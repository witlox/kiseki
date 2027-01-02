//! A chunk is sealed again under a later key (ADR-003 Rev 3).

use std::time::Duration;

use kiseki_common::ids::{ChunkRef, CompositionId, NodeId, SequenceNumber};
use kiseki_log::error::LogError;
use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};

use super::*;
use crate::reseal::{
    Batch, CannotSeal, Finished, Kept, NotKept, Objects, Pace, Page, Resealer, Round, Sealing,
};
use crate::{ScrubScheduler, UnderReplicationPolicy};

const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const GRACE: Duration = Duration::from_millis(200);

/// The chunk with this id, sealed under `epoch`.
fn sealed(n: u8, epoch: u8) -> Envelope {
    let plain = chunk(n);
    Envelope {
        ciphertext: plain.ciphertext.iter().map(|b| b ^ epoch).collect(),
        auth_tag: [epoch; 16],
        nonce: [epoch; 12],
        system_epoch: KeyEpoch(u64::from(epoch)),
        ..plain
    }
}

/// Where the chunks are. Each has one row per place.
#[derive(Default)]
struct Log {
    rows: Mutex<Vec<(ChunkId, Vec<u64>)>>,
    /// Of these the last reference is gone.
    dropped: Mutex<Vec<ChunkId>>,
    /// The shard says so often that it has not decided.
    undecided: Mutex<usize>,
    /// Up to when it was asked to.
    asked: Mutex<Vec<u64>>,
    settled: Mutex<u64>,
}

#[async_trait::async_trait]
impl LogOps for Log {
    fn counts_chunk_references(&self) -> bool {
        true
    }
    fn settled_ms(&self) -> u64 {
        *self.settled.lock().unwrap()
    }
    async fn is_decided_up_to(&self, _: ShardId, wall_ms: u64) -> Result<bool, LogError> {
        self.asked.lock().unwrap().push(wall_ms);
        let mut undecided = self.undecided.lock().unwrap();
        let decided = *undecided == 0;
        *undecided = undecided.saturating_sub(1);
        Ok(decided)
    }
    async fn cluster_chunk_state_iter(
        &self,
        _: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        let dropped = self.dropped.lock().unwrap().clone();
        let row = |(id, placement): &(ChunkId, Vec<u64>)| {
            let row = ClusterChunkStateEntry {
                refcount: 1,
                placement: placement.clone(),
                tombstoned: dropped.contains(id),
                created_ms: 0,
                original_len: LEN as u64,
                relocated: false,
            };
            (tenant(), *id, row)
        };
        Ok(self.rows.lock().unwrap().iter().map(row).collect())
    }
    async fn cluster_chunk_state_get(
        &self,
        shard: ShardId,
        _: OrgId,
        chunk_id: ChunkId,
    ) -> Result<Option<ClusterChunkStateEntry>, LogError> {
        let rows = self.cluster_chunk_state_iter(shard).await?;
        let row = rows.into_iter().find(|(_, id, _)| *id == chunk_id);
        Ok(row.map(|(_, _, row)| row))
    }
    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        Ok(ShardInfo {
            shard_id,
            tenant_id: tenant(),
            raft_members: vec![NodeId(1)],
            voters: vec![NodeId(1)],
            leader: None,
            tip: SequenceNumber(0),
            delta_count: 0,
            byte_size: 0,
            state: ShardState::Healthy,
            config: ShardConfig::default(),
            range_start: [0; 32],
            range_end: [0xff; 32],
            born: Vec::new(),
            children: Vec::new(),
        })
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

/// Knows the chunks' content without a tenant's key.
struct Keys {
    epoch: Mutex<Option<u64>>,
    nodes: Mutex<Vec<u64>>,
    /// It is not the chunk that comes back.
    confused: Mutex<bool>,
    /// The tenant's key cannot be had now.
    closed: Mutex<bool>,
    /// Nor ever again.
    shredded: Mutex<bool>,
    /// How often it was asked for one.
    asked: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Sealing for Keys {
    fn seals_under(&self) -> Option<u64> {
        *self.epoch.lock().unwrap()
    }
    async fn nodes(&self) -> Result<Vec<u64>, String> {
        Ok(self.nodes.lock().unwrap().clone())
    }
    async fn can_open(&self, _: OrgId, _: &ChunkRef) -> Result<(), CannotSeal> {
        if *self.shredded.lock().unwrap() {
            return Err(CannotSeal::Shredded);
        }
        let is_closed = *self.closed.lock().unwrap();
        (!is_closed)
            .then_some(())
            .ok_or_else(|| CannotSeal::Now("its key cannot be had".into()))
    }
    async fn is_shredded(&self, _: OrgId) -> bool {
        *self.shredded.lock().unwrap()
    }

    async fn seal_again(
        &self,
        of: OrgId,
        named: &ChunkRef,
        old: &Envelope,
        epoch: u64,
    ) -> Result<Envelope, CannotSeal> {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!((of, named.wrapped_secret.as_slice()), (tenant(), &b"s"[..]));
        let n = named.chunk_id.0[0];
        let was = u8::try_from(old.system_epoch.0).unwrap();
        assert_eq!(*old, sealed(n, was), "a reader would not get this");
        let n = n + u8::from(*self.confused.lock().unwrap());
        Ok(sealed(n, u8::try_from(epoch).unwrap()))
    }
}

struct There {
    cluster: Cluster,
    log: Arc<Log>,
    keys: Arc<Keys>,
    resealer: Resealer,
}

/// What node `me` of `members` works with. All seal under epoch 2.
fn there(cluster: Cluster, me: u64, members: &[u64]) -> There {
    let log = Arc::new(Log::default());
    for node in members {
        cluster.seals.lock().unwrap().insert(*node, 2);
    }
    let keys = Arc::new(Keys {
        epoch: Mutex::new(Some(2)),
        nodes: Mutex::new(members.to_vec()),
        confused: Mutex::new(false),
        closed: Mutex::new(false),
        shredded: Mutex::new(false),
        asked: std::sync::atomic::AtomicUsize::new(0),
    });
    let policy = UnderReplicationPolicy {
        target_copies: 3,
        min_acks: 2,
    };
    let local = Arc::clone(&cluster.node(me).local);
    let scrub = ScrubScheduler::new(
        Arc::clone(&log) as _,
        Arc::clone(&local),
        Arc::new(FabricAvailabilityOracle::new(&[])),
        Arc::new(FabricRepairer::new(&[])),
        Arc::new(|| vec![SHARD]),
        policy,
    );
    let store = if members == [me] {
        let form = defaults_for(1);
        let cfg = ClusterCfg::new(tenant(), "default").with_ec_strategy(form.strategy);
        ClusteredChunkStore::new(local, Vec::new(), cfg)
    } else {
        cluster.store_of(me, members, &no_rows(members))
    };
    let resealer = Resealer::new(
        Arc::new(store),
        Arc::new(scrub),
        Arc::clone(&keys) as _,
        GRACE,
    );
    There {
        cluster,
        log,
        keys,
        resealer,
    }
}

impl There {
    /// A chunk under the key of epoch 1, with a row. Returns its nodes.
    async fn stored(&self, n: u8, members: &[u64]) -> Vec<u64> {
        let env = sealed(n, 1);
        let at = place(&env.chunk_id, members);
        let store = self.cluster.store(1, members, &no_rows(members));
        store.write_chunk(env.clone(), "default").await.unwrap();
        // It is done when enough have it, and the others get it a little later.
        for (i, node) in (0..).zip(&at) {
            let index = if at.len() == 6 { i } else { WHOLE_COPY };
            while self.epochs(n, *node, index).await.is_empty() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        self.log
            .rows
            .lock()
            .unwrap()
            .push((env.chunk_id, at.clone()));
        at
    }

    async fn epochs(&self, n: u8, node: u64, index: u32) -> Vec<u64> {
        let local = &self.cluster.node(node).local;
        let sets = local.fragment_sets(&ChunkId([n; 32]), index).await;
        let mut epochs: Vec<u64> = sets.iter().map(|s| s.epoch).collect();
        epochs.sort_unstable();
        epochs
    }

    /// Of the fragments of the nodes in `at`.
    async fn all_have(&self, n: u8, at: &[u64], epochs: &[u64]) {
        for (index, node) in (0..).zip(at) {
            assert_eq!(self.epochs(n, *node, index).await, epochs, "node {node}");
        }
    }

    async fn keep(&self, n: u8, up_to: u64) -> Result<Kept, NotKept> {
        let rows = self.resealer.rows().await.unwrap();
        let named = ChunkRef::new(ChunkId([n; 32]), b"s".to_vec());
        self.resealer.keep(&rows, tenant(), &named, up_to).await
    }

    /// Of one chunk that is sealed again now.
    async fn batch(&self, n: u8) -> Batch {
        let mut batch = Batch::default();
        match self.keep(n, 1).await {
            Ok(Kept::Beside(waiting)) => {
                self.resealer.add(&mut batch, ChunkId([n; 32]), waiting);
            }
            other => panic!("{other:?}"),
        }
        batch
    }

    async fn drop_older(&self, batch: &mut Batch) -> Option<Finished> {
        self.resealer.drop_older(batch, 1).await.unwrap()
    }

    async fn reads(&self, n: u8, members: &[u64], epoch: u8) {
        for node in members {
            let store = self.cluster.store(*node, members, &no_rows(members));
            reads(&store, &sealed(n, epoch)).await;
        }
    }
}

const DONE: Option<Finished> = Some(Finished { done: 1, again: 0 });
const AGAIN: Option<Finished> = Some(Finished { done: 0, again: 1 });

/// First every node has both, and only then the old one goes: not before the grace period is over,
/// and not while a write that relied on it can still get into the log.
#[tokio::test]
async fn the_old_fragments_go_when_nothing_can_need_them() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(20, &SIX).await;
    let mut batch = there.batch(20).await;
    assert_eq!((batch.len(), batch.bytes()), (1, 6 * LEN as u64 / 4));
    assert!(batch.contains(&ChunkId([20; 32])));
    there.all_have(20, &at, &[1, 2]).await;
    there.reads(20, &SIX, 2).await;

    assert_eq!(there.drop_older(&mut batch).await, None);
    assert!(there.log.asked.lock().unwrap().is_empty(), "too early");
    tokio::time::sleep(GRACE).await;
    *there.log.undecided.lock().unwrap() = 1;
    assert_eq!(there.drop_older(&mut batch).await, None);
    there.all_have(20, &at, &[1, 2]).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    there.all_have(20, &at, &[2]).await;
    there.reads(20, &SIX, 2).await;
    assert!(batch.is_empty());

    assert_eq!(there.keep(20, 1).await, Ok(Kept::Already));
    let unknown = there.keep(21, 1).await;
    assert_eq!(unknown, Ok(Kept::NotStored), "small, or gone");
}

/// The shards decide on what is older than the last yes, by the clock that is furthest ahead. That
/// one is asked for once, or a shard that goes on taking writes would never have decided.
#[tokio::test]
async fn the_shards_decide_on_what_is_older_than_the_last_yes() {
    let there = there(Cluster::new(6), 2, &SIX);
    there.stored(22, &SIX).await;
    let now = || crate::reclaim::Moment::now(there.log.as_ref()).wall_ms;
    let before = now();
    let mut batch = there.batch(22).await;
    let after = now();
    tokio::time::sleep(GRACE).await;
    *there.log.undecided.lock().unwrap() = 2;
    assert_eq!(there.drop_older(&mut batch).await, None);
    let ahead = after + 1_000_000;
    *there.log.settled.lock().unwrap() = ahead;
    assert_eq!(there.drop_older(&mut batch).await, None);
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    let asked = there.log.asked.lock().unwrap().clone();
    assert!((before..=after).contains(&asked[0]), "{asked:?}");
    assert_eq!(asked, [asked[0]; 3]);

    there.stored(23, &SIX).await;
    *there.log.settled.lock().unwrap() = 0;
    let mut batch = there.batch(23).await;
    tokio::time::sleep(GRACE).await;
    *there.log.settled.lock().unwrap() = ahead;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    assert_eq!(there.log.asked.lock().unwrap().last(), Some(&ahead));
}

/// A write that relied on the old fragments has got into the log meanwhile, and its row says other
/// nodes. Then nothing goes, and next time those are asked too.
#[tokio::test]
async fn a_row_that_comes_meanwhile_keeps_the_old_fragments() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(24, &SIX).await;
    let mut batch = there.batch(24).await;
    tokio::time::sleep(GRACE).await;
    let mut other = at.clone();
    other.rotate_left(1);
    for (index, node) in (0..).zip(&other) {
        let part = &crate::encode_for_placement(
            defaults_for(6).strategy,
            &sealed(24, 1).ciphertext,
            &other,
        )
        .unwrap()[usize::try_from(index).unwrap()];
        let part = Envelope {
            ciphertext: part.bytes.clone(),
            ..sealed(24, 1)
        };
        let local = &there.cluster.node(*node).local;
        local.write_fragment(index, part, "default").await.unwrap();
    }
    let row = (ChunkId([24; 32]), other.clone());
    there.log.rows.lock().unwrap().push(row);
    assert_eq!(there.drop_older(&mut batch).await, AGAIN);
    there.all_have(24, &at, &[1, 2]).await;

    let mut batch = there.batch(24).await;
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    there.all_have(24, &at, &[2]).await;
    there.all_have(24, &other, &[2]).await;
}

/// Not one chunk is touched before all nodes have the very key: one that lacks it could not read
/// it any more.
#[tokio::test]
async fn nothing_is_sealed_again_before_all_have_the_key() {
    let there = there(Cluster::new(7), 2, &SIX);
    let at = there.stored(25, &SIX).await;
    let seals = |node, epoch| there.cluster.seals.lock().unwrap().insert(node, epoch);
    let not_yet = |kept| matches!(kept, Err(NotKept::Any(_)));
    for epoch in [0, 1, 3] {
        seals(5, epoch);
        assert!(not_yet(there.keep(25, 1).await), "{epoch}");
    }
    seals(5, 2);
    *there.keys.epoch.lock().unwrap() = None;
    assert!(not_yet(there.keep(25, 1).await), "no key here");
    *there.keys.epoch.lock().unwrap() = Some(2);
    assert!(not_yet(there.keep(25, 2).await), "not a later one");
    there.all_have(25, &at, &[1]).await;

    assert!(matches!(there.keep(25, 1).await, Ok(Kept::Beside(_))));
    // They are not asked about each chunk, but again when this node has another key.
    seals(5, 1);
    assert!(matches!(there.keep(25, 1).await, Ok(Kept::Beside(_))));
    *there.keys.epoch.lock().unwrap() = Some(3);
    assert!(not_yet(there.keep(25, 1).await), "the others have 2");
    there.all_have(25, &at, &[1, 2]).await;
}

/// A node that is no holder has to have the key all the same, and has to be known.
#[tokio::test]
async fn a_node_that_does_not_answer_has_no_key() {
    let at = place(&ChunkId([26; 32]), &[1, 2, 3, 4]);
    let me = at[0];
    let idle = (1..=4).find(|n| !at.contains(n)).unwrap();
    let all = [1, 2, 3, 4];
    let there = there(Cluster::new(4), me, &all);
    there.stored(26, &all).await;
    there.keys.nodes.lock().unwrap().push(9);
    let kept = there.keep(26, 1).await;
    assert!(matches!(kept, Err(NotKept::Any(_))), "{kept:?}");
    there.keys.nodes.lock().unwrap().pop();
    there.cluster.away(&[idle]);
    let kept = there.keep(26, 1).await;
    assert!(matches!(kept, Err(NotKept::Any(_))), "{kept:?}");
    there.cluster.away(&[]);
    assert_eq!(there.keep(26, 1).await, Ok(Kept::Replaced));
}

/// Whoever is away gets nothing and drops nothing, and the others wait for it.
#[tokio::test]
async fn a_holder_that_is_away_holds_the_chunk_up() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(27, &SIX).await;
    let gone = *at.iter().find(|n| **n != 2).unwrap();
    there.cluster.away(&[gone]);
    let kept = there.keep(27, 1).await;
    assert!(matches!(kept, Err(NotKept::This(_))), "{kept:?}");
    there.all_have(27, &at, &[1]).await;
    there.cluster.away(&[]);

    let mut batch = there.batch(27).await;
    tokio::time::sleep(GRACE).await;
    there.cluster.away(&[gone]);
    assert_eq!(there.drop_older(&mut batch).await, AGAIN);
    there.cluster.away(&[]);
    let index = u32::try_from(at.iter().position(|n| *n == gone).unwrap()).unwrap();
    assert_eq!(there.epochs(27, gone, index).await, [1, 2]);
    // Some have both now, and one has only the new one: the chunk comes round.
    let mut batch = there.batch(27).await;
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    there.all_have(27, &at, &[2]).await;
}

/// What a holder said is not true any more. It keeps the old one, and the chunk comes round.
#[tokio::test]
async fn a_holder_that_lost_the_new_part_keeps_the_old_one() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(28, &SIX).await;
    let mut batch = there.batch(28).await;
    tokio::time::sleep(GRACE).await;
    let local = &there.cluster.node(at[3]).local;
    let id = ChunkId([28; 32]);
    local.delete_fragment(&id, 3).await.unwrap();
    let old = sealed(28, 1);
    local.write_fragment(3, old, "default").await.unwrap();
    assert_eq!(there.drop_older(&mut batch).await, AGAIN);
    assert_eq!(there.epochs(28, at[3], 3).await, [1]);
}

/// What has nothing under an old key is done, whatever it lacks. That is for the repair.
#[tokio::test]
async fn what_has_nothing_old_is_done() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(29, &SIX).await;
    let mut batch = there.batch(29).await;
    let local = &there.cluster.node(at[1]).local;
    let id = ChunkId([29; 32]);
    local.delete_fragment(&id, 1).await.unwrap();
    // One old part is enough to go on.
    assert!(matches!(there.keep(29, 1).await, Ok(Kept::Beside(_))));
    assert_eq!(there.epochs(29, at[1], 1).await, [2]);
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    assert_eq!(there.keep(29, 1).await, Ok(Kept::Already));
    local.delete_fragment(&id, 1).await.unwrap();
    assert_eq!(there.keep(29, 1).await, Ok(Kept::Already));
    assert_eq!(there.epochs(29, at[1], 1).await, [0_u64; 0]);
}

/// A whole copy changes on its node, and waits for nothing. It is still counted as before.
#[tokio::test]
async fn whole_copies_are_replaced_at_once() {
    let there = there(Cluster::new(3), 2, &THREE);
    let at = there.stored(30, &THREE).await;
    let id = ChunkId([30; 32]);
    let count = there.cluster.node(3).local.refcount(&id).await.unwrap();
    assert_eq!(there.keep(30, 1).await, Ok(Kept::Replaced));
    for node in at {
        assert_eq!(there.epochs(30, node, WHOLE_COPY).await, [2]);
        let local = &there.cluster.node(node).local;
        assert_eq!(local.read_chunk(&id, None).await.unwrap(), sealed(30, 2));
    }
    let after = there.cluster.node(3).local.refcount(&id).await.unwrap();
    assert_eq!(after, count);
    assert_eq!(there.keep(30, 1).await, Ok(Kept::Already));
}

/// The cluster has grown between two writes of a chunk: some have the whole of it, and all have
/// fragments.
#[tokio::test]
async fn whole_copies_and_fragments_of_one_chunk() {
    let there = there(Cluster::new(6), 2, &SIX);
    let copies = there.stored(31, &THREE).await;
    let at = there.stored(31, &SIX).await;
    let mut batch = there.batch(31).await;
    for node in &copies {
        assert_eq!(there.epochs(31, *node, WHOLE_COPY).await, [2]);
    }
    there.all_have(31, &at, &[1, 2]).await;
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    there.all_have(31, &at, &[2]).await;
}

/// One of the whole copies is lost. Nothing waits for it, and what is new already is not sent again.
#[tokio::test]
async fn a_whole_copy_that_is_missing_holds_nothing_up() {
    let there = there(Cluster::new(6), 2, &SIX);
    let copies = there.stored(35, &THREE).await;
    let at = there.stored(35, &SIX).await;
    let lost = &there.cluster.node(copies[1]).local;
    lost.delete_chunk_force(&ChunkId([35; 32])).await.unwrap();
    let index = u32::try_from(at.iter().position(|n| *n == copies[1]).unwrap()).unwrap();
    lost.write_fragment(index, sealed(35, 1), "default")
        .await
        .unwrap();
    let mut batch = there.batch(35).await;
    assert_eq!(there.epochs(35, copies[1], WHOLE_COPY).await, [0_u64; 0]);
    assert_eq!(there.epochs(35, copies[0], WHOLE_COPY).await, [2]);
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.drop_older(&mut batch).await, DONE);
    assert_eq!(there.keep(35, 1).await, Ok(Kept::Already));
}

/// It is not even read.
#[tokio::test]
async fn what_nobody_can_open_is_not_read() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(36, &SIX).await;
    *there.keys.closed.lock().unwrap() = true;
    there.cluster.asked.lock().unwrap().clear();
    let kept = there.keep(36, 1).await;
    assert!(matches!(&kept, Err(NotKept::This(why)) if why.contains("cannot be had")));
    *there.keys.shredded.lock().unwrap() = true;
    assert_eq!(there.keep(36, 1).await, Ok(Kept::OfShredded));
    assert!(there.cluster.asked.lock().unwrap().is_empty());
    there.all_have(36, &at, &[1]).await;
}

/// A server without others has no rows to go by, and needs none.
#[tokio::test]
async fn a_server_alone_seals_its_chunks_again() {
    let there = there(Cluster::new(1), 1, &[1]);
    let local = &there.cluster.node(1).local;
    let old = sealed(32, 1);
    local.write_chunk(old, "default").await.unwrap();
    assert_eq!(there.keep(32, 1).await, Ok(Kept::Replaced));
    let read = local.read_chunk(&ChunkId([32; 32]), None).await;
    assert_eq!(read.unwrap(), sealed(32, 2));
    assert_eq!(there.keep(32, 1).await, Ok(Kept::Already));
    assert_eq!(there.keep(33, 1).await, Ok(Kept::NotStored));
}

/// What is not the chunk is sent to nobody.
#[tokio::test]
async fn what_is_sealed_as_another_chunk_goes_nowhere() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(34, &SIX).await;
    *there.keys.confused.lock().unwrap() = true;
    let kept = there.keep(34, 1).await;
    assert!(matches!(kept, Err(NotKept::This(_))), "{kept:?}");
    there.all_have(34, &at, &[1]).await;
}

/// It was deleted while its old fragments waited. That is no reason to come back.
#[tokio::test]
async fn a_chunk_that_was_deleted_does_not_come_round() {
    let there = there(Cluster::new(6), 2, &SIX);
    there.stored(35, &SIX).await;
    let mut batch = there.batch(35).await;
    tokio::time::sleep(GRACE).await;
    there.log.rows.lock().unwrap().clear();
    there.cluster.away(&[1]);
    assert_eq!(there.drop_older(&mut batch).await, DONE);
}

/// Each names one chunk, and a page has two of them.
struct Named(Vec<u8>);

#[async_trait::async_trait]
impl Objects for Named {
    async fn page(&self, after: Option<CompositionId>) -> Result<Page, String> {
        let from = after.map_or(0, |a| usize::try_from(a.0.as_u128()).unwrap());
        let of = |n: &u8| (tenant(), ChunkRef::new(ChunkId([*n; 32]), b"s".to_vec()));
        let to = (from + 2).min(self.0.len());
        let more = to < self.0.len();
        Ok(Page {
            named: self.0[from..to].iter().map(of).collect(),
            in_slabs: 1,
            last: more.then(|| CompositionId(uuid::Uuid::from_u128(to as u128))),
        })
    }
}

const SOON: Pace = Pace {
    chunks: 100,
    of_free: 20,
    rows_for: Duration::from_secs(600),
    decide: Duration::from_millis(500),
};

/// All objects are looked at, and the old parts of all go in the end.
#[tokio::test]
async fn a_round_leaves_nothing_under_the_old_key() {
    let there = there(Cluster::new(6), 2, &SIX);
    let mut at = Vec::new();
    for n in 40..45 {
        at.push(there.stored(n, &SIX).await);
    }
    // One object more than chunks, and one that is small.
    let objects = Named(vec![40, 41, 42, 40, 43, 90, 44]);
    let round = there
        .resealer
        .round(&objects, None, 1, SOON, &|| true)
        .await;
    let done = Round {
        done: 5,
        in_slabs: 4,
        at: Some(CompositionId(uuid::Uuid::from_u128(6))),
        ..Round::default()
    };
    assert_eq!(round, done);
    for (n, at) in (40..45).zip(&at) {
        there.all_have(n, at, &[2]).await;
    }
    let again = there
        .resealer
        .round(&objects, None, 1, SOON, &|| true)
        .await;
    assert_eq!(again, Round { done: 0, ..done });
}

/// Not more than some have more parts than they need at the same time.
#[tokio::test]
async fn a_round_stops_to_drop_the_old_parts() {
    let there = there(Cluster::new(6), 2, &SIX);
    for n in 50..54 {
        there.stored(n, &SIX).await;
    }
    let objects = Named((50..54).collect());
    let few = Pace { chunks: 2, ..SOON };
    let little = Pace {
        of_free: u64::MAX,
        ..SOON
    };
    for (up_to, pace) in [(1, few), (2, little)] {
        let epoch = up_to + 1;
        *there.keys.epoch.lock().unwrap() = Some(epoch);
        for node in SIX {
            there.cluster.seals.lock().unwrap().insert(node, epoch);
        }
        there.log.asked.lock().unwrap().clear();
        let round = there
            .resealer
            .round(&objects, None, up_to, pace, &|| true)
            .await;
        assert_eq!((round.done, round.left, round.ended), (4, 0, None));
        assert_eq!(there.log.asked.lock().unwrap().len(), 2, "one per page");
    }
}

/// When the keys are not everywhere, the round ends, and what it had begun it finishes.
#[tokio::test]
async fn a_round_ends_when_a_node_has_no_key() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(60, &SIX).await;
    let last = there.stored(61, &SIX).await;
    there.cluster.seals.lock().unwrap().insert(4, 1);
    let objects = Named(vec![60, 61]);
    let round = there
        .resealer
        .round(&objects, None, 1, SOON, &|| true)
        .await;
    assert_eq!((round.done, round.left, round.at), (0, 0, None));
    assert!(round.ended.unwrap().contains("node 4"));
    there.all_have(60, &at, &[1]).await;
    there.all_have(61, &last, &[1]).await;
}

/// The old parts of a request that was taken back stay, and it seals nothing any more.
#[tokio::test]
async fn a_round_that_nobody_wants_stops() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(62, &SIX).await;
    let last = there.stored(63, &SIX).await;
    let objects = Named(vec![62, 90, 63]);
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let once = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
    let round = there.resealer.round(&objects, None, 1, SOON, &once).await;
    assert_eq!((round.done, round.left), (0, 1));
    assert!(round.ended.is_some());
    there.all_have(62, &at, &[1, 2]).await;
    there.all_have(63, &last, &[1]).await;
}

/// Also when they could go by the time it is looked at again.
#[tokio::test]
async fn what_waits_stays_when_the_request_is_taken_back() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(65, &SIX).await;
    let asked = std::sync::atomic::AtomicUsize::new(0);
    // Before the chunk, before the first try to drop, and after it.
    let thrice = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < 3;
    let objects = Named(vec![65]);
    let round = there.resealer.round(&objects, None, 1, SOON, &thrice).await;
    assert_eq!((round.done, round.left), (0, 1));
    there.all_have(65, &at, &[1, 2]).await;
}

/// A round that ends early says where, and the next one goes on from there. Within a group each
/// chunk is sealed once.
#[tokio::test]
async fn the_next_round_goes_on_where_one_ended() {
    let there = there(Cluster::new(6), 2, &SIX);
    let first = there.stored(66, &SIX).await;
    let last = there.stored(67, &SIX).await;
    let objects = Named(vec![66, 66, 67]);
    let asked = std::sync::atomic::AtomicUsize::new(0);
    // For the first page, and not for the second.
    let once = || asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
    let round = there.resealer.round(&objects, None, 1, SOON, &once).await;
    assert_eq!((round.done, round.left), (0, 1), "{round:?}");
    let sent = there.keys.asked.load(std::sync::atomic::Ordering::SeqCst);
    assert_eq!(sent, 1, "both objects have the same chunk");
    let behind_it = round.at;
    assert!(behind_it.is_some());
    let round = there.resealer.round(&objects, behind_it, 1, SOON, &|| true);
    let round = round.await;
    assert_eq!((round.done, round.left, round.ended), (1, 0, None));
    there.all_have(66, &first, &[1, 2]).await;
    there.all_have(67, &last, &[2]).await;
}

/// If one node takes no parts, the others are not asked: each would have the chunk twice, and
/// nothing could go. That one is nearly full, so it says so first.
#[tokio::test]
async fn nobody_stores_what_one_holder_does_not_take() {
    let there = there(Cluster::new(6), 2, &SIX);
    let mut at = Vec::new();
    for n in 70..75 {
        at.push(there.stored(n, &SIX).await);
    }
    let much = Envelope {
        ciphertext: vec![7; 61 << 20],
        ..sealed(99, 1)
    };
    let full = &there.cluster.node(5).local;
    full.write_chunk(much, "default").await.unwrap();
    let objects = Named((70..75).collect());
    let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
    let round = round.await;
    assert_eq!((round.done, round.left, round.ended), (0, 5, None));
    assert!(round.why.unwrap().contains("node 5"));
    for (n, at) in (70..75).zip(&at) {
        there.all_have(n, at, &[1]).await;
    }
    full.delete_chunk_force(&ChunkId([99; 32])).await.unwrap();
    let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
    assert_eq!(round.await.done, 5);
}

/// The batch was lost before the drop, and now a holder is full: of what it has already. It needs no
/// more room, and only this gives it some.
#[tokio::test]
async fn a_full_holder_that_has_the_new_part_drops_the_old_one() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(76, &SIX).await;
    drop(there.batch(76).await);
    there.all_have(76, &at, &[1, 2]).await;
    let much = Envelope {
        ciphertext: vec![7; 61 << 20],
        ..sealed(99, 1)
    };
    let full = &there.cluster.node(5).local;
    full.write_chunk(much, "default").await.unwrap();
    let objects = Named(vec![76]);
    let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
    let round = round.await;
    assert_eq!((round.done, round.left, round.ended), (1, 0, None));
    there.all_have(76, &at, &[2]).await;
}

/// One that only finds out when it is asked costs the others no more than one group of chunks, in
/// however many rounds.
#[tokio::test]
async fn a_holder_that_fails_is_asked_before_the_others() {
    let mut there = there(Cluster::new(6), 2, &SIX);
    let mut at = Vec::new();
    for n in 80..92 {
        at.push(there.stored(n, &SIX).await);
    }
    there.cluster.refuses.lock().unwrap().insert(5);
    let objects = Named((80..92).collect());
    for rest in [Duration::from_secs(60), Duration::ZERO, Duration::ZERO] {
        there.resealer.rest = rest;
        let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
        let round = round.await;
        assert_eq!((round.done, round.left, round.ended), (0, 12, None));
        assert!(round.why.unwrap().contains("node 5"));
        let mut twice = 0;
        for (n, at) in (80..92).zip(&at) {
            for (index, node) in (0..).zip(at).filter(|(_, node)| **node != 5) {
                twice += usize::from(there.epochs(n, *node, index).await.len() == 2);
            }
        }
        // Those that were on their way when the first one failed.
        assert!((1..=4 * 5).contains(&twice), "{twice}");
    }
    there.cluster.refuses.lock().unwrap().clear();
    let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
    assert_eq!(round.await.done, 12);
}

/// One that fails now and then is still asked first, until it has said yes for a while.
#[tokio::test]
async fn a_holder_that_fails_now_and_then_has_nobody_store_twice() {
    let there = there(Cluster::new(6), 2, &SIX);
    let refuses = |refuses: bool| {
        let mut nodes = there.cluster.refuses.lock().unwrap();
        nodes.clear();
        nodes.extend(refuses.then_some(5));
    };
    let twice = |n: u8, at: Vec<u64>| {
        let there = &there;
        async move {
            let mut twice = 0;
            for (index, node) in (0..).zip(&at) {
                twice += usize::from(there.epochs(n, *node, index).await.len() == 2);
            }
            twice
        }
    };
    let mut grew = Vec::new();
    for n in 130..176 {
        let at = there.stored(n, &SIX).await;
        let fails = [130, 132, 134, 175].contains(&n);
        refuses(fails);
        assert_eq!(there.keep(n, 1).await.is_err(), fails);
        if fails {
            grew.push(twice(n, at).await);
        }
    }
    // The first time nobody knew, and at the end it was long ago.
    assert_eq!(grew, [5, 0, 0, 5]);
}

/// A few chunks that a node cannot take, now and then, do not keep it from the others. If it takes
/// none, it is left alone for a while.
#[tokio::test]
async fn a_yes_makes_good_for_the_failures_before_it() {
    let mut there = there(Cluster::new(6), 2, &SIX);
    for n in 110..120 {
        there.stored(n, &SIX).await;
    }
    let fails = |n: u8, fails: bool| {
        let mut refuses = there.cluster.refuses.lock().unwrap();
        refuses.clear();
        refuses.extend(fails.then_some(5));
        drop(refuses);
        there.keep(n, 1)
    };
    for n in [110, 111, 113, 114] {
        assert!(matches!(fails(n, true).await, Err(NotKept::This(_))));
        if n == 111 {
            assert!(matches!(fails(112, false).await, Ok(Kept::Beside(_))));
        }
    }
    assert!(matches!(fails(115, false).await, Ok(Kept::Beside(_))));
    for n in 116..119 {
        assert!(matches!(fails(n, true).await, Err(NotKept::This(_))));
    }
    assert!(matches!(fails(119, false).await, Err(NotKept::This(_))));
    there.resealer.rest = Duration::ZERO;
    assert!(matches!(there.keep(119, 1).await, Ok(Kept::Beside(_))));
}

/// Its row came after the round had read the rows. An old one is of an upload that is over since.
/// Most are new: they were written meanwhile, and are not left for another pass, or none would ever
/// be the last while clients write.
#[tokio::test]
async fn a_chunk_whose_row_is_newer_than_the_round() {
    let there = there(Cluster::new(6), 2, &SIX);
    let rows = there.resealer.rows().await.unwrap();
    let old = there.stored(77, &SIX).await;
    let id = ChunkId([79; 32]);
    let new = place(&id, &SIX);
    let store = there.cluster.store(1, &SIX, &no_rows(&SIX));
    store.write_chunk(sealed(79, 2), "default").await.unwrap();
    there.log.rows.lock().unwrap().push((id, new));
    let keep = |n: u8| {
        let named = ChunkRef::new(ChunkId([n; 32]), b"s".to_vec());
        let rows = &rows;
        let resealer = &there.resealer;
        async move { resealer.keep(rows, tenant(), &named, 1).await }
    };
    assert_eq!(keep(79).await, Ok(Kept::Already));
    assert_eq!(keep(78).await, Ok(Kept::NotStored));
    // Written and deleted meanwhile.
    there.stored(74, &SIX).await;
    there.log.dropped.lock().unwrap().push(ChunkId([74; 32]));
    assert_eq!(keep(74).await, Ok(Kept::NotStored));
    assert!(matches!(keep(77).await, Ok(Kept::Beside(_))));
    there.all_have(77, &old, &[1, 2]).await;
}

/// A shard that cannot decide holds nothing up for good.
#[tokio::test]
async fn a_round_does_not_wait_for_ever() {
    let there = there(Cluster::new(6), 2, &SIX);
    let at = there.stored(64, &SIX).await;
    *there.log.undecided.lock().unwrap() = usize::MAX;
    let objects = Named(vec![64]);
    let round = there.resealer.round(&objects, None, 1, SOON, &|| true);
    let limit = Duration::from_secs(20);
    let round = tokio::time::timeout(limit, round).await.expect("an end");
    assert_eq!((round.done, round.left), (0, 1));
    assert!(round.ended.unwrap().contains("a shard"));
    there.all_have(64, &at, &[1, 2]).await;
}
