//! The sweep that frees this node's copy of a chunk no object uses (I-C2).
//!
//! A chunk's id is the same in all of a tenant's namespaces, but every shard
//! counts its own references. No single shard's row, and no node's own
//! refcount, says that a chunk is unused. So every node decides for its own
//! copy, from all shards:
//!
//! 1. A row lost its last reference: unless another shard has a live row,
//!    the chunk is *dying* ([`kiseki_chunk::dying`]).
//! 2. Its grace period is over: this node catches up with the leader of every
//!    shard, looks again, and frees what still has no live row.
//!
//! While a retention hold exists only the cluster's own chunks are freed (I-C2b,
//! [`Cover`]).
//!
//! Nothing here is remembered over a restart: the rows are read again and
//! the grace period starts anew.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::dying::DyingChunks;
use kiseki_chunk::{AsyncChunkOps, Cover};
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_log::error::LogError;
use kiseki_log::traits::LogOps;

use crate::ShardSource;

/// How long one shard may take to confirm its tip and to be caught up with.
const CATCH_UP_LIMIT: Duration = Duration::from_secs(5);

/// One per node.
pub struct ReclaimSweep {
    log: Arc<dyn LogOps>,
    local: Arc<dyn AsyncChunkOps>,
    dying: Arc<DyingChunks>,
    shards: ShardSource,
    /// Under which tenants a dying chunk had a row.
    tenants: tokio::sync::Mutex<HashMap<ChunkId, HashSet<OrgId>>>,
}

impl ReclaimSweep {
    /// `local` must be the store that `dying` was given to.
    #[must_use]
    pub fn new(
        log: Arc<dyn LogOps>,
        local: Arc<dyn AsyncChunkOps>,
        dying: Arc<DyingChunks>,
        shards: ShardSource,
    ) -> Self {
        Self {
            log,
            local,
            dying,
            shards,
            tenants: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// One pass. Returns how many chunks were freed.
    ///
    /// # Errors
    /// A shard could not be read, or not be caught up with: nothing more is
    /// freed in this pass, and the chunks stay dying.
    pub async fn run_once(&self) -> Result<u64, LogError> {
        let shards = (self.shards)();
        let mut tenants = self.tenants.lock().await;
        for shard in &shards {
            for (tenant, chunk_id) in self.log.take_tombstoned_chunks(*shard).await? {
                tenants.entry(chunk_id).or_default().insert(tenant);
                self.dying.mark(chunk_id);
            }
        }
        // As far as this node knows, some are used again, or still.
        let mut used = Vec::new();
        for (chunk_id, of) in tenants.iter() {
            if self.is_referenced(&shards, of, *chunk_id).await? {
                used.push(*chunk_id);
            }
        }
        for chunk_id in used {
            self.dying.unmark(&chunk_id);
            tenants.remove(&chunk_id);
        }
        // What a write asked for since then may have a row that the shards'
        // logs, as read below, do not show yet.
        let then = std::time::Instant::now();
        let mut due = self.dying.due(then);
        if !self.local.may_reclaim(Cover::Holds).await {
            let whose = |id: &ChunkId| tenants.get(id).into_iter().flatten();
            due.retain(|id| Cover::of(whose(id)) == Cover::Nothing);
        }
        if due.is_empty() || !self.local.may_reclaim(Cover::Nothing).await {
            return Ok(0);
        }
        // Only now does this node have what the control plane's log says: it
        // may have been cut off, and hear of a new bucket's shard since.
        let shards = all_caught_up(self.log.as_ref(), (self.shards)()).await?;
        let mut freed = 0;
        // A hold may come meanwhile. It does not end the pass for what it cannot cover.
        let mut is_held = false;
        for chunk_id in due {
            // Without a tenant to ask for, nothing says that it is unused.
            let Some(of) = tenants.get(&chunk_id).cloned() else {
                continue;
            };
            let cover = Cover::of(&of);
            if is_held && cover == Cover::Holds {
                continue;
            }
            if self.is_referenced(&shards, &of, chunk_id).await? {
                self.dying.unmark(&chunk_id);
                tenants.remove(&chunk_id);
                continue;
            }
            match self.local.free_dying(cover, &chunk_id, then).await {
                Ok(here) => freed += u64::from(here),
                Err(e) => {
                    tracing::debug!(%chunk_id, error = %e, "reclaim: kept for now");
                    if !self.local.may_reclaim(Cover::Nothing).await {
                        break;
                    }
                    is_held = !self.local.may_reclaim(Cover::Holds).await;
                }
            }
            if !self.dying.contains(&chunk_id) {
                tenants.remove(&chunk_id);
            }
        }
        Ok(freed)
    }

    async fn is_referenced(
        &self,
        shards: &[ShardId],
        tenants: &HashSet<OrgId>,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        for shard in shards {
            for tenant in tenants {
                let row = self.log.cluster_chunk_state_get(*shard, *tenant, chunk_id);
                if row.await?.is_some_and(|row| !row.tombstoned) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Until this node's replica of each has every write acknowledged before now. Returns them
/// with those that they were split into: such a shard has its later rows in another one. If
/// that is not here, it cannot be caught up with, and that is an error.
pub(crate) async fn all_caught_up(
    log: &dyn LogOps,
    mut shards: Vec<ShardId>,
) -> Result<Vec<ShardId>, LogError> {
    let mut next = 0;
    while let Some(shard) = shards.get(next).copied() {
        next += 1;
        for child in catch_up(log, shard).await? {
            if !shards.contains(&child) {
                shards.push(child);
            }
        }
    }
    Ok(shards)
}

/// One that lags may not have the row that keeps a chunk. Returns the shards that this one
/// was split into.
async fn catch_up(log: &dyn LogOps, shard: ShardId) -> Result<Vec<ShardId>, LogError> {
    let caught_up = async {
        let tip = log.read_barrier(shard).await?;
        loop {
            let here = log.shard_health(shard).await?;
            if here.tip >= tip {
                return Ok(here.children);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let waited = tokio::time::timeout(CATCH_UP_LIMIT, caught_up).await;
    waited.unwrap_or(Err(LogError::LeaderUnavailable(shard)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering::SeqCst};

    use kiseki_chunk::{ChunkStore, ReclaimFence, SyncBridge};
    use kiseki_common::ids::{NodeId, SequenceNumber};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_crypto::envelope::Envelope;
    use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
    use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
    use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};

    const CHUNK: ChunkId = ChunkId([7; 32]);
    /// The leader's tip. The chunk's new row is at this position.
    const TIP: u64 = 4;

    /// A replica that lags: the chunk's old row is tombstoned here, and the
    /// row a later write made comes with the last entry.
    struct LaggingReplica {
        here: AtomicU64,
        leader: bool,
        child: Child,
        fence: Arc<ReclaimFence>,
        /// Whose rows the chunk had.
        of: Vec<OrgId>,
    }

    /// Another shard, with the chunk's live row.
    #[derive(Clone, Copy, PartialEq)]
    enum Child {
        None,
        /// None, and nothing uses the chunk any more.
        Unused,
        /// The first one was split into it.
        Here,
        NotHere,
        /// A new bucket's. This node was cut off from the control plane, and
        /// hears of it while the pass looks at the rows.
        New,
    }

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(5));
    const SPLIT_OFF: ShardId = ShardId(uuid::Uuid::from_u128(2));

    #[async_trait::async_trait]
    impl LogOps for LaggingReplica {
        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
            _under: Vec<kiseki_log::leases::LeaseProof>,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn read_barrier(&self, shard: ShardId) -> Result<SequenceNumber, LogError> {
            let led = self.leader && (shard != SPLIT_OFF || self.child != Child::NotHere);
            let tip = led.then_some(SequenceNumber(TIP));
            tip.ok_or(LogError::LeaderUnavailable(shard))
        }
        async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
            Ok(ShardInfo {
                shard_id,
                tenant_id: OrgId(uuid::Uuid::nil()),
                raft_members: vec![NodeId(1)],
                voters: vec![NodeId(1)],
                leader: None,
                tip: SequenceNumber(self.here.fetch_add(1, SeqCst)),
                delta_count: 0,
                byte_size: 0,
                state: ShardState::Healthy,
                config: ShardConfig::default(),
                range_start: [0; 32],
                range_end: [0xff; 32],
                born: Vec::new(),
                children: match self.child {
                    Child::None | Child::Unused | Child::New => Vec::new(),
                    Child::Here | Child::NotHere => vec![SPLIT_OFF],
                },
            })
        }
        async fn take_tombstoned_chunks(
            &self,
            _: ShardId,
        ) -> Result<Vec<(OrgId, ChunkId)>, LogError> {
            Ok(self.of.iter().map(|tenant| (*tenant, CHUNK)).collect())
        }
        async fn cluster_chunk_state_get(
            &self,
            shard: ShardId,
            _: OrgId,
            _: ChunkId,
        ) -> Result<Option<ClusterChunkStateEntry>, LogError> {
            if self.child == Child::New {
                self.fence.set_caught_up(true);
            }
            let live = match self.child {
                Child::None => self.here.load(SeqCst) > TIP,
                Child::Unused => false,
                _ => shard == SPLIT_OFF,
            };
            Ok(Some(ClusterChunkStateEntry {
                refcount: u64::from(live),
                placement: vec![1],
                tombstoned: !live,
                created_ms: 0,
                original_len: 0,
                relocated: false,
            }))
        }

        async fn put_intent_and_fan(
            &self,
            _: ShardId,
            _: kiseki_log::intent::WriteIntent,
        ) -> Result<(), LogError> {
            unreachable!()
        }
        async fn append_delta(&self, _: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
            unreachable!()
        }
        async fn read_deltas(
            &self,
            _: ReadDeltasRequest,
        ) -> Result<Vec<kiseki_log::delta::Delta>, LogError> {
            unreachable!()
        }
        async fn set_maintenance(&self, _: ShardId, _: bool) -> Result<(), LogError> {
            unreachable!()
        }
        async fn truncate_log(&self, _: ShardId) -> Result<SequenceNumber, LogError> {
            unreachable!()
        }
        async fn compact_shard(&self, _: ShardId) -> Result<u64, LogError> {
            unreachable!()
        }
        fn create_shard(&self, _: ShardId, _: OrgId, _: NodeId, _: ShardConfig) {}
        fn update_shard_range(&self, _: ShardId, _: [u8; 32], _: [u8; 32]) {}
        fn set_shard_state(&self, _: ShardId, _: ShardState) {}
        fn set_shard_config(&self, _: ShardId, _: ShardConfig) {}
        async fn register_consumer(
            &self,
            _: ShardId,
            _: &str,
            _: SequenceNumber,
        ) -> Result<(), LogError> {
            unreachable!()
        }
        async fn advance_watermark(
            &self,
            _: ShardId,
            _: &str,
            _: SequenceNumber,
        ) -> Result<(), LogError> {
            unreachable!()
        }
    }

    /// One pass over a replica that lags. Its result, and whether the bytes
    /// are still there.
    async fn sweep_once(leader: bool, holds: usize) -> (Result<u64, LogError>, bool) {
        sweep_split(leader, holds, Child::None).await
    }

    async fn sweep_split(
        leader: bool,
        holds: usize,
        child: Child,
    ) -> (Result<u64, LogError>, bool) {
        sweep_of(vec![TENANT], leader, holds, child).await
    }

    async fn sweep_of(
        of: Vec<OrgId>,
        leader: bool,
        holds: usize,
        child: Child,
    ) -> (Result<u64, LogError>, bool) {
        let fence = Arc::new(ReclaimFence::open_without_holds());
        fence.set_held(holds);
        fence.set_caught_up(child != Child::New);
        let dying = Arc::new(DyingChunks::new(Duration::ZERO));
        let local: Arc<dyn AsyncChunkOps> = Arc::new(
            SyncBridge::new(ChunkStore::new())
                .with_dying(Arc::clone(&dying))
                .with_reclaim_fence(Arc::clone(&fence)),
        );
        let envelope = Envelope {
            chunk_id: CHUNK,
            ciphertext: vec![7; 64],
            auth_tag: [0; 16],
            nonce: [0; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
        };
        local.write_chunk(envelope, "default").await.unwrap();
        let log = Arc::new(LaggingReplica {
            here: AtomicU64::new(0),
            leader,
            child,
            of,
            fence: Arc::clone(&fence),
        });
        // The control plane's log opens a new shard before the fence.
        let shards: ShardSource = Arc::new(move || {
            let new = child == Child::New && fence.reclaim_allowed(Cover::Holds);
            let old = ShardId(uuid::Uuid::from_u128(1));
            [old].into_iter().chain(new.then_some(SPLIT_OFF)).collect()
        });
        let sweep = ReclaimSweep::new(log, Arc::clone(&local), dying, shards);
        let pass = sweep.run_once().await;
        (pass, local.read_chunk(&CHUNK, None).await.is_ok())
    }

    #[tokio::test]
    async fn a_node_that_lags_catches_up_before_it_frees() {
        let (pass, there) = sweep_once(true, 0).await;
        assert_eq!(pass.unwrap(), 0);
        assert!(there, "a write this node had not seen references the chunk");
    }

    /// @lemma I-L17, I-C2. The list of shards was made before the split.
    #[tokio::test]
    async fn a_shard_that_was_split_off_keeps_its_chunks() {
        let (pass, there) = sweep_split(true, 0, Child::Here).await;
        assert_eq!(pass.unwrap(), 0);
        assert!(there, "the new shard's row references the chunk");
        let (pass, there) = sweep_split(true, 0, Child::NotHere).await;
        assert!(pass.is_err());
        assert!(there);
    }

    /// @lemma I-C2. The node heard of the new bucket after the pass began.
    #[tokio::test]
    async fn a_new_buckets_shard_is_asked_too() {
        let (pass, there) = sweep_split(true, 0, Child::New).await;
        assert_eq!(pass.unwrap(), 0);
        assert!(there, "the new bucket's object references the chunk");
    }

    #[tokio::test]
    async fn nothing_is_freed_while_a_shard_has_no_leader() {
        let (pass, there) = sweep_once(false, 0).await;
        assert!(pass.is_err());
        assert!(there);
    }

    /// Under a hold there is nothing to do, so no shard is asked either: this
    /// one would answer with an error.
    #[tokio::test]
    async fn a_hold_ends_the_pass_before_any_shard_is_asked() {
        let (pass, there) = sweep_once(false, 1).await;
        assert_eq!(pass.unwrap(), 0);
        assert!(there);
    }

    /// @lemma I-C2b, I-A8. ADR-009 §4: no hold covers the segments of the audit log. They are freed
    /// like everything else: not on a replica that lags, and not if a tenant has the chunk too.
    #[tokio::test]
    async fn a_hold_does_not_keep_the_clusters_own_chunks() {
        let of = |of: &[OrgId], child| sweep_of(of.to_vec(), true, 1, child);
        let (pass, there) = of(&[OrgId::CLUSTER], Child::Unused).await;
        assert_eq!((pass.unwrap(), there), (1, false));
        let (pass, there) = of(&[TENANT], Child::Unused).await;
        assert_eq!((pass.unwrap(), there), (0, true));
        let (pass, there) = of(&[OrgId::CLUSTER, TENANT], Child::Unused).await;
        assert_eq!((pass.unwrap(), there), (0, true));
        let (pass, there) = of(&[OrgId::CLUSTER], Child::None).await;
        assert_eq!((pass.unwrap(), there), (0, true), "it is used again");
    }
}
