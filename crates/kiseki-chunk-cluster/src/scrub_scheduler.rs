//! Scrub scheduler (Phase 16c step 5).
//!
//! Glues steps 3+4 to the 16b scrub primitives: walks the local
//! store with [`AsyncChunkOps::list_chunk_ids`], queries the
//! Raft state machine via [`LogOps::cluster_chunk_state_get`] /
//! `_iter`, and drives the orphan + under-replication scrub
//! orchestrators against the result.
//!
//! Layered for testability:
//!
//! - [`ScrubScheduler::run_once`] executes a single pass — easy to
//!   drive from a unit test with mocks for every dependency.
//! - [`ScrubScheduler::start_periodic`] spawns a tokio task that
//!   calls `run_once` on a fixed interval; ergonomic for the
//!   server runtime.
//!
//! Spec: closes Finding 1 from
//! `specs/findings/phase-16b-adversary-audit.md`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_log::traits::LogOps;

use crate::scrub::{
    ChunkPlacementWithLen, ChunkScrubInfo, ClusterChunkOracle, FragmentAvailabilityOracle,
    OrphanDeleter, OrphanScrub, OrphanScrubPolicy, OrphanScrubReport, Repairer,
    UnderReplicationPolicy, UnderReplicationReport, UnderReplicationScrub,
};

/// Result of one scrub pass — orphan + under-replication combined.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScrubReport {
    /// Orphan-fragment scrub outcomes.
    pub orphan: OrphanScrubReport,
    /// Under-replication scrub outcomes.
    pub under_replication: UnderReplicationReport,
}

/// The shards whose `cluster_chunk_state` the scrub reads: every shard
/// this node hosts. Under D28g stage 1 that is every shard of the cluster.
pub type ShardSource = Arc<dyn Fn() -> Vec<ShardId> + Send + Sync>;

/// Every `cluster_chunk_state` row: (tenant, chunk, entry).
type ChunkRows = Vec<(
    OrgId,
    ChunkId,
    kiseki_log::raft::state_machine::ClusterChunkStateEntry,
)>;

/// What a row says is where, if it is live.
fn candidate(
    (tenant, chunk_id, row): (
        OrgId,
        ChunkId,
        kiseki_log::raft::state_machine::ClusterChunkStateEntry,
    ),
) -> Option<ChunkPlacementWithLen> {
    let live = !row.tombstoned && !row.placement.is_empty();
    live.then(|| ChunkPlacementWithLen {
        tenant,
        chunk_id,
        placement: row.placement,
        original_len: usize::try_from(row.original_len).unwrap_or(0),
    })
}

/// Answers the orphan scrub from the live rows of every shard: a chunk has
/// cluster metadata if any shard, under any tenant, holds a non-tombstoned
/// row for it.
struct LiveSetOracle {
    live: std::collections::HashSet<ChunkId>,
    started_at: std::time::Instant,
}

#[async_trait::async_trait]
impl ClusterChunkOracle for LiveSetOracle {
    async fn check(&self, chunk_id: ChunkId) -> ChunkScrubInfo {
        // Age as `LogChunkOracle` measures it: time since this oracle was
        // built, i.e. since the pass began (see the 2026-12-19 note in
        // `enforcement-parity.md`: this keeps the orphan scrub from ever
        // reaching the 24 h TTL).
        ChunkScrubInfo {
            age: self.started_at.elapsed(),
            has_cluster_metadata: self.live.contains(&chunk_id),
        }
    }
}

/// The live rows of all shards, as they were when all were caught up with.
pub struct LiveRows {
    /// Of a chunk whose live rows do not say where it is there is nothing.
    of: HashMap<ChunkId, Vec<ChunkPlacementWithLen>>,
    /// The chunks that a row says are deleted.
    deleted: HashSet<ChunkId>,
}

/// What becomes of a copy or fragment that this node cannot read any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    /// All pieces that the chunk's rows ask for are there: this one is not needed.
    No,
    /// No row asks for the chunk. It is deleted, and the reclaim sweep frees it; or it belongs
    /// to an upload that goes on, and is asked for later, or was given up, and never is.
    NotAskedFor,
    /// All that was missing of the chunk was stored again just now.
    Stored,
    /// Not all of it can be stored again yet.
    Waits,
    /// No node has the chunk, or too few have pieces of it.
    Lost,
}

/// Scheduler holding every dependency needed for a scrub pass.
/// Build once at runtime startup; call [`run_once`] from a
/// `tokio::time::interval` loop or directly from tests.
pub struct ScrubScheduler {
    log: Arc<dyn LogOps>,
    local: Arc<dyn AsyncChunkOps>,
    peer_oracle: Arc<dyn FragmentAvailabilityOracle>,
    deleter: Arc<dyn OrphanDeleter>,
    repairer: Arc<dyn Repairer>,
    orphan_policy: OrphanScrubPolicy,
    under_replication_policy: UnderReplicationPolicy,
    /// Phase 16e step 3: when set, the under-replication scrub
    /// uses [`UnderReplicationScrub::run_ec`] + the repairer's
    /// `repair_ec` method (decode + re-encode). When `None` the
    /// legacy Replication-N path runs.
    strategy: Option<crate::ec::EcStrategy>,
    shards: ShardSource,
    /// All nodes, for a chunk that no row says the nodes of.
    nodes: Vec<u64>,
}

impl ScrubScheduler {
    /// Build a scheduler with explicit policies.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        log: Arc<dyn LogOps>,
        local: Arc<dyn AsyncChunkOps>,
        peer_oracle: Arc<dyn FragmentAvailabilityOracle>,
        deleter: Arc<dyn OrphanDeleter>,
        repairer: Arc<dyn Repairer>,
        shards: ShardSource,
        orphan_policy: OrphanScrubPolicy,
        under_replication_policy: UnderReplicationPolicy,
    ) -> Self {
        Self {
            log,
            local,
            peer_oracle,
            deleter,
            repairer,
            orphan_policy,
            under_replication_policy,
            strategy: None,
            shards,
            nodes: Vec::new(),
        }
    }

    /// The cluster's nodes. Without them [`Self::may_go`] only lets go what was deleted.
    #[must_use]
    pub fn with_nodes(mut self, nodes: Vec<u64>) -> Self {
        self.nodes = nodes;
        self
    }

    /// Phase 16e step 3: configure the EC strategy. When set,
    /// `run_once` builds candidate placements with `original_len`
    /// from `cluster_chunk_state` and dispatches via
    /// `UnderReplicationScrub::run_ec`.
    #[must_use]
    pub fn with_strategy(mut self, strategy: crate::ec::EcStrategy) -> Self {
        self.strategy = Some(strategy);
        self
    }

    /// Execute one scrub pass. Reads the local chunk set + the
    /// `cluster_chunk_state` table, runs both scrub orchestrators,
    /// and returns the combined report.
    ///
    /// # Errors
    /// Returns [`kiseki_log::error::LogError`] only on the
    /// `cluster_chunk_state_iter` call — every other dep absorbs
    /// errors into the per-scrub report.
    pub async fn run_once(&self) -> Result<ScrubReport, kiseki_log::error::LogError> {
        // Every shard's rows. Before 2026-12-19 only shard 1's were read,
        // so chunks recorded in any other shard were never repaired, and
        // the orphan scrub judged them unreferenced.
        let shards = (self.shards)();
        let rows = self.rows(&shards).await?;
        let orphan = self.orphan_pass(&shards, &rows).await;
        Ok(ScrubReport {
            orphan,
            under_replication: self.repair_pass(rows).await,
        })
    }

    /// Stores the copies again that node `me` has lost, soon after a start
    /// without one of its devices (I-D1). The other nodes find them too, but
    /// at their next periodic pass.
    ///
    /// At first neither all rows nor all nodes may be there, and a node that
    /// does not answer looks like one without copies. So it goes on until two
    /// passes in a row see the same number of chunks and the second finds all
    /// copies, or `passes` are over. The periodic pass finds what is left.
    #[must_use]
    pub fn repair_soon(
        self: Arc<Self>,
        me: u64,
        pause: Duration,
        passes: u32,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut seen = 0;
            for _ in 0..passes {
                tokio::time::sleep(pause).await;
                let mut rows = match self.rows(&(self.shards)()).await {
                    Ok(rows) => rows,
                    Err(e) => {
                        tracing::warn!(error = %e, "repair after a lost device: tried again");
                        continue;
                    }
                };
                rows.retain(|(_, _, row)| row.placement.contains(&me));
                let pass = self.repair_pass(rows).await;
                tracing::info!(
                    chunks = pass.scanned,
                    repaired = pass.repaired,
                    errors = pass.repair_errors,
                    lost = pass.lost,
                    "repair after a lost device",
                );
                if pass.scanned > 0 && pass.healthy == pass.scanned && pass.scanned == seen {
                    return;
                }
                seen = pass.scanned;
            }
        })
    }

    async fn rows(&self, shards: &[ShardId]) -> Result<ChunkRows, kiseki_log::error::LogError> {
        let mut rows = ChunkRows::new();
        for shard in shards {
            rows.extend(self.log.cluster_chunk_state_iter(*shard).await?);
        }
        Ok(rows)
    }

    /// For [`Self::store_again`].
    ///
    /// # Errors
    /// A shard cannot be read, or not be caught up with: what a row says that is not here
    /// yet would be missing.
    pub async fn live_rows(&self) -> Result<LiveRows, kiseki_log::error::LogError> {
        // The control plane may have made a shard that this node does not have yet.
        if !self.local.may_reclaim(kiseki_chunk::Cover::Nothing).await {
            return Err(kiseki_log::error::LogError::Unavailable);
        }
        let shards = (self.shards)();
        if shards.is_empty() || !self.log.counts_chunk_references() {
            // Otherwise it would look as if nothing were used.
            return Err(kiseki_log::error::LogError::Unavailable);
        }
        let shards = crate::reclaim::all_caught_up(self.log.as_ref(), shards).await?;
        let (mut of, mut deleted) = (HashMap::<_, Vec<_>>::new(), HashSet::new());
        for (tenant, chunk_id, row) in self.rows(&shards).await? {
            if row.tombstoned {
                deleted.insert(chunk_id);
            } else {
                let there = candidate((tenant, chunk_id, row));
                of.entry(chunk_id).or_default().extend(there);
            }
        }
        Ok(LiveRows { of, deleted })
    }

    /// Whether this node's piece of a chunk that no row asks for may go: the chunk was deleted,
    /// or other nodes have enough of it. Otherwise it can be the last that there is of an
    /// upload that goes on.
    pub async fn may_go(&self, rows: &LiveRows, chunk_id: ChunkId) -> bool {
        if rows.deleted.contains(&chunk_id) {
            return true;
        }
        let copies = self.under_replication_policy.target_copies;
        let whole = crate::ec::EcStrategy::Replication { copies };
        let form = self.strategy.unwrap_or(whole);
        let nodes =
            crate::placement::pick_placement(&chunk_id, &self.nodes, form.total_fragments());
        let there = match form {
            crate::ec::EcStrategy::Ec { .. } => self.peer_oracle.check(chunk_id, &nodes).await,
            crate::ec::EcStrategy::Replication { .. } => {
                self.peer_oracle.check_replicas(chunk_id, &nodes).await
            }
        };
        there.into_iter().filter(|there| *there).count() >= form.min_fragments_for_read()
    }

    /// Stores what is missing of the chunk again where its rows say, and tells whether the
    /// cluster still wants the piece that this node cannot read.
    pub async fn store_again(&self, rows: &LiveRows, chunk_id: ChunkId) -> Wanted {
        let Some(rows) = rows.of.get(&chunk_id) else {
            return Wanted::NotAskedFor;
        };
        if rows.is_empty() {
            return Wanted::Waits;
        }
        let pass = self.repair(rows.iter().cloned()).await;
        if pass.healthy == pass.scanned {
            Wanted::No
        } else if pass.lost > 0 {
            Wanted::Lost
        } else if pass.repair_errors == 0 {
            Wanted::Stored
        } else {
            Wanted::Waits
        }
    }

    async fn orphan_pass(&self, shards: &[ShardId], rows: &ChunkRows) -> OrphanScrubReport {
        // Orphan scrub: walk the local store against the live rows of
        // every shard. With no shard to read, every chunk would look
        // unreferenced, so the pass deletes nothing (fail closed).
        if shards.is_empty() {
            tracing::warn!("scrub: no shard to read; orphan scrub skipped");
            crate::scrub::OrphanScrubReport::default()
        } else {
            let local_ids = self.local.list_chunk_ids().await;
            let oracle = LiveSetOracle {
                live: rows
                    .iter()
                    .filter(|(_, _, e)| !e.tombstoned)
                    .map(|(_, c, _)| *c)
                    .collect(),
                started_at: std::time::Instant::now(),
            };
            OrphanScrub::new(self.orphan_policy)
                .run(&local_ids, &oracle, self.deleter.as_ref())
                .await
        }
    }

    async fn repair_pass(&self, rows: ChunkRows) -> UnderReplicationReport {
        // Under-replication scrub: ask the peer oracle about each row's
        // placement.
        self.repair(rows.into_iter().filter_map(candidate)).await
    }

    /// Look for the missing pieces of each chunk and store them again, in the
    /// form its row says. A row that is older than the cluster's last growth
    /// can say another form than the cluster has now (I-L5): whole copies in
    /// an EC cluster.
    async fn repair(
        &self,
        candidates: impl Iterator<Item = ChunkPlacementWithLen>,
    ) -> UnderReplicationReport {
        let UnderReplicationPolicy {
            target_copies: copies,
            min_acks,
        } = self.under_replication_policy;
        let strategy = self
            .strategy
            .unwrap_or(crate::ec::EcStrategy::Replication { copies });
        let today = crate::defaults::ClusterDurabilityDefaults {
            copies,
            min_acks,
            strategy,
        };
        let mut by_form = std::collections::BTreeMap::<usize, Vec<_>>::new();
        for c in candidates {
            by_form.entry(c.placement.len()).or_default().push(c);
        }
        let mut report = UnderReplicationReport::default();
        for (slots, chunks) in by_form {
            let form = crate::defaults::stored_as(slots, today);
            let policy = UnderReplicationPolicy {
                target_copies: form.copies,
                min_acks: form.min_acks,
            };
            let scrub = UnderReplicationScrub::new(policy).with_strategy(form.strategy);
            let (oracle, repairer) = (self.peer_oracle.as_ref(), self.repairer.as_ref());
            report.add(&scrub.run_ec(&chunks, oracle, repairer).await);
        }
        report
    }

    /// Trigger a scrub pass *now* without disrupting the periodic
    /// schedule (ADR-025 W4 — `TriggerScrub`). Spawns a tokio task
    /// that calls [`run_once`] once and returns immediately so the
    /// admin RPC can hand back a `scrub_id` without waiting for the
    /// pass to complete. Returns the spawned `JoinHandle` for
    /// callers that want to await completion in tests.
    #[must_use]
    pub fn trigger_now(self: Arc<Self>) -> tokio::task::JoinHandle<ScrubReport> {
        tokio::spawn(async move {
            match self.run_once().await {
                Ok(r) => {
                    tracing::info!(
                        orphan_deleted = r.orphan.deleted,
                        under_repl_repaired = r.under_replication.repaired,
                        under_repl_critical = r.under_replication.critical,
                        under_repl_lost = r.under_replication.lost,
                        "scrub triggered manually completed"
                    );
                    r
                }
                Err(e) => {
                    tracing::warn!(error=%e, "manual scrub trigger failed");
                    ScrubReport::default()
                }
            }
        })
    }

    /// Repair a specific chunk on demand (ADR-025 W4 — `RepairChunk`).
    /// Looks up the chunk's placement in `cluster_chunk_state`,
    /// probes peers via the configured oracle, and triggers
    /// repair via the configured `Repairer` if any fragment is
    /// missing.
    ///
    /// Returns `Ok(true)` if the chunk was already healthy at the
    /// time of the call (caller's `RepairChunkResponse.already_healthy`),
    /// `Ok(false)` if it was repaired (the repair is awaited), or
    /// `Err(...)` on a hard failure (chunk not in `cluster_chunk_state`,
    /// log read error) or when the repair did not restore it: lost,
    /// still critical, or a repair error (#374 item 6).
    pub async fn repair_one_chunk(&self, chunk_id: ChunkId) -> Result<bool, String> {
        let mut row = None;
        for shard in (self.shards)() {
            let rows = self
                .log
                .cluster_chunk_state_iter(shard)
                .await
                .map_err(|e| format!("cluster_chunk_state read: {e}"))?;
            if let Some(r) = rows
                .into_iter()
                .find(|(_, cid, e)| *cid == chunk_id && !e.tombstoned)
            {
                row = Some(r);
                break;
            }
        }
        let Some((tenant, _, entry)) = row else {
            return Err(format!(
                "chunk {chunk_id:?} not found in cluster_chunk_state",
            ));
        };
        if entry.tombstoned {
            return Err(format!("chunk {chunk_id:?} is tombstoned"));
        }
        if entry.placement.is_empty() {
            return Err(format!("chunk {chunk_id:?} has empty placement"));
        }
        let candidate = ChunkPlacementWithLen {
            tenant,
            chunk_id,
            placement: entry.placement,
            original_len: usize::try_from(entry.original_len).unwrap_or(0),
        };
        let report = self.repair(std::iter::once(candidate)).await;
        // Read the whole report: `repaired == 0` alone also holds for a
        // chunk the scrub could not repair (lost or still critical).
        if report.healthy > 0 {
            Ok(true)
        } else if report.repaired > 0 && report.lost == 0 && report.repair_errors == 0 {
            Ok(false)
        } else {
            Err(format!(
                "chunk {chunk_id:?} not repaired: lost={} critical={} repair_errors={}",
                report.lost, report.critical, report.repair_errors,
            ))
        }
    }

    /// Spawn a tokio task that calls [`run_once`] every `interval`.
    /// Errors from `run_once` are logged and the loop continues —
    /// a one-shard hiccup must not stall the rest. Phase 16e step 4
    /// adds graceful shutdown: the loop exits cleanly when
    /// `shutdown.changed()` fires (caller sends `true`), so the
    /// returned `JoinHandle` joins normally rather than via abort.
    #[must_use]
    pub fn start_periodic(
        self: Arc<Self>,
        interval: Duration,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            // Skip the immediate fire so the runtime has time to settle.
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // first tick fires immediately; absorb it
            loop {
                tokio::select! {
                    biased; // check shutdown first so a pending tick + shutdown
                            // exits cleanly instead of running one more pass
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            tracing::info!("scrub scheduler: shutdown received, draining");
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        match self.run_once().await {
                            Ok(report) => {
                                if report.orphan.deleted > 0
                                    || report.under_replication.repaired > 0
                                {
                                    tracing::info!(
                                        orphan_deleted = report.orphan.deleted,
                                        under_repl_repaired = report.under_replication.repaired,
                                        under_repl_critical = report.under_replication.critical,
                                        under_repl_lost = report.under_replication.lost,
                                        "scrub pass made changes",
                                    );
                                }
                            }
                            Err(e) => {
                                tracing::warn!(error=%e, "scrub pass failed");
                            }
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use kiseki_chunk::ChunkError;
    use kiseki_common::ids::{ChunkId, NodeId, SequenceNumber};
    use kiseki_crypto::envelope::Envelope;
    use kiseki_log::raft::state_machine::ClusterChunkStateEntry;

    use super::*;

    fn cid(b: u8) -> ChunkId {
        ChunkId([b; 32])
    }

    fn shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }

    fn one_shard() -> ShardSource {
        Arc::new(|| vec![shard()])
    }

    fn tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(2))
    }

    /// `AsyncChunkOps` mock returning a fixed `list_chunk_ids`.
    /// Other methods are unreachable for the scheduler tests.
    struct FakeLocalChunks {
        chunk_ids: Vec<ChunkId>,
    }

    #[async_trait]
    impl AsyncChunkOps for FakeLocalChunks {
        async fn write_chunk(&self, _env: Envelope, _pool: &str) -> Result<bool, ChunkError> {
            unreachable!("scheduler test does not write")
        }
        async fn read_chunk(
            &self,
            _id: &ChunkId,
            _original_len: Option<u64>,
        ) -> Result<Envelope, ChunkError> {
            unreachable!("scheduler test does not read")
        }
        async fn increment_refcount(&self, _id: &ChunkId) -> Result<u64, ChunkError> {
            unreachable!()
        }
        async fn try_increment_if_exists(&self, _id: &ChunkId) -> Result<Option<u64>, ChunkError> {
            unreachable!("scheduler test does not dedup-write")
        }
        async fn decrement_refcount(&self, _id: &ChunkId) -> Result<u64, ChunkError> {
            unreachable!()
        }
        async fn set_retention_hold(&self, _id: &ChunkId, _hold: &str) -> Result<(), ChunkError> {
            Ok(())
        }
        async fn release_retention_hold(
            &self,
            _id: &ChunkId,
            _hold: &str,
        ) -> Result<(), ChunkError> {
            Ok(())
        }
        async fn gc(&self) -> u64 {
            0
        }
        async fn refcount(&self, _id: &ChunkId) -> Result<u64, ChunkError> {
            Ok(0)
        }
        async fn list_chunk_ids(&self) -> Vec<ChunkId> {
            self.chunk_ids.clone()
        }
    }

    /// `LogOps` mock answering only the `cluster_chunk_state` methods.
    struct FakeLog {
        single: HashMap<ChunkId, ClusterChunkStateEntry>,
        iter: Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>,
        /// When non-empty, rows per shard: `get` and `iter` answer from
        /// the shard asked, as the real log does.
        by_shard: HashMap<ShardId, Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>>,
    }

    #[async_trait]
    impl LogOps for FakeLog {
        fn counts_chunk_references(&self) -> bool {
            true
        }
        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
            _under: Vec<kiseki_log::leases::LeaseProof>,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn put_intent_and_fan(
            &self,
            _shard_id: ShardId,
            _intent: kiseki_log::intent::WriteIntent,
        ) -> Result<(), kiseki_log::error::LogError> {
            unreachable!()
        }
        async fn append_delta(
            &self,
            _req: kiseki_log::traits::AppendDeltaRequest,
        ) -> Result<SequenceNumber, kiseki_log::error::LogError> {
            unreachable!()
        }
        async fn read_deltas(
            &self,
            _req: kiseki_log::traits::ReadDeltasRequest,
        ) -> Result<Vec<kiseki_log::delta::Delta>, kiseki_log::error::LogError> {
            unreachable!()
        }
        async fn shard_health(
            &self,
            shard_id: ShardId,
        ) -> Result<kiseki_log::shard::ShardInfo, kiseki_log::error::LogError> {
            if !self.by_shard.is_empty() && !self.by_shard.contains_key(&shard_id) {
                return Err(kiseki_log::error::LogError::ShardNotFound(shard_id));
            }
            Ok(kiseki_log::shard::ShardInfo {
                shard_id,
                tenant_id: tenant(),
                raft_members: vec![NodeId(1)],
                voters: vec![NodeId(1)],
                leader: None,
                tip: SequenceNumber(0),
                delta_count: 0,
                byte_size: 0,
                state: kiseki_log::shard::ShardState::Healthy,
                config: kiseki_log::shard::ShardConfig::default(),
                range_start: [0; 32],
                range_end: [0xff; 32],
                born: Vec::new(),
                children: Vec::new(),
            })
        }
        async fn set_maintenance(
            &self,
            _shard_id: ShardId,
            _enabled: bool,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }
        async fn truncate_log(
            &self,
            _shard_id: ShardId,
        ) -> Result<SequenceNumber, kiseki_log::error::LogError> {
            Ok(SequenceNumber(0))
        }
        async fn compact_shard(
            &self,
            _shard_id: ShardId,
        ) -> Result<u64, kiseki_log::error::LogError> {
            Ok(0)
        }
        fn create_shard(
            &self,
            _shard_id: ShardId,
            _tenant_id: OrgId,
            _node_id: NodeId,
            _config: kiseki_log::shard::ShardConfig,
        ) {
        }
        fn update_shard_range(
            &self,
            _shard_id: ShardId,
            _range_start: [u8; 32],
            _range_end: [u8; 32],
        ) {
        }
        fn set_shard_state(&self, _shard_id: ShardId, _state: kiseki_log::shard::ShardState) {}
        fn set_shard_config(&self, _shard_id: ShardId, _config: kiseki_log::shard::ShardConfig) {}
        async fn register_consumer(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }
        async fn advance_watermark(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), kiseki_log::error::LogError> {
            Ok(())
        }

        async fn cluster_chunk_state_get(
            &self,
            shard_id: ShardId,
            tenant_id: OrgId,
            chunk_id: ChunkId,
        ) -> Result<Option<ClusterChunkStateEntry>, kiseki_log::error::LogError> {
            if !self.by_shard.is_empty() {
                return Ok(self.by_shard.get(&shard_id).and_then(|rows| {
                    rows.iter()
                        .find(|(t, c, _)| *t == tenant_id && *c == chunk_id)
                        .map(|(_, _, e)| e.clone())
                }));
            }
            Ok(self.single.get(&chunk_id).cloned())
        }
        async fn cluster_chunk_state_iter(
            &self,
            shard_id: ShardId,
        ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, kiseki_log::error::LogError>
        {
            if !self.by_shard.is_empty() {
                return Ok(self.by_shard.get(&shard_id).cloned().unwrap_or_default());
            }
            Ok(self.iter.clone())
        }
    }

    struct FakePeerOracle;

    #[async_trait]
    impl FragmentAvailabilityOracle for FakePeerOracle {
        async fn check(&self, _chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
            // Pretend every peer reports `true` (healthy) — the
            // under-replication scrub should observe Healthy.
            vec![true; peer_ids.len()]
        }
    }

    #[derive(Default)]
    struct FakeDeleter {
        deleted: Mutex<Vec<ChunkId>>,
    }

    #[async_trait]
    impl OrphanDeleter for FakeDeleter {
        async fn delete(&self, chunk_id: ChunkId) -> Result<bool, String> {
            self.deleted.lock().unwrap().push(chunk_id);
            Ok(true)
        }
    }

    #[derive(Default)]
    struct FakeRepairer {
        repairs: Mutex<u32>,
    }

    #[async_trait]
    impl Repairer for FakeRepairer {
        async fn repair(
            &self,
            _t: OrgId,
            _chunk_id: ChunkId,
            _from: u64,
            _to: u64,
        ) -> Result<(), String> {
            *self.repairs.lock().unwrap() += 1;
            Ok(())
        }
    }

    /// Copies of one chunk on nodes 1 to 3. No node answers the first look, and
    /// the first repair fails.
    #[derive(Default)]
    struct Copies {
        there: Mutex<Vec<bool>>,
        looks: Mutex<u32>,
        repairs: Mutex<u32>,
    }

    #[async_trait]
    impl FragmentAvailabilityOracle for Copies {
        async fn check(&self, _chunk_id: ChunkId, _peer_ids: &[u64]) -> Vec<bool> {
            let mut looks = self.looks.lock().unwrap();
            *looks += 1;
            if *looks == 1 {
                return vec![false; 3];
            }
            self.there.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Repairer for Copies {
        async fn repair(
            &self,
            _t: OrgId,
            _chunk_id: ChunkId,
            _from: u64,
            to: u64,
        ) -> Result<(), String> {
            let mut repairs = self.repairs.lock().unwrap();
            *repairs += 1;
            if *repairs == 1 {
                return Err("not up yet".into());
            }
            self.there.lock().unwrap()[usize::try_from(to).unwrap() - 1] = true;
            Ok(())
        }
    }

    /// I-D1. After a start without a device the lost copies are stored again
    /// at once, all of them, also if a first try comes too early.
    #[tokio::test(start_paused = true)]
    async fn lost_copies_are_stored_again_soon_after_the_start() {
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let copies = |there: [bool; 3]| {
            Arc::new(Copies {
                there: Mutex::new(there.to_vec()),
                ..Default::default()
            })
        };
        let scheduler = |copies: &Arc<Copies>| {
            Arc::new(ScrubScheduler::new(
                Arc::new(FakeLog {
                    single: HashMap::new(),
                    iter: vec![(OrgId(uuid::Uuid::from_u128(1)), cid(0xE1), entry.clone())],
                    by_shard: HashMap::new(),
                }),
                Arc::new(FakeLocalChunks {
                    chunk_ids: Vec::new(),
                }),
                Arc::clone(copies) as Arc<dyn FragmentAvailabilityOracle>,
                Arc::new(FakeDeleter::default()),
                Arc::clone(copies) as Arc<dyn Repairer>,
                one_shard(),
                OrphanScrubPolicy::default(),
                UnderReplicationPolicy {
                    target_copies: 3,
                    min_acks: 2,
                },
            ))
        };
        let pause = Duration::from_secs(10);
        let lost = copies([true, false, false]);
        let started = tokio::time::Instant::now();
        scheduler(&lost).repair_soon(3, pause, 30).await.unwrap();
        assert_eq!(*lost.there.lock().unwrap(), [true; 3]);
        // Nobody there, one of two stored, the other, all there.
        assert_eq!(started.elapsed(), pause * 4);

        // It ends where a repair never works.
        let hopeless = copies([false; 3]);
        scheduler(&hopeless).repair_soon(3, pause, 7).await.unwrap();
        assert_eq!(*hopeless.looks.lock().unwrap(), 7);

        // It leaves alone what is not on this node.
        let others = copies([true, false, false]);
        scheduler(&others).repair_soon(4, pause, 7).await.unwrap();
        assert_eq!(*others.looks.lock().unwrap(), 0);
    }

    fn row(refcount: u64, tombstoned: bool, placement: &[u64]) -> ClusterChunkStateEntry {
        ClusterChunkStateEntry {
            refcount,
            placement: placement.to_vec(),
            tombstoned,
            created_ms: 0,
            original_len: 64,
            relocated: false,
        }
    }

    /// Of a chunk with these pieces, all rows in one shard. The first repair fails.
    fn with_rows(
        rows: &[ClusterChunkStateEntry],
        there: &[bool],
        strategy: crate::ec::EcStrategy,
    ) -> ScrubScheduler {
        let copies = Arc::new(Copies {
            there: Mutex::new(there.to_vec()),
            looks: Mutex::new(1),
            ..Default::default()
        });
        let rows = rows.iter().map(|row| (tenant(), cid(1), row.clone()));
        let policy = UnderReplicationPolicy {
            target_copies: u8::try_from(there.len()).unwrap(),
            min_acks: 2,
        };
        ScrubScheduler::new(
            Arc::new(FakeLog {
                single: HashMap::new(),
                iter: rows.collect(),
                by_shard: HashMap::new(),
            }),
            Arc::new(FakeLocalChunks { chunk_ids: vec![] }),
            Arc::clone(&copies) as Arc<dyn FragmentAvailabilityOracle>,
            Arc::new(FakeDeleter::default()),
            copies,
            one_shard(),
            OrphanScrubPolicy::default(),
            policy,
        )
        .with_strategy(strategy)
    }

    /// ADR-050 D7: what the node cannot read is not needed, comes back, waits, or is lost.
    #[tokio::test]
    async fn a_piece_that_cannot_be_read_is_told_by_the_rows_of_its_chunk() {
        const WHOLE: crate::ec::EcStrategy = crate::ec::EcStrategy::Replication { copies: 3 };
        let ask = |scrub: ScrubScheduler| async move {
            let rows = scrub.live_rows().await.unwrap();
            let first = scrub.store_again(&rows, cid(1)).await;
            [first, scrub.store_again(&rows, cid(1)).await]
        };
        let used = [row(1, false, &[1, 2, 3])];
        let whole = |there: [bool; 3]| ask(with_rows(&used, &there, WHOLE));
        assert_eq!(whole([true; 3]).await, [Wanted::No; 2]);
        let (yes, no) = (true, false);
        assert_eq!(whole([yes, yes, no]).await, [Wanted::Waits, Wanted::Stored]);
        assert_eq!(whole([no; 3]).await, [Wanted::Lost; 2]);

        // Whether it is deleted, or the upload is not over: that is not for this to tell.
        for none in [&[][..], &[row(0, true, &[1, 2, 3])]] {
            let told = ask(with_rows(none, &[yes; 3], WHOLE)).await;
            assert_eq!(told, [Wanted::NotAskedFor; 2]);
        }
        // It is used, and nobody knows where it is.
        let nowhere = ask(with_rows(&[row(1, false, &[])], &[yes; 3], WHOLE)).await;
        assert_eq!(nowhere, [Wanted::Waits; 2]);

        // Four of six are enough, three are not.
        let ec = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        let used = [row(1, false, &[1, 2, 3, 4, 5, 6])];
        let few = with_rows(&used, &[yes, yes, yes, no, no, no], ec);
        assert_eq!(ask(few).await, [Wanted::Lost; 2]);
        let enough = with_rows(&used, &[yes, yes, yes, yes, yes, no], ec);
        assert_eq!(ask(enough).await, [Wanted::Waits, Wanted::Stored]);
    }

    /// ADR-050 D7: the part of an upload is acknowledged with as many pieces as it needs, and
    /// nothing stores the others before the upload is complete.
    #[tokio::test]
    async fn the_last_pieces_of_an_upload_do_not_go() {
        let (yes, no) = (true, false);
        let ec = crate::ec::EcStrategy::Ec { data: 4, parity: 2 };
        let whole = crate::ec::EcStrategy::Replication { copies: 3 };
        let ask = |rows: &[ClusterChunkStateEntry], there: &[bool], form| {
            let nodes = (1..=there.len() as u64).collect();
            let scrub = with_rows(rows, there, form).with_nodes(nodes);
            async move {
                let rows = scrub.live_rows().await.unwrap();
                scrub.may_go(&rows, cid(1)).await
            }
        };
        assert!(ask(&[], &[yes, yes, yes, yes, no, no], ec).await);
        assert!(!ask(&[], &[yes, yes, yes, no, no, no], ec).await);
        assert!(ask(&[], &[no, no, yes], whole).await);
        assert!(!ask(&[], &[no; 3], whole).await);
        let deleted = [row(0, true, &[1, 2, 3])];
        assert!(ask(&deleted, &[no; 3], whole).await);
    }

    /// Without all rows a chunk would look unused, and its last copy would be dropped.
    #[tokio::test]
    async fn without_every_shard_nothing_is_said_to_be_unused() {
        let strategy = crate::ec::EcStrategy::Replication { copies: 3 };
        let mut scrub = with_rows(&[], &[true; 3], strategy);
        assert!(scrub.live_rows().await.is_ok());
        let fence = Arc::new(kiseki_chunk::ReclaimFence::open_without_holds());
        let store = kiseki_chunk::SyncBridge::new(kiseki_chunk::ChunkStore::new());
        scrub.local = Arc::new(store.with_reclaim_fence(Arc::clone(&fence)));
        fence.set_held(1);
        assert!(scrub.live_rows().await.is_ok(), "a hold hides no shard");
        fence.set_caught_up(false);
        assert!(scrub.live_rows().await.is_err());
        fence.set_caught_up(true);
        // It is asked first: a new shard is there before the control plane is caught up with.
        let behind = Arc::clone(&fence);
        scrub.shards = Arc::new(move || {
            assert!(behind.reclaim_allowed(kiseki_chunk::Cover::Nothing));
            behind.set_caught_up(false);
            vec![shard()]
        });
        assert!(scrub.live_rows().await.is_ok());
        assert!(scrub.live_rows().await.is_err());
        fence.set_caught_up(true);
        scrub.shards = Arc::new(Vec::new);
        assert!(scrub.live_rows().await.is_err());
        // A log that has the shard, and does not count what is used.
        let log = kiseki_log::MemShardStore::new();
        let config = kiseki_log::shard::ShardConfig::default();
        log.create_shard(shard(), tenant(), NodeId(1), config);
        scrub.shards = one_shard();
        scrub.log = Arc::new(log);
        assert!(scrub.live_rows().await.is_err());
        // One that cannot be caught up with.
        scrub.shards = Arc::new(|| vec![shard(), ShardId(uuid::Uuid::from_u128(9))]);
        scrub.log = Arc::new(FakeLog {
            single: HashMap::new(),
            iter: Vec::new(),
            by_shard: HashMap::from([(shard(), Vec::new())]),
        });
        assert!(scrub.live_rows().await.is_err());
    }

    struct DeadPeerOracle;

    #[async_trait]
    impl FragmentAvailabilityOracle for DeadPeerOracle {
        async fn check(&self, _chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
            vec![false; peer_ids.len()]
        }
    }

    /// #374 item 6: a manual repair of a chunk no peer holds must not be
    /// reported as "already healthy" (`repaired == 0` was read as
    /// healthy, so a lost chunk was recorded as Succeeded).
    #[tokio::test]
    async fn repair_of_a_lost_chunk_is_an_error_not_already_healthy() {
        let id = cid(0xC7);
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single: HashMap::from([(id, entry.clone())]),
            iter: vec![(tenant(), id, entry)],
            by_shard: HashMap::new(),
        });
        let scheduler = ScrubScheduler::new(
            log,
            Arc::new(FakeLocalChunks { chunk_ids: vec![] }),
            Arc::new(DeadPeerOracle),
            Arc::new(FakeDeleter::default()),
            Arc::new(FakeRepairer::default()),
            one_shard(),
            OrphanScrubPolicy::default(),
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );
        let r = scheduler.repair_one_chunk(id).await;
        assert!(r.is_err(), "a lost chunk was reported as {r:?}");
    }

    /// A healthy chunk is still reported as already healthy.
    #[tokio::test]
    async fn repair_of_a_healthy_chunk_is_already_healthy() {
        let id = cid(0xC8);
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single: HashMap::from([(id, entry.clone())]),
            iter: vec![(tenant(), id, entry)],
            by_shard: HashMap::new(),
        });
        let scheduler = ScrubScheduler::new(
            log,
            Arc::new(FakeLocalChunks { chunk_ids: vec![] }),
            Arc::new(FakePeerOracle),
            Arc::new(FakeDeleter::default()),
            Arc::new(FakeRepairer::default()),
            one_shard(),
            OrphanScrubPolicy::default(),
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );
        assert_eq!(scheduler.repair_one_chunk(id).await, Ok(true));
    }

    /// Phase 16c step 5: a fully-healthy 3-node cluster scrub pass
    /// scans every local chunk, finds metadata for each, and reports
    /// nothing to do.
    #[tokio::test]
    async fn run_once_healthy_cluster_does_nothing() {
        let chunk_ids = vec![cid(0xA1), cid(0xA2)];
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let single: HashMap<_, _> = chunk_ids.iter().map(|id| (*id, entry.clone())).collect();
        let iter = chunk_ids
            .iter()
            .map(|id| (tenant(), *id, entry.clone()))
            .collect();

        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single,
            iter,
            by_shard: HashMap::new(),
        });
        let local: Arc<dyn AsyncChunkOps> = Arc::new(FakeLocalChunks { chunk_ids });
        let peer_oracle: Arc<dyn FragmentAvailabilityOracle> = Arc::new(FakePeerOracle);
        let deleter: Arc<dyn OrphanDeleter> = Arc::new(FakeDeleter::default());
        let repairer: Arc<dyn Repairer> = Arc::new(FakeRepairer::default());

        let scheduler = ScrubScheduler::new(
            log,
            local,
            peer_oracle,
            Arc::clone(&deleter),
            Arc::clone(&repairer),
            one_shard(),
            OrphanScrubPolicy::default(),
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );

        let report = scheduler.run_once().await.expect("ok");
        assert_eq!(report.orphan.scanned, 2, "every local chunk scanned");
        assert_eq!(report.orphan.deleted, 0, "healthy cluster: nothing deleted");
        assert_eq!(report.under_replication.scanned, 2);
        assert_eq!(report.under_replication.healthy, 2);
        assert_eq!(report.under_replication.repaired, 0);
    }

    /// Phase 16c step 5: when a local chunk has no
    /// `cluster_chunk_state` row AND age (process uptime) ≥ TTL, the
    /// orphan scrub deletes it. We force this with a TTL of zero.
    #[tokio::test]
    async fn run_once_reclaims_truly_orphaned_chunks() {
        let orphan_chunk = cid(0xBE);
        let local: Arc<dyn AsyncChunkOps> = Arc::new(FakeLocalChunks {
            chunk_ids: vec![orphan_chunk],
        });
        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single: HashMap::new(), // no metadata for the orphan
            iter: Vec::new(),
            by_shard: HashMap::new(),
        });
        let peer_oracle: Arc<dyn FragmentAvailabilityOracle> = Arc::new(FakePeerOracle);
        // Hold the concrete deleter so the test can read its log
        // without erasing through the trait object.
        let deleter_inner = Arc::new(FakeDeleter::default());
        let deleter: Arc<dyn OrphanDeleter> = Arc::clone(&deleter_inner) as _;
        let repairer: Arc<dyn Repairer> = Arc::new(FakeRepairer::default());

        let scheduler = ScrubScheduler::new(
            log,
            local,
            peer_oracle,
            deleter,
            repairer,
            one_shard(),
            OrphanScrubPolicy {
                ttl: Duration::ZERO, // force the Delete branch
            },
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );

        let report = scheduler.run_once().await.expect("ok");
        assert_eq!(report.orphan.scanned, 1);
        assert_eq!(report.orphan.deleted, 1);
        let log_entries = deleter_inner.deleted.lock().unwrap();
        assert!(log_entries.contains(&orphan_chunk));
    }

    /// Phase 16e step 4: the scrub task exits cleanly when the
    /// shutdown signal fires. The `JoinHandle` joins normally (not
    /// via abort) within a small bound so production runtimes can
    /// drain in-flight work before exiting.
    #[tokio::test(flavor = "multi_thread")]
    async fn start_periodic_drains_on_shutdown_signal() {
        let chunk_ids = vec![cid(0xA1)];
        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single: HashMap::new(),
            iter: Vec::new(),
            by_shard: HashMap::new(),
        });
        let local: Arc<dyn AsyncChunkOps> = Arc::new(FakeLocalChunks { chunk_ids });
        let peer_oracle: Arc<dyn FragmentAvailabilityOracle> = Arc::new(FakePeerOracle);
        let deleter: Arc<dyn OrphanDeleter> = Arc::new(FakeDeleter::default());
        let repairer: Arc<dyn Repairer> = Arc::new(FakeRepairer::default());

        let scheduler = Arc::new(ScrubScheduler::new(
            log,
            local,
            peer_oracle,
            deleter,
            repairer,
            one_shard(),
            OrphanScrubPolicy::default(),
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        ));

        let (tx, rx) = tokio::sync::watch::channel(false);
        let handle = scheduler.start_periodic(Duration::from_millis(20), rx);

        // Let one tick happen, then signal shutdown.
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(true).expect("send shutdown");

        // The handle must complete cleanly (no abort) within a
        // small bound — the loop hits the `shutdown.changed()`
        // arm on the next select iteration.
        let join_result = tokio::time::timeout(Duration::from_millis(500), handle)
            .await
            .expect("scrub task did not exit within 500ms of shutdown signal");
        join_result.expect("scrub task panicked instead of clean join");
    }

    /// A chunk whose row lives in a shard other than shard 1, under a
    /// tenant other than the bootstrap one, is live: the orphan scrub must
    /// keep it. Before 2026-12-19 the scheduler read shard 1 and the
    /// bootstrap tenant only, so once the node had been up for the orphan
    /// TTL (24 h) every such fragment was deleted on each pass.
    #[tokio::test]
    async fn a_chunk_recorded_in_another_shard_is_not_an_orphan() {
        let id = cid(0xD1);
        let other_shard = ShardId(uuid::Uuid::from_u128(7));
        let other_tenant = OrgId(uuid::Uuid::from_u128(9));
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let log: Arc<dyn LogOps> = Arc::new(FakeLog {
            single: HashMap::new(),
            iter: Vec::new(),
            by_shard: HashMap::from([
                (shard(), Vec::new()),
                (other_shard, vec![(other_tenant, id, entry)]),
            ]),
        });
        let deleter = Arc::new(FakeDeleter::default());
        let scheduler = ScrubScheduler::new(
            log,
            Arc::new(FakeLocalChunks {
                chunk_ids: vec![id],
            }),
            Arc::new(FakePeerOracle),
            Arc::clone(&deleter) as Arc<dyn OrphanDeleter>,
            Arc::new(FakeRepairer::default()),
            Arc::new(move || vec![shard(), other_shard]),
            OrphanScrubPolicy {
                ttl: std::time::Duration::ZERO,
            },
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );
        scheduler.run_once().await.expect("scrub pass");
        assert!(
            deleter.deleted.lock().unwrap().is_empty(),
            "a live chunk recorded in shard 7 was deleted as an orphan"
        );
    }

    /// With no shard to read, every local chunk would look unreferenced;
    /// the pass deletes nothing instead.
    #[tokio::test]
    async fn no_shard_to_read_deletes_nothing() {
        let deleter = Arc::new(FakeDeleter::default());
        let scheduler = ScrubScheduler::new(
            Arc::new(FakeLog {
                single: HashMap::new(),
                iter: Vec::new(),
                by_shard: HashMap::new(),
            }),
            Arc::new(FakeLocalChunks {
                chunk_ids: vec![cid(0xE1)],
            }),
            Arc::new(FakePeerOracle),
            Arc::clone(&deleter) as Arc<dyn OrphanDeleter>,
            Arc::new(FakeRepairer::default()),
            Arc::new(Vec::new),
            OrphanScrubPolicy {
                ttl: std::time::Duration::ZERO,
            },
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );
        scheduler.run_once().await.expect("scrub pass");
        assert!(deleter.deleted.lock().unwrap().is_empty());
    }

    /// The under-replication scrub sees a chunk recorded in shard 7: its
    /// missing copy is reported, where shard 1 alone would scan nothing.
    #[tokio::test]
    async fn a_chunk_in_another_shard_is_scanned_for_repair() {
        let id = cid(0xE2);
        let other_shard = ShardId(uuid::Uuid::from_u128(7));
        let entry = ClusterChunkStateEntry {
            refcount: 1,
            placement: vec![1, 2, 3],
            tombstoned: false,
            created_ms: 0,
            original_len: 0,
            relocated: false,
        };
        let scheduler = ScrubScheduler::new(
            Arc::new(FakeLog {
                single: HashMap::new(),
                iter: Vec::new(),
                by_shard: HashMap::from([
                    (shard(), Vec::new()),
                    (other_shard, vec![(tenant(), id, entry)]),
                ]),
            }),
            Arc::new(FakeLocalChunks { chunk_ids: vec![] }),
            Arc::new(DeadPeerOracle),
            Arc::new(FakeDeleter::default()),
            Arc::new(FakeRepairer::default()),
            Arc::new(move || vec![shard(), other_shard]),
            OrphanScrubPolicy::default(),
            UnderReplicationPolicy {
                target_copies: 3,
                min_acks: 2,
            },
        );
        let r = scheduler.run_once().await.expect("scrub pass");
        assert_eq!(r.under_replication.scanned, 1, "{r:?}");
        assert_eq!(r.under_replication.lost, 1, "{r:?}");
    }

    /// Says that the second node of every row has nothing, in either form.
    struct OneIsMissing;

    #[async_trait]
    impl FragmentAvailabilityOracle for OneIsMissing {
        async fn check(&self, _chunk_id: ChunkId, peer_ids: &[u64]) -> Vec<bool> {
            (0..peer_ids.len()).map(|i| i != 1).collect()
        }
    }

    #[derive(Default)]
    struct WhichRepair {
        copies: Mutex<Vec<(OrgId, ChunkId)>>,
        fragments: Mutex<Vec<(OrgId, ChunkId, usize)>>,
    }

    #[async_trait]
    impl Repairer for WhichRepair {
        async fn repair(
            &self,
            tenant: OrgId,
            chunk_id: ChunkId,
            _from: u64,
            _to: u64,
        ) -> Result<(), String> {
            self.copies.lock().unwrap().push((tenant, chunk_id));
            Ok(())
        }

        async fn repair_ec(
            &self,
            tenant: OrgId,
            chunk_id: ChunkId,
            _healthy: &[(u64, u32)],
            _missing: (u64, u32),
            strategy: crate::ec::EcStrategy,
            _original_len: usize,
        ) -> Result<(), String> {
            let total = strategy.total_fragments();
            self.fragments
                .lock()
                .unwrap()
                .push((tenant, chunk_id, total));
            Ok(())
        }
    }

    /// I-L5: a cluster that has grown repairs each chunk in the form its row
    /// says, whichever form it stores new chunks in. And as whose it says: a copy of a segment of
    /// the audit log has to count as one (ADR-009 §4).
    #[tokio::test]
    async fn each_chunk_is_repaired_in_the_form_it_was_stored() {
        let (old, new) = (cid(0xD1), cid(0xD2));
        let entry = |n: u64| ClusterChunkStateEntry {
            refcount: 1,
            placement: (1..=n).collect(),
            tombstoned: false,
            created_ms: 0,
            original_len: 512,
            relocated: false,
        };
        let log = OrgId::CLUSTER;
        for (size, [one, other]) in [
            (5, [tenant(), log]),
            (6, [log, tenant()]),
            (9, [tenant(), log]),
        ] {
            let rows = vec![(one, old, entry(3)), (other, new, entry(6))];
            let today = crate::defaults_for(size);
            let which = Arc::new(WhichRepair::default());
            let scheduler = ScrubScheduler::new(
                Arc::new(FakeLog {
                    single: HashMap::new(),
                    iter: rows.clone(),
                    by_shard: HashMap::new(),
                }),
                Arc::new(FakeLocalChunks { chunk_ids: vec![] }),
                Arc::new(OneIsMissing),
                Arc::new(FakeDeleter::default()),
                Arc::clone(&which) as Arc<dyn Repairer>,
                one_shard(),
                OrphanScrubPolicy::default(),
                UnderReplicationPolicy {
                    target_copies: today.copies,
                    min_acks: today.min_acks,
                },
            )
            .with_strategy(today.strategy);
            let report = scheduler.run_once().await.unwrap().under_replication;
            assert_eq!((report.scanned, report.repaired), (2, 2), "{size} nodes");
            assert_eq!(scheduler.repair_one_chunk(old).await, Ok(false));
            assert_eq!(
                *which.copies.lock().unwrap(),
                [(one, old); 2],
                "{size} nodes"
            );
            assert_eq!(
                *which.fragments.lock().unwrap(),
                [(other, new, 6)],
                "{size} nodes"
            );
        }
    }
}
