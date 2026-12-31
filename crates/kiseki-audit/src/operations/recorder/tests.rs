use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::*;
use crate::operations::tests::tenant;

const LONG: Duration = Duration::from_secs(20);
const SHORT: Duration = Duration::from_millis(50);

fn request(of: u128) -> Request {
    Request {
        surface: Surface::Native,
        operation: Operation::Delete,
        tenant: tenant(of),
        who: Who {
            principal: "k".into(),
            identity: None,
        },
        workflow: None,
        token: None,
    }
}

fn done() -> Ended {
    Ended::with(Outcome::Done)
}

/// A recorder with a clock that is set by hand.
fn there(room: usize) -> (Arc<Recorder>, Arc<AtomicU64>) {
    let clock = Arc::new(AtomicU64::new(100));
    let read = clock.clone();
    let recorder = Recorder::new(room, 0, 0, move || read.load(Ordering::SeqCst));
    (recorder, clock)
}

async fn deferred(recorder: &Arc<Recorder>, of: u128) -> Place {
    let place = recorder.place(request(of), Need::Deferred, Duration::ZERO);
    place.await.unwrap()
}

/// `(tenant, sequence, at)` of each record.
fn which(taken: &Taken) -> Vec<(OrgId, u64, u64)> {
    let of = taken.records.iter();
    of.map(|r| (r.tenant, r.sequence, r.at_ms)).collect()
}

/// `(sequence, outcome, begun)` of each record.
fn ends(taken: &Taken) -> Vec<(u64, Outcome, Option<u64>)> {
    let of = taken.records.iter();
    of.map(|r| (r.sequence, r.outcome, r.begun)).collect()
}

#[tokio::test]
async fn each_tenant_has_numbers_of_its_own() {
    let (recorder, clock) = there(10);
    for of in [1, 2, 2, 1] {
        let place = deferred(&recorder, of).await;
        clock.fetch_add(1, Ordering::SeqCst);
        place.fill(done());
    }
    let taken = recorder.take();
    let wanted = [(1, 1, 101), (2, 1, 102), (2, 2, 103), (1, 2, 104)];
    assert_eq!(which(&taken), wanted.map(|(t, n, at)| (tenant(t), n, at)));
    assert_eq!((taken.lost, taken.complete_to_ms), (vec![], 104));
    assert!(taken.begun.is_empty());
    // Nothing is taken twice.
    assert_eq!(which(&recorder.take()), []);
}

/// "Complete up to" stays true when the clock goes back, also over a restart.
#[tokio::test]
async fn nothing_ends_before_what_was_said_to_be_complete() {
    let (recorder, clock) = there(10);
    let place = deferred(&recorder, 1).await;
    clock.store(500, Ordering::SeqCst);
    assert_eq!(recorder.take().complete_to_ms, 500);
    clock.store(200, Ordering::SeqCst);
    place.fill(done());
    let taken = recorder.take();
    assert_eq!(which(&taken), [(tenant(1), 1, 500)]);
    assert_eq!(taken.complete_to_ms, 500);

    let again = Recorder::new(10, 9, 500, || 200);
    deferred(&again, 1).await.fill(done());
    // The numbers go on too: this is the ninth millisecond that a node was started in.
    assert_eq!(which(&again.take()), [(tenant(1), 9001, 500)]);
}

/// The request was cancelled, or panicked: it may have had its effect.
#[tokio::test]
async fn a_place_that_is_dropped_is_recorded_as_unknown() {
    let (recorder, _) = there(10);
    drop(deferred(&recorder, 1).await);
    assert_eq!(ends(&recorder.take()), [(1, Outcome::Unknown, None)]);
}

#[tokio::test]
async fn without_room_a_gap_is_left_or_the_request_refused() {
    let (recorder, clock) = there(2);
    let first = |within| recorder.place(request(1), Need::First, within);
    let one = deferred(&recorder, 1).await;
    // It needs two: one for the end. Otherwise it could end without a record.
    assert_eq!(first(LONG).await.unwrap_err(), Refused::NoRoom);
    let two = deferred(&recorder, 1).await;
    for at in [110, 120] {
        clock.store(at, Ordering::SeqCst);
        deferred(&recorder, 3).await.fill(done());
    }
    one.fill(done());
    two.fill(done());
    let taken = recorder.take();
    assert_eq!(taken.records.len(), 2);
    let lost = Lost {
        tenant: tenant(3),
        from_ms: 110,
        to_ms: 121,
        count: 2,
    };
    assert_eq!(taken.lost, [lost]);
    // To take them makes no room: they are on no disk yet.
    assert_eq!(first(LONG).await.unwrap_err(), Refused::NoRoom);
    recorder.spooled(2);
    assert_eq!(first(SHORT).await.unwrap_err(), Refused::NotConfirmed);
    assert_eq!(recorder.take().lost, []);
    // Those that went on without a record are not among them.
    assert_eq!(recorder.refused(), 3);
}

/// One tenant's records take no place from another's.
#[tokio::test]
async fn a_tenant_that_is_full_is_full_alone() {
    let (recorder, _) = there(10);
    let one = || Full::These([tenant(1)].into());
    recorder.set_full(By::Spool, one());
    assert_eq!(recorder.without_room(), Some(1));
    // One of the two is enough.
    recorder.set_full(By::Group, Full::default());
    let first = |of| recorder.place(request(of), Need::First, SHORT);
    assert_eq!(first(1).await.unwrap_err(), Refused::NoRoom);
    assert_eq!(first(2).await.unwrap_err(), Refused::NotConfirmed);
    deferred(&recorder, 1).await.fill(done());
    assert_eq!(recorder.take().lost[0].tenant, tenant(1));
    recorder.set_full(By::Group, Full::All);
    recorder.set_full(By::Spool, Full::default());
    assert_eq!(recorder.without_room(), None);
    recorder.set_full(By::Group, one());
    assert_eq!(recorder.without_room(), Some(1));
    recorder.set_full(By::Group, Full::default());
    assert_eq!(recorder.without_room(), Some(0));
    assert_eq!(first(1).await.unwrap_err(), Refused::NotConfirmed);
}

#[tokio::test]
async fn in_backpressure_mode_the_record_comes_first() {
    let (recorder, _) = there(10);
    deferred(&recorder, 1).await.fill(done());
    let mut place = std::pin::pin!(recorder.place(request(1), Need::First, LONG));
    assert!(tokio::time::timeout(SHORT, &mut place).await.is_err());
    // Whoever writes the records is told that somebody waits.
    let told = tokio::time::timeout(LONG, recorder.awaited()).await;
    told.unwrap();
    let mut taken = recorder.take();
    let wanted = [(1, Outcome::Done, None), (2, Outcome::Begun, None)];
    assert_eq!(ends(&taken), wanted);
    // On disk is not enough: it is one disk.
    recorder.spooled(2);
    assert!(tokio::time::timeout(SHORT, &mut place).await.is_err());
    let begun = taken.begun.pop().unwrap();
    assert_eq!((&begun.record, taken.begun.len()), (&taken.records[1], 0));
    assert!(!begun.given_up());
    begun.recorded();
    place.await.unwrap().fill(done());
    let taken = recorder.take();
    assert_eq!(ends(&taken), [(3, Outcome::Done, Some(2))]);
    assert!(taken.begun.is_empty(), "nobody waits for the end");
}

/// Each waits for its own record: that a later one got there says nothing of it.
#[tokio::test]
async fn a_record_that_did_not_get_there_refuses_its_own_request_at_once() {
    let (recorder, _) = there(10);
    let first = || recorder.place(request(1), Need::First, LONG);
    let answers = async {
        let mut begun = recorder.take().begun;
        assert_eq!(begun.len(), 2);
        begun.pop().unwrap().recorded();
        drop(begun);
    };
    let (one, two, ()) = tokio::join!(first(), first(), answers);
    assert_eq!(one.unwrap_err(), Refused::NotConfirmed);
    assert!(two.is_ok());
}

/// It was refused, so it had no effect, and the record says so. The same if the client goes
/// away while it waits.
#[tokio::test]
async fn a_request_that_was_not_recorded_in_time_had_no_effect() {
    let (recorder, _) = there(10);
    let refused = recorder.place(request(1), Need::First, SHORT).await;
    assert_eq!(refused.unwrap_err(), Refused::NotConfirmed);
    let gone = recorder.place(request(1), Need::First, LONG);
    assert!(tokio::time::timeout(SHORT, gone).await.is_err());
    let taken = recorder.take();
    assert!(taken.begun.iter().all(Begun::given_up));
    let wanted = [
        (1, Outcome::Begun, None),
        (2, Outcome::Unavailable, Some(1)),
        (3, Outcome::Begun, None),
        (4, Outcome::Unavailable, Some(3)),
    ];
    assert_eq!(ends(&taken), wanted);
}

/// It was years ahead, and is right now: records follow it, and do not stay in the future.
#[tokio::test]
async fn a_clock_that_is_corrected_is_followed() {
    let (recorder, clock) = there(10);
    clock.store(10_000_000, Ordering::Relaxed);
    deferred(&recorder, 1).await.fill(done());
    clock.store(5000, Ordering::Relaxed);
    deferred(&recorder, 1).await.fill(done());
    let taken = recorder.take();
    let times: Vec<_> = taken.records.iter().map(|r| r.at_ms).collect();
    assert_eq!(
        (times, taken.complete_to_ms),
        (vec![10_000_000, 5000], 5000)
    );
}

/// Who notes something waits for nothing. Without room the log says that a record is missing.
#[tokio::test]
async fn a_note_takes_a_place_or_is_lost() {
    let (recorder, _) = there(1);
    let note = |outcome| {
        let ended = Ended {
            bytes: 7,
            ..Ended::with(outcome)
        };
        recorder.note(request(1), ended);
    };
    note(Outcome::Unavailable);
    note(Outcome::Done);
    let taken = recorder.take();
    assert_eq!(ends(&taken), [(1, Outcome::Unavailable, None)]);
    assert_eq!((taken.records[0].bytes, taken.lost.len()), (7, 1));
    recorder.close(SHORT).await;
    note(Outcome::Done);
    assert_eq!(ends(&recorder.take()), []);
}

const HERE: Option<NamespaceId> = Some(NamespaceId(uuid::Uuid::from_u128(5)));

/// `(principal, namespace, number)` of the records of requests over a quota.
fn over(taken: &Taken) -> Vec<(String, Option<NamespaceId>, u64)> {
    let of = taken.records.iter();
    let mut of: Vec<_> = of
        .inspect(|r| assert_eq!(r.outcome, Outcome::OverQuota))
        .map(|r| (r.who.principal.to_string(), r.namespace, r.bytes))
        .collect();
    of.sort_by(|a, b| a.0.cmp(&b.0));
    of
}

async fn over_quota(recorder: &Arc<Recorder>, who: &str, namespace: Option<NamespaceId>) {
    let mut asked = request(1);
    asked.who.principal = who.into();
    let place = recorder.place(asked, Need::Deferred, Duration::ZERO);
    place.await.unwrap().over_quota(namespace);
}

/// `I-T2`, G63: a client that is held back and goes on asking leaves one record each time that
/// the records are taken.
#[tokio::test]
async fn requests_over_a_quota_are_counted() {
    let (recorder, _) = there(2);
    for _ in 0..100 {
        over_quota(&recorder, "k", HERE).await;
    }
    // And so all that ended before is there.
    let taken = recorder.take();
    assert_eq!(over(&taken), [("k".into(), HERE, 100)]);
    assert_eq!(taken.lost.len(), 0);
    assert_eq!(recorder.take().records.len(), 0);
    // They took the room of one, and have given it back.
    recorder.spooled(1);
    over_quota(&recorder, "a", HERE).await;
    over_quota(&recorder, "b", HERE).await;
    over_quota(&recorder, "c", HERE).await;
    assert!(recorder.close(LONG).await);
    let taken = recorder.take();
    assert_eq!(over(&taken), [("a".into(), HERE, 1), ("b".into(), HERE, 1)]);
    assert_eq!(taken.lost[0].count, 1, "there was no room for it");
}

/// The rest is counted without saying who, or who has many names could fill the memory.
#[tokio::test]
async fn only_so_many_kinds_are_told_apart() {
    let (recorder, _) = there(100);
    for who in ["a", "b", "c", "d", "e", "a"] {
        over_quota(&recorder, who, HERE).await;
    }
    assert!(recorder.close(LONG).await);
    let rest = ("-".into(), None, 2);
    let mut each = vec![rest];
    each.extend([("a", 2), ("b", 1), ("c", 1)].map(|(who, n)| (who.into(), HERE, n)));
    assert_eq!(over(&recorder.take()), each);
}

/// A tenant in backpressure mode has two records of each, as of all that it does.
#[tokio::test]
async fn what_was_recorded_first_has_its_own_end() {
    let (recorder, _) = there(100);
    for _ in 0..2 {
        let place = recorder.place(request(1), Need::First, LONG);
        let told = async {
            tokio::time::sleep(SHORT).await;
            let taken = recorder.take();
            taken.begun.into_iter().for_each(Begun::recorded);
        };
        let (place, ()) = tokio::join!(place, told);
        place.unwrap().over_quota(HERE);
    }
    let ends = ends(&recorder.take());
    assert!(ends.contains(&(4, Outcome::OverQuota, Some(3))), "{ends:?}");
}
