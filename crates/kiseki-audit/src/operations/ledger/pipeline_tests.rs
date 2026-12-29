use super::super::super::limits::DAY_MS;
use super::super::super::recorder::Lost;
use super::super::super::ship::{Gone, HandOver};
use super::super::super::tests::tenant;
use super::super::removal::tests::{at, day, ledger, segment, with_room, NOW};
use super::super::tests::{handed, NODE};
use super::super::{Answer, Change, HeldBy, Remove};
use super::*;

const ONE: u128 = 1;

fn turn(ledger: &mut Ledger, whose: u128, on: bool) -> u64 {
    let tenant = tenant(whose);
    let after = ledger.pipeline(tenant).generation;
    let done = ledger.apply(&Change::Pipeline { tenant, on, after });
    assert_eq!(done, Answer::Done);
    ledger.pipeline(tenant).generation
}

fn confirm(ledger: &mut Ledger, whose: u128, generation: u64, of: UpTo) -> bool {
    let change = Change::Confirm {
        tenant: tenant(whose),
        generation,
        of: vec![of],
        by: Confirmed {
            at_ms: NOW,
            by: "receiver".to_owned(),
        },
    };
    let answer = ledger.apply(&change);
    assert!(answer == Answer::Holds(vec![]) || answer == Answer::Holds(vec![of.node]));
    answer != Answer::Holds(vec![])
}

fn up_to(ledger: &Ledger, to_ms: u64) -> UpTo {
    let late = ledger.of(tenant(ONE))[0].late;
    UpTo {
        node: NODE,
        to_ms,
        late,
    }
}

/// Of each removal, whose and up to when.
fn removable(ledger: &Ledger, now_ms: u64) -> Vec<(OrgId, u64)> {
    let removable = at(ledger, now_ms).removable(now_ms).into_iter();
    removable.map(|r| (r.tenant, r.to_ms)).collect()
}

/// Four days, a segment for each, all older than the limit.
fn four() -> Ledger {
    let of = |n: u8| segment(ONE, n, (day(u64::from(n)), day(u64::from(n)) + 9));
    ledger((1..=4).map(of).collect())
}

#[test]
fn nothing_leaves_before_the_receiver_has_it() {
    let mut ledger = four();
    let end = |n| (tenant(ONE), day(n) + 10);
    assert_eq!(removable(&ledger, NOW), [end(4)]);
    let generation = turn(&mut ledger, ONE, true);
    assert_eq!(removable(&ledger, NOW), []);
    // Whatever a leader proposes.
    let all = Remove {
        node: NODE,
        tenant: tenant(ONE),
        to_ms: day(4) + 10,
        at_ms: NOW,
    };
    assert_eq!(ledger.clone().remove(&all), None);

    let first = up_to(&ledger, day(2) + 10);
    assert!(confirm(&mut ledger, ONE, generation, first));
    assert_eq!(removable(&ledger, NOW), [end(2)]);
    assert_eq!(ledger.clone().remove(&all), None);
    // Up to the middle of a segment is not all of it.
    let middle = up_to(&ledger, day(3) + 9);
    assert!(confirm(&mut ledger, ONE, generation, middle));
    assert_eq!(removable(&ledger, NOW), [end(2)]);
    let third = Remove {
        to_ms: day(3) + 10,
        ..all
    };
    assert_eq!(ledger.clone().remove(&third), None);
    // It only goes forward, and an answer that was lost is asked for again.
    assert!(confirm(&mut ledger, ONE, generation, first));
    assert_eq!(ledger.pipeline(tenant(ONE)).nodes[0].to_ms, day(3) + 9);
    // Of another tenant it says nothing.
    assert!(!confirm(&mut ledger, 2, generation, first));
    turn(&mut ledger, ONE, false);
    assert_eq!(removable(&ledger, NOW), [end(4)]);
}

/// The time alone does not let a record go that is confirmed, nor does a hold.
#[test]
fn what_is_confirmed_leaves_when_it_would_without_a_receiver() {
    let mut ledger = ledger(vec![segment(ONE, 1, (day(80), day(81)))]);
    let generation = turn(&mut ledger, ONE, true);
    let all = up_to(&ledger, NOW);
    assert!(confirm(&mut ledger, ONE, generation, all));
    assert_eq!(removable(&ledger, NOW), []);
    assert_eq!(removable(&ledger, day(112)).len(), 1);
    let hold = Change::Hold {
        tenant: tenant(ONE),
        by: HeldBy::Tenant,
        since_ms: Some(1),
    };
    ledger.apply(&hold);
    assert_eq!(removable(&ledger, day(112)), []);
}

type Late = fn(&mut HandOver);

/// Somebody had what was there, and then something of an earlier time came.
#[test]
fn what_came_late_is_not_confirmed_by_who_did_not_see_it() {
    let late: [(&str, Late); 4] = [
        ("a segment", |f| {
            f.segments = vec![segment(ONE, 9, (day(2), day(2) + 5))];
        }),
        ("what an earlier start left", |f| {
            f.left = vec![segment(ONE, 9, (day(2), day(2) + 5))];
        }),
        ("a gap of the tenant", |f| f.lost = vec![gap()]),
        ("a gap of the node", |f| {
            f.missing_ms = Some((day(2), day(3)));
        }),
    ];
    for (what, change) in late {
        let mut ledger = four();
        let generation = turn(&mut ledger, ONE, true);
        let before = up_to(&ledger, day(3));
        assert!(confirm(&mut ledger, ONE, generation, before));
        // A list was read here, and its receiver is about to confirm it.
        let read = up_to(&ledger, day(4) + 10);
        let mut file = handed(2, vec![]);
        file.complete_to_ms = NOW + 1;
        change(&mut file);
        ledger.hand_over(&file).unwrap();
        assert_eq!(
            ledger.pipeline(tenant(ONE)).nodes[0].to_ms,
            day(2),
            "{what}"
        );
        assert!(!confirm(&mut ledger, ONE, generation, read), "{what}");
        let again = up_to(&ledger, day(4) + 10);
        assert!(confirm(&mut ledger, ONE, generation, again), "{what}");
    }
    // One that follows makes no list worse.
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let read = up_to(&ledger, NOW);
    let mut next = handed(2, vec![segment(ONE, 9, (NOW, NOW + 5))]);
    next.complete_to_ms = NOW + 6;
    ledger.hand_over(&next).unwrap();
    assert!(confirm(&mut ledger, ONE, generation, read));
}

const fn gap() -> Lost {
    Lost {
        tenant: OrgId(Uuid::from_u128(ONE)),
        from_ms: 2 * DAY_MS,
        to_ms: 2 * DAY_MS + 1,
        count: 1,
    }
}

/// A node of which nobody knew anything about this tenant has a gap for it too.
#[test]
fn a_gap_of_a_node_concerns_a_tenant_without_records_there() {
    let mut ledger = four();
    let generation = turn(&mut ledger, 5, true);
    let read = up_to(&ledger, NOW);
    let mut file = handed(2, vec![]);
    (file.complete_to_ms, file.missing_ms) = (NOW + 1, Some((day(2), day(3))));
    ledger.hand_over(&file).unwrap();
    assert!(!confirm(&mut ledger, 5, generation, read));
}

/// Whoever has it knows it by its beginning, and would count one that begins earlier twice.
#[test]
fn a_gap_grows_and_does_not_begin_earlier() {
    let mut ledger = four();
    let lost = |from_ms, to_ms| Lost {
        from_ms,
        to_ms,
        ..gap()
    };
    let start = day(2);
    let gaps = [lost(start, start + 5), lost(start + 3, start + 9)];
    for (number, lost) in (2..).zip(gaps.into_iter().chain([lost(start - 5, start + 1)])) {
        let mut file = handed(number, vec![]);
        (file.complete_to_ms, file.lost) = (NOW, vec![lost]);
        ledger.hand_over(&file).unwrap();
    }
    let there = ledger.of(tenant(ONE)).remove(0).lost;
    let there: Vec<_> = there
        .iter()
        .map(|l| (l.from_ms, l.to_ms, l.count))
        .collect();
    let grown = (start, start + 9, 2);
    assert_eq!(there, [grown, (start - 5, start + 1, 1)]);
}

/// A node that was taken out left something, and it may have been there again since.
#[test]
fn what_a_node_left_may_come_late() {
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let read = up_to(&ledger, day(4) + 10);
    let gone = Gone {
        node: NODE,
        last: Some(handed(1, vec![]).file),
        begun: 0,
        at_ms: NOW + 5,
        missing_ms: None,
        left: vec![segment(ONE, 9, (day(3), day(3) + 1))],
        lost: vec![],
    };
    assert!(ledger.gone(&gone));
    assert!(!confirm(&mut ledger, ONE, generation, read));
}

/// Of the time before that nobody confirmed anything.
#[test]
fn a_pipeline_that_was_turned_on_again_begins_from_the_beginning() {
    let mut ledger = four();
    let first = turn(&mut ledger, ONE, true);
    let all = up_to(&ledger, NOW);
    assert!(confirm(&mut ledger, ONE, first, all));
    assert_eq!(turn(&mut ledger, ONE, true), first, "it was on");
    assert_eq!(ledger.pipeline(tenant(ONE)).nodes[0].to_ms, NOW);
    assert_eq!(turn(&mut ledger, ONE, false), first);
    assert!(!confirm(&mut ledger, ONE, first, all), "there is none");
    let second = turn(&mut ledger, ONE, true);
    assert!(second > first);
    assert_eq!(ledger.pipeline(tenant(ONE)).nodes[0].to_ms, 0);
    assert_eq!(ledger.pipeline(tenant(ONE)).last, None);
    assert!(!confirm(&mut ledger, ONE, first, all));
    assert_eq!(removable(&ledger, NOW), []);
    assert!(confirm(&mut ledger, ONE, second, all));
}

#[test]
fn nobody_has_what_was_not_handed_over() {
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let ahead = up_to(&ledger, NOW + 1);
    assert!(!confirm(&mut ledger, ONE, generation, ahead));
    let nobody = UpTo {
        node: NodeId(99),
        ..up_to(&ledger, 1)
    };
    assert!(!confirm(&mut ledger, ONE, generation, nobody));
    assert_eq!(ledger.pipeline(tenant(ONE)).last, None);
}

/// Whoever asked did not hear that it was done, and it is done now, after others did something.
#[test]
fn a_command_that_comes_late_does_nothing_to_a_later_pipeline() {
    let mut ledger = four();
    let segment = ledger.of(tenant(ONE))[0].segments[0].object;
    let first = turn(&mut ledger, ONE, true);
    let of_the_first = [
        Change::Pipeline {
            tenant: tenant(ONE),
            on: false,
            after: first,
        },
        Change::GiveUp {
            tenant: tenant(ONE),
            node: NODE,
            segment,
            generation: first,
        },
    ];
    turn(&mut ledger, ONE, false);
    let second = turn(&mut ledger, ONE, true);
    for late in &of_the_first {
        assert_eq!(ledger.apply(late), Answer::NotNow, "{late:?}");
    }
    let now = ledger.pipeline(tenant(ONE));
    assert_eq!((now.on, now.generation), (true, second));
    assert_eq!(ledger.of(tenant(ONE))[0].given_up, []);
    // One that was done is done once.
    let again = Change::Pipeline {
        tenant: tenant(ONE),
        on: true,
        after: first,
    };
    assert_eq!(ledger.apply(&again), Answer::Done);
    assert_eq!(ledger.pipeline(tenant(ONE)), now);
}

/// Whoever merges segments has read them: the receiver gets the records after all, and the
/// ledger does not gather ids for ever.
#[test]
fn what_was_given_up_and_is_merged_is_asked_for_again() {
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let segments = ledger.of(tenant(ONE))[0].segments.clone();
    for given_up in &segments[1..3] {
        let give_up = Change::GiveUp {
            tenant: tenant(ONE),
            node: NODE,
            segment: given_up.object,
            generation,
        };
        assert_eq!(ledger.apply(&give_up), Answer::Done);
    }
    let into = Stored {
        ended_ms: (segments[0].ended_ms.0, segments[1].ended_ms.1),
        level: 1,
        ..segment(ONE, 9, (0, 0))
    };
    let from = [segments[0].object, segments[1].object];
    assert!(ledger.merge(NODE, &from, &into));
    let there = ledger.of(tenant(ONE)).remove(0);
    assert_eq!(there.given_up, [segments[2].object]);
}

/// For the cluster's admin, and the gauge.
#[test]
fn it_says_for_whom_how_much_waits_since_when() {
    let mut ledger = ledger(vec![
        segment(ONE, 1, (day(1), day(1) + 9)),
        segment(ONE, 2, (day(2), day(2) + 9)),
        segment(ONE, 3, (day(3), day(3) + 9)),
        segment(2, 4, (day(1), day(1) + 9)),
    ]);
    assert_eq!(ledger.waiting(), [], "nobody has a pipeline");
    let generation = turn(&mut ledger, ONE, true);
    let waits = |bytes, since_ms| Waiting {
        tenant: tenant(ONE),
        bytes,
        since_ms,
    };
    assert_eq!(ledger.waiting(), [waits(300, day(1))]);
    let first = up_to(&ledger, day(1) + 10);
    assert!(confirm(&mut ledger, ONE, generation, first));
    assert_eq!(ledger.waiting(), [waits(200, day(2))]);
    let all = up_to(&ledger, NOW);
    assert!(confirm(&mut ledger, ONE, generation, all));
    assert_eq!(ledger.waiting(), []);
}

/// Each thing that is said of a node is judged for itself.
#[test]
fn one_that_holds_does_not_carry_another() {
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let of = vec![up_to(&ledger, 7), up_to(&ledger, NOW + 1)];
    let by = Confirmed {
        at_ms: NOW,
        by: "receiver".to_owned(),
    };
    let holds = ledger.confirm(tenant(ONE), generation, &of, &by);
    assert_eq!(holds, [of[0].node]);
    assert_eq!(ledger.pipeline(tenant(ONE)).nodes[0].to_ms, 7);
}

/// What waits for a receiver takes no room from others, and pushes out nobody's records.
#[test]
fn what_waits_for_the_receiver_counts_for_itself() {
    let of = |whose, n: u8| {
        let from = day(90) + u64::from(n) * 1000;
        segment(whose, n, (from, from + 1))
    };
    let segments = vec![of(1, 1), of(1, 2), of(1, 3), of(2, 4), of(2, 5)];
    let mut ledger = at(&ledger(segments), day(1));
    // For 300 bytes, and there are 500.
    with_room(&mut ledger, 30_000, 100);
    let mut ledger = at(&ledger, NOW);
    assert_eq!(removable(&ledger, NOW).len(), 2);
    let generation = turn(&mut ledger, ONE, true);
    assert_eq!(removable(&ledger, NOW), [], "the other has 200");
    assert_eq!(ledger.listed().kept[&tenant(1).0], 300);
    // The first is with the receiver: it counts again, and there is room for it.
    let first = up_to(&ledger, day(90) + 1002);
    assert!(confirm(&mut ledger, ONE, generation, first));
    assert_eq!(ledger.listed().kept[&tenant(1).0], 200);
    assert_eq!(removable(&ledger, NOW), []);
    with_room(&mut ledger, 20_000, 100);
    let ledger_now = at(&ledger, NOW);
    let counted = ledger_now.listed();
    assert_eq!(counted.kept.len(), 1);
    // Under a hold all of it is kept.
    let hold = Change::Hold {
        tenant: tenant(ONE),
        by: HeldBy::Tenant,
        since_ms: Some(1),
    };
    ledger.apply(&hold);
    assert_eq!(ledger.listed().kept[&tenant(1).0], 300);
}

/// One that came late has its place by its time, so that the order of the list is that of time.
#[test]
fn segments_are_in_the_order_in_which_they_end() {
    let mut ledger = four();
    let mut file = handed(2, vec![segment(ONE, 9, (day(2) + 20, day(2) + 30))]);
    file.complete_to_ms = NOW + 1;
    ledger.hand_over(&file).unwrap();
    let ends = |ledger: &Ledger| -> Vec<u64> {
        let segments = ledger.of(tenant(ONE))[0].segments.clone();
        segments.iter().map(|s| s.ended_ms.1).collect()
    };
    let expected = [day(1) + 9, day(2) + 9, day(2) + 30, day(3) + 9, day(4) + 9];
    assert_eq!(ends(&ledger), expected);
    // One that lies in the middle of another cannot leave without it.
    let mut wide = handed(3, vec![segment(ONE, 8, (day(1) + 5, day(3) + 10))]);
    wide.complete_to_ms = NOW + 2;
    ledger.hand_over(&wide).unwrap();
    let generation = turn(&mut ledger, ONE, true);
    let some = up_to(&ledger, day(3) + 10);
    assert!(confirm(&mut ledger, ONE, generation, some));
    assert_eq!(removable(&ledger, NOW), []);
    let more = up_to(&ledger, day(3) + 11);
    assert!(confirm(&mut ledger, ONE, generation, more));
    assert_eq!(removable(&ledger, NOW), [(tenant(ONE), day(3) + 11)]);
}

#[test]
fn a_snapshot_has_the_pipelines() {
    let mut ledger = four();
    let generation = turn(&mut ledger, ONE, true);
    let some = up_to(&ledger, day(2) + 10);
    assert!(confirm(&mut ledger, ONE, generation, some));
    let by = ledger.pipeline(tenant(ONE)).last.unwrap();
    ledger.confirm_events(tenant(ONE), 7, &by);
    let text = serde_json::to_string(&ledger).unwrap();
    let copy: Ledger = serde_json::from_str(&text).unwrap();
    assert_eq!(copy, ledger);
    let told = copy.pipeline(tenant(ONE));
    assert!(told.on && told.last.is_some_and(|last| last.by == "receiver"));
    assert_eq!(told.nodes[0].to_ms, day(2) + 10);
    // Or this voter would keep what the others remove.
    assert_eq!(copy.events_confirmed(tenant(ONE).0), 7);
}
