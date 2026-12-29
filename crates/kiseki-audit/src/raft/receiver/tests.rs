use super::*;
use crate::operations::ledger::removal::tests::day;
use crate::operations::ledger::{Change, WINDOW_MS};
use crate::operations::tests::tenant;
use crate::raft::ages::tests::{group, happens, leave, mark, there};
use crate::raft::ages::Stays;

const NO: [u64; 0] = [];

fn turn(group: &mut AuditSmInner, on: bool) -> u64 {
    let one = tenant(1);
    let after = group.operations.pipeline(one).generation;
    let turned = Change::Pipeline {
        tenant: one,
        on,
        after,
    };
    assert_eq!(group.operations.apply(&turned), Answer::Done);
    group.operations.pipeline(one).generation
}

fn receives(group: &mut AuditSmInner, generation: u64, events: u64) -> bool {
    let by = Confirmed {
        at_ms: 5,
        by: "receiver".to_owned(),
    };
    let expected = group.receives(tenant(1), generation, &[], events);
    let answer = group.received(tenant(1), generation, &[], events, &by);
    let wanted = Answer::Received {
        nodes: expected.0,
        events: expected.1,
    };
    assert_eq!(answer, wanted, "what is said before is what happens");
    expected.1
}

fn numbers(told: &EventsTold) -> Vec<u64> {
    told.events.iter().map(|e| e.sequence).collect()
}

/// `I-A8`: a year is over, and still they stay until the receiver has the last event of the mark.
#[test]
fn events_stay_until_the_receiver_has_them() {
    let (mut group, one) = (group(), Some(tenant(1)));
    let pipeline = turn(&mut group, true);
    happens(&mut group, one, 3);
    assert!(mark(&mut group, day(1000)));
    happens(&mut group, one, 2);
    assert!(mark(&mut group, day(1001)));
    let late = day(3000);
    assert_eq!(leave(&mut group, late), []);
    assert_eq!(group.overdue().map(|o| o.why), Some(Stays::Pipeline));
    assert!(receives(&mut group, pipeline, 2));
    assert_eq!(leave(&mut group, late), [], "the third is of the same mark");
    assert!(receives(&mut group, pipeline, 3));
    let first = day(1000) + WINDOW_MS;
    assert_eq!(leave(&mut group, late), [(Some(tenant(1).0), first)]);
    assert_eq!(there(&group, one), [4, 5]);
    // The second mark waits, and is told to.
    assert_eq!(group.overdue().map(|o| o.why), Some(Stays::Pipeline));
    assert!(receives(&mut group, pipeline, 5));
    assert_eq!(leave(&mut group, late).len(), 1);
    assert_eq!(there(&group, one), NO);
    // Confirmed is not over: what comes now has its year.
    happens(&mut group, one, 1);
    assert!(mark(&mut group, late));
    assert!(receives(&mut group, pipeline, 6));
    assert_eq!(leave(&mut group, late + day(364)), []);
    assert_eq!(leave(&mut group, late + day(366)).len(), 1);
}

/// What a receiver says of events that are not there, or of a pipeline that is over, takes nothing away.
#[test]
fn a_confirmation_holds_for_what_is_there_and_for_this_pipeline() {
    let (mut group, one) = (group(), Some(tenant(1)));
    happens(&mut group, one, 3);
    assert!(!receives(&mut group, 1, 3), "there is no pipeline");
    let first = turn(&mut group, true);
    assert!(
        !receives(&mut group, first, 4),
        "nobody can have the fourth"
    );
    assert_eq!(group.operations.events_confirmed(tenant(1).0), 0);
    assert!(receives(&mut group, first, 3));
    assert!(receives(&mut group, first, 1));
    let has = |group: &AuditSmInner| group.operations.events_confirmed(tenant(1).0);
    assert_eq!(has(&group), 3, "a lower one changes nothing");
    let news = |group: &AuditSmInner, of, events| group.receives(tenant(1), of, &[], events).2;
    assert!(!news(&group, first, 3), "nor has it a place in the log");
    happens(&mut group, one, 1);
    assert!(news(&group, first, 4));
    assert!(!news(&group, first, 5));

    turn(&mut group, false);
    assert!(!receives(&mut group, first, 4));
    let second = turn(&mut group, true);
    assert_eq!(has(&group), 0, "the new one has nothing yet");
    assert!(!receives(&mut group, first, 4));
    assert!(receives(&mut group, second, 4));
    let last = group.operations.pipeline(tenant(1)).last.unwrap();
    assert_eq!((last.at_ms, &*last.by), (5, "receiver"));
}

/// The events and the nodes are one command.
#[test]
fn the_nodes_are_confirmed_with_the_events() {
    let mut group = group();
    let pipeline = turn(&mut group, true);
    let node = group.operations.of(tenant(1))[0].node;
    let up_to = |to_ms| UpTo {
        node,
        to_ms,
        late: 0,
    };
    let of = [up_to(day(999))];
    let by = Confirmed {
        at_ms: 1,
        by: String::new(),
    };
    let (nodes, events, is_news) = group.receives(tenant(1), pipeline, &of, 9);
    assert_eq!((nodes, events, is_news), (vec![node], false, true));
    group.received(tenant(1), pipeline, &of, 9, &by);
    let has = |group: &AuditSmInner| group.operations.of(tenant(1))[0].confirmed_ms;
    assert_eq!(
        has(&group),
        day(999),
        "one that holds does not wait for the other"
    );
}

/// It gets them once, in order, from where it was, and of itself only.
#[test]
fn a_receiver_gets_the_events_after_the_last_it_has() {
    let (mut group, one) = (group(), Some(tenant(1)));
    let nothing = group.events_after(tenant(1), None, 9);
    assert_eq!(
        (nothing.first, nothing.last, numbers(&nothing)),
        (1, 0, vec![])
    );
    let pipeline = turn(&mut group, true);
    happens(&mut group, one, 5);
    happens(&mut group, Some(tenant(2)), 7);
    happens(&mut group, None, 8);
    let all = group.events_after(tenant(1), None, 9);
    assert_eq!((numbers(&all), all.last), (vec![1, 2, 3, 4, 5], 5));
    let first = &all.events[0];
    let text = (&*first.kind, &*first.actor, &*first.description);
    assert_eq!(text, ("KeyRotation", "a", "d"));
    assert!(receives(&mut group, pipeline, 2));
    let rest = group.events_after(tenant(1), None, 2);
    assert_eq!((rest.confirmed, numbers(&rest)), (2, vec![3, 4]));
    assert_eq!(numbers(&group.events_after(tenant(1), Some(4), 9)), [5]);
    assert_eq!(numbers(&group.events_after(tenant(1), None, 0)), NO);

    // It hears what it will never get.
    assert!(mark(&mut group, day(1000)));
    assert!(receives(&mut group, pipeline, 5));
    leave(&mut group, day(3000));
    turn(&mut group, false);
    turn(&mut group, true);
    happens(&mut group, one, 1);
    let late = group.events_after(tenant(1), None, 9);
    assert_eq!(
        (late.confirmed, late.first, numbers(&late)),
        (0, 6, vec![6])
    );
    assert_eq!(late.removed_before_ms, day(1000) + WINDOW_MS);
}

/// A message has room for them, and one that is larger than all the rest comes too.
#[test]
fn a_part_is_not_larger_than_a_message() {
    let mut group = group();
    let size = BYTES_AT_ONCE / 2;
    for length in [size, size - 1, 1, BYTES_AT_ONCE + 1, 1] {
        let event = crate::raft_store::AuditCommand::AppendEvent {
            tenant_id: Some(*tenant(1).0.as_bytes()),
            event_type: "KeyRotation".into(),
            actor: String::new(),
            description: "d".repeat(length),
        };
        assert!(group.apply_command(&event));
    }
    let after = |n| numbers(&group.events_after(tenant(1), Some(n), 9));
    assert_eq!((after(0), after(3)), (vec![1, 2, 3], vec![4]));
    happens(
        &mut group,
        Some(tenant(1)),
        2 * u64::try_from(EVENTS_AT_ONCE).unwrap(),
    );
    let many = group.events_after(tenant(1), Some(5), usize::MAX);
    assert_eq!(many.events.len(), EVENTS_AT_ONCE);
}

/// Somebody who sees nothing of the events themselves sees that nobody comes for them.
#[test]
fn what_waits_is_seen() {
    let (mut group, one) = (group(), Some(tenant(1)));
    happens(&mut group, one, 3);
    assert!(mark(&mut group, day(1000)));
    assert_eq!(group.waiting(), [], "no pipeline");
    let pipeline = turn(&mut group, true);
    let since = day(1000) + WINDOW_MS;
    let waits = |bytes, since_ms| Waiting {
        tenant: tenant(1),
        bytes,
        since_ms,
    };
    // Two letters each.
    assert_eq!(group.waiting(), [waits(6, since)]);
    assert!(receives(&mut group, pipeline, 1));
    assert_eq!(group.waiting(), [waits(4, since)]);
    assert!(receives(&mut group, pipeline, 3));
    assert_eq!(group.waiting(), []);
    happens(&mut group, one, 1);
    assert_eq!(group.waiting(), [], "nobody knows yet since when");
    assert!(mark(&mut group, day(1001)));
    assert_eq!(group.waiting(), [waits(2, day(1001) + WINDOW_MS)]);
    turn(&mut group, false);
    assert_eq!(group.waiting(), [], "nobody comes for them any more");
}
