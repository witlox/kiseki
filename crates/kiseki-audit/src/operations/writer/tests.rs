use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::NodeId;

use super::super::recorder::{Ended, Lost, Need, Refused, Request};
use super::super::ship::tests::There;
use super::super::tests::tenant;
use super::super::{Operation, Outcome, Surface, Who};
use super::*;

const LONG: Duration = Duration::from_secs(10);

fn now_ms() -> u64 {
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    u64::try_from(now.as_millis()).unwrap()
}

const QUICK: Pace = Pace {
    write: Duration::from_millis(5),
    sync: Duration::from_millis(5),
    cut: Duration::from_millis(40),
    cut_bytes: 1 << 20,
    close: LONG,
    stop: Duration::from_secs(10),
};

fn room(may_take: u64) -> RoomOfSpool {
    Box::new(move || SpoolRoom {
        may_take,
        disk_free: u64::MAX,
    })
}

fn roomy() -> RoomOfSpool {
    room(u64::MAX)
}

fn start(dir: &Path, there: &There, pace: Pace) -> Writer {
    let to = (there.clone(), there.clone());
    Writer::start(NodeId(7), dir, 1000, pace, to, roomy(), now_ms).unwrap()
}

fn request() -> Request {
    Request {
        surface: Surface::Native,
        operation: Operation::Write,
        tenant: tenant(1),
        who: Who {
            principal: Arc::from("somebody"),
            identity: None,
        },
        workflow: None,
        token: None,
    }
}

async fn done(writer: &Writer, need: Need) -> Result<(), Refused> {
    let place = writer.recorder.place(request(), need, LONG).await?;
    place.fill(Ended::with(Outcome::Done));
    Ok(())
}

/// Counted from the first.
fn sequences(there: &There) -> Vec<u64> {
    let records = there.records(tenant(1));
    let first = records.first().map_or(0, |r| r.sequence);
    let from_one = records.iter().map(|r| r.sequence - first + 1);
    from_one.collect()
}

async fn eventually(what: &str, holds: impl Fn() -> bool) {
    let begun = std::time::Instant::now();
    while !holds() {
        assert!(begun.elapsed() < LONG, "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Nobody asks for it: the records get there while the node works, and the last ones when
/// it stops.
#[tokio::test]
async fn records_get_into_the_audit_log() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let writer = start(dir.path(), &there, QUICK);
    done(&writer, Need::Deferred).await.unwrap();
    eventually("the first", || sequences(&there) == [1]).await;
    done(&writer, Need::Deferred).await.unwrap();
    writer.stop().await;
    assert_eq!(sequences(&there), [1, 2]);
    // Nothing but which start it was.
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!((there.position().ended, left), (true, 1));
    assert_eq!(there.0.lock().unwrap().begun, Vec::<Vec<_>>::new());
}

/// The audit group is away when the node stops: the next start hands it over.
#[tokio::test]
async fn the_next_start_goes_on_where_the_last_one_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    there.0.lock().unwrap().away = usize::MAX;
    let pace = Pace {
        stop: Duration::from_millis(50),
        ..QUICK
    };
    let writer = start(dir.path(), &there, pace);
    done(&writer, Need::Deferred).await.unwrap();
    writer.stop().await;
    assert_eq!(there.0.lock().unwrap().files, []);
    there.0.lock().unwrap().away = 0;
    let writer = start(dir.path(), &there, QUICK);
    done(&writer, Need::Deferred).await.unwrap();
    writer.stop().await;
    let records = there.records(tenant(1));
    assert_eq!(records.len(), 2);
    let state = there.0.lock().unwrap();
    assert!(state.files.iter().all(|f| f.missing_ms.is_none()));
}

/// Other protocols still take requests while the node stops. What has begun is waited for,
/// and nothing else begins.
#[tokio::test]
async fn nothing_happens_unrecorded_while_the_node_stops() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let writer = start(dir.path(), &there, QUICK);
    let recorder = writer.recorder.clone();
    let begun = recorder.place(request(), Need::Deferred, LONG).await;
    let stopping = tokio::spawn(writer.stop());
    let begins = || recorder.place(request(), Need::Deferred, Duration::ZERO);
    let moment = Duration::from_millis(50);
    let until = std::time::Instant::now() + LONG;
    while tokio::time::timeout(moment, begins()).await.is_ok() {
        assert!(std::time::Instant::now() < until, "it does not close");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let before = there.records(tenant(1)).len();
    assert!(!stopping.is_finished());
    begun.unwrap().fill(Ended::with(Outcome::Done));
    stopping.await.unwrap();
    let records = there.records(tenant(1));
    assert!(records.len() > before);
    assert_eq!(records.last().unwrap().outcome, Outcome::Done);
    assert!(there.position().ended);
}

/// A request that does not end may still have an effect, which nobody records.
#[tokio::test]
async fn a_request_that_outlives_the_node_leaves_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let pace = Pace {
        close: Duration::from_millis(50),
        ..QUICK
    };
    let writer = start(dir.path(), &there, pace);
    let never = writer.recorder.place(request(), Need::Deferred, LONG).await;
    writer.stop().await;
    assert!(!there.position().ended);
    start(dir.path(), &there, QUICK).stop().await;
    let state = there.0.lock().unwrap();
    assert!(state.files.iter().any(|f| f.missing_ms.is_some()));
    drop(never);
}

/// A request that waits for the group when the node stops is refused, and holds nothing up.
#[tokio::test]
async fn who_waits_for_the_group_is_refused_when_the_node_stops() {
    let recorder = Recorder::new(10, 1, 0, now_ms);
    let waits = recorder.place(request(), Need::First, LONG);
    let (refused, closed) = tokio::join!(waits, async {
        tokio::task::yield_now().await;
        recorder.close(LONG / 2).await
    });
    assert_eq!(refused.unwrap_err(), Refused::NotConfirmed);
    assert!(closed);
}

/// In backpressure mode a request goes on when the audit group has its first record, and
/// does not wait for a segment.
#[tokio::test]
async fn a_request_goes_on_when_the_group_knows_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let pace = Pace {
        cut: LONG * 100,
        write: LONG * 100,
        ..QUICK
    };
    let writer = start(dir.path(), &there, pace);
    done(&writer, Need::First).await.unwrap();
    {
        let state = there.0.lock().unwrap();
        assert_eq!((state.begun.len(), state.files.len()), (1, 0));
        assert_eq!(state.begun[0][0].outcome, Outcome::Begun);
    }
    // And is refused at once when it is not taken.
    there.0.lock().unwrap().away = 1;
    let begun = std::time::Instant::now();
    let refused = done(&writer, Need::First).await;
    assert_eq!(refused, Err(Refused::NotConfirmed));
    assert!(begun.elapsed() < LONG / 2);
}

fn one_record() -> Taken {
    Taken {
        records: vec![super::super::tests::record(1)],
        lost: Vec::new(),
        complete_to_ms: 2000,
        begun: Vec::new(),
    }
}

/// The disk failed, and takes everything again in the moment in which the node stops. What
/// came after the failure is there too when the node says that nothing is missing.
#[tokio::test]
async fn a_disk_that_recovers_when_the_node_stops_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let recorder = Recorder::new(10, 1, 100, now_ms);
    let place = recorder.place(request(), Need::Deferred, LONG).await;
    place.unwrap().fill(Ended::with(Outcome::Done));
    let work = Work {
        rest: Some(one_record()),
        ..Work::new(spool, roomy())
    };
    let (to_ship, mut files) = mpsc::unbounded_channel();
    let (to_tell, _begun) = mpsc::unbounded_channel();
    let writing = Writing {
        recorder,
        pace: Pace { cut: LONG, ..QUICK },
        to_ship,
        to_tell,
        telling: tokio::spawn(async {}).abort_handle(),
    };
    let (_stop, stopped) = watch::channel(true);
    writing.run(work, stopped).await;
    let contents = files.recv().await.unwrap().read().unwrap();
    assert_eq!((contents.records.len(), contents.ended), (2, true));
}

/// The group does not answer: that holds the end of the process up no longer than the rest.
#[tokio::test]
async fn a_group_that_does_not_answer_does_not_hold_the_stop_up() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    there.0.lock().unwrap().silent = true;
    // Longer than a slow disk takes for the end of the spool.
    let pace = Pace {
        stop: Duration::from_millis(50),
        close: LONG * 10,
        ..QUICK
    };
    let writer = start(dir.path(), &there, pace);
    let recorder = writer.recorder.clone();
    let waits = tokio::spawn(async move {
        let given = recorder.place(request(), Need::First, LONG * 10).await;
        given.map(drop)
    });
    eventually("it is told", || there.0.lock().unwrap().asked > 0).await;
    let stopped = tokio::time::timeout(LONG * 5, writer.stop()).await;
    assert!(stopped.is_ok());
    assert_eq!(waits.await.unwrap(), Err(Refused::NotConfirmed));
}

/// What the disk did not take is tried again, once each.
#[tokio::test]
async fn a_disk_that_fails_for_a_while_loses_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut work = Work {
        rest: Some(one_record()),
        ..Work::new(spool, roomy())
    };
    let pace = Pace {
        cut: Duration::ZERO,
        ..QUICK
    };
    // The next file cannot be made.
    let moved = dir.path().with_extension("moved");
    std::fs::rename(dir.path(), &moved).unwrap();
    let done = work.step(pace);
    assert_eq!((done.written, done.closed.is_some()), (1, false));
    assert!(done.error.is_some());
    std::fs::rename(&moved, dir.path()).unwrap();
    let done = work.step(pace);
    assert!(done.error.is_none());
    assert_eq!(done.closed.unwrap().read().unwrap().records.len(), 1);
}

/// A tenant that has too many in the group is refused, and nobody with it.
#[tokio::test]
async fn a_tenant_without_room_in_the_group_is_refused_alone() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    let writer = start(dir.path(), &there, QUICK);
    {
        let mut state = there.0.lock().unwrap();
        let one = |n| [super::super::tests::record(n)];
        let mut full = false;
        for n in 1..100 {
            full |= !state
                .ledger
                .begun(NodeId(8), uuid::Uuid::nil(), &one(n))
                .is_empty();
        }
        assert!(full);
    }
    let of = |owner| Request {
        tenant: tenant(owner),
        ..request()
    };
    let one = writer.recorder.place(of(1), Need::First, LONG);
    let two = writer.recorder.place(of(2), Need::First, LONG);
    let (one, two) = tokio::join!(one, two);
    assert_eq!(one.unwrap_err(), Refused::NotConfirmed);
    assert!(two.is_ok());
    // In one command, or this shows nothing.
    assert_eq!(there.0.lock().unwrap().begun.len(), 1);
}

/// `I-A8`: while the group is away the records of a busy tenant stay on the node, up to a part
/// of the disk. A quiet one still gets a place, and all do when the files were handed over.
#[tokio::test]
async fn a_full_spool_has_a_place_for_the_quiet() {
    let dir = tempfile::tempdir().unwrap();
    let there = There::default();
    there.0.lock().unwrap().away = usize::MAX;
    let to = (there.clone(), there.clone());
    let room = room(20_000);
    // Few in memory: all of them may come to the disk after it was slow.
    let writer = Writer::start(NodeId(7), dir.path(), 100, QUICK, to, room, now_ms).unwrap();
    let of = |owner| Request {
        tenant: tenant(owner),
        ..request()
    };
    // It is asked for, and not used.
    let refused = |owner| {
        let place = writer
            .recorder
            .place(of(owner), Need::First, Duration::ZERO);
        async move { place.await.err() == Some(Refused::NoRoom) }
    };
    let begun = std::time::Instant::now();
    while writer.recorder.without_room() != Some(1) {
        assert!(begun.elapsed() < LONG);
        let place = writer.recorder.place(of(1), Need::Deferred, LONG).await;
        place.unwrap().fill(Ended::with(Outcome::Done));
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let (_, bytes) = Spool::open(dir.path(), 0).unwrap().0.there().unwrap();
    assert!((8_000..18_000).contains(&bytes), "{bytes}");
    // There may be no room in memory for a moment either.
    while refused(2).await {
        assert!(begun.elapsed() < LONG);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(refused(1).await);
    there.0.lock().unwrap().away = 0;
    while refused(1).await {
        assert!(begun.elapsed() < 2 * LONG);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    writer.stop().await;
    // What is left counts from the first moment on.
    let to = (there.clone(), there.clone());
    let none = self::room(0);
    let writer = Writer::start(NodeId(7), dir.path(), 1000, QUICK, to, none, now_ms).unwrap();
    assert_eq!(writer.recorder.without_room(), None);
}

/// `I-A8`: nobody gets a place, and the group is away. What is lost then takes no more room
/// however long it lasts. When the group is back there are files again, also without records:
/// they say that the node is there.
#[test]
fn what_is_lost_does_not_fill_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut work = Work::new(spool, room(0));
    let pace = Pace {
        cut: Duration::ZERO,
        ..QUICK
    };
    let lose = |work: &mut Work, at| {
        let lost = Lost {
            tenant: tenant(1),
            from_ms: at,
            to_ms: at + 1,
            count: 1,
        };
        work.rest = Some(Taken {
            records: Vec::new(),
            lost: vec![lost],
            complete_to_ms: at + 1,
            begun: Vec::new(),
        });
        let done = work.step(pace);
        assert!(done.error.is_none());
        assert_eq!(done.full, Some(Full::All));
        done.closed
    };
    work.rest = Some(one_record());
    let waits = work.step(pace).closed.unwrap();
    for at in 3000..3100 {
        assert!(lose(&mut work, at).is_none());
    }
    waits.remove().unwrap();
    let closed = lose(&mut work, 3100).unwrap().read().unwrap();
    let told = closed.lost.iter().map(|l| (l.count, l.from_ms, l.to_ms));
    assert_eq!(told.collect::<Vec<_>>(), [(101, 3000, 3101)]);
}

/// Whoever has one record is not charged for what others lose.
#[test]
fn what_is_lost_is_nobodys() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    // One record is no two hundred bytes, and the marks of a thousand tenants are many more.
    let mut work = Work::new(
        spool,
        Box::new(|| SpoolRoom {
            may_take: u64::MAX,
            disk_free: 2_000,
        }),
    );
    let lost = (2..1002).map(|n| Lost {
        tenant: tenant(n),
        from_ms: 1,
        to_ms: 2,
        count: 1,
    });
    work.rest = Some(Taken {
        lost: lost.collect(),
        ..one_record()
    });
    let pace = Pace {
        cut: Duration::ZERO,
        ..QUICK
    };
    let done = work.step(pace);
    assert!(std::fs::read_dir(dir.path()).unwrap().count() > 1);
    assert_eq!(done.full, Some(Full::default()));
}

/// Each try says what was lost, so a disk that fails is not asked again at once.
#[test]
fn a_file_that_cannot_be_closed_is_left_alone_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut work = Work::new(spool, roomy());
    let pace = Pace {
        cut: Duration::from_millis(300),
        // It is also longer than a file should be.
        cut_bytes: 1,
        ..QUICK
    };
    std::thread::sleep(pace.cut);
    let moved = dir.path().with_extension("moved");
    std::fs::rename(dir.path(), &moved).unwrap();
    assert!(work.step(pace).error.is_some());
    assert!(work.step(pace).error.is_none());
    std::fs::rename(&moved, dir.path()).unwrap();
}

/// Nobody hands over what is left of an attempt to begin the next file.
#[test]
fn a_file_that_was_not_begun_is_not_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut work = Work::new(spool, room(0));
    let pace = Pace {
        cut: Duration::ZERO,
        ..QUICK
    };
    // The first is written to now: the second could not be begun.
    let there = std::fs::read_dir(dir.path()).unwrap();
    let mut there = there.map(|entry| entry.unwrap().path());
    let first = there
        .find(|path| path.to_str().unwrap().contains("-1."))
        .unwrap();
    let name = first.file_name().unwrap().to_str().unwrap();
    let of_the_second = name.replace("-1.", "-2.");
    assert_ne!(of_the_second, name);
    std::fs::write(dir.path().join(of_the_second), b"").unwrap();
    let done = work.step(pace);
    assert_eq!(done.full, Some(Full::All));
    assert!(done.closed.is_some());
}

/// Also when it is as long as a file may be: the disk is asked as seldom, and what is the
/// same is not written again.
#[test]
fn a_file_that_stays_open_does_not_grow() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut work = Work::new(spool, room(0));
    let pace = Pace {
        cut: Duration::from_secs(600),
        cut_bytes: 1,
        ..QUICK
    };
    let one = |of, at| Lost {
        tenant: tenant(of),
        from_ms: at,
        to_ms: at + 1,
        count: 1,
    };
    let lose_of = |work: &mut Work, of, at| {
        work.rest = Some(Taken {
            records: Vec::new(),
            lost: vec![one(of, at)],
            complete_to_ms: at + 1,
            begun: Vec::new(),
        });
        let done = work.step(pace);
        assert!(done.error.is_none() && work.rest.is_none());
        done
    };
    let lose = |work: &mut Work, at| lose_of(work, 1, at);
    work.rest = Some(one_record());
    let waits = work.step(pace).closed.unwrap();
    assert_eq!(lose(&mut work, 3000).full, Some(Full::All));
    let long = work.spool.written();
    for at in 3001..3100 {
        let done = lose(&mut work, at);
        assert!(done.full.is_none() && done.closed.is_none());
    }
    assert_eq!(work.spool.written(), long);
    // What is new is there at once, or a crash would hide it.
    lose_of(&mut work, 2, 3099);
    work.rest = Some(Taken {
        complete_to_ms: 3100,
        ..one_record()
    });
    assert_eq!(work.step(pace).written, 1);
    let there = work.spool.closed().read().unwrap();
    assert_eq!((there.lost.len(), there.records.len()), (2, 1));
    waits.remove().unwrap();
    // Ten minutes later.
    work.begun = work.begun.checked_sub(pace.cut).unwrap();
    let closed = lose(&mut work, 3100).closed.unwrap().read().unwrap();
    let mut told = closed.lost;
    told.sort_by_key(|l| l.from_ms);
    let told = told.iter().map(|l| (l.count, l.from_ms, l.to_ms));
    assert_eq!(
        told.collect::<Vec<_>>(),
        [(101, 3000, 3101), (1, 3099, 3100)]
    );
    assert_eq!(closed.records.len(), 1);
    assert_eq!(closed.covers.unwrap().1, 3101);
}

/// A tenant that has no room any more with the file that was just closed gets no place from
/// then on, and not from the next file on.
#[test]
fn the_file_that_was_just_closed_counts() {
    let dir = tempfile::tempdir().unwrap();
    let (spool, _) = Spool::open(dir.path(), 100).unwrap();
    let mut rest = one_record();
    rest.records = vec![rest.records[0].clone(); 100];
    let bytes = framed_length(&rest);
    // There is room for the file, and for less than another one.
    let mut work = Work::new(spool, room(bytes * 3 / 2 * 10 / 9));
    let own = rest.records[0].tenant;
    work.rest = Some(rest);
    let pace = Pace {
        cut: Duration::ZERO,
        ..QUICK
    };
    let done = work.step(pace);
    assert_eq!(
        done.full,
        Some(Full::These(std::collections::HashSet::from([own])))
    );
}

/// How long the file is that has this.
fn framed_length(taken: &Taken) -> u64 {
    let dir = tempfile::tempdir().unwrap();
    let (mut spool, _) = Spool::open(dir.path(), 100).unwrap();
    spool.append(taken).unwrap();
    spool.written()
}
