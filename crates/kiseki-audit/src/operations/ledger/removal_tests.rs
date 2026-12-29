use super::super::super::limits::DAY_MS;
use super::super::super::recorder::Lost;
use super::super::super::tests::tenant;
use super::super::tests::{handed, NODE};
use super::super::{Answer, Change};
use super::*;

pub const NOW: u64 = 100 * DAY_MS;

/// A segment of `whose` with records from `from` to `to`, of 100 bytes.
pub fn segment(whose: u128, n: u8, (from, to): (u64, u64)) -> Stored {
    Stored {
        tenant: tenant(whose),
        object: CompositionId(Uuid::from_u128(whose << 8 | u128::from(n))),
        hash: [n; 32],
        ended_ms: (from, to),
        sequences: (u64::from(n) * 10, u64::from(n) * 10 + 1),
        level: 0,
        records: 2,
        bytes: 100,
    }
}

/// One file with all of them, complete up to [`NOW`].
pub fn ledger(segments: Vec<Stored>) -> Ledger {
    let mut ledger = Ledger::default();
    let mut file = handed(1, segments);
    file.complete_to_ms = NOW;
    ledger.hand_over(&file).unwrap();
    at(&ledger, NOW)
}

pub const fn day(n: u64) -> u64 {
    n * DAY_MS
}

/// Two other nodes whose clocks say `now_ms`.
fn with_others(ledger: &Ledger, now_ms: u64) -> Ledger {
    let mut ledger = ledger.clone();
    for id in [101, 102] {
        let node = ledger.nodes.entry(id).or_default();
        node.last = Some(handed(1, vec![]).file);
        node.complete_to_ms = now_ms;
    }
    ledger
}

/// `ledger` at `now_ms`, if all nodes have always been there and still are.
pub fn at(ledger: &Ledger, now_ms: u64) -> Ledger {
    let mut ledger = with_others(ledger, now_ms);
    let node = ledger.nodes.get_mut(&NODE.0).unwrap();
    (node.complete_to_ms, node.steady_since_ms) = (now_ms, 0);
    ledger
}

/// Of each removal, whose and up to when.
fn removable(ledger: &Ledger, now_ms: u64) -> Vec<(OrgId, u64)> {
    let removable = at(ledger, now_ms).removable(now_ms).into_iter();
    removable.map(|r| (r.tenant, r.to_ms)).collect()
}

fn remove_all(ledger: &mut Ledger, now_ms: u64) -> usize {
    *ledger = at(ledger, now_ms);
    let removable = ledger.removable(now_ms);
    let gone = removable.iter().map(|r| ledger.remove(r).unwrap().len());
    gone.sum()
}

/// The nodes take turns, so that one with many tenants does not keep the others back.
#[test]
fn each_node_has_its_turn() {
    let many = REMOVALS as u128 + 6;
    let of = |whose| segment(whose, 1, (day(1), day(2)));
    let mut ledger = ledger((1..=many).map(of).collect());
    let other = NodeId(NODE.0 + 1);
    let node = ledger.nodes[&NODE.0].clone();
    ledger.nodes.insert(other.0, node);
    let one = ledger.nodes.get_mut(&other.0).unwrap();
    one.tenants.retain(|id, _| *id == tenant(3).0);

    let first = ledger.removable(NOW);
    assert_eq!(first.len(), REMOVALS);
    assert_eq!(first.iter().filter(|r| r.node == other).count(), 1);
    for remove in &first {
        assert!(ledger.remove(remove).is_some());
    }
    assert_eq!(ledger.removable(NOW).len(), 7);
}

#[test]
fn records_leave_after_thirty_days() {
    let segments = [(1, 2), (3, 4), (69, 71), (80, 81)];
    let segments =
        segments.map(|(from, to)| segment(1, u8::try_from(to).unwrap(), (day(from), day(to))));
    let mut ledger = ledger(segments.to_vec());
    let to = day(4) + 1;
    assert_eq!(removable(&ledger, NOW), [(tenant(1), to)]);
    let remove = ledger.removable(NOW)[0];
    let gone = ledger.apply(&Change::Remove(remove));
    let first = segments[..2].iter().map(|s| s.object).collect();
    assert_eq!(gone, Answer::Removed(first));
    let told = &ledger.of(tenant(1))[0];
    assert_eq!((told.horizon_ms, &told.segments[..]), (to, &segments[2..]));
    assert_eq!(removable(&ledger, NOW), []);
    // The same command again removes nothing.
    assert_eq!(ledger.apply(&Change::Remove(remove)), Answer::NotNow);
    // To the millisecond.
    assert_eq!(removable(&ledger, day(101)), []);
    assert_eq!(removable(&ledger, day(101) + 1).len(), 1);
}

/// A command may be older than what it finds, or wrong.
#[test]
fn a_command_removes_nothing_that_may_not_go() {
    let ledger = ledger(vec![
        segment(1, 1, (day(1), day(2))),
        segment(1, 2, (day(3), day(4))),
    ]);
    let right = Remove {
        node: NODE,
        tenant: tenant(1),
        to_ms: day(2) + 1,
        at_ms: NOW,
    };
    assert!(ledger.clone().remove(&right).is_some());
    for wrong in [
        // In the middle of a segment.
        Remove {
            to_ms: day(2),
            ..right
        },
        Remove {
            to_ms: day(3) + 1,
            ..right
        },
        // In a time of which nothing was there.
        Remove {
            to_ms: day(2) + 2,
            ..right
        },
        Remove { to_ms: 0, ..right },
        Remove {
            at_ms: day(32),
            ..right
        },
        Remove { at_ms: 0, ..right },
        Remove {
            node: NodeId(99),
            ..right
        },
        Remove {
            tenant: tenant(9),
            ..right
        },
    ] {
        let mut ledger = ledger.clone();
        assert_eq!(ledger.remove(&wrong), None, "{wrong:?}");
        assert_eq!(
            ledger,
            self::ledger(vec![
                segment(1, 1, (day(1), day(2))),
                segment(1, 2, (day(3), day(4))),
            ])
        );
    }
}

#[test]
fn nothing_leaves_under_a_hold() {
    let mut ledger = ledger(vec![
        segment(1, 1, (day(1), day(2))),
        segment(2, 1, (day(1), day(2))),
    ]);
    // It was proposed before the hold, and carried out after it.
    let proposed = ledger.removable(NOW);
    let set_hold = |by, since_ms| Change::Hold {
        tenant: tenant(1),
        by,
        since_ms,
    };
    for (by, ms) in [
        (HeldBy::Tenant, 5),
        (HeldBy::Tenant, 7),
        (HeldBy::Cluster, 6),
    ] {
        assert_eq!(ledger.apply(&set_hold(by, Some(ms))), Answer::Done);
    }
    let held = |by_tenant_ms, by_cluster_ms, from_ms| Held {
        by_tenant_ms,
        by_cluster_ms,
        from_ms,
    };
    assert_eq!(ledger.held(tenant(1)), held(Some(5), Some(6), 0));
    assert_eq!(ledger.held(tenant(2)), held(None, None, 0));
    let gone: Vec<_> = proposed
        .iter()
        .map(|r| ledger.remove(r).is_some())
        .collect();
    assert_eq!(gone, [false, true]);
    assert_eq!(removable(&ledger, NOW), []);
    assert_eq!(ledger.held(tenant(2)), held(None, None, day(2) + 1));
    // Nobody lifts the hold of the other.
    assert_eq!(ledger.apply(&set_hold(HeldBy::Tenant, None)), Answer::Done);
    assert_eq!(ledger.held(tenant(1)), held(None, Some(6), 0));
    assert_eq!(removable(&ledger, NOW), []);
    assert_eq!(ledger.apply(&set_hold(HeldBy::Cluster, None)), Answer::Done);
    assert_eq!(removable(&ledger, NOW), [(tenant(1), day(2) + 1)]);
    assert!(ledger.holds.is_empty());
}

/// Two segments can have records of one millisecond. The horizon is not in the middle of them.
#[test]
fn what_ended_at_once_leaves_at_once() {
    let mut ledger = ledger(vec![
        segment(1, 1, (day(1), day(2))),
        segment(1, 2, (day(2), day(3))),
        segment(1, 3, (day(4), day(5))),
    ]);
    // Of the first alone it would be time.
    assert_eq!(removable(&ledger, day(32) + 1), []);
    assert_eq!(removable(&ledger, day(33) + 1), [(tenant(1), day(3) + 1)]);
    assert_eq!(remove_all(&mut ledger, day(33) + 1), 2);
}

/// The first record of a segment may have been made before the limit was lowered.
#[test]
fn a_segment_stays_as_long_as_any_record_in_it() {
    let mut ledger = at(&ledger(vec![segment(1, 1, (day(50), day(52)))]), day(51));
    let lower = Change::Limits {
        of: LimitsOf::Cluster,
        at_ms: day(51),
        to: SetLimits {
            kept_ms: Some(day(1)),
            share_ppm: None,
        },
    };
    assert_eq!(ledger.apply(&lower), Answer::Done);
    assert_eq!(removable(&ledger, day(80)), []);
    assert_eq!(removable(&ledger, day(83)).len(), 1);
}

pub fn with_room(ledger: &mut Ledger, capacity: u64, stored_percent: u64) {
    let room = Room {
        capacity,
        stored_percent,
    };
    let told = ledger.apply(&Change::Room {
        node: NODE,
        at_ms: 0,
        room,
    });
    assert_eq!(told, Answer::Done);
}

/// Of the tenant that has the most, and no more than has to go.
#[test]
fn the_oldest_records_leave_when_there_is_no_more_room() {
    let of = |whose, n: u8| {
        let from = day(80) + u64::from(n);
        segment(whose, n, (from * 1000, from * 1000 + 1))
    };
    let end = |n: u64| (day(80) + n) * 1000 + 2;
    let segments = vec![of(1, 1), of(2, 2), of(2, 3), of(2, 4), of(2, 5)];
    let mut ledger = Ledger::default();
    let mut file = handed(1, segments);
    file.complete_to_ms = u64::MAX / 2;
    ledger.hand_over(&file).unwrap();
    let now = end(5) + WINDOW_MS;
    assert_eq!(
        removable(&ledger, now),
        [],
        "nobody knows how large the disk is"
    );
    // A hundredth of it is 500 bytes, which is what there is. Two copies are 1000.
    with_room(&mut ledger, 50_000, 100);
    assert_eq!(removable(&ledger, now), []);
    with_room(&mut ledger, 50_000, 200);
    assert_eq!(
        removable(&ledger, now),
        [2, 3, 4].map(|n| (tenant(2), end(n)))
    );
    // What a hold keeps does not count, and does not push out what others have.
    let hold = Change::Hold {
        tenant: tenant(2),
        by: HeldBy::Tenant,
        since_ms: Some(1),
    };
    ledger.apply(&hold);
    assert_eq!(removable(&ledger, now), []);
}

/// The command may come from a leader that counted wrong, or late.
#[test]
fn for_want_of_room_only_the_first_of_whoever_has_the_most_leave() {
    let of = |whose, n: u8| {
        let from = day(90) + u64::from(n) * 1000;
        segment(whose, n, (from, from + 1))
    };
    let segments = vec![of(1, 1), of(2, 2), of(2, 3), of(2, 4)];
    let mut ledger = at(&ledger(segments), day(1));
    // For 300 bytes, and there are 400.
    with_room(&mut ledger, 30_000, 100);
    let ledger = at(&ledger, NOW);
    let of = |whose, n: u64| Remove {
        node: NODE,
        tenant: tenant(whose),
        to_ms: day(90) + n * 1000 + 2,
        at_ms: NOW,
    };
    let gone = |remove| ledger.clone().remove(&remove).map(|gone| gone.len());
    assert_eq!(gone(of(2, 2)), Some(1));
    assert_eq!(gone(of(1, 1)), None, "it has less than the other");
    assert_eq!(gone(of(2, 3)), None, "one is enough");
    // What a hold keeps takes no room away from the others.
    let mut held = ledger.clone();
    held.apply(&Change::Hold {
        tenant: tenant(1),
        by: HeldBy::Tenant,
        since_ms: Some(1),
    });
    assert_eq!(removable(&held, NOW), []);
}

/// The horizon says from when on everything is there or told to be missing.
#[test]
fn the_horizon_goes_forward_and_not_past_what_is_complete() {
    let mut ledger = ledger(vec![
        segment(1, 1, (day(1), day(2))),
        segment(1, 2, (day(3), day(4))),
        segment(1, 3, (day(80), day(81))),
    ]);
    let remove = |to_ms| Remove {
        node: NODE,
        tenant: tenant(1),
        to_ms,
        at_ms: NOW,
    };
    // It was taken out, and nobody knows what it had after the first day.
    let mut out = ledger.clone();
    let node = out.nodes.get_mut(&NODE.0).unwrap();
    (node.gone, node.complete_to_ms) = (true, day(3));
    assert!(out.remove(&remove(day(2) + 1)).is_some());
    assert_eq!(out.remove(&remove(day(4) + 1)), None);

    let gap = |to_ms| Lost {
        tenant: tenant(1),
        from_ms: to_ms - 1,
        to_ms,
        count: 1,
    };
    let of = |ledger: &mut Ledger, change: &dyn Fn(&mut OfTenant)| {
        let node = ledger.nodes.get_mut(&NODE.0).unwrap();
        change(node.tenants.get_mut(&tenant(1).0).unwrap());
    };
    of(&mut ledger, &|t| {
        t.lost = vec![gap(day(3)), gap(day(4) + 1), gap(day(50))];
    });
    assert!(ledger.remove(&remove(day(4) + 1)).is_some());
    // Of a time from which nothing is there, no gap is told.
    of(&mut ledger, &|t| assert_eq!(t.lost, [gap(day(50))]));
    // One from before the horizon came late. It leaves with those after it.
    of(&mut ledger, &|t| {
        t.segments.insert(0, segment(1, 1, (day(1), day(2))));
    });
    assert_eq!(ledger.remove(&remove(day(2) + 1)), None);
    assert_eq!(ledger.held(tenant(1)).from_ms, day(4) + 1);
    assert_eq!(removable(&ledger, day(112)), [(tenant(1), day(81) + 1)]);
}

/// What was handed over a moment ago is not removed, however full it is.
#[test]
fn what_is_new_stays() {
    let mut ledger = at(&ledger(vec![segment(1, 1, (NOW - 10, NOW - 1))]), day(1));
    with_room(&mut ledger, 100, 100);
    assert_eq!(removable(&ledger, NOW), []);
    assert_eq!(removable(&ledger, NOW + WINDOW_MS - 1), []);
    assert_eq!(removable(&ledger, NOW + WINDOW_MS), [(tenant(1), NOW)]);
}

#[test]
fn a_node_may_have_limits_of_its_own() {
    let mut ledger = ledger(vec![segment(1, 1, (day(60), day(61)))]);
    let limits = |of, days: u64| Change::Limits {
        of,
        at_ms: day(10),
        to: SetLimits {
            kept_ms: Some(day(days)),
            share_ppm: None,
        },
    };
    let node = LimitsOf::Node(NODE);
    assert_eq!(ledger.apply(&limits(node, 90)), Answer::Done);
    let own = SetLimits {
        kept_ms: Some(day(90)),
        ..SetLimits::DEFAULT
    };
    let all = [(LimitsOf::Cluster, SetLimits::DEFAULT), (node, own)];
    assert_eq!(ledger.limits(), all);
    assert_eq!(removable(&ledger, NOW), []);
    assert_eq!(ledger.apply(&limits(node, 0)), Answer::NotNow);
    assert_eq!(ledger.apply(&limits(LimitsOf::Cluster, 100)), Answer::Done);
    assert_eq!(removable(&ledger, day(152)).len(), 1);
}

/// What it hands over next may begin before the horizon, and what it owes it owes from then on.
#[test]
fn nothing_leaves_of_a_node_that_is_away() {
    let file = |number, to_ms| {
        let first = segment(1, 1, (day(1), day(2)));
        let mut file = handed(number, if number == 1 { vec![first] } else { vec![] });
        file.complete_to_ms = to_ms;
        file
    };
    let mut ledger = Ledger::default();
    let may = |ledger: &Ledger, now_ms| {
        let ledger = with_others(ledger, now_ms);
        !ledger.removable(now_ms).is_empty()
    };
    // It came a moment ago.
    ledger.hand_over(&file(1, NOW)).unwrap();
    assert!(!may(&ledger, NOW));
    assert!(!may(&ledger, NOW + WINDOW_MS - 1));
    assert!(may(&ledger, NOW + WINDOW_MS));
    assert!(!may(&ledger, NOW + WINDOW_MS + 1));
    // It is back after a window, and after more than that.
    let mut back = ledger.clone();
    back.hand_over(&file(2, NOW + WINDOW_MS)).unwrap();
    assert!(may(&back, NOW + WINDOW_MS + 1));
    let mut back = ledger.clone();
    let late = NOW + WINDOW_MS + 1;
    back.hand_over(&file(2, late)).unwrap();
    assert!(!may(&back, late));
    assert!(may(&back, late + WINDOW_MS));
    // It was taken out: what is there goes on to age.
    let remains = ledger.remains(NODE).unwrap();
    let (gone, _) = crate::operations::ship::close(NODE, &remains, late, late);
    assert!(ledger.gone(&gone));
    assert!(!may(&ledger, late));
    assert!(may(&ledger, NOW + day(9)));
}

/// It hands over all that it has kept, one file after the other, and each is only a little later.
#[test]
fn a_node_that_comes_up_with_the_group_was_away_until_then() {
    const STEP: u64 = WINDOW_MS / 6;
    let mut ledger = ledger(vec![segment(1, 1, (day(1), day(2)))]);
    let mut now = NOW + 40 * STEP;
    let mut number = 1;
    let mut complete = NOW;
    while complete + STEP <= now {
        number += 1;
        complete += STEP;
        let mut file = handed(number, vec![]);
        file.complete_to_ms = complete;
        // A hundred of them take a second.
        now += 10;
        let taken = Change::Taken { file, at_ms: now };
        ledger = with_others(&ledger, now);
        assert_eq!(ledger.apply(&taken), Answer::Done);
        assert_eq!(ledger.removable(now), [], "{number}");
    }
    let mut back = complete;
    while complete < back + 2 * WINDOW_MS {
        number += 1;
        complete += STEP;
        let mut file = handed(number, vec![]);
        file.complete_to_ms = complete;
        let at_ms = complete;
        ledger = with_others(&ledger, complete);
        ledger.apply(&Change::Taken { file, at_ms });
        if ledger.removable(complete).len() == 1 {
            break;
        }
    }
    back = complete - back;
    assert!((WINDOW_MS / 6..=WINDOW_MS + STEP).contains(&back), "{back}");
}

/// Nor the leader's: a removal is for good.
#[test]
fn the_clock_of_one_node_removes_nothing() {
    let old = segment(1, 1, (day(1), day(2)));
    let new = segment(1, 2, (day(90), day(91)));
    let wrong = NOW + day(400);
    let mut ledger = ledger(vec![old, new]);
    // It leads, and has the records too.
    ledger.nodes.get_mut(&NODE.0).unwrap().complete_to_ms = wrong;
    let to = |ledger: &Ledger| {
        let all = ledger.removable(wrong).into_iter();
        all.map(|r| r.to_ms).collect::<Vec<_>>()
    };
    assert_eq!(to(&ledger), [day(2) + 1]);
    // The records of a node that was taken out go by the same time.
    let mut out = ledger.clone();
    let node = out.nodes.get_mut(&NODE.0).unwrap();
    (node.gone, node.complete_to_ms) = (true, NOW - WINDOW_MS);
    assert_eq!(to(&out), [day(2) + 1]);
    // Most of them have to have reached it: of two, both.
    out.nodes.get_mut(&101).unwrap().complete_to_ms = wrong;
    assert_eq!(to(&out), [day(2) + 1]);
    // Whoever was taken out has no say.
    let mut left = ledger.clone();
    for id in [101, 102] {
        left.nodes.get_mut(&id).unwrap().gone = true;
    }
    assert_eq!(to(&left).len(), 0);
    // Whoever is alone cannot tell.
    ledger.nodes.retain(|id, _| *id == NODE.0);
    assert_eq!(to(&ledger).len(), 0);
    let remove = Remove {
        node: NODE,
        tenant: tenant(1),
        to_ms: day(2) + 1,
        at_ms: wrong,
    };
    assert_eq!(ledger.remove(&remove), None);
}

/// Then the log does not know the time, and an admin has to hear of it.
#[test]
fn the_time_of_the_log_stands_still_without_half_of_the_nodes() {
    const TEN: u64 = 10 * WINDOW_MS;
    let mut ledger = ledger(vec![]);
    let later = NOW + TEN + 1;
    assert!(!ledger.stands_still(TEN, NOW + TEN));
    assert!(ledger.stands_still(TEN, later));
    assert_eq!(ledger.nodes.len(), 3);
    ledger.nodes.get_mut(&101).unwrap().complete_to_ms = later;
    assert!(ledger.stands_still(TEN, later));
    // Both that are there have come further. The third was replaced, and somebody took it out.
    ledger.nodes.get_mut(&102).unwrap().gone = true;
    assert!(ledger.stands_still(TEN, later));
    ledger.nodes.get_mut(&NODE.0).unwrap().complete_to_ms = later;
    assert!(!ledger.stands_still(TEN, later));
    // A server of one node has no such time at all.
    ledger.nodes.retain(|id, _| *id == NODE.0);
    assert!(!ledger.stands_still(TEN, later + TEN + 1));
}

/// A node may start without some of its disks. What it had room for stays.
#[test]
fn less_room_counts_for_later_records_only() {
    let of = |n: u8| {
        let from = day(90) + u64::from(n) * 1000;
        segment(1, n, (from, from + 1))
    };
    let mut ledger = at(&ledger((1..=4).map(of).collect()), day(1));
    with_room(&mut ledger, 40_000, 100);
    ledger = at(&ledger, day(90) + 4500);
    assert_eq!(removable(&ledger, NOW), []);
    with_room(&mut ledger, 20_000, 100);
    assert_eq!(removable(&ledger, NOW), []);
    let node = ledger.nodes.get_mut(&NODE.0).unwrap();
    let there = &mut node.tenants.get_mut(&tenant(1).0).unwrap().segments;
    there.extend([5, 6].map(of));
    // Those that it had room for go first now, until there are no more than four, and then none:
    // the first of those that are left had more room.
    assert_eq!(removable(&ledger, NOW).len(), 2);
    let node = ledger.nodes.get_mut(&NODE.0).unwrap();
    let there = &mut node.tenants.get_mut(&tenant(1).0).unwrap().segments;
    there.retain(|s| s.ended_ms.0 > day(90) + 4500);
    there.extend([7, 8].map(of));
    assert_eq!(removable(&ledger, NOW).len(), 2);
    // It has its disks again.
    with_room(&mut ledger, 40_000, 100);
    assert_eq!(removable(&ledger, NOW), []);
}

/// A node says what room it has some time after it has begun. What was made before that takes room
/// like all else: as the oldest it would keep all others there for as long as time lets it.
#[test]
fn the_first_room_that_is_known_counts_for_all_records() {
    let of = |n: u8| {
        let from = day(90) + u64::from(n) * 1000;
        segment(1, n, (from, from + 1))
    };
    let mut ledger = at(&ledger((1..=4).map(of).collect()), day(90) + 2500);
    assert_eq!(removable(&ledger, NOW), []);
    with_room(&mut ledger, 20_000, 100);
    assert_eq!(removable(&ledger, NOW).len(), 2);
    // If it does not know it for a while, that is no news.
    ledger = at(&ledger, day(90) + 3500);
    with_room(&mut ledger, 0, 100);
    with_room(&mut ledger, 10_000, 100);
    assert_eq!(removable(&ledger, NOW).len(), 2);
}

/// Who sets the one limit of a node says nothing about the other.
#[test]
fn a_node_has_only_the_limits_that_were_set_for_it() {
    let mut ledger = ledger(vec![segment(1, 1, (day(60), day(61)))]);
    let limits = |of, kept_ms, share_ppm| Change::Limits {
        of,
        at_ms: NOW,
        to: SetLimits { kept_ms, share_ppm },
    };
    let own = limits(LimitsOf::Node(NODE), None, Some(5_000));
    assert_eq!(ledger.apply(&own), Answer::Done);
    let longer = limits(LimitsOf::Cluster, Some(day(365)), Some(20_000));
    assert_eq!(ledger.apply(&longer), Answer::Done);
    let now = SetLimits {
        kept_ms: Some(day(365)),
        share_ppm: Some(5_000),
    };
    assert_eq!(ledger.limits()[1], (LimitsOf::Node(NODE), now));
    assert_eq!(removable(&ledger, day(400)), []);
    assert_eq!(removable(&ledger, day(427)).len(), 1);
    // A node that nobody knows is a mistake.
    let nobody = limits(LimitsOf::Node(NodeId(99)), Some(day(9)), None);
    assert_eq!(ledger.apply(&nobody), Answer::NotNow);
    assert_eq!(ledger.limits().len(), 2);
}

/// The leader's clock may be behind: a lower limit counts for none of the records that are there.
#[test]
fn a_lower_limit_does_not_begin_before_it_was_set() {
    let mut ledger = ledger(vec![segment(1, 1, (day(98), day(99)))]);
    let lower = Change::Limits {
        of: LimitsOf::Cluster,
        at_ms: day(5),
        to: SetLimits {
            kept_ms: Some(day(1)),
            share_ppm: None,
        },
    };
    assert_eq!(ledger.apply(&lower), Answer::Done);
    assert_eq!(ledger.kept_ms(NODE, NOW - 1), day(30));
    assert_eq!(ledger.kept_ms(NODE, NOW), day(1));
}

/// A node that gets the ledger as a snapshot judges as the others do.
#[test]
fn a_snapshot_has_the_holds_the_limits_the_room_and_the_horizons() {
    let segments = [(1, 2), (3, 4), (80, 81)];
    let segments =
        segments.map(|(from, to)| segment(1, u8::try_from(to).unwrap(), (day(from), day(to))));
    let mut ledger = ledger(segments.to_vec());
    let first = Remove {
        node: NODE,
        tenant: tenant(1),
        to_ms: day(2) + 1,
        at_ms: NOW,
    };
    assert!(ledger.remove(&first).is_some());
    with_room(&mut ledger, 40_000, 100);
    let own = Change::Limits {
        of: LimitsOf::Node(NODE),
        at_ms: NOW,
        to: SetLimits {
            kept_ms: Some(day(90)),
            share_ppm: None,
        },
    };
    let hold = Change::Hold {
        tenant: tenant(1),
        by: HeldBy::Cluster,
        since_ms: Some(NOW),
    };
    for change in [own, hold] {
        assert_eq!(ledger.apply(&change), Answer::Done);
    }
    let text = serde_json::to_string(&ledger).unwrap();
    let copy: Ledger = serde_json::from_str(&text).unwrap();
    assert_eq!(copy, ledger);
    assert_eq!(copy.held(tenant(1)).by_cluster_ms, Some(NOW));
    assert_eq!(copy.held(tenant(1)).from_ms, day(2) + 1);
    assert_eq!(copy.removable(day(150)), []);
}
