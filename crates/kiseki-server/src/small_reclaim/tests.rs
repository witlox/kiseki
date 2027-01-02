use super::*;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::Mutex;

use kiseki_common::ids::{ChunkRef, CompositionId, NamespaceId, NodeId, OrgId};
use kiseki_common::inline_store::InlineKey;
use kiseki_composition::composition::Composition;
use kiseki_composition::persistent::HydrationBatch;
use kiseki_log::error::LogError;
use kiseki_log::old_keys::StillOld;
use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};

pub(crate) const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const CHILD: ShardId = ShardId(uuid::Uuid::from_u128(2));

pub(crate) type Hook = Box<dyn FnOnce() + Send>;

/// One shard's log, as far as the sweeps ask it.
pub(crate) struct Log {
    pub(crate) tip: AtomicU64,
    pub(crate) has_leader: AtomicBool,
    pub(crate) was_split: AtomicBool,
    /// Whether older writes can still get in, and how often that was asked.
    pub(crate) undecided: AtomicBool,
    pub(crate) asked: AtomicU64,
    pub(crate) owed: AtomicBool,
    /// A snapshot is taken in whenever it is asked how far it is.
    notes_when_asked: AtomicBool,
    pub(crate) noted: AtomicU64,
    pub(crate) pin: Mutex<Option<u64>>,
    looks: AtomicU64,
    /// Runs when the look is over, before anything is freed.
    pub(crate) then: Mutex<Option<Hook>>,
    /// The chunks that have a row, and whether it is a live one.
    pub(crate) chunks: Mutex<Vec<(ChunkId, bool)>>,
    /// Other shards with a leader, and how many entries they have.
    pub(crate) others: Mutex<HashMap<ShardId, u64>>,
    /// Of each shard.
    pub(crate) first_key: AtomicU64,
    /// What each shard still has under old system keys, and how often that was asked.
    pub(crate) old: Mutex<HashMap<ShardId, StillOld>>,
    pub(crate) maintenance: Arc<kiseki_log::maintenance::Maintenance>,
    pub(crate) lets_go: AtomicU64,
    /// What it was told of the disk then.
    pub(crate) had_room: AtomicBool,
    /// Another tenant has a row of these too.
    pub(crate) of_another: Mutex<Vec<ChunkId>>,
    /// This shard's log cannot be asked what it has.
    pub(crate) cannot_say: Mutex<Option<ShardId>>,
}

impl Log {
    /// With four entries.
    pub(crate) fn new() -> Self {
        Self {
            tip: AtomicU64::new(4),
            has_leader: AtomicBool::new(true),
            was_split: AtomicBool::new(false),
            undecided: AtomicBool::new(false),
            asked: AtomicU64::new(0),
            owed: AtomicBool::new(false),
            notes_when_asked: AtomicBool::new(false),
            noted: AtomicU64::new(0),
            pin: Mutex::new(None),
            looks: AtomicU64::new(0),
            then: Mutex::new(None),
            chunks: Mutex::default(),
            others: Mutex::default(),
            maintenance: Arc::default(),
            first_key: AtomicU64::new(0),
            old: Mutex::default(),
            lets_go: AtomicU64::new(0),
            had_room: AtomicBool::new(true),
            of_another: Mutex::default(),
            cannot_say: Mutex::default(),
        }
    }
}

impl Log {
    fn tip_of(&self, shard: ShardId) -> SequenceNumber {
        let other = self.others.lock().unwrap().get(&shard).copied();
        SequenceNumber(other.unwrap_or_else(|| self.tip.load(SeqCst)))
    }
}

#[async_trait::async_trait]
impl LogOps for Log {
    fn maintenance(&self) -> Option<Arc<kiseki_log::maintenance::Maintenance>> {
        Some(Arc::clone(&self.maintenance))
    }

    async fn is_decided_up_to(&self, _: ShardId, _: u64) -> Result<bool, LogError> {
        self.asked.fetch_add(1, SeqCst);
        Ok(!self.undecided.load(SeqCst))
    }
    async fn let_go(&self, shard: ShardId, _: u64, has_room: bool) -> Result<StillOld, LogError> {
        self.lets_go.fetch_add(1, SeqCst);
        self.had_room.store(has_room, SeqCst);
        if *self.cannot_say.lock().unwrap() == Some(shard) {
            return Err(LogError::Unavailable);
        }
        let old = self.old.lock().unwrap().get(&shard).copied();
        Ok(old.unwrap_or_default())
    }
    async fn read_barrier(&self, shard: ShardId) -> Result<SequenceNumber, LogError> {
        if self.notes_when_asked.load(SeqCst) {
            self.noted.fetch_add(1, SeqCst);
        }
        self.looks.fetch_add(1, SeqCst);
        if self.others.lock().unwrap().contains_key(&shard) {
            return Ok(self.tip_of(shard));
        }
        if shard != SHARD || !self.has_leader.load(SeqCst) {
            return Err(LogError::LeaderUnavailable(shard));
        }
        Ok(SequenceNumber(self.tip.load(SeqCst)))
    }
    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        let children = self.was_split.load(SeqCst).then_some(CHILD);
        Ok(ShardInfo {
            shard_id,
            tenant_id: OrgId(uuid::Uuid::nil()),
            raft_members: vec![NodeId(1)],
            voters: vec![NodeId(1)],
            leader: None,
            tip: self.tip_of(shard_id),
            delta_count: 0,
            byte_size: 0,
            state: ShardState::Healthy,
            config: ShardConfig::default(),
            range_start: [u8::try_from(self.first_key.load(SeqCst)).unwrap(); 32],
            range_end: [0xff; 32],
            born: Vec::new(),
            children: children.into_iter().collect(),
        })
    }
    fn counts_chunk_references(&self) -> bool {
        true
    }
    async fn cluster_chunk_state_iter(
        &self,
        _: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        let chunks = self.chunks.lock().unwrap();
        let row = |tenant: u128, id: &ChunkId, live: bool| {
            let entry = ClusterChunkStateEntry {
                relocated: false,
                refcount: u64::from(live),
                tombstoned: !live,
                placement: vec![1],
                created_ms: 0,
                original_len: 1,
            };
            (OrgId(uuid::Uuid::from_u128(tenant)), *id, entry)
        };
        let of_another = self.of_another.lock().unwrap();
        let of_another = of_another.iter().map(|id| row(6, id, false));
        let rows = chunks.iter().map(|(id, live)| row(5, id, *live));
        Ok(rows.chain(of_another).collect())
    }
    fn payloads_owed(&self, _: ShardId) -> Option<u64> {
        self.owed.load(SeqCst).then_some(1)
    }
    fn payloads_noted(&self, _: ShardId) -> u64 {
        self.noted.load(SeqCst)
    }
    async fn lowest_pin(&self, _: ShardId) -> Result<Option<SequenceNumber>, LogError> {
        let pin = self.pin.lock().unwrap().map(SequenceNumber);
        if let Some(hook) = self.then.lock().unwrap().take() {
            hook();
        }
        Ok(pin)
    }

    async fn append_once(
        &self,
        _: kiseki_log::traits::AppendChunkAndDeltaRequest,
        _: kiseki_log::intent::PerspectiveSeq,
        _: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<kiseki_log::traits::Placed, LogError> {
        unreachable!()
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

const PACE: Pace = Pace {
    between: Duration::from_millis(10),
    again: Duration::from_millis(10),
    at_most: Duration::from_secs(20),
    ids: 100,
};

struct There {
    log: Arc<Log>,
    rows: Arc<CompositionStore>,
    small: Arc<SmallObjectStore>,
    fence: Arc<ReclaimFence>,
    sweep: Arc<SmallSweep>,
    _dir: tempfile::TempDir,
}

fn key(id: u8) -> InlineKey {
    InlineKey::Object([id; 32])
}

/// A row that names the content.
pub(crate) fn row(id: u8) -> Composition {
    Composition {
        id: CompositionId(uuid::Uuid::from_u128(id.into())),
        tenant_id: OrgId(uuid::Uuid::from_u128(5)),
        namespace_id: NamespaceId(uuid::Uuid::from_u128(6)),
        shard_id: SHARD,
        chunks: vec![ChunkRef::new(ChunkId([id; 32]), Vec::new())],
        version: 1,
        size: 1,
        has_inline_data: false,
        content_type: None,
        chunk_plaintext_lens: Vec::new(),
        chunk_locations: Vec::new(),
        node: kiseki_composition::node::Node::default(),
        hashed_key: [0; 32],
        refs_in: None,
    }
}

impl There {
    /// Contents 1 and 2 are here, and a row names 2.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let small = SmallObjectStore::open(&dir.path().join("small")).unwrap();
        let small = Arc::new(small.with_grace(Duration::from_millis(100)));
        for id in [1, 2] {
            small.put_many(&[(key(id), b"bytes")]).unwrap();
        }
        let log = Arc::new(Log::new());
        let rows = Arc::new(CompositionStore::new());
        let fence = Arc::new(ReclaimFence::open_without_holds());
        let sweep = SmallSweep {
            log: Arc::clone(&log) as Arc<dyn LogOps>,
            rows: Arc::clone(&rows),
            small: Arc::clone(&small),
            fence: Arc::clone(&fence),
            shards: Arc::new(|| vec![SHARD]),
            freed: prometheus::IntCounter::new("freed", "freed").unwrap(),
        };
        let there = Self {
            log,
            rows,
            small,
            fence,
            sweep: Arc::new(sweep),
            _dir: dir,
        };
        there.has_row(2);
        there.applied(4);
        there
    }

    fn has_row(&self, id: u8) {
        self.rows.with_storage_locked(|s| s.put(row(id))).unwrap();
    }

    fn applied(&self, at: u64) {
        let batch = HydrationBatch::advance(SHARD, SequenceNumber(at));
        let apply = |s: &dyn kiseki_composition::persistent::CompositionStorage| {
            s.apply_hydration_batch(batch)
        };
        self.rows.with_storage_locked(apply).unwrap();
    }

    fn has(&self) -> Vec<u8> {
        let has = |id: &u8| self.small.get(&ChunkId([*id; 32])).unwrap().is_some();
        (1..=9).filter(has).collect()
    }

    fn after_the_look(&self, hook: impl FnOnce() + Send + 'static) {
        *self.log.then.lock().unwrap() = Some(Box::new(hook));
    }

    /// A round that something stands in the way of. It frees nothing until that is gone.
    async fn waits_until(&self, gone: impl FnOnce(&Self)) {
        let sweep = Arc::clone(&self.sweep);
        let round = tokio::spawn(async move { sweep.round(PACE).await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!round.is_finished());
        assert_eq!(self.has(), [1, 2]);
        gone(self);
        assert_eq!(round.await.unwrap(), Ok((1, false)));
        assert_eq!(self.has(), [2]);
    }
}

#[tokio::test]
async fn what_no_row_names_leaves_and_the_rest_stays() {
    let there = There::new();
    let delta = (InlineKey::Delta([1; 32]), b"names".as_slice());
    there.small.put_many(&[delta]).unwrap();
    assert_eq!(there.sweep.round(PACE).await, Ok((1, false)));
    assert_eq!(there.has(), [2]);
    assert_eq!(there.sweep.freed.get(), 1);
    let left = kiseki_common::inline_store::InlineStore::get(there.small.as_ref(), &delta.0);
    assert!(
        left.unwrap().is_some(),
        "an entry's own payload is another kind"
    );
    assert_eq!(there.sweep.round(PACE).await, Ok((0, false)));
}

/// The row came during the grace period, through the log.
#[tokio::test]
async fn what_is_named_when_the_grace_is_over_stays() {
    let there = There::new();
    let sweep = Arc::clone(&there.sweep);
    let round = tokio::spawn(async move { sweep.round(PACE).await });
    while !there.small.dying().contains(&ChunkId([1; 32])) {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // This node has the entry and not yet its row.
    there.log.tip.store(5, SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    there.has_row(1);
    there.applied(5);
    assert_eq!(round.await.unwrap(), Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
    assert_eq!(there.small.dying().due(Instant::now()), []);
}

/// A node that was away brings a second name for the bytes, which nobody acknowledged. It gets in
/// while the shard decides, and its row comes a while later.
#[tokio::test]
async fn an_older_name_that_can_still_come_keeps_the_bytes() {
    let there = There::new();
    there.log.undecided.store(true, SeqCst);
    let sweep = Arc::clone(&there.sweep);
    let round = tokio::spawn(async move { sweep.round(PACE).await });
    while there.log.asked.load(SeqCst) < 3 {
        assert!(!round.is_finished(), "it did not wait for the decision");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    there.log.tip.store(5, SeqCst);
    there.log.undecided.store(false, SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;
    there.has_row(1);
    there.applied(5);
    assert_eq!(round.await.unwrap(), Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
}

/// A look can take longer than the grace.
#[tokio::test]
async fn what_was_stored_again_since_the_look_began_stays() {
    let there = There::new();
    let small = Arc::clone(&there.small);
    there.after_the_look(move || {
        small.put_many(&[(key(1), b"bytes")]).unwrap();
        std::thread::sleep(Duration::from_millis(200));
    });
    assert_eq!(there.sweep.round(PACE).await, Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
}

/// I-V4: the pin reads the state at its position, and what was deleted since is in it.
#[tokio::test]
async fn a_pin_from_before_the_look_keeps_all() {
    let there = There::new();
    *there.log.pin.lock().unwrap() = Some(3);
    let mut looks = 0;
    there
        .waits_until(|there| {
            looks = there.log.looks.load(SeqCst);
            // Later than the look: what it can ask for was named then.
            there.log.tip.store(9, SeqCst);
            there.applied(9);
            *there.log.pin.lock().unwrap() = Some(4);
        })
        .await;
    assert_eq!(there.log.looks.load(SeqCst), looks, "one look is enough");
}

/// Rows from another member's store come without their bytes.
#[tokio::test]
async fn rows_that_came_past_the_log_are_looked_at_again() {
    let there = There::new();
    let (rows, log) = (Arc::clone(&there.rows), Arc::clone(&there.log));
    there.after_the_look(move || {
        log.noted.fetch_add(1, SeqCst);
        rows.with_storage_locked(|s| s.put(row(1))).unwrap();
    });
    // The hook runs once the first shard has been asked for its pins, so this is seen by the
    // next question.
    *there.log.pin.lock().unwrap() = Some(3);
    let sweep = Arc::clone(&there.sweep);
    let round = tokio::spawn(async move { sweep.round(PACE).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    *there.log.pin.lock().unwrap() = None;
    assert_eq!(round.await.unwrap(), Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
}

#[tokio::test]
async fn nothing_goes_while_there_is_a_hold() {
    let there = There::new();
    let fence = Arc::clone(&there.fence);
    there.after_the_look(move || fence.set_held(1));
    there.waits_until(|there| there.fence.set_held(0)).await;

    let there = There::new();
    there.fence.set_held(1);
    assert_eq!(there.sweep.round(PACE).await, Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
}

#[tokio::test]
async fn nothing_goes_while_this_node_may_not_know_all() {
    let there = There::new();
    there.log.has_leader.store(false, SeqCst);
    there
        .waits_until(|t| t.log.has_leader.store(true, SeqCst))
        .await;

    let there = There::new();
    there.log.was_split.store(true, SeqCst);
    there
        .waits_until(|t| t.log.was_split.store(false, SeqCst))
        .await;

    let there = There::new();
    let halted = |to| {
        let batch = HydrationBatch {
            halted: Some(to),
            ..HydrationBatch::advance(SHARD, SequenceNumber(4))
        };
        let apply = |s: &dyn kiseki_composition::persistent::CompositionStorage| {
            s.apply_hydration_batch(batch)
        };
        there.rows.with_storage_locked(apply).unwrap();
    };
    halted(true);
    there.waits_until(|_| halted(false)).await;
}

/// A full store cannot take what it lacks, and this is what empties it.
#[tokio::test]
async fn bytes_that_this_node_lacks_do_not_keep_the_others() {
    let there = There::new();
    there.log.owed.store(true, SeqCst);
    assert_eq!(there.sweep.round(PACE).await, Ok((1, false)));
    assert_eq!(there.has(), [2]);
}

/// They were counted before the look, and are not in it yet.
#[tokio::test]
async fn rows_that_come_past_the_log_during_the_look_are_not_forgotten() {
    let there = There::new();
    there.log.notes_when_asked.store(true, SeqCst);
    let sweep = Arc::clone(&there.sweep);
    let round = tokio::spawn(async move { sweep.round(PACE).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    there.has_row(1);
    there.log.notes_when_asked.store(false, SeqCst);
    assert_eq!(round.await.unwrap(), Ok((0, false)));
    assert_eq!(there.has(), [1, 2]);
}

#[tokio::test]
async fn a_round_that_waits_too_long_ends_and_forgets() {
    let there = There::new();
    there.log.has_leader.store(false, SeqCst);
    let pace = Pace {
        at_most: Duration::from_millis(300),
        ..PACE
    };
    let round = tokio::time::timeout(Duration::from_secs(20), there.sweep.round(pace));
    round.await.expect("it ends").unwrap_err();
    assert!(!there.small.dying().contains(&ChunkId([1; 32])));
    assert_eq!(there.has(), [1, 2]);
}

#[tokio::test]
async fn the_rest_is_for_the_next_round() {
    let there = There::new();
    there.small.put_many(&[(key(3), b"bytes")]).unwrap();
    let pace = Pace { ids: 1, ..PACE };
    assert_eq!(there.sweep.round(pace).await, Ok((1, true)));
    assert_eq!(there.has(), [2, 3]);
    assert_eq!(there.sweep.round(pace).await, Ok((1, false)));
    assert_eq!(there.has(), [2]);
}

#[test]
fn the_filter_never_denies_what_it_has() {
    let id = |n: u32| {
        let mut id = [0; 32];
        id[20..24].copy_from_slice(&n.to_le_bytes());
        ChunkId(id)
    };
    let hits = |salt| {
        let mut named = Named::empty(salt);
        (0..1_000_000).for_each(|n| named.add(&id(n)));
        assert!((0..1_000_000).all(|n| named.may_have(&id(n))));
        let others = 1_000_000..5_000_000;
        others
            .filter(|n| named.may_have(&id(*n)))
            .collect::<Vec<_>>()
    };
    let (one, two) = (hits([1, 2]), hits([3, 4]));
    // (2 · 10⁶ / 2²⁸)² of four million: 222.
    assert!((100..400).contains(&one.len()), "{}", one.len());
    assert!((100..400).contains(&two.len()), "{}", two.len());
    let both = one.iter().filter(|n| two.contains(n)).count();
    assert!(both < 5, "{both} stay in both rounds");
}
