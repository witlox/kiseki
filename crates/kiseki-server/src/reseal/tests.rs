use super::*;

use std::sync::atomic::Ordering::SeqCst;
use std::sync::Mutex;

use kiseki_chunk::{AsyncChunkOps, PersistentChunkStore};
use kiseki_chunk_cluster::ec::EcStrategy;
use kiseki_chunk_cluster::{
    ClusterCfg, ClusteredChunkStore, FabricAvailabilityOracle, FabricRepairer, ScrubScheduler,
    UnderReplicationPolicy,
};
use kiseki_common::ids::{ChunkId, SequenceNumber};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_common::SlabId;
use kiseki_composition::persistent::HydrationBatch;

use crate::small_reclaim::tests::{row, Log, SHARD};

pub(super) const OTHER: ShardId = ShardId(uuid::Uuid::from_u128(9));

/// Knows the key of epoch 2.
#[derive(Default)]
pub(super) struct Fake {
    /// It has no key any more once it has sealed so many chunks.
    pub(super) until: Mutex<Option<usize>>,
    /// How often it was asked for its key.
    pub(super) looks: Mutex<u64>,
    /// The tenant's key cannot be had.
    pub(super) closed: Mutex<bool>,
    /// The tenant was crypto-shredded.
    pub(super) shredded: Mutex<bool>,
    /// This one was.
    pub(super) shredded_one: Mutex<Option<OrgId>>,
    /// Who asks for the nodes waits.
    pub(super) silent: Mutex<bool>,
    /// To seal takes until this is not set any more, and so many were begun.
    pub(super) slow: Mutex<bool>,
    pub(super) begun: Mutex<u64>,
}

#[async_trait]
impl Sealing for Fake {
    fn seals_under(&self) -> Option<u64> {
        *self.looks.lock().unwrap() += 1;
        (*self.until.lock().unwrap() != Some(0)).then_some(2)
    }
    async fn nodes(&self) -> Result<Vec<u64>, String> {
        while *self.silent.lock().unwrap() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(vec![1])
    }
    async fn can_open(&self, of: OrgId, _: &ChunkRef) -> Result<(), CannotSeal> {
        if *self.shredded.lock().unwrap() || *self.shredded_one.lock().unwrap() == Some(of) {
            return Err(CannotSeal::Shredded);
        }
        let is_closed = *self.closed.lock().unwrap();
        (!is_closed)
            .then_some(())
            .ok_or_else(|| CannotSeal::Now("no key".into()))
    }
    async fn is_shredded(&self, of: OrgId) -> bool {
        *self.shredded.lock().unwrap() || *self.shredded_one.lock().unwrap() == Some(of)
    }

    async fn seal_again(
        &self,
        of: OrgId,
        named: &ChunkRef,
        old: &Envelope,
        epoch: u64,
    ) -> Result<Envelope, CannotSeal> {
        self.can_open(of, named).await?;
        *self.begun.lock().unwrap() += 1;
        while *self.slow.lock().unwrap() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if let Some(until) = self.until.lock().unwrap().as_mut() {
            *until -= 1;
        }
        Ok(sealed(old.chunk_id, epoch))
    }
}

pub(super) fn sealed(chunk_id: ChunkId, epoch: u64) -> Envelope {
    Envelope {
        chunk_id,
        ciphertext: vec![u8::try_from(epoch).unwrap(); 64],
        auth_tag: [u8::try_from(epoch).unwrap(); 16],
        nonce: [0; 12],
        system_epoch: KeyEpoch(epoch),
        tenant_epoch: None,
        tenant_wrapped_material: None,
    }
}

pub(super) fn applied(rows: &CompositionStore, shard: ShardId, ids: std::ops::Range<u8>) {
    let batch = HydrationBatch {
        puts: ids.map(row).collect(),
        ..HydrationBatch::advance(shard, SequenceNumber(4))
    };
    let applied = rows.with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
}

/// The objects of the shards that this node leads, page after page, and none twice.
#[tokio::test]
async fn the_objects_of_the_led_shards_are_named_once() {
    let rows = Arc::new(CompositionStore::new());
    applied(&rows, SHARD, 1..4);
    applied(&rows, OTHER, 10..12);
    let mut in_slab = row(4);
    in_slab.chunks.extend(row(5).chunks);
    in_slab.chunk_locations = vec![
        ChunkRefLocation::Cold {
            pool_name: "p".into(),
            slab_id: SlabId(uuid::Uuid::from_u128(7)),
            offset_in_slab: 0,
            length: 1,
        },
        ChunkRefLocation::Hot {
            pool_name: "p".into(),
        },
    ];
    let batch = HydrationBatch {
        puts: vec![in_slab],
        ..HydrationBatch::advance(SHARD, SequenceNumber(5))
    };
    let applied = rows.with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
    let led = |shards: &[ShardId]| Led {
        rows: Arc::clone(&rows),
        shards: shards.iter().copied().collect(),
    };
    let named =
        |page: &Page| -> Vec<u8> { page.named.iter().map(|(_, c)| c.chunk_id.0[0]).collect() };

    let page = led(&[SHARD]).page(None).await.unwrap();
    assert_eq!((named(&page), page.in_slabs), (vec![1, 2, 3, 5], 1));
    assert_eq!(page.last, None);
    assert_eq!(page.named[0].0, row(1).tenant_id);
    let page = led(&[SHARD]).page(Some(row(2).id)).await.unwrap();
    assert_eq!(named(&page), [3, 5]);
    let page = led(&[OTHER]).page(None).await.unwrap();
    assert_eq!(named(&page), [10, 11]);
}

/// More objects than fit on a page.
#[tokio::test]
async fn there_are_as_many_pages_as_it_takes() {
    let rows = Arc::new(CompositionStore::new());
    let many = PAGE + 1;
    let of = |n: usize| {
        let mut row = row(1);
        row.id = CompositionId(uuid::Uuid::from_u128(n as u128));
        row
    };
    let batch = HydrationBatch {
        puts: (0..many).map(of).collect(),
        ..HydrationBatch::advance(SHARD, SequenceNumber(4))
    };
    let applied = rows.with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
    let led = Led {
        rows,
        shards: HashSet::from([SHARD]),
    };
    let first = led.page(None).await.unwrap();
    assert_eq!(first.named.len(), PAGE);
    let second = led.page(first.last).await.unwrap();
    assert_eq!((second.named.len(), second.last), (1, None));
}

pub(super) struct There {
    _dir: tempfile::TempDir,
    pub(super) keys: Arc<Fake>,
    pub(super) log: Arc<Log>,
    pub(super) rows: Arc<CompositionStore>,
    pub(super) chunks: Arc<dyn AsyncChunkOps>,
    leads: Arc<Mutex<Vec<ShardId>>>,
    pub(super) retiring: watch::Sender<Option<Retiring>>,
    left: prometheus::IntGauge,
}

async fn there(leads: &[ShardId]) -> There {
    let (there, walk) = walk(leads).await;
    walk.spawn();
    there
}

/// A server alone, with chunk 1 and an object that names it, and chunk 10 of another shard.
pub(super) async fn walk(leads: &[ShardId]) -> (There, Walk) {
    let dir = tempfile::tempdir().unwrap();
    let (device, meta) = (dir.path().join("device"), dir.path().join("meta"));
    let store = PersistentChunkStore::init(&device, &meta, 64 << 20).unwrap();
    let chunks = kiseki_chunk::arc_async(store);
    let rows = Arc::new(CompositionStore::new());
    for (shard, n) in [(SHARD, 1), (OTHER, 10)] {
        applied(&rows, shard, n..n + 1);
        let old = sealed(ChunkId([n; 32]), 1);
        chunks.write_chunk(old, "default").await.unwrap();
    }
    let log = Arc::new(Log::new());
    log.others.lock().unwrap().insert(OTHER, 4);
    let keys = Arc::new(Fake::default());
    let scrub = ScrubScheduler::new(
        Arc::clone(&log) as _,
        Arc::clone(&chunks),
        Arc::new(FabricAvailabilityOracle::new(&[])),
        Arc::new(FabricRepairer::new(&[])),
        Arc::new(|| vec![SHARD]),
        UnderReplicationPolicy {
            target_copies: 1,
            min_acks: 1,
        },
    );
    let cfg = ClusterCfg::new(row(1).tenant_id, "default")
        .with_ec_strategy(EcStrategy::Replication { copies: 1 });
    let store = ClusteredChunkStore::new(Arc::clone(&chunks), Vec::new(), cfg);
    let resealer = Resealer::new(
        Arc::new(store),
        Arc::new(scrub),
        Arc::clone(&keys) as _,
        Duration::ZERO,
    );
    let (retiring_tx, retiring) = watch::channel(None);
    let leads = Arc::new(Mutex::new(leads.to_vec()));
    let led = Arc::clone(&leads);
    let left = prometheus::IntGauge::new("left", "left").unwrap();
    let walk = Walk {
        resealer: Arc::new(resealer),
        log: Arc::clone(&log) as _,
        rows: Arc::clone(&rows),
        leads: Arc::new(move || led.lock().unwrap().clone()),
        retiring,
        between: Duration::from_millis(20),
        sealed_again: prometheus::IntCounter::new("sealed", "sealed").unwrap(),
        left: left.clone(),
    };
    let there = There {
        _dir: dir,
        keys,
        log,
        rows,
        chunks,
        leads,
        retiring: retiring_tx,
        left,
    };
    (there, walk)
}

impl There {
    async fn epoch(&self, n: u8) -> u64 {
        let chunk = self.chunks.read_chunk(&ChunkId([n; 32]), None).await;
        chunk.unwrap().system_epoch.0
    }

    async fn says(&self, left: i64) {
        let begin = std::time::Instant::now();
        while self.left.get() != left {
            assert!(begin.elapsed() < Duration::from_secs(20), "{left}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn gets_epoch_2(&self, n: u8) {
        let begin = std::time::Instant::now();
        while self.epoch(n).await != 2 {
            assert!(begin.elapsed() < Duration::from_secs(20), "chunk {n}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

pub(super) fn retiring(up_to: u64) -> Retiring {
    Retiring {
        id: uuid::Uuid::new_v4(),
        up_to: KeyEpoch(up_to),
    }
}

/// Nothing happens before it is asked for, and only the leader of a shard does it. Whoever leads it
/// later need not wait for an hour.
#[tokio::test]
async fn the_leader_seals_again_what_is_asked_for() {
    let there = there(&[SHARD]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(there.epoch(1).await, 1);
    there.retiring.send(Some(retiring(1))).unwrap();
    there.gets_epoch_2(1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(there.epoch(10).await, 1);
    there.leads.lock().unwrap().push(OTHER);
    there.gets_epoch_2(10).await;
    there.says(0).await;
}

/// A node whose rows lack what is in its log does not know all objects.
#[tokio::test]
async fn rows_that_are_behind_say_nothing() {
    let there = there(&[SHARD]).await;
    // [`applied`] is up to 4.
    there.log.tip.store(5, SeqCst);
    there.retiring.send(Some(retiring(1))).unwrap();
    there.says(1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((there.left.get(), there.epoch(1).await), (1, 1));
    let batch = HydrationBatch::advance(SHARD, SequenceNumber(5));
    let applied = there
        .rows
        .with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
    there.gets_epoch_2(1).await;
    there.says(0).await;
    // Whoever leads nothing any more has nothing to say.
    there.log.tip.store(6, SeqCst);
    there.retiring.send(Some(retiring(1))).unwrap();
    there.says(1).await;
    there.leads.lock().unwrap().clear();
    there.says(0).await;
}

/// A shard whose rows are behind does not hold up the others.
#[tokio::test]
async fn what_can_be_sealed_again_is() {
    let there = there(&[SHARD, OTHER]).await;
    there.log.tip.store(5, SeqCst);
    there.retiring.send(Some(retiring(1))).unwrap();
    there.gets_epoch_2(10).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((there.left.get(), there.epoch(1).await), (1, 1));
    there.log.tip.store(4, SeqCst);
    there.gets_epoch_2(1).await;
    there.says(0).await;
}

/// This node's own log can lack what was acknowledged, so its tip alone says nothing.
#[tokio::test]
async fn a_log_that_may_lack_something_has_not_caught_up() {
    let (there, walk) = walk(&[SHARD]).await;
    assert_eq!(walk.caught_up(SHARD).await, Ok(()));
    there.log.has_leader.store(false, SeqCst);
    assert!(walk.caught_up(SHARD).await.is_err());
}

/// Objects of the shard that name a chunk each, by number.
fn puts(there: &There, rows: Vec<(usize, u8)>) {
    let of = |(n, chunk): (usize, u8)| {
        let mut row = row(chunk);
        row.id = CompositionId(uuid::Uuid::from_u128(n as u128));
        row
    };
    let batch = HydrationBatch {
        puts: rows.into_iter().map(of).collect(),
        ..HydrationBatch::advance(SHARD, SequenceNumber(4))
    };
    let applied = there
        .rows
        .with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
}

/// A pass asks all holders of all chunks, so it is not made again and again for nothing.
#[tokio::test]
async fn passes_in_vain_get_rarer() {
    let (there, walk) = walk(&[SHARD]).await;
    puts(&there, vec![(5, 10), (6, 1)]);
    let request = retiring(1);
    there.retiring.send(Some(request)).unwrap();
    *there.keys.closed.lock().unwrap() = true;
    let mut pass = None;
    let mut waits = Vec::new();
    for _ in 0..20 {
        assert!(!walk.go_on(&mut pass, request).await);
        waits.push(walk.wait(pass.as_ref(), false));
    }
    let first = Duration::from_millis(40);
    assert_eq!(waits[..3], [first, first * 2, first * 4]);
    assert!(waits.iter().all(|wait| *wait <= IDLE) && waits[19] > first * 1000);
    assert_eq!(there.left.get(), 2);

    // It can go on again, but not to the end. It is not left alone for an hour then.
    *there.keys.closed.lock().unwrap() = false;
    let rest = (0..PAGE).map(|n| (1000 + n, 1)).chain([(9000, 2)]);
    puts(&there, rest.collect());
    let other = sealed(ChunkId([2; 32]), 1);
    there.chunks.write_chunk(other, "default").await.unwrap();
    *there.keys.until.lock().unwrap() = Some(2);
    assert!(!walk.go_on(&mut pass, request).await);
    assert!(pass.as_ref().unwrap().at.is_some());
    assert_eq!(walk.wait(pass.as_ref(), false), walk.between);

    // A last pass is none in vain.
    *there.keys.until.lock().unwrap() = None;
    assert!(!walk.go_on(&mut pass, request).await);
    for _ in 0..3 {
        assert!(walk.go_on(&mut pass, request).await);
    }
    assert_eq!(walk.wait(pass.as_ref(), true), IDLE);
    assert_eq!(walk.wait(pass.as_ref(), false), walk.between);
}

/// Nor is a shard that is left out for long a reason to ask all others again and again.
#[tokio::test]
async fn passes_without_a_shard_get_rarer_too() {
    let (there, walk) = walk(&[SHARD]).await;
    let request = retiring(1);
    there.retiring.send(Some(request)).unwrap();
    there.log.has_leader.store(false, SeqCst);
    let mut pass = None;
    for times in [2, 4, 8] {
        assert!(!walk.go_on(&mut pass, request).await);
        assert_eq!(walk.wait(pass.as_ref(), false), walk.between * times);
    }
    there.leads.lock().unwrap().push(OTHER);
    there.log.has_leader.store(true, SeqCst);
    assert!(!walk.go_on(&mut pass, request).await);
    assert_eq!(walk.wait(pass.as_ref(), false), walk.between);
}

/// What a shard brought along may lie before the place where the pass is.
#[tokio::test]
async fn a_pass_that_a_shard_joined_is_not_the_last() {
    for grown in [false, true] {
        let (there, walk) = walk(&[SHARD]).await;
        for (n, epoch) in [(2, 2), (3, 1)] {
            let chunk = sealed(ChunkId([n; 32]), epoch);
            there.chunks.write_chunk(chunk, "default").await.unwrap();
        }
        // All of the first page is done already, and the second one cannot be done now.
        puts(
            &there,
            (0..PAGE)
                .map(|n| (1000 + n, 2))
                .chain([(1, 2), (9000, 3)])
                .collect(),
        );
        let request = retiring(1);
        there.retiring.send(Some(request)).unwrap();
        *there.keys.until.lock().unwrap() = Some(0);
        let mut pass = None;
        assert!(!walk.go_on(&mut pass, request).await);
        let now = pass.as_ref().unwrap();
        assert!(now.at.is_some() && now.done + now.left == 0);

        // Meanwhile somebody else has done it.
        *there.keys.until.lock().unwrap() = None;
        puts(&there, vec![(9000, 2)]);
        if grown {
            there.log.first_key.store(7, SeqCst);
        }
        pass.as_mut().unwrap().in_vain = 5;
        assert_eq!(walk.go_on(&mut pass, request).await, !grown);
        assert_eq!(there.left.get(), i64::from(grown));
        // There is something new to look at, or nothing at all.
        assert_eq!(walk.wait(pass.as_ref(), false), walk.between);
    }
}

/// A round that has to end does not begin again with the first object, whatever becomes of the
/// shards. What a shard brings along that is new here is looked at after the others.
#[tokio::test]
async fn a_pass_goes_on_where_a_round_ended() {
    for grown in [false, true] {
        let (there, walk) = walk(&[SHARD]).await;
        let puts = |rows| puts(&there, rows);
        for n in [2, 3] {
            let old = sealed(ChunkId([n; 32]), 1);
            there.chunks.write_chunk(old, "default").await.unwrap();
        }
        // Chunk 1 is on the first page only, and chunk 2 on the second one only.
        puts(
            (0..PAGE)
                .map(|n| (1000 + n, 1))
                .chain([(9000, 2)])
                .collect(),
        );
        let request = retiring(1);
        there.retiring.send(Some(request)).unwrap();
        *there.keys.until.lock().unwrap() = Some(1);
        let mut pass = None;
        assert!(!walk.go_on(&mut pass, request).await);
        assert_eq!((there.epoch(1).await, there.epoch(2).await), (2, 1));
        assert_eq!(there.left.get(), 1);

        *there.keys.until.lock().unwrap() = None;
        puts(vec![(5, 3)]);
        if grown {
            // Another shard was merged into it.
            there.log.first_key.store(7, SeqCst);
        } else {
            there.leads.lock().unwrap().push(OTHER);
        }
        assert!(!walk.go_on(&mut pass, request).await);
        assert_eq!((there.epoch(2).await, there.epoch(3).await), (2, 1));
        assert_eq!(there.left.get(), 1, "not all were looked at");
        assert!(!walk.go_on(&mut pass, request).await);
        assert_eq!(there.epoch(3).await, 2);
        assert!(
            walk.go_on(&mut pass, request).await,
            "nothing is left to do"
        );
        assert_eq!(there.left.get(), 0);
        // While it waits it hears of a shard that grows.
        assert!(!pass.as_ref().unwrap().lacks(&walk.led().await));
        there.log.first_key.store(8, SeqCst);
        assert!(pass.as_ref().unwrap().lacks(&walk.led().await));
    }
}

/// What cannot be done now is counted, until the request is taken back.
#[tokio::test]
async fn what_is_left_is_counted() {
    let there = there(&[SHARD]).await;
    // This node has no later key than epoch 2.
    there.retiring.send(Some(retiring(2))).unwrap();
    there.says(1).await;
    there.retiring.send(None).unwrap();
    there.says(0).await;
    assert_eq!(there.epoch(1).await, 1);
}

/// The keyservers are asked once for all objects of a tenant whose key cannot be had, and again
/// after a while.
#[test]
fn a_tenant_without_a_key_is_not_asked_for_with_each_object() {
    let (closed, now) = (Closed::default(), Instant::now());
    let [one, other, later] = [(1, 1), (2, 1), (1, 2)]
        .map(|(tenant, epoch)| (OrgId(uuid::Uuid::from_u128(tenant)), epoch));
    assert_eq!(closed.check(one, now), Ok(()));
    let away = GatewayError::ServiceUnavailable("away".into());
    let why = CannotSeal::Now("away".into());
    assert_eq!(closed.note(one, now, &away), why);
    assert_eq!(closed.check(one, now), Err(why));
    assert_eq!(closed.check(other, now), Ok(()));
    // Another key of the same tenant.
    assert_eq!(closed.check(later, now), Ok(()));
    let shredded = GatewayError::TenantShredded("gone".into());
    assert_eq!(closed.note(other, now, &shredded), CannotSeal::Shredded);
    assert_eq!(closed.check(other, now), Err(CannotSeal::Shredded));
    assert_eq!(closed.check(one, now + ASK_AGAIN), Ok(()));
    // One object's secret says nothing about the others.
    let broken = GatewayError::Upstream("broken".into());
    assert!(matches!(closed.note(one, now, &broken), CannotSeal::Now(_)));
    assert_eq!(closed.check(one, now), Ok(()));
}

/// Nobody can seal them again, and nobody needs the key for them. A tenant whose key cannot be had
/// now is another matter.
#[tokio::test]
async fn the_walk_ends_when_only_shredded_tenants_have_some() {
    let (there, walk) = walk(&[SHARD]).await;
    let request = retiring(1);
    there.retiring.send(Some(request)).unwrap();
    *there.keys.closed.lock().unwrap() = true;
    let mut pass = None;
    assert!(!walk.go_on(&mut pass, request).await);
    assert!(there.left.get() > 0);
    *there.keys.shredded.lock().unwrap() = true;
    assert!(walk.go_on(&mut pass, request).await);
    assert_eq!((there.left.get(), walk.sealed_again.get()), (0, 0));
}

/// `I-O6`, ADR-025 W3: the walk rests while the cluster is in maintenance. It says that something is
/// left, and goes on afterwards.
#[tokio::test]
async fn the_walk_rests_in_maintenance() {
    let there = there(&[SHARD]).await;
    let all = |all| kiseki_log::maintenance::InMaintenance {
        all,
        ..Default::default()
    };
    there.log.maintenance.set(all(true));
    there.retiring.send(Some(retiring(1))).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!((there.epoch(1).await, there.left.get()), (1, 1));
    there.log.maintenance.set(all(false));
    there.gets_epoch_2(1).await;
    there.says(0).await;
}

/// `I-O6`: also a round that had begun before ends, and has sealed nothing more.
#[tokio::test]
async fn a_round_ends_when_maintenance_begins() {
    let (there, walk) = walk(&[SHARD]).await;
    let request = retiring(1);
    there.retiring.send(Some(request)).unwrap();
    let mut pass = Pass::new(request, walk.led().await);
    let all = kiseki_log::maintenance::InMaintenance {
        all: true,
        ..Default::default()
    };
    there.log.maintenance.set(all);
    let round = walk.round(&mut pass).await;
    assert_eq!((round.done, there.epoch(1).await), (0, 1));
    // And none begins, or each would end with a warning until the maintenance is over.
    let mut before = None;
    assert!(!walk.go_on(&mut before, request).await && before.is_none());
    assert_eq!(there.left.get(), 1);
    let off = kiseki_log::maintenance::InMaintenance::default();
    there.log.maintenance.set(off);
    let round = walk.round(&mut pass).await;
    assert_eq!((round.done, there.epoch(1).await), (1, 2));
}
