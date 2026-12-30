use super::*;

use std::sync::atomic::Ordering::SeqCst;

use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy};
use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{ReclaimFence, SyncBridge};
use kiseki_common::ids::{NodeId, OrgId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_common::SlabId;
use kiseki_composition::persistent::HydrationBatch;
use kiseki_crypto::envelope::Envelope;

use crate::cluster_control::commands::{ControlCommand, NamespaceFidelity, ShardRecord};
use crate::small_reclaim::tests::{row, Log, SHARD};

const GRACE: Duration = Duration::from_millis(100);

const SLAB: SlabId = SlabId(uuid::Uuid::from_u128(77));

struct There {
    log: Arc<Log>,
    rows: Arc<CompositionStore>,
    chunks: Arc<dyn AsyncChunkOps>,
    fence: Arc<ReclaimFence>,
    sweep: OrphanSweep,
}

fn id(n: u8) -> ChunkId {
    ChunkId([n; 32])
}

impl There {
    /// Chunk 1 is an orphan at once, chunk 2 has a row.
    async fn new() -> Self {
        let store = ChunkStore::new();
        store.add_pool(AffinityPool {
            name: "p".to_owned(),
            device_class: DeviceClass::NvmeSsd,
            durability: DurabilityStrategy::Replication { copies: 1 },
            capacity_bytes: 1 << 30,
            ..Default::default()
        });
        let dying = Arc::new(DyingChunks::new(GRACE));
        let fence = Arc::new(ReclaimFence::open_without_holds());
        let chunks = SyncBridge::new(store)
            .with_dying(Arc::clone(&dying))
            .with_reclaim_fence(Arc::clone(&fence));
        let chunks: Arc<dyn AsyncChunkOps> = Arc::new(chunks);
        let log = Arc::new(Log::new());
        let rows = Arc::new(CompositionStore::new());
        let sweep = OrphanSweep {
            log: Arc::clone(&log) as Arc<dyn LogOps>,
            rows: Arc::clone(&rows),
            local: Arc::clone(&chunks),
            dying,
            shards: Arc::new(|| vec![SHARD]),
            control: None,
            ttl: Duration::ZERO,
            pins_end: Duration::ZERO,
            freed: prometheus::IntCounter::new("freed", "freed").unwrap(),
        };
        let there = Self {
            log,
            rows,
            chunks,
            fence,
            sweep,
        };
        there.applied(4);
        there.stored(id(1)).await;
        there.stored(id(2)).await;
        there.has_chunk_row(2, true);
        there
    }

    async fn stored(&self, chunk_id: ChunkId) {
        let sealed = Self::sealed(chunk_id);
        self.chunks.write_chunk(sealed, "p").await.unwrap();
    }

    /// As a holder of an EC chunk has it that did not write it.
    async fn stored_a_fragment(&self, chunk_id: ChunkId) {
        let sealed = Self::sealed(chunk_id);
        self.chunks.write_fragment(3, sealed, "p").await.unwrap();
    }

    fn sealed(chunk_id: ChunkId) -> Envelope {
        Envelope {
            ciphertext: vec![1; 64],
            auth_tag: [0xAA; 16],
            nonce: [0xBB; 12],
            system_epoch: KeyEpoch(1),
            tenant_epoch: None,
            tenant_wrapped_material: None,
            chunk_id,
        }
    }

    fn has_chunk_row(&self, n: u8, live: bool) {
        self.log.chunks.lock().unwrap().push((id(n), live));
    }

    fn applied(&self, at: u64) {
        let batch = HydrationBatch::advance(SHARD, SequenceNumber(at));
        let apply = |s: &dyn kiseki_composition::persistent::CompositionStorage| {
            s.apply_hydration_batch(batch)
        };
        self.rows.with_storage_locked(apply).unwrap();
    }

    async fn has(&self, chunk_id: ChunkId) -> bool {
        self.chunks.list_chunk_ids().await.contains(&chunk_id)
    }

    /// Until the first look is over. Then `meanwhile`, and what the round came to.
    async fn round_and(
        &self,
        meanwhile: impl std::future::Future<Output = ()>,
    ) -> Result<u64, String> {
        let after = async {
            while !self.sweep.dying.contains(&id(1)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            meanwhile.await;
        };
        tokio::join!(self.sweep.round(), after).0
    }
}

#[tokio::test]
async fn what_no_row_names_leaves_and_what_a_row_names_stays() {
    let there = There::new().await;
    // The object that it had is deleted. Then a write of the same content died.
    there.stored(id(3)).await;
    there.has_chunk_row(3, false);
    // Of EC chunks this node has a fragment only.
    there.stored_a_fragment(id(4)).await;
    there.stored_a_fragment(id(5)).await;
    there.has_chunk_row(5, true);
    assert_eq!(there.sweep.round().await, Ok(3));
    let mut has = Vec::new();
    for n in 1..=5 {
        has.push(there.has(id(n)).await);
    }
    assert_eq!(has, [false, true, false, false, true]);
    assert_eq!(there.sweep.freed.get(), 3);
}

/// A part of an upload that is stored between the finding and the mark has a day from then on, not
/// the grace period.
#[tokio::test]
async fn one_that_was_asked_for_before_it_was_marked_stays() {
    let mut there = There::new().await;
    there.sweep.ttl = Duration::from_millis(400);
    there.sweep.dying.set_unnamed(&[id(1)].into());
    tokio::time::sleep(there.sweep.ttl).await;
    let mut old = there.sweep.dying.unnamed_for(there.sweep.ttl);
    assert_eq!(old, [id(1)]);
    let first_look = FirstLook {
        moment: Moment::now(there.log.as_ref()),
        rows_at: HashMap::new(),
    };
    there.chunks.keep(&id(1), &[1]).await;
    there.sweep.dying.mark(id(1));
    tokio::time::sleep(GRACE).await;
    assert_eq!(
        there.sweep.free(&mut old, &first_look).await,
        Ok(Step::Freed(0))
    );
    assert!(there.has(id(1)).await);
    tokio::time::sleep(there.sweep.ttl).await;
    assert_eq!(
        there.sweep.free(&mut old, &first_look).await,
        Ok(Step::Freed(1))
    );
}

/// The last look can take longer than the grace period.
#[tokio::test]
async fn one_that_was_asked_for_during_the_last_look_stays() {
    let there = There::new().await;
    let dying = Arc::clone(&there.sweep.dying);
    let look = move || {
        dying.renew(&id(1));
        std::thread::sleep(GRACE * 2);
    };
    *there.log.then.lock().unwrap() = Some(Box::new(look));
    assert_eq!(there.sweep.round().await, Ok(0));
    assert!(there.has(id(1)).await);
}

/// The sweep of deleted chunks has marked it, and waits for its grace: that does not begin anew.
#[tokio::test]
async fn one_that_the_other_sweep_has_in_hand_is_left_to_it() {
    let there = There::new().await;
    there.sweep.dying.mark(id(1));
    tokio::time::sleep(GRACE).await;
    assert_eq!(there.sweep.round().await, Ok(0));
    assert!(there.sweep.dying.is_due(&id(1), Instant::now()));
}

/// One that cannot be freed does not keep the others.
#[tokio::test]
async fn a_chunk_under_a_hold_of_its_own_stays_alone() {
    let there = There::new().await;
    for n in 3..=8 {
        there.stored(id(n)).await;
    }
    there.chunks.set_retention_hold(&id(5), "h").await.unwrap();
    assert_eq!(there.sweep.round().await, Ok(6));
    assert!(there.has(id(5)).await);
}

/// F-D7: a day, counted from when it was first found so, or last asked for.
#[tokio::test]
async fn one_that_is_young_or_was_asked_for_stays() {
    let mut there = There::new().await;
    there.sweep.ttl = Duration::from_millis(300);
    assert_eq!(there.sweep.round().await, Ok(0));
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        there.chunks.keep(&id(1), &[1]).await;
        assert_eq!(there.sweep.round().await, Ok(0));
    }
    assert!(there.has(id(1)).await, "an upload that goes on has it");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(there.sweep.round().await, Ok(1));
}

/// Its time as an orphan begins anew if it had a name in between.
#[tokio::test]
async fn one_that_had_a_name_is_young_again() {
    let mut there = There::new().await;
    there.sweep.ttl = Duration::from_millis(300);
    assert_eq!(there.sweep.round().await, Ok(0));
    there.has_chunk_row(1, true);
    assert_eq!(there.sweep.round().await, Ok(0));
    tokio::time::sleep(Duration::from_millis(310)).await;
    there.log.chunks.lock().unwrap().pop();
    assert_eq!(there.sweep.round().await, Ok(0));
    assert!(there.has(id(1)).await);
}

/// The write relied on the chunk, and its row came during the grace period.
#[tokio::test]
async fn one_that_got_a_name_or_was_asked_for_during_the_grace_stays() {
    let there = There::new().await;
    let named = async { there.has_chunk_row(1, true) };
    assert_eq!(there.round_and(named).await, Ok(0));
    assert!(there.has(id(1)).await);

    let there = There::new().await;
    let asked = async {
        tokio::time::sleep(GRACE / 2).await;
        there.chunks.keep(&id(1), &[1]).await;
    };
    assert_eq!(there.round_and(asked).await, Ok(0));
    assert!(there.has(id(1)).await);
}

/// ADR-048: a slab has no chunk row. The rows of the objects in it name it.
#[tokio::test]
async fn a_slab_stays_as_long_as_an_object_is_in_it() {
    let there = There::new().await;
    let slab = slab_id_as_chunk_id(SLAB);
    there.stored_a_fragment(slab).await;
    let mut object = row(9);
    object.chunk_locations = vec![ChunkRefLocation::Cold {
        pool_name: "p".into(),
        slab_id: SLAB,
        offset_in_slab: 0,
        length: 1,
    }];
    let it = object.id;
    there.rows.with_storage_locked(|s| s.put(object)).unwrap();
    assert_eq!(there.sweep.round().await, Ok(1), "chunk 1");
    assert!(there.has(slab).await);
    there.rows.with_storage_locked(|s| s.remove(it)).unwrap();
    assert_eq!(there.sweep.round().await, Ok(1));
    assert!(!there.has(slab).await);
}

/// The slab was written, and the rows that name it came during the grace period.
#[tokio::test]
async fn a_slab_that_gets_its_first_row_during_the_grace_stays() {
    let there = There::new().await;
    let slab = slab_id_as_chunk_id(SLAB);
    there.stored_a_fragment(slab).await;
    let mut object = row(9);
    object.chunk_locations = vec![ChunkRefLocation::Cold {
        pool_name: "p".into(),
        slab_id: SLAB,
        offset_in_slab: 0,
        length: 1,
    }];
    let named = async { there.rows.with_storage_locked(|s| s.put(object)).unwrap() };
    assert_eq!(there.round_and(named).await, Ok(1), "chunk 1");
    assert!(there.has(slab).await);
}

/// A pin ends. The search waits for that with its marks: who makes one pin after the other would
/// stop it for ever otherwise.
#[tokio::test]
async fn a_search_waits_for_an_older_pin_to_end() {
    let mut there = There::new().await;
    there.sweep.pins_end = Duration::from_secs(20);
    *there.log.pin.lock().unwrap() = Some(3);
    let ends = async {
        tokio::time::sleep(GRACE * 5).await;
        assert!(there.has(id(1)).await);
        // A new one, from after the search began.
        *there.log.pin.lock().unwrap() = Some(4);
    };
    assert_eq!(there.round_and(ends).await, Ok(1));
}

/// A node that was away for days brings a write that nobody acknowledged. The search waits until the
/// shard has decided on all of those, and sees the row of the one that got in.
#[tokio::test]
async fn an_older_write_that_can_still_come_keeps_its_chunk() {
    let mut there = There::new().await;
    there.stored(id(3)).await;
    there.log.undecided.store(true, SeqCst);
    let why = there.sweep.round().await.unwrap_err();
    assert!(why.contains("still take a write"), "{why}");
    assert!(!there.sweep.dying.contains(&id(1)));

    there.sweep.pins_end = Duration::from_secs(20);
    let comes = async {
        let before = there.log.asked.load(SeqCst);
        while there.log.asked.load(SeqCst) < before + 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        there.has_chunk_row(1, true);
        there.log.undecided.store(false, SeqCst);
    };
    assert_eq!(there.round_and(comes).await, Ok(1), "chunk 3");
    assert!(there.has(id(1)).await);
}

/// A TTL that is longer here than at the holders must not make this node ask too seldom.
#[test]
fn parts_are_asked_for_four_times_in_the_ttl() {
    let hours = |n: u64| Duration::from_secs(n * 3600);
    let every = [8, 24, 7 * 24].map(|ttl| ask_every(hours(ttl)));
    assert_eq!(every, [hours(2), hours(6), hours(6)]);
}

/// I-V4: a pin from before the first look can ask for what was deleted since.
#[tokio::test]
async fn an_older_pin_a_hold_and_a_silent_leader_keep_all() {
    let there = There::new().await;
    *there.log.pin.lock().unwrap() = Some(3);
    assert!(there.sweep.round().await.unwrap_err().contains("pin"));
    *there.log.pin.lock().unwrap() = Some(4);
    there.log.has_leader.store(false, SeqCst);
    assert!(there.sweep.round().await.is_err());
    there.log.has_leader.store(true, SeqCst);
    // The rows of the objects are behind the log.
    there.log.tip.store(5, SeqCst);
    assert!(there.sweep.round().await.unwrap_err().contains("behind"));
    there.applied(5);
    *there.log.pin.lock().unwrap() = None;
    there.log.was_split.store(true, SeqCst);
    assert!(
        there.sweep.round().await.is_err(),
        "the other part is not here"
    );
    there.log.was_split.store(false, SeqCst);

    there.fence.set_held(1);
    assert_eq!(there.sweep.round().await, Ok(0));
    there.fence.set_held(0);
    let held = async { there.fence.set_held(1) };
    assert!(there.round_and(held).await.unwrap_err().contains("hold"));
    assert!(there.has(id(1)).await);
    assert!(
        !there.sweep.dying.contains(&id(1)),
        "nothing is left marked"
    );
    there.fence.set_held(0);
    assert_eq!(there.sweep.round().await, Ok(1));
}

/// D28g: a chunk of a shard that is not here would look like an orphan.
#[tokio::test]
async fn nothing_is_freed_while_a_shard_is_not_here() {
    let mut there = There::new().await;
    let control = ControlStateMachine::new();
    let elsewhere = ShardRecord {
        shard_id: ShardId(uuid::Uuid::from_u128(8)),
        range_start: [0; 32],
        range_end: [0xff; 32],
        leader_node: NodeId(1),
        members: vec![NodeId(1)],
    };
    let created = ControlCommand::CreateNamespace {
        namespace_id: uuid::Uuid::from_u128(9).to_string(),
        tenant_id: OrgId(uuid::Uuid::from_u128(5)),
        shards: vec![elsewhere],
        fidelity: NamespaceFidelity::default(),
    };
    control.apply_for_tests(&created).await;
    there.sweep.control = Some(Arc::new(control));
    assert!(there.sweep.round().await.unwrap_err().contains("not here"));
    there.sweep.shards = Arc::new(Vec::new);
    there.sweep.control = None;
    assert!(there.sweep.round().await.unwrap_err().contains("no shard"));
    assert!(there.has(id(1)).await);
}
