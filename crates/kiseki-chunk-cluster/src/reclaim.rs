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
//!    shard, looks again, and frees what still has no live row. Before that look
//!    each shard has decided on every write from before the grace period ended,
//!    also on one that nobody acknowledged and that a node which was away
//!    brings back.
//!
//! While a retention hold exists only the cluster's own chunks are freed (I-C2b,
//! [`Cover`]).
//!
//! Nothing here is remembered over a restart: the rows are read again and
//! the grace period starts anew.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use kiseki_chunk::dying::{DyingChunks, ASK_AGAIN_AFTER, SAFE_GRACE};
use kiseki_chunk::{AsyncChunkOps, Cover};
use kiseki_common::ids::{ChunkId, OrgId, ShardId};
use kiseki_log::error::LogError;
use kiseki_log::traits::LogOps;

use crate::ShardSource;

/// How long one shard may take to confirm its tip and to be caught up with.
const CATCH_UP_LIMIT: Duration = Duration::from_secs(5);

/// Whoever waits this long for a shard to decide says so.
const SLOW_DECISION: Duration = Duration::from_secs(600);

/// See [`Moment::at_full`]. What was due in the last minute can wait for the next one, but a grace
/// period that is set short is meant to be short.
fn shared_step(grace: Duration) -> Duration {
    if grace < SAFE_GRACE {
        Duration::ZERO
    } else {
        ASK_AGAIN_AFTER
    }
}

/// One per node.
pub struct ReclaimSweep {
    log: Arc<dyn LogOps>,
    local: Arc<dyn AsyncChunkOps>,
    dying: Arc<DyingChunks>,
    shards: ShardSource,
    /// Under which tenants a dying chunk had a row.
    tenants: tokio::sync::Mutex<HashMap<ChunkId, HashSet<OrgId>>>,
    /// What was due then waits until the shards have decided on what is older.
    waits: tokio::sync::Mutex<Option<Moment>>,
}

/// A time by both clocks: this node's own, and that of the writes.
#[derive(Clone, Copy, Debug)]
pub struct Moment {
    /// By the clock that does not jump.
    pub at: Instant,
    /// By the wall clock, or by the shards' floors if that is behind them.
    pub wall_ms: u64,
}

impl Moment {
    /// Now.
    #[must_use]
    pub fn now(log: &dyn LogOps) -> Self {
        let wall = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let wall_ms = wall.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        Self {
            at: Instant::now(),
            wall_ms: wall_ms.max(log.settled_ms()),
        }
    }

    /// The last full `step` before it. All nodes ask a shard about the same time then, and it decides
    /// once for all of them: each time costs it an entry of its log.
    fn at_full(self, step: Duration) -> Self {
        let step = u64::try_from(step.as_millis()).unwrap_or(u64::MAX).max(1);
        let past = self.wall_ms % step;
        let at = self.at.checked_sub(Duration::from_millis(past));
        at.map_or(self, |at| Self {
            at,
            wall_ms: self.wall_ms - past,
        })
    }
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
            waits: tokio::sync::Mutex::new(None),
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
        // The search for orphans marks chunks too, and takes its marks back.
        for chunk_id in tenants.keys().filter(|id| !self.dying.contains(id)) {
            self.dying.mark(*chunk_id);
        }
        // What a write asked for since then may have a row that the shards'
        // logs, as read below, do not show yet.
        let mut waits = self.waits.lock().await;
        let now = Moment::now(self.log.as_ref());
        // One that is still to come was taken before the clock was set back.
        let kept = waits.filter(|m| m.wall_ms <= now.wall_ms);
        let step = shared_step(self.dying.grace());
        let mut moment = kept.unwrap_or_else(|| now.at_full(step));
        *waits = None;
        let then = moment.at;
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
        // Until it has freed what was due then, also after an error: with another time in each pass
        // the shards would have to decide again.
        *waits = Some(moment);
        let shards = all_caught_up(self.log.as_ref(), (self.shards)()).await?;
        if kept.is_none() {
            // It may have heard only now how far the clocks of the writers are.
            moment.wall_ms = moment.wall_ms.max(self.log.settled_ms());
            *waits = Some(moment);
        }
        if !all_decided(self.log.as_ref(), &shards, moment).await? {
            return Ok(0);
        }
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
                // A write asked for it, or the search for orphans took its mark back.
                Ok(None) => {}
                Ok(Some(here)) => {
                    freed += u64::from(here);
                    tenants.remove(&chunk_id);
                }
                Err(e) => {
                    tracing::debug!(%chunk_id, error = %e, "reclaim: kept for now");
                    if !self.local.may_reclaim(Cover::Nothing).await {
                        break;
                    }
                    is_held = !self.local.may_reclaim(Cover::Holds).await;
                }
            }
        }
        *waits = None;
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
///
/// # Errors
/// A shard could not be caught up with.
pub async fn all_caught_up(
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

/// Whether no write from before `moment` can get into the logs of `shards` any more, and all that
/// did are applied here. If not, they are asked to decide: ask again later.
///
/// # Errors
/// This node does not have one of the shards.
pub async fn all_decided(
    log: &dyn LogOps,
    shards: &[ShardId],
    moment: Moment,
) -> Result<bool, LogError> {
    let mut all = true;
    for shard in shards {
        let asked = log.is_decided_up_to(*shard, moment.wall_ms);
        // A leader that does not answer has not decided.
        let decided = tokio::time::timeout(CATCH_UP_LIMIT, asked);
        let decided = decided.await.unwrap_or(Ok(false))?;
        let waited = moment.at.elapsed();
        if !decided && waited > SLOW_DECISION {
            tracing::warn!(shard = %shard.0, ?waited, "nothing is freed: this shard can still take older writes; do most of its voters answer?");
        }
        all &= decided;
    }
    Ok(all)
}

/// One that lags may not have the row that keeps a chunk. Returns the shards that this one
/// was split into.
async fn catch_up(log: &dyn LogOps, shard: ShardId) -> Result<Vec<ShardId>, LogError> {
    let caught_up = async {
        let tip = log.read_barrier(shard).await?;
        loop {
            let here = log.shard_health(shard).await?;
            if here.tip >= tip {
                return Ok(kiseki_log::counts::still_open(log, here.children));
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
    use std::sync::Mutex;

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
        dying: Arc<DyingChunks>,
        /// Up to when the shard was asked to decide.
        asked: Arc<Mutex<Vec<u64>>>,
        /// Whose rows the chunk had. Told once.
        of: Mutex<Vec<OrgId>>,
    }

    /// Another shard, with the chunk's live row.
    #[derive(Clone, Copy, PartialEq)]
    enum Child {
        None,
        /// None, and nothing uses the chunk any more.
        Unused,
        /// As `Unused`, but the shard has not decided on older writes when it is first asked.
        Undecided,
        /// As `Undecided`, and the next question fails.
        Fails,
        /// As `Undecided`. One of those writes uses the chunk, and gets into the log.
        Returned,
        /// As `Unused`. The search for orphans takes its marks back while the first pass catches up.
        Unmarked,
        /// The first one was split into it.
        Here,
        NotHere,
        /// The first one was split into one that was merged into it, and that is closed (ADR-034 §2b).
        Closed,
        /// A new bucket's. This node was cut off from the control plane, and
        /// hears of it while the pass looks at the rows.
        New,
    }

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(5));
    const SPLIT_OFF: ShardId = ShardId(uuid::Uuid::from_u128(2));
    const CLOSED: ShardId = ShardId(uuid::Uuid::from_u128(3));

    #[async_trait::async_trait]
    impl LogOps for LaggingReplica {
        fn closed(&self, shard: ShardId) -> Option<kiseki_log::counts::ClosedShard> {
            (shard == CLOSED).then(|| kiseki_log::counts::ClosedShard {
                tenant: TENANT,
                gave_to: vec![SPLIT_OFF],
            })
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

        async fn is_decided_up_to(&self, _: ShardId, wall_ms: u64) -> Result<bool, LogError> {
            let mut asked = self.asked.lock().unwrap();
            asked.push(wall_ms);
            let decides_at = match self.child {
                Child::Undecided | Child::Returned => 2,
                Child::Fails if asked.len() == 2 => return Err(LogError::Unavailable),
                Child::Fails => 3,
                _ => 1,
            };
            Ok(asked.len() >= decides_at)
        }

        async fn read_barrier(&self, shard: ShardId) -> Result<SequenceNumber, LogError> {
            if self.child == Child::Unmarked && self.here.load(SeqCst) == 0 {
                self.dying.unmark(&CHUNK);
            }
            let led = self.leader
                && shard != CLOSED
                && (shard != SPLIT_OFF || self.child != Child::NotHere);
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
                    Child::Here | Child::NotHere => vec![SPLIT_OFF],
                    Child::Closed if shard_id != SPLIT_OFF => vec![CLOSED],
                    _ => Vec::new(),
                },
            })
        }
        async fn take_tombstoned_chunks(
            &self,
            _: ShardId,
        ) -> Result<Vec<(OrgId, ChunkId)>, LogError> {
            let of = std::mem::take(&mut *self.of.lock().unwrap());
            Ok(of.into_iter().map(|tenant| (tenant, CHUNK)).collect())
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
                Child::Unused | Child::Unmarked | Child::Undecided | Child::Fails => false,
                Child::Returned => self.asked.lock().unwrap().len() > 1,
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
        async fn append_chunk_and_delta(
            &self,
            _: kiseki_log::traits::AppendChunkAndDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, kiseki_log::error::LogError> {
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
        let (sweep, local, _) = sweep_with(of, leader, holds, child).await;
        let pass = sweep.run_once().await;
        (pass, local.read_chunk(&CHUNK, None).await.is_ok())
    }

    async fn sweep_with(
        of: Vec<OrgId>,
        leader: bool,
        holds: usize,
        child: Child,
    ) -> (ReclaimSweep, Arc<dyn AsyncChunkOps>, Arc<ReclaimFence>) {
        let (sweep, local, fence, _) = sweep_and_log(of, leader, holds, child).await;
        (sweep, local, fence)
    }

    async fn sweep_and_log(
        of: Vec<OrgId>,
        leader: bool,
        holds: usize,
        child: Child,
    ) -> (
        ReclaimSweep,
        Arc<dyn AsyncChunkOps>,
        Arc<ReclaimFence>,
        Arc<Mutex<Vec<u64>>>,
    ) {
        let asked = Arc::new(Mutex::new(Vec::new()));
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
            of: Mutex::new(of),
            fence: Arc::clone(&fence),
            dying: Arc::clone(&dying),
            asked: Arc::clone(&asked),
        });
        let its_fence = Arc::clone(&fence);
        // The control plane's log opens a new shard before the fence.
        let shards: ShardSource = Arc::new(move || {
            let new = child == Child::New && fence.reclaim_allowed(Cover::Holds);
            let old = ShardId(uuid::Uuid::from_u128(1));
            [old].into_iter().chain(new.then_some(SPLIT_OFF)).collect()
        });
        let sweep = ReclaimSweep::new(log, Arc::clone(&local), dying, shards);
        (sweep, local, its_fence, asked)
    }

    /// I-C2, ADR-030. A write that nobody acknowledged is on a node that is away. It can still get
    /// into the log, and what it names must be there then.
    #[tokio::test]
    async fn an_older_write_that_can_still_come_keeps_its_chunk() {
        let (sweep, local, _) = sweep_with(vec![TENANT], true, 0, Child::Returned).await;
        for _ in 0..3 {
            assert_eq!(sweep.run_once().await.unwrap(), 0);
        }
        local.read_chunk(&CHUNK, None).await.unwrap();
        assert!(!sweep.dying.contains(&CHUNK), "it has a row again");
    }

    /// The shard is asked about one time until it has decided. With a later one each pass it never
    /// would have: it needs 10 s.
    #[tokio::test]
    async fn a_shard_that_decided_lets_the_chunk_go() {
        let (sweep, local, _, asked) = sweep_and_log(vec![TENANT], true, 0, Child::Undecided).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        local.read_chunk(&CHUNK, None).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(sweep.run_once().await.unwrap(), 1);
        local.read_chunk(&CHUNK, None).await.unwrap_err();
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0], asked[1]);
    }

    /// What was asked for while the shard decided is not older than the time that it decided on.
    #[tokio::test]
    async fn a_chunk_that_was_asked_for_meanwhile_waits_for_the_next_time() {
        let (sweep, local, _) = sweep_with(vec![TENANT], true, 0, Child::Undecided).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        local.keep(&CHUNK, &[1]).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        local.read_chunk(&CHUNK, None).await.unwrap();
        assert_eq!(sweep.run_once().await.unwrap(), 1);
    }

    /// Nor does an error in between begin it again.
    #[tokio::test]
    async fn an_error_does_not_change_the_time_that_is_asked_for() {
        let (sweep, local, _, asked) = sweep_and_log(vec![TENANT], true, 0, Child::Fails).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        tokio::time::sleep(Duration::from_millis(5)).await;
        sweep.run_once().await.unwrap_err();
        assert_eq!(sweep.run_once().await.unwrap(), 1);
        local.read_chunk(&CHUNK, None).await.unwrap_err();
        assert!(sweep.waits.lock().await.is_none(), "the next one begins");
        let asked = asked.lock().unwrap();
        assert_eq!(asked[0], asked[2], "{asked:?}");
    }

    #[test]
    fn nodes_ask_about_the_same_time() {
        let minute = shared_step(kiseki_chunk::dying::DEFAULT_GRACE);
        let at = Instant::now();
        let ask = |ms| {
            let late = Duration::from_millis(ms);
            let now = Moment {
                at: at + Duration::from_secs(120) + late,
                wall_ms: 1_200_000 + ms,
            };
            now.at_full(minute)
        };
        for late in [0, 1, 59_999] {
            let asked = ask(late);
            assert_eq!(asked.wall_ms, 1_200_000);
            assert_eq!(
                asked.at,
                at + Duration::from_secs(120),
                "both clocks go back"
            );
        }
        assert_eq!(ask(60_000).wall_ms, 1_260_000);
        assert_eq!(shared_step(Duration::from_secs(2)), Duration::ZERO);
    }

    /// This node's clock was ahead, and is set back: the shard would not decide for as long.
    #[tokio::test]
    async fn a_time_that_is_still_to_come_is_not_waited_for() {
        let (sweep, _, _, asked) = sweep_and_log(vec![TENANT], true, 0, Child::Undecided).await;
        let ahead = Moment {
            at: Instant::now(),
            wall_ms: u64::MAX,
        };
        *sweep.waits.lock().await = Some(ahead);
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        assert!(asked.lock().unwrap()[0] < u64::MAX);
    }

    /// The search for orphans takes its marks back when it is over, and with them that of a
    /// chunk that had a row meanwhile and lost it. The log tells of that once.
    #[tokio::test]
    async fn a_chunk_that_somebody_unmarked_is_freed_all_the_same() {
        let (sweep, local, fence) = sweep_with(vec![TENANT], true, 1, Child::Unused).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0, "there is a hold");
        sweep.dying.unmark(&CHUNK);
        fence.set_held(0);
        assert_eq!(sweep.run_once().await.unwrap(), 1);
        local.read_chunk(&CHUNK, None).await.unwrap_err();
    }

    /// It was due, and is not any more when it is freed. That is not to say that it is gone.
    #[tokio::test]
    async fn a_chunk_that_is_unmarked_during_the_pass_is_not_forgotten() {
        let (sweep, local, _) = sweep_with(vec![TENANT], true, 0, Child::Unmarked).await;
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        local.read_chunk(&CHUNK, None).await.unwrap();
        assert_eq!(sweep.run_once().await.unwrap(), 1);
        assert_eq!(sweep.run_once().await.unwrap(), 0);
        assert!(sweep.tenants.lock().await.is_empty(), "now it is");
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

    /// @lemma I-C2. The log of the merged shard is gone, and nobody can catch up with it.
    #[tokio::test]
    async fn the_taker_of_a_closed_shard_is_asked_in_its_place() {
        let (pass, there) = sweep_split(true, 0, Child::Closed).await;
        assert_eq!(pass.unwrap(), 0);
        assert!(there, "the taker's row references the chunk");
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
