use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::NodeId;

use super::super::recorder::{Ended, Need, Refused, Request};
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

fn start(dir: &Path, there: &There, pace: Pace) -> Writer {
    let to = (there.clone(), there.clone());
    Writer::start(NodeId(7), dir, 1000, pace, to, now_ms).unwrap()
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
        ..Work::new(spool)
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
    let pace = Pace {
        stop: Duration::from_millis(50),
        ..QUICK
    };
    let writer = start(dir.path(), &there, pace);
    let recorder = writer.recorder.clone();
    let waits = tokio::spawn(async move {
        let given = recorder.place(request(), Need::First, LONG * 10).await;
        given.map(drop)
    });
    eventually("it is told", || there.0.lock().unwrap().asked > 0).await;
    let stopped = tokio::time::timeout(LONG / 2, writer.stop()).await;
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
        ..Work::new(spool)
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
