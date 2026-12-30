use super::*;

use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;

use kiseki_common::ids::SequenceNumber;
use kiseki_composition::persistent::HydrationBatch;

use crate::reseal::tests::{applied, retiring, sealed, walk, There, OTHER};
use crate::small_reclaim::tests::{row, SHARD};

struct Own {
    there: There,
    dir: tempfile::TempDir,
    small: Arc<SmallObjectStore>,
    hosts: Arc<Mutex<Vec<ShardId>>>,
    sealed_again: prometheus::IntCounter,
    shards_left: prometheus::IntGauge,
    small_left: prometheus::IntGauge,
    has_room: Arc<AtomicBool>,
    seen: watch::Receiver<Option<Seen>>,
}

const LOG: StillOld = StillOld {
    waiting: 0,
    in_state: 0,
    in_snapshot: false,
    in_log: true,
    is_guess: false,
};

/// The small objects 1 of [`SHARD`] and 10 of [`OTHER`], under epoch 1.
async fn own() -> Own {
    own_that(Duration::ZERO, 100).await
}

async fn own_that(late: Duration, at_once: usize) -> Own {
    let (there, walk) = walk(&[]).await;
    let dir = tempfile::tempdir().unwrap();
    let small = Arc::new(SmallObjectStore::open(&dir.path().join("small")).unwrap());
    let hosts = Arc::new(Mutex::new(vec![SHARD, OTHER]));
    let hosted = Arc::clone(&hosts);
    let gauge = |name| prometheus::IntGauge::new(name, name).unwrap();
    let (seen, _) = watch::channel(None);
    let own = Own {
        dir,
        small: Arc::clone(&small),
        hosts,
        sealed_again: prometheus::IntCounter::new("small", "small").unwrap(),
        shards_left: gauge("logs"),
        small_left: gauge("objects"),
        has_room: Arc::new(AtomicBool::new(true)),
        seen: seen.subscribe(),
        there,
    };
    let has_room = Arc::clone(&own.has_room);
    own.puts(1, 1);
    own.puts(10, 1);
    OwnCopy {
        log: walk.log,
        rows: walk.rows,
        small: Some(small),
        resealer: walk.resealer,
        sealing: Arc::clone(&own.there.keys) as _,
        hosts: Arc::new(move || hosted.lock().unwrap().clone()),
        retiring: walk.retiring,
        between: Duration::from_millis(10),
        late,
        at_once,
        has_room: Arc::new(move || has_room.load(SeqCst)),
        sealed_again: own.sealed_again.clone(),
        shards_left: own.shards_left.clone(),
        small_left: own.small_left.clone(),
        seen,
    }
    .spawn();
    own
}

impl Own {
    fn puts(&self, n: u8, epoch: u64) {
        let id = ChunkId([n; 32]);
        let bytes = postcard::to_stdvec(&sealed(id, epoch)).unwrap();
        self.small.put(&id, &bytes).unwrap();
    }

    fn epoch(&self, n: u8) -> u64 {
        let bytes = self.small.get(&ChunkId([n; 32])).unwrap().unwrap();
        let sealed: Envelope = postcard::from_bytes(&bytes).unwrap();
        sealed.system_epoch.0
    }

    fn log_has(&self, shard: ShardId, still: StillOld) {
        let mut old = self.there.log.old.lock().unwrap();
        old.insert(shard, still);
    }

    fn asks(&self) {
        self.there.retiring.send_replace(Some(retiring(1)));
    }

    /// So many shards, and so many small objects.
    async fn says(&self, shards: i64, small: i64) {
        let begin = std::time::Instant::now();
        while (self.shards_left.get(), self.small_left.get()) != (shards, small) {
            assert!(
                begin.elapsed() < Duration::from_secs(20),
                "{} {}",
                self.shards_left.get(),
                self.small_left.get()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn has_sealed(&self, count: u64) {
        let begin = std::time::Instant::now();
        while self.sealed_again.get() < count {
            assert!(begin.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The logs were asked some more times.
    async fn some_passes(&self) {
        let asked = &self.there.log.lets_go;
        let (begin, before) = (std::time::Instant::now(), asked.load(SeqCst));
        while asked.load(SeqCst) < before + 6 {
            assert!(begin.elapsed() < Duration::from_secs(20));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

/// A log that is replayed puts the old bytes back, so all logs come first.
#[tokio::test]
async fn small_objects_wait_for_the_logs_of_all_shards() {
    let own = own().await;
    own.log_has(OTHER, LOG);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(own.there.log.lets_go.load(SeqCst), 0);
    own.asks();
    own.says(1, 1).await;
    own.some_passes().await;
    assert_eq!((own.epoch(1), own.epoch(10)), (1, 1));

    own.log_has(OTHER, StillOld::default());
    own.says(0, 0).await;
    assert_eq!((own.epoch(1), own.epoch(10)), (2, 2));
    assert_eq!(own.sealed_again.get(), 2);
}

/// A log that cannot be asked may have anything, as that of a server alone, which never lets go.
#[tokio::test]
async fn a_log_that_cannot_be_asked_is_not_through() {
    let own = own().await;
    *own.there.log.cannot_say.lock().unwrap() = Some(OTHER);
    own.asks();
    own.some_passes().await;
    own.says(1, 1).await;
    assert_eq!((own.epoch(1), own.epoch(10)), (1, 1));
    *own.there.log.cannot_say.lock().unwrap() = None;
    own.says(0, 0).await;
}

/// A write that was sealed under the old key may be on its way to a log.
#[tokio::test]
async fn a_shard_that_can_take_older_writes_is_not_through() {
    let own = own().await;
    own.there.log.undecided.store(true, SeqCst);
    own.asks();
    own.says(2, 1).await;
    own.some_passes().await;
    assert_eq!(own.epoch(1), 1);
    own.there.log.undecided.store(false, SeqCst);
    own.says(0, 0).await;
    assert_eq!(own.epoch(1), 2);
}

/// Nobody may take a node for one that is through before it has looked.
#[tokio::test]
async fn it_does_not_say_none_before_it_has_looked() {
    let own = own().await;
    *own.there.keys.silent.lock().unwrap() = true;
    own.asks();
    own.says(1, 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!((own.shards_left.get(), own.small_left.get()), (1, 1));
    *own.there.keys.silent.lock().unwrap() = false;
    own.has_sealed(2).await;
    own.says(0, 0).await;
}

/// Another member that asks this one for the bytes could not read them.
#[tokio::test]
async fn nothing_begins_before_every_node_has_the_key() {
    let own = own().await;
    *own.there.keys.until.lock().unwrap() = Some(0);
    own.asks();
    own.says(2, 1).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(own.there.log.lets_go.load(SeqCst), 0);
    assert_eq!(own.epoch(1), 1);
    *own.there.keys.until.lock().unwrap() = None;
    own.says(0, 0).await;
}

/// Its secret is nowhere. It is counted until it is freed (I-SF6).
#[tokio::test]
async fn what_no_object_names_is_left() {
    let own = own().await;
    own.puts(77, 1);
    own.asks();
    own.says(0, 1).await;
    assert_eq!((own.epoch(1), own.epoch(77)), (2, 1));
    own.small.delete(&ChunkId([77; 32])).unwrap();
    own.says(0, 0).await;
}

/// To wait for writes that are on their way is no reason to look ever less often.
#[tokio::test]
async fn it_goes_on_as_soon_as_the_last_old_write_can_be_known() {
    let late = Duration::from_millis(1400);
    let own = own_that(late, 100).await;
    let log = &own.there.log;
    log.undecided.store(true, SeqCst);
    own.asks();
    let begin = std::time::Instant::now();
    while log.asked.load(SeqCst) < 2 {
        assert!(begin.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(begin.elapsed() >= late);
    log.undecided.store(false, SeqCst);
    own.has_sealed(2).await;
    assert!(
        begin.elapsed() < Duration::from_millis(2300),
        "{:?}",
        begin.elapsed()
    );
}

/// A node without the new key came before that was over. It can seal under the old one, so the
/// wait begins again after it.
#[tokio::test]
async fn it_waits_anew_when_the_nodes_did_not_agree_for_a_while() {
    let late = Duration::from_millis(600);
    let own = own_that(late, 100).await;
    let (log, keys) = (&own.there.log, &own.there.keys);
    own.asks();
    own.some_passes().await;
    *keys.until.lock().unwrap() = Some(0);
    tokio::time::sleep(late).await;
    let looks = *keys.looks.lock().unwrap();
    tokio::time::sleep(late).await;
    let looks = *keys.looks.lock().unwrap() - looks;
    assert!(looks < 10, "{looks} looks");
    assert_eq!(log.asked.load(SeqCst), 0);

    *keys.until.lock().unwrap() = None;
    let begin = std::time::Instant::now();
    own.has_sealed(2).await;
    assert!(begin.elapsed() >= late, "{:?}", begin.elapsed());
}

/// They do not say which key they need.
#[tokio::test]
async fn bytes_that_cannot_be_read_count() {
    let own = own().await;
    own.small.put(&ChunkId([77; 32]), &[0xFF; 9]).unwrap();
    own.asks();
    own.says(0, 1).await;
    assert_eq!(own.epoch(1), 2);
}

/// What the count says of this pass (ADR-003 Rev 3, "The counts").
#[tokio::test]
async fn each_pass_says_what_it_found_and_when_it_looked() {
    let own = own().await;
    let mut seen = own.seen.clone();
    let before = wall_clock_ms();
    own.log_has(OTHER, LOG);
    own.asks();
    let request = own.there.retiring.borrow().unwrap();
    let wants = |shards: usize, small| {
        move |seen: &Option<Seen>| {
            let left = seen.as_ref().map(|s| (s.left.shards.len(), s.left.small));
            left == Some((shards, small))
        }
    };
    let first = seen.wait_for(wants(1, None)).await.unwrap().clone();
    let first = first.unwrap();
    assert_eq!(first.request, request);
    assert!(first.began_ms >= before);
    own.log_has(OTHER, StillOld::default());
    seen.wait_for(wants(0, Some(0))).await.unwrap();

    // It does not read the small objects again, so what it says of them is as old as that.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let later = wall_clock_ms();
    own.there.retiring.send_replace(Some(request));
    seen.changed().await.unwrap();
    let again = seen.borrow_and_update().clone().unwrap();
    assert_eq!(again.left.small, Some(0));
    assert!(again.began_ms < later);
    // One that is new can have brought some.
    *own.hosts.lock().unwrap() = vec![OTHER, SHARD];
    own.there.retiring.send_replace(Some(request));
    let looks_anew = |seen: &Option<Seen>| seen.as_ref().is_some_and(|s| s.began_ms >= later);
    seen.wait_for(looks_anew).await.unwrap();
    own.there.retiring.send_replace(None);
    seen.wait_for(Option::is_none).await.unwrap();
}

/// The one of the last object, behind those of a whole page.
#[tokio::test]
async fn the_objects_of_all_pages_are_looked_at() {
    let own = own().await;
    let of = |n: usize| {
        let mut row = row(if n == PAGE { 50 } else { 51 });
        row.id = CompositionId(uuid::Uuid::from_u128(u128::MAX - PAGE as u128 + n as u128));
        row
    };
    let batch = HydrationBatch {
        puts: (0..=PAGE).map(of).collect(),
        ..HydrationBatch::advance(SHARD, SequenceNumber(5))
    };
    let rows = &own.there.rows;
    let applied = rows.with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
    own.puts(50, 1);
    own.asks();
    own.has_sealed(3).await;
    own.says(0, 0).await;
    assert_eq!(own.epoch(50), 2);
}

/// The tenant's key cannot be had now. The others go on.
#[tokio::test]
async fn an_object_that_cannot_be_opened_is_tried_again() {
    let own = own().await;
    *own.there.keys.closed.lock().unwrap() = true;
    own.asks();
    own.says(0, 2).await;
    assert_eq!(own.epoch(1), 1);
    *own.there.keys.closed.lock().unwrap() = false;
    own.says(0, 0).await;
    assert_eq!(own.epoch(1), 2);
}

/// Whoever becomes a member of another shard need not wait for an hour.
#[tokio::test]
async fn a_shard_that_comes_later_is_looked_at() {
    let own = own().await;
    *own.hosts.lock().unwrap() = vec![SHARD];
    own.asks();
    own.has_sealed(2).await;
    own.says(0, 0).await;
    own.puts(11, 1);
    applied(&own.there.rows, OTHER, 11..12);
    own.log_has(OTHER, LOG);
    *own.hosts.lock().unwrap() = vec![SHARD, OTHER];
    own.says(1, 1).await;
    own.log_has(OTHER, StillOld::default());
    own.says(0, 0).await;
    assert_eq!(own.epoch(11), 2);
}

#[tokio::test]
async fn it_stops_when_the_request_is_taken_back() {
    let own = own().await;
    own.log_has(SHARD, LOG);
    own.asks();
    own.says(1, 1).await;
    own.there.retiring.send_replace(None);
    own.says(0, 0).await;
    own.log_has(SHARD, StillOld::default());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(own.epoch(1), 1);
    assert!(own.dir.path().exists());
}

/// Also in the middle of a pass, which can be long.
#[tokio::test]
async fn it_stops_between_two_objects() {
    let own = own().await;
    let keys = &own.there.keys;
    *keys.slow.lock().unwrap() = true;
    own.asks();
    let begin = std::time::Instant::now();
    while *keys.begun.lock().unwrap() == 0 {
        assert!(begin.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    own.there.retiring.send_replace(None);
    *keys.slow.lock().unwrap() = false;
    own.says(0, 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*keys.begun.lock().unwrap(), 1);
}

/// What others still send can be under the old key. Once it is here, it is looked at.
#[tokio::test]
async fn small_objects_that_are_on_their_way_are_waited_for() {
    let own = own().await;
    own.there.log.owed.store(true, SeqCst);
    own.asks();
    own.has_sealed(2).await;
    own.some_passes().await;
    own.says(0, 1).await;
    let left = own.seen.borrow().clone().unwrap().left;
    assert!(left.is_guess, "nobody has seen an old one: {left:?}");
    own.there.log.owed.store(false, SeqCst);
    own.says(0, 0).await;

    // Later, when nothing was left, a snapshot comes, and then what it needs.
    own.there.log.owed.store(true, SeqCst);
    own.there.log.noted.fetch_add(1, SeqCst);
    own.says(0, 1).await;
    own.puts(1, 1);
    own.there.log.owed.store(false, SeqCst);
    own.says(0, 0).await;
    assert_eq!(own.epoch(1), 2);

    // And one that was here before anybody looked.
    own.puts(1, 1);
    own.there.log.noted.fetch_add(1, SeqCst);
    own.has_sealed(4).await;
    own.says(0, 0).await;
    assert_eq!(own.epoch(1), 2);
}

/// Nobody can open it any more, so nobody needs the key for it.
#[tokio::test]
async fn an_object_of_a_shredded_tenant_stands_in_nobodys_way() {
    let own = own().await;
    *own.there.keys.shredded.lock().unwrap() = true;
    own.puts(77, 1);
    own.asks();
    // The one that no object names.
    own.says(0, 1).await;
    own.small.delete(&ChunkId([77; 32])).unwrap();
    own.says(0, 0).await;
    assert_eq!((own.epoch(1), own.epoch(10)), (1, 1));
    assert_eq!(own.sealed_again.get(), 0);
}

/// Some that cannot be sealed come first.
#[tokio::test]
async fn it_gets_behind_those_that_stay() {
    let own = own_that(Duration::ZERO, 1).await;
    own.puts(0, 1);
    own.asks();
    own.says(0, 1).await;
    let epochs = [0, 1, 10].map(|n| own.epoch(n));
    assert_eq!(epochs, [1, 2, 2]);
}

/// A client's bytes are sealed before the write has its sequence.
#[tokio::test]
async fn a_write_that_has_no_sequence_yet_is_waited_for() {
    let own = own_that(Duration::from_millis(300), 100).await;
    own.asks();
    own.says(2, 1).await;
    let begin = std::time::Instant::now();
    own.says(0, 0).await;
    assert!(begin.elapsed() >= Duration::from_millis(200));
}

/// A snapshot that cannot be written ends the shard's group on this node. What needs none goes on.
#[tokio::test]
async fn a_log_hears_whether_there_is_room_for_a_snapshot() {
    let own = own().await;
    own.has_room.store(false, SeqCst);
    own.log_has(SHARD, LOG);
    own.asks();
    own.says(1, 1).await;
    own.some_passes().await;
    assert!(!own.there.log.had_room.load(SeqCst));
    own.has_room.store(true, SeqCst);
    own.some_passes().await;
    assert!(own.there.log.had_room.load(SeqCst));
}

/// They can be where the look had been already.
#[tokio::test]
async fn small_objects_that_come_during_a_look_are_looked_at() {
    let own = own().await;
    let keys = &own.there.keys;
    *keys.slow.lock().unwrap() = true;
    own.asks();
    let begin = std::time::Instant::now();
    while *keys.begun.lock().unwrap() == 0 {
        assert!(begin.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Behind the look: it has read all.
    own.puts(11, 1);
    applied(&own.there.rows, OTHER, 11..12);
    own.there.log.noted.fetch_add(1, SeqCst);
    *keys.slow.lock().unwrap() = false;
    while own.sealed_again.get() < 3 {
        assert_eq!(own.small_left.get(), 1);
        assert!(begin.elapsed() < Duration::from_secs(20));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    own.says(0, 0).await;
    assert_eq!(own.epoch(11), 2);
}

/// The object of the shredded one comes first.
#[tokio::test]
async fn an_object_that_a_living_tenant_has_too_is_sealed_again() {
    let own = own().await;
    let gone = OrgId(uuid::Uuid::from_u128(0xdead));
    let mut first = row(1);
    first.id = CompositionId(uuid::Uuid::nil());
    first.tenant_id = gone;
    let batch = HydrationBatch {
        puts: vec![first],
        ..HydrationBatch::advance(SHARD, SequenceNumber(5))
    };
    let rows = &own.there.rows;
    let applied = rows.with_storage_locked(|s| s.apply_hydration_batch(batch));
    applied.unwrap();
    *own.there.keys.shredded_one.lock().unwrap() = Some(gone);
    // Its key cannot be had yet.
    *own.there.keys.closed.lock().unwrap() = true;
    own.asks();
    own.says(0, 2).await;
    *own.there.keys.closed.lock().unwrap() = false;
    own.says(0, 0).await;
    assert_eq!((own.epoch(1), own.epoch(10)), (2, 2));
}
