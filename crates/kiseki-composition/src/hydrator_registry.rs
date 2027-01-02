//! Per-shard composition-hydrator registry.
//!
//! Each Raft shard has its own delta log with its own sequence space.
//! The Phase 16f composition hydrator was originally wired against a
//! single bootstrap shard at startup — fine when every namespace lived
//! on that one shard, but the ADR-033 §4 / §1 multi-shard topology
//! puts each tenant namespace on its own per-namespace shard (created
//! at first-touch by `ControlPlaneNamespaces`). Without a hydrator
//! polling those shards, followers would never install the
//! composition rows for objects PUT through their per-shard Raft log,
//! so cross-node S3 GET in fresh tenant buckets returned 404.
//!
//! This registry spawns one hydrator task per known shard. The
//! cluster-control apply hook calls [`HydratorRegistry::register`]
//! whenever a `CreateNamespace` / `PrepareSplit` commits, so every
//! node hosting that shard immediately starts hydrating it. Idempotent
//! — re-registering an already-active shard is a no-op.
//!
//! The registry is in-memory only: on restart the runtime re-registers
//! the bootstrap shard and the apply hook re-fires for every shard the
//! control-plane state machine knows about (apply hooks run on replay
//! through snapshot install + tail catch-up, so the same shard set
//! gets re-registered).
//!
//! Per-shard `last_applied_seq` in `CompositionStorage` survives
//! restart, so re-registration does not cause a full log replay.
//!
//! The backlog is usually small, but it is not always empty — a node
//! that was down while peers took writes resumes behind the tip, and
//! until it catches up that node answers 404 for objects that exist
//! elsewhere. [`HydratorRegistry::rebuild_blocking`] drains every
//! known shard inline, before the protocol listeners bind, so the
//! window is unobservable; [`HydratorRegistry::register`]'s background
//! loops then resume from where the drain finished.
//!
//! **Why the index is still persisted at all.** It looks like pure
//! derived state, and a rebuild-from-log would delete both the F3
//! fsync and the shared-journal contention between per-shard
//! hydrators. Delta pruning is what stops that:
//! `prune_deltas_below_gc_boundary` drains `deltas`, and
//! `snapshot_bytes` serialises that same `Vec`, so pruned deltas leave
//! the snapshot too and a rebuild has nothing to replay below the
//! boundary. See
//! `hydrator::tests::boot_rebuild_cannot_restore_a_pruned_shard_and_says_so`.
//! This store is the record that survives pruning, and it is what
//! licenses pruning at all.

use crate::sealing::DeltaPayloadCodec;
use std::collections::HashSet;
use std::sync::Arc;

use kiseki_common::ids::ShardId;
use kiseki_log::traits::{LogOps, HYDRATOR_CONSUMER};
use parking_lot::Mutex;

use crate::composition::CompositionStore;
use crate::hydrator::CompositionHydrator;
use crate::metrics::CompositionMetrics;

/// Test-only: when set, every hydrator loop on this node skips its poll
/// but still reports its (now lagging) position. Process-wide, mirroring
/// the log's `set_intent_put_deny_incoming`; the server exposes it only
/// behind its test knobs (`POST /admin/test/hydrator/pause/{0|1}`). Lets a
/// scenario hold one replica behind while the watermark round runs (I-X3).
static HYDRATOR_PAUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Set or clear [`HYDRATOR_PAUSED`].
pub fn set_hydrator_paused(paused: bool) {
    HYDRATOR_PAUSED.store(paused, std::sync::atomic::Ordering::Relaxed);
}

/// The loop of a shard runs until this is dropped.
struct Runs(Arc<Mutex<HashSet<ShardId>>>, ShardId);

impl Drop for Runs {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

/// Tracks one hydrator task per registered shard.
pub struct HydratorRegistry {
    compositions: Arc<CompositionStore>,
    log: Arc<dyn LogOps + Send + Sync>,
    metrics: Option<Arc<CompositionMetrics>>,
    /// In-memory set of shards already being polled. Guards against
    /// double-spawn under concurrent calls from the apply hook.
    active: Arc<Mutex<HashSet<ShardId>>>,
    /// The shards whose loops have not ended yet.
    running: Arc<Mutex<HashSet<ShardId>>>,
    poll_interval: std::time::Duration,
    /// Test seam (`with_batch_window`); `None` = the spawned
    /// hydrators read `KISEKI_HYDRATOR_BATCH` themselves.
    batch_window: Option<u64>,
    /// Opens sealed payloads in every hydrator (I-K3, GH #332).
    codec: Option<Arc<dyn DeltaPayloadCodec>>,
    /// Seals names in every hydrator (I-L7).
    names: Option<Arc<dyn crate::naming::NameKeySource>>,
    /// ADR-040 §D6.2 base pull, given to every per-shard poll loop (not
    /// to the boot rebuild, which must not wait on peers).
    base_fetch: Option<crate::base_transfer::BaseFetchFn>,
}

impl HydratorRegistry {
    /// Build a registry. No hydrator tasks are spawned until
    /// [`HydratorRegistry::register`] is called.
    #[must_use]
    pub fn new(
        compositions: Arc<CompositionStore>,
        log: Arc<dyn LogOps + Send + Sync>,
        metrics: Option<Arc<CompositionMetrics>>,
    ) -> Self {
        // Poll cadence is tunable via KISEKI_HYDRATOR_POLL_MS (default
        // 100 ms). Set it very high to effectively pause hydration — used
        // by the #126/#133 perf bisection to isolate the hydrator's
        // runtime impact on the write path.
        let poll_ms = std::env::var("KISEKI_HYDRATOR_POLL_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(100);
        Self {
            compositions,
            log,
            metrics,
            active: Arc::new(Mutex::new(HashSet::new())),
            running: Arc::new(Mutex::new(HashSet::new())),
            poll_interval: std::time::Duration::from_millis(poll_ms),
            batch_window: None,
            codec: None,
            names: None,
            base_fetch: None,
        }
    }

    /// ADR-040 §D6.2: a hydrator that halts on a pruned log pulls the
    /// shard base with `fetch`.
    #[must_use]
    pub fn with_base_fetch(mut self, fetch: crate::base_transfer::BaseFetchFn) -> Self {
        self.base_fetch = Some(fetch);
        self
    }

    /// Test seam: pin the poll interval directly, bypassing the
    /// `KISEKI_HYDRATOR_POLL_MS` env read in `new`. Env mutation in
    /// tests races sibling threads under plain `cargo test` (the
    /// Coverage llvm-cov lane has no process-per-test isolation).
    #[must_use]
    pub fn with_poll_interval(mut self, interval: std::time::Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Test seam: pin the per-poll batch window forwarded to every
    /// spawned hydrator (same rationale as
    /// [`HydratorRegistry::with_poll_interval`]).
    #[must_use]
    pub fn with_batch_window(mut self, window: u64) -> Self {
        self.batch_window = Some(window);
        self
    }

    /// Open every hydrated payload with `codec` (I-K3, GH #332).
    #[must_use]
    pub fn with_codec(mut self, codec: Arc<dyn DeltaPayloadCodec>) -> Self {
        self.codec = Some(codec);
        self
    }

    /// Seal every hydrated name with keys from `names` (I-L7).
    #[must_use]
    pub fn with_name_keys(mut self, names: Arc<dyn crate::naming::NameKeySource>) -> Self {
        self.names = Some(names);
        self
    }

    /// Register a shard for hydration. Spawns a new tokio task that
    /// polls this shard's delta log every 100 ms, and every 5 ms while a
    /// read waits for it. Idempotent —
    /// re-registering an active shard returns immediately.
    ///
    /// MUST be called from inside a tokio runtime (uses
    /// `tokio::spawn`).
    pub fn register(&self, shard_id: ShardId) {
        {
            let mut active = self.active.lock();
            if !active.insert(shard_id) {
                tracing::debug!(
                    shard_id = %shard_id.0,
                    "hydrator registry: shard already registered — skipping",
                );
                return;
            }
        }
        let compositions = Arc::clone(&self.compositions);
        let log = Arc::clone(&self.log);
        let metrics = self.metrics.clone();
        let interval = self.poll_interval;
        let batch_window = self.batch_window;
        let codec = self.codec.clone();
        let names = self.names.clone();
        let base_fetch = self.base_fetch.clone();
        let active = Arc::clone(&self.active);
        self.running.lock().insert(shard_id);
        let runs = Runs(Arc::clone(&self.running), shard_id);
        tokio::spawn(async move {
            let _runs = runs;
            let mut hydrator = CompositionHydrator::new(Arc::clone(&compositions), shard_id)
                .with_retry_interval(interval);
            if let Some(f) = base_fetch {
                hydrator = hydrator.with_base_fetch(f);
            }
            if let Some(m) = metrics {
                hydrator = hydrator.with_metrics(m);
            }
            if let Some(w) = batch_window {
                hydrator = hydrator.with_batch_window(w);
            }
            if let Some(c) = codec {
                hydrator = hydrator.with_codec(c);
            }
            if let Some(n) = names {
                hydrator = hydrator.with_name_keys(n);
            }
            tracing::info!(
                shard_id = %shard_id.0,
                "composition hydrator: per-shard poll loop started",
            );
            while active.lock().contains(&shard_id) {
                if HYDRATOR_PAUSED.load(std::sync::atomic::Ordering::Relaxed) {
                    log.report_consumer_position(
                        shard_id,
                        HYDRATOR_CONSUMER,
                        hydrator.last_applied(),
                    );
                    tokio::time::sleep(interval).await;
                    continue;
                }
                // It was registered by who did not know yet.
                if log.closed(shard_id).is_some() {
                    active.lock().remove(&shard_id);
                    break;
                }
                let applied = hydrator.poll(log.as_ref()).await;
                // P3 / I-L4: report this NODE's consumption position —
                // synchronous, infallible, node-local (NEVER a Raft
                // write: register/advance forward to the leader and
                // fail forever on followers). The shard leader's
                // supervisor gathers every voter's reported position
                // and proposes `min` as the replicated `hydrator`
                // watermark, so delta pruning can never outrun this
                // node. Reported after EVERY poll (not just applying
                // ones) so a restarted node's durable last_applied is
                // visible to the gather even on an idle shard — at one
                // map insert per poll the throttle isn't worth having.
                log.report_consumer_position(shard_id, HYDRATOR_CONSUMER, hydrator.last_applied());
                // #212 / #133 residue: drain while busy. Sleeping
                // unconditionally capped sustained hydration at
                // ~window/interval deltas/s and — once the write rate
                // outran that — let the backlog cross the compaction
                // horizon into permanent halt. Re-poll immediately
                // whenever the last poll applied anything; only sleep
                // once caught up (applied == 0).
                // A read that waits for this node cuts the pause short.
                if applied == 0 {
                    compositions.hydration().idle(interval).await;
                } else {
                    compositions.hydration().notify_applied();
                }
            }
            compositions.pinned().forget(shard_id);
        });
    }

    /// Stop polling `shard_id`: its shard is gone from this node.
    pub fn unregister(&self, shard_id: ShardId) {
        self.active.lock().remove(&shard_id);
    }

    /// Whether nothing that was read from the log of `shard_id` will be stored here any more.
    /// To be asked after [`Self::unregister`].
    #[must_use]
    pub fn has_ended(&self, shard_id: ShardId) -> bool {
        !self.running.lock().contains(&shard_id)
    }

    /// Drain every listed shard to its log tip **inline**, before the
    /// node serves traffic.
    ///
    /// This is the boot rebuild. It exists because a non-durable
    /// composition index starts empty on every restart: `register`'s
    /// background loop would catch up eventually, but until it did,
    /// lookups would miss and the gateway would answer 404 for objects
    /// that exist. Draining before the listeners bind means no caller
    /// can observe the empty index.
    ///
    /// Cost is ~1.2 µs/delta, flat from 1k to 25k deltas — see
    /// `hydrator::tests::measure_boot_rebuild_vs_durable_materialisation`
    /// — so roughly 1.2 s per million resident deltas. That is the
    /// whole price of dropping the durable index, and it is 4-5x
    /// cheaper *per delta* than the durable write it replaces.
    ///
    /// Composes with [`HydratorRegistry::register`] rather than
    /// replacing it: both resume from the backend's
    /// `last_applied_seq`, so a shard drained here continues from
    /// where this stopped. Harmless against a durable backend — it
    /// simply finds nothing to apply.
    ///
    /// A shard that halts on a compaction gap stops contributing
    /// (`poll` returns 0) and is reported in `halted`, so a gap cannot
    /// wedge boot.
    pub async fn rebuild_blocking(&self, shards: &[ShardId]) -> RebuildReport {
        let started = std::time::Instant::now();
        let mut report = RebuildReport {
            shards: shards.len(),
            deltas_applied: 0,
            halted: Vec::new(),
            elapsed: std::time::Duration::ZERO,
        };
        let hydrator_of = |shard_id| {
            let mut hydrator = CompositionHydrator::new(Arc::clone(&self.compositions), shard_id);
            if let Some(m) = self.metrics.clone() {
                hydrator = hydrator.with_metrics(m);
            }
            if let Some(w) = self.batch_window {
                hydrator = hydrator.with_batch_window(w);
            }
            if let Some(c) = self.codec.clone() {
                hydrator = hydrator.with_codec(c);
            }
            if let Some(n) = self.names.clone() {
                hydrator = hydrator.with_name_keys(n);
            }
            hydrator
        };
        let mut hydrators: Vec<_> = shards.iter().map(|&s| (s, hydrator_of(s))).collect();
        // One may wait for the rows that another one gives it (ADR-033 §3a).
        loop {
            let before = report.deltas_applied;
            for (_, hydrator) in &mut hydrators {
                loop {
                    let applied = hydrator.poll(self.log.as_ref()).await;
                    if applied == 0 {
                        break;
                    }
                    report.deltas_applied += applied;
                }
            }
            if report.deltas_applied == before {
                break;
            }
        }
        for (shard_id, hydrator) in hydrators {
            // Same I-L4 report the background loop makes, so the
            // leader's watermark gather sees this node's rebuilt
            // position immediately rather than one poll interval late.
            self.log
                .report_consumer_position(shard_id, HYDRATOR_CONSUMER, hydrator.last_applied());
            if self
                .compositions
                .with_storage_locked(|s| s.halted(shard_id).unwrap_or(false))
            {
                report.halted.push(shard_id);
            }
        }
        report.elapsed = started.elapsed();
        report
    }

    /// Number of shards currently registered (test/observability helper).
    #[must_use]
    pub fn active_count(&self) -> usize {
        self.active.lock().len()
    }
}

/// What [`HydratorRegistry::rebuild_blocking`] cost, for the boot log.
#[derive(Debug, Clone)]
pub struct RebuildReport {
    /// Shards drained.
    pub shards: usize,
    /// Deltas materialised into the index.
    pub deltas_applied: u64,
    /// Shards that ended the drain halted on a compaction gap. These
    /// serve 503 on lookup-miss rather than 404 (I-CP5b), so boot
    /// proceeds instead of wedging.
    pub halted: Vec<ShardId>,
    /// Wall time for the whole drain.
    pub elapsed: std::time::Duration,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::naming::testing::source;

    use kiseki_common::ids::{ChunkId, CompositionId, NamespaceId, OrgId, SequenceNumber};
    use kiseki_log::delta::{Delta, OperationType};
    use kiseki_log::error::LogError;
    use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
    use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};
    use kiseki_log::MemShardStore;

    use crate::composition::encode_composition_create_payload;
    use crate::namespace::Namespace;

    const TEST_NS: u128 = 2;

    fn fresh_store_with_default_ns() -> Arc<CompositionStore> {
        let store = CompositionStore::new();
        store.add_namespace(Namespace {
            id: NamespaceId(uuid::Uuid::from_u128(TEST_NS)),
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: crate::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        Arc::new(store)
    }

    fn fresh_log() -> (Arc<MemShardStore>, ShardId) {
        let log = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        log.create_shard(
            shard_id,
            OrgId(uuid::Uuid::from_u128(1)),
            kiseki_common::ids::NodeId(1),
            ShardConfig::default(),
        );
        (Arc::new(log), shard_id)
    }

    async fn append_creates(log: &MemShardStore, shard_id: ShardId, n: u64, id_offset: u128) {
        let ns_id = NamespaceId(uuid::Uuid::from_u128(TEST_NS));
        for i in 0..n {
            let comp_id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + id_offset + 1));
            let payload = encode_composition_create_payload(comp_id, ns_id, 64, None, &[], None);
            log.append_delta(AppendDeltaRequest {
                shard_id,
                tenant_id: OrgId(uuid::Uuid::from_u128(1)),
                operation: OperationType::Create,
                timestamp: kiseki_common::time::DeltaTimestamp {
                    hlc: kiseki_common::time::HybridLogicalClock {
                        physical_ms: 0,
                        logical: 0,
                        node_id: kiseki_common::ids::NodeId(0),
                    },
                    wall: kiseki_common::time::WallTime {
                        millis_since_epoch: 0,
                        timezone: "UTC".into(),
                    },
                    quality: kiseki_common::time::ClockQuality::Ntp,
                },
                hashed_key: [0u8; 32],
                chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0u8; 32],
                ))],
                payload,
                has_inline_data: false,
            })
            .await
            .unwrap();
        }
    }

    /// Observable traffic from the registry's poll loop.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum LogEvent {
        Report { consumer: String, position: u64 },
        ReadDeltas,
    }

    /// `LogOps` wrapper around `MemShardStore` that records the calls
    /// the registry makes. Only the methods the hydrator/registry
    /// exercise are real; the rest are `unimplemented!()` (same
    /// precedent as `GapInjectingLog` in `hydrator.rs`).
    struct RecordingLog {
        inner: Arc<MemShardStore>,
        events: std::sync::Mutex<Vec<LogEvent>>,
        closed: std::sync::OnceLock<()>,
    }

    impl RecordingLog {
        fn new(inner: Arc<MemShardStore>) -> Self {
            Self {
                inner,
                events: std::sync::Mutex::new(Vec::new()),
                closed: std::sync::OnceLock::new(),
            }
        }

        fn close(&self) {
            self.closed.set(()).unwrap();
        }

        fn events(&self) -> Vec<LogEvent> {
            self.events.lock().unwrap().clone()
        }

        fn record(&self, ev: LogEvent) {
            self.events.lock().unwrap().push(ev);
        }
    }

    #[allow(clippy::unimplemented)]
    #[async_trait::async_trait]
    impl LogOps for RecordingLog {
        fn closed(&self, _: ShardId) -> Option<kiseki_log::counts::ClosedShard> {
            let left = |()| kiseki_log::counts::ClosedShard {
                tenant: OrgId(uuid::Uuid::nil()),
                gave_to: Vec::new(),
            };
            self.closed.get().copied().map(left)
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
        ) -> Result<(), LogError> {
            unimplemented!("test stub: hydrator never produces intents")
        }
        async fn append_chunk_and_delta(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
            self.inner.append_chunk_and_delta(req).await
        }

        async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
            self.inner.append_delta(req).await
        }
        async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
            self.record(LogEvent::ReadDeltas);
            self.inner.read_deltas(req).await
        }
        async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
            self.inner.shard_health(shard_id).await
        }
        async fn earliest_visible_seq(
            &self,
            shard_id: ShardId,
        ) -> Result<SequenceNumber, LogError> {
            self.inner.earliest_visible_seq(shard_id).await
        }
        async fn set_maintenance(
            &self,
            _shard_id: ShardId,
            _enabled: bool,
        ) -> Result<(), LogError> {
            unimplemented!()
        }
        async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
            self.inner.truncate_log(shard_id).await
        }
        async fn compact_shard(&self, _shard_id: ShardId) -> Result<u64, LogError> {
            unimplemented!()
        }
        fn create_shard(
            &self,
            _shard_id: ShardId,
            _tenant_id: OrgId,
            _node_id: kiseki_common::ids::NodeId,
            _config: ShardConfig,
        ) {
            unimplemented!()
        }
        fn update_shard_range(
            &self,
            _shard_id: ShardId,
            _range_start: [u8; 32],
            _range_end: [u8; 32],
        ) {
            unimplemented!()
        }
        fn set_shard_state(&self, _shard_id: ShardId, _state: ShardState) {
            unimplemented!()
        }
        fn set_shard_config(&self, _shard_id: ShardId, _config: ShardConfig) {
            unimplemented!()
        }
        async fn register_consumer(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), LogError> {
            unimplemented!(
                "P3: the hydrator must NEVER register via Raft — see report_consumer_position"
            )
        }
        async fn advance_watermark(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), LogError> {
            unimplemented!(
                "P3: the hydrator must NEVER advance via Raft — see report_consumer_position"
            )
        }
        fn report_consumer_position(
            &self,
            shard_id: ShardId,
            consumer: &str,
            position: SequenceNumber,
        ) {
            self.record(LogEvent::Report {
                consumer: consumer.to_owned(),
                position: position.0,
            });
            self.inner
                .report_consumer_position(shard_id, consumer, position);
        }
    }

    async fn wait_until(deadline_ms: u64, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(deadline_ms);
        while std::time::Instant::now() < deadline {
            if cond() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        cond()
    }

    fn last_applied(store: &CompositionStore, shard_id: ShardId) -> u64 {
        store
            .with_storage_locked(|s| s.last_applied_seq(shard_id))
            .map_or(0, |s| s.0)
    }

    /// P3 / I-L4 — the poll loop reports the hydrator's `last_applied`
    /// via the LOCAL `report_consumer_position` seam (never the Raft
    /// register/advance path, which fails forever on followers — the
    /// `unimplemented!` stubs above are the proof: hitting either
    /// panics the task and the drain assert below fails). After
    /// draining the backlog the final reported position equals the
    /// backlog tip, every reported position carries `last_applied`
    /// (monotonic, ≤ tip), and the report reaches the underlying
    /// store's watermark machinery.
    /// D1's load-bearing claim: an index that is **not** persisted
    /// comes back intact from the delta log alone.
    ///
    /// Simulates a restart — the index is thrown away and a fresh,
    /// empty one is built over the *same* log — then runs the boot
    /// rebuild and checks every composition is back. If this test
    /// fails, dropping the durable composition store loses data, and
    /// the whole "composition is derived state" premise is wrong.
    #[tokio::test]
    async fn boot_rebuild_restores_a_lost_index_from_the_log_alone() {
        const N: u64 = 64;
        let (log, shard_id) = fresh_log();
        append_creates(&log, shard_id, N, 0).await;
        let log_ops = Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>;

        // Steady state: the index is materialised and complete.
        let before = fresh_store_with_default_ns();
        let first = HydratorRegistry::new(Arc::clone(&before), Arc::clone(&log_ops), None)
            .with_name_keys(source())
            .rebuild_blocking(&[shard_id])
            .await;
        assert_eq!(first.deltas_applied, N);
        assert_eq!(before.count().unwrap(), N);
        drop(before);

        // Restart: a brand-new, empty index over the same durable log.
        let after = fresh_store_with_default_ns();
        assert_eq!(after.count().unwrap(), 0, "a fresh index starts empty");

        let report = HydratorRegistry::new(Arc::clone(&after), Arc::clone(&log_ops), None)
            .with_name_keys(source())
            .rebuild_blocking(&[shard_id])
            .await;

        assert_eq!(report.shards, 1);
        assert_eq!(report.deltas_applied, N, "rebuild replayed every delta");
        assert!(report.halted.is_empty(), "no halt on a gapless log");
        assert_eq!(after.count().unwrap(), N, "index fully restored");

        // Counted is not the same as present — check each one.
        for i in 0..N {
            let id = CompositionId(uuid::Uuid::from_u128(u128::from(i) + 1));
            let got = after
                .with_storage_locked(|s| s.get(id))
                .unwrap_or_else(|e| panic!("composition {i} errored after rebuild: {e}"))
                .unwrap_or_else(|| panic!("composition {i} missing after rebuild"));
            assert_eq!(
                got.namespace_id,
                NamespaceId(uuid::Uuid::from_u128(TEST_NS)),
                "composition {i} rebuilt into the wrong namespace",
            );
        }
    }

    /// The rebuild runs before the background poll loops start, and
    /// both resume from the backend's `last_applied_seq`. A second
    /// drain must therefore apply nothing — otherwise registering
    /// after a rebuild would replay the whole log a second time.
    #[tokio::test]
    async fn boot_rebuild_is_a_no_op_once_the_index_is_current() {
        const N: u64 = 16;
        let (log, shard_id) = fresh_log();
        append_creates(&log, shard_id, N, 0).await;
        let log_ops = Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>;
        let store = fresh_store_with_default_ns();
        let registry = HydratorRegistry::new(Arc::clone(&store), Arc::clone(&log_ops), None)
            .with_name_keys(source());

        assert_eq!(
            registry.rebuild_blocking(&[shard_id]).await.deltas_applied,
            N
        );
        let second = registry.rebuild_blocking(&[shard_id]).await;
        assert_eq!(second.deltas_applied, 0, "second drain re-applied deltas");
        assert_eq!(store.count().unwrap(), N, "index unchanged by the no-op");
    }

    #[tokio::test]
    async fn poll_loop_reports_last_applied_through_local_seam() {
        let store = fresh_store_with_default_ns();
        let (mem, shard_id) = fresh_log();
        append_creates(&mem, shard_id, 1_500, 0).await;
        let rec = Arc::new(RecordingLog::new(Arc::clone(&mem)));

        let registry = HydratorRegistry::new(
            Arc::clone(&store),
            Arc::clone(&rec) as Arc<dyn LogOps + Send + Sync>,
            None,
        )
        .with_name_keys(source());
        registry.register(shard_id);

        assert!(
            wait_until(5_000, || last_applied(&store, shard_id) >= 1_500).await,
            "hydrator did not drain the backlog",
        );
        assert!(
            wait_until(2_000, || rec.events().iter().any(|e| matches!(
                e,
                LogEvent::Report { consumer, position }
                    if consumer == HYDRATOR_CONSUMER && *position == 1_500
            )))
            .await,
            "no report at the drained tip observed; events: {:?}",
            rec.events(),
        );
        // Reported positions are monotonic and never past the tip.
        let mut prev = 0u64;
        for e in rec.events() {
            if let LogEvent::Report { consumer, position } = e {
                assert_eq!(consumer, HYDRATOR_CONSUMER);
                assert!(position >= prev, "reports must be monotonic");
                assert!(position <= 1_500, "reports must never pass last_applied");
                prev = position;
            }
        }
        // The report reached the underlying store's watermark
        // machinery: with the hydrator as sole consumer, truncate_log
        // prunes up to exactly the reported position (I-L4).
        let boundary = mem.truncate_log(shard_id).await.unwrap();
        assert_eq!(
            boundary,
            SequenceNumber(1_500),
            "gc boundary should follow the reported position",
        );
    }

    /// ADR-034 §2b: what a hydrator that is told to stop still stores is waited for.
    #[tokio::test]
    async fn a_hydrator_has_ended_when_its_last_look_is_over() {
        let store = fresh_store_with_default_ns();
        let (mem, shard_id) = fresh_log();
        let registry = HydratorRegistry::new(store, mem, None).with_name_keys(source());
        assert!(registry.has_ended(shard_id));
        registry.register(shard_id);
        // Nothing runs between these two.
        registry.unregister(shard_id);
        assert!(!registry.has_ended(shard_id));
        assert!(wait_until(5_000, || registry.has_ended(shard_id)).await);
    }

    /// Who registers a shard may not know yet that it is closed.
    #[tokio::test]
    async fn a_closed_shard_gets_no_hydrator() {
        let store = fresh_store_with_default_ns();
        let (mem, shard_id) = fresh_log();
        let rec = Arc::new(RecordingLog::new(mem));
        rec.close();
        let log = Arc::clone(&rec) as Arc<dyn LogOps + Send + Sync>;
        let registry = HydratorRegistry::new(store, log, None).with_name_keys(source());
        registry.register(shard_id);
        assert!(wait_until(5_000, || registry.has_ended(shard_id)).await);
        assert!(!rec.events().contains(&LogEvent::ReadDeltas));
    }

    /// A fresh shard with nothing applied reports position 0 — which
    /// can never advance a watermark (`min > current` is false) but
    /// keeps the node visible to the leader's gather.
    #[tokio::test]
    async fn idle_shard_reports_zero_position() {
        let store = fresh_store_with_default_ns();
        let (mem, shard_id) = fresh_log();
        let rec = Arc::new(RecordingLog::new(Arc::clone(&mem)));

        let registry = HydratorRegistry::new(
            Arc::clone(&store),
            Arc::clone(&rec) as Arc<dyn LogOps + Send + Sync>,
            None,
        )
        .with_name_keys(source());
        registry.register(shard_id);

        assert!(
            wait_until(2_000, || rec
                .events()
                .iter()
                .any(|e| matches!(e, LogEvent::Report { position: 0, .. })))
            .await,
            "idle hydrator must still report (position 0); events: {:?}",
            rec.events(),
        );
        // And the poll loop keeps polling after reporting.
        assert!(
            rec.events().contains(&LogEvent::ReadDeltas),
            "poll loop must keep polling; events: {:?}",
            rec.events(),
        );
    }
}
