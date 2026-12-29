use super::*;
use crate::operations::ledger::removal::tests::{at, day, ledger};
use crate::operations::ledger::{Change, HeldBy};
use crate::operations::tests::tenant;
use crate::raft_store::AuditCommand;

/// The group at the beginning of day 1000, when all nodes agree what time it is.
pub(in crate::raft) fn group() -> AuditSmInner {
    let mut group = AuditSmInner::new();
    group.operations = ledger(Vec::new());
    be_at(&mut group, day(1000));
    group
}

fn be_at(group: &mut AuditSmInner, now_ms: u64) {
    group.operations = at(&group.operations, now_ms);
}

/// Something happens, `n` times, at a node whose clock is anywhere.
pub(in crate::raft) fn happens(group: &mut AuditSmInner, of: Option<OrgId>, n: u64) {
    for _ in 0..n {
        let event = AuditCommand::AppendEvent {
            tenant_id: of.map(|of| *of.0.as_bytes()),
            event_type: "KeyRotation".into(),
            actor: "a".into(),
            description: "d".into(),
        };
        assert!(group.apply_command(&event));
    }
}

pub(in crate::raft) fn mark(group: &mut AuditSmInner, now_ms: u64) -> bool {
    be_at(group, now_ms);
    assert_eq!(group.may_mark(now_ms), group.mark_at(now_ms).is_some());
    group.age(&Age::Mark { at_ms: now_ms })
}

/// The numbers of the events that are there.
pub(in crate::raft) fn there(group: &AuditSmInner, of: Option<OrgId>) -> Vec<u64> {
    let events = group.shards.get(&key(of)).map(|s| &s.events);
    events.map_or_else(Vec::new, |e| e.iter().map(|e| e.sequence.0).collect())
}

/// All that may leave at `now_ms` does. Gives whose, and up to when.
pub(in crate::raft) fn leave(group: &mut AuditSmInner, now_ms: u64) -> Vec<(Option<Uuid>, u64)> {
    be_at(group, now_ms);
    let mut gone = Vec::new();
    loop {
        let may = group.removable_events(now_ms);
        if may.is_empty() {
            gone.sort_unstable();
            return gone;
        }
        for remove in may {
            assert!(group.age(&Age::Remove(remove)));
            gone.push((remove.of.map(|t| t.0), remove.to_ms));
        }
    }
}

fn sorted(all: &[(Option<OrgId>, u64)]) -> Vec<(Option<Uuid>, u64)> {
    let mut all: Vec<_> = all.iter().map(|(t, ms)| (t.map(|t| t.0), *ms)).collect();
    all.sort_unstable();
    all
}

/// A year after the first mark that comes after it, and not a millisecond earlier. Each stream
/// goes its own way, and its numbers go on.
#[test]
fn an_event_leaves_a_year_after_the_mark_that_follows_it() {
    let (mut group, one) = (group(), Some(tenant(1)));
    happens(&mut group, one, 2);
    happens(&mut group, None, 1);
    // It has no mark yet, however long ago that is.
    assert_eq!(leave(&mut group, day(3000)), []);
    assert!(mark(&mut group, day(3000)));
    let first = day(3000) + WINDOW_MS;
    happens(&mut group, one, 1);
    assert!(mark(&mut group, day(3001)));
    let over = first + day(365);
    assert_eq!(leave(&mut group, over - 1), []);
    assert_eq!(group.horizon_ms(one), 0);
    assert_eq!(
        leave(&mut group, over),
        sorted(&[(None, first), (one, first)])
    );
    assert_eq!((there(&group, one), there(&group, None)), (vec![3], vec![]));
    assert_eq!(
        (group.horizon_ms(one), group.horizon_ms(None)),
        (first, first)
    );
    assert_eq!(group.horizon_ms(Some(tenant(2))), 0);
    // The system's stream is empty now, and does not begin anew.
    happens(&mut group, None, 1);
    assert_eq!(there(&group, None), [2]);
    // Nothing goes twice.
    let again = RemoveEvents {
        of: one,
        to_ms: first,
        at_ms: over,
    };
    assert!(!group.age(&Age::Remove(again)));
    assert_eq!(there(&group, one), [3]);
}

/// A mark is above both clocks, or an event could be of a later time than the horizon says.
#[test]
fn a_mark_is_set_when_leader_and_nodes_agree() {
    let mut group = group();
    happens(&mut group, None, 1);
    let now = day(1000);
    for (leader, set) in [
        (now - WINDOW_MS - 1, None),
        (now + WINDOW_MS + 1, None),
        (now - WINDOW_MS, Some(now + WINDOW_MS)),
        (now + WINDOW_MS, Some(now + 2 * WINDOW_MS)),
    ] {
        assert_eq!(group.mark_at(leader), set);
    }
    assert!(!group.age(&Age::Mark {
        at_ms: now + WINDOW_MS + 1
    }));
    assert_eq!(group.last_mark_ms(), 0);
    assert!(mark(&mut group, now));
    // Once a day.
    assert!(!mark(&mut group, now + day(1) - 1));
    assert!(mark(&mut group, now + day(1)));
    // Nobody knows the time in a group of which no node has said anything.
    let mut alone = AuditSmInner::new();
    happens(&mut alone, None, 1);
    assert!(!alone.age(&Age::Mark { at_ms: now }));
    assert_eq!(alone.removable_events(u64::MAX), []);
}

/// What a leader says does not matter if most of the nodes are not there yet.
#[test]
fn no_clock_alone_takes_an_event_away() {
    let mut group = group();
    happens(&mut group, None, 1);
    assert!(mark(&mut group, day(1000)));
    let to_ms = day(1000) + WINDOW_MS;
    let early = RemoveEvents {
        of: None,
        to_ms,
        at_ms: day(9000),
    };
    assert!(!group.age(&Age::Remove(early)));
    be_at(&mut group, day(9000));
    let behind = RemoveEvents {
        at_ms: day(1001),
        ..early
    };
    assert!(!group.age(&Age::Remove(behind)));
    let other = RemoveEvents {
        to_ms: to_ms + 1,
        ..early
    };
    assert!(!group.age(&Age::Remove(other)));
    assert!(group.age(&Age::Remove(early)));
}

/// Whoever sets a lower limit cannot remove the record of that, nor of what they did earlier
/// that day.
#[test]
fn a_lower_limit_is_for_what_comes_after_it() {
    let (mut group, one) = (group(), Some(tenant(1)));
    let keep = |n| Age::Keep { kept_ms: day(n) };
    happens(&mut group, one, 1);
    assert!(!group.age(&keep(90 - 1)));
    // A slip of the pen would keep all that is there for good.
    assert!(!group.age(&keep(3654)));
    assert!(group.age(&keep(90)));
    assert_eq!(group.events_kept_ms(), day(90));
    happens(&mut group, one, 1);
    assert!(mark(&mut group, day(1000)));
    happens(&mut group, one, 1);
    assert!(mark(&mut group, day(1001)));
    happens(&mut group, one, 1);
    assert!(mark(&mut group, day(1002)));
    assert_eq!(leave(&mut group, day(1300)), []);
    assert_eq!(there(&group, one), [1, 2, 3, 4]);
    // The first mark goes after a year, and the others, whose time was over, with it.
    assert_eq!(leave(&mut group, day(1366)).len(), 3);
    assert_eq!(there(&group, one), [0; 0]);
}

/// The horizon goes from mark to mark: else it would say that events have left that are there.
#[test]
fn events_leave_from_the_front() {
    let mut group = group();
    for n in [1000, 1001] {
        happens(&mut group, None, 1);
        assert!(mark(&mut group, day(n)));
    }
    let now = day(3000);
    be_at(&mut group, now);
    let to = |n| RemoveEvents {
        of: None,
        to_ms: day(n) + WINDOW_MS,
        at_ms: now,
    };
    assert!(!group.age(&Age::Remove(to(1001))));
    assert_eq!(
        (there(&group, None), group.horizon_ms(None)),
        (vec![1, 2], 0)
    );
    assert!(group.age(&Age::Remove(to(1000))));
    assert!(group.age(&Age::Remove(to(1001))));
    assert_eq!(group.horizon_ms(None), to(1001).to_ms);
}

/// An admin is told of the ones that wait for longest, and of none before its time.
#[test]
fn the_longest_overdue_is_told() {
    let (mut group, one, two) = (group(), Some(tenant(1)), Some(tenant(2)));
    happens(&mut group, two, 1);
    assert!(mark(&mut group, day(1000)));
    happens(&mut group, one, 1);
    assert!(mark(&mut group, day(1001)));
    let over = day(1365) + WINDOW_MS;
    be_at(&mut group, over - 1);
    assert_eq!(group.overdue(), None);
    be_at(&mut group, day(3000));
    let (of, why) = (two, Stays::No);
    let first = Overdue {
        of,
        since_ms: over,
        why,
        by: None,
    };
    assert_eq!(group.overdue(), Some(first));
}

/// More counts for what is there, too.
#[test]
fn a_higher_limit_is_for_all() {
    let mut group = group();
    assert!(group.age(&Age::Keep { kept_ms: day(90) }));
    assert!(mark(&mut group, day(1000)));
    happens(&mut group, None, 1);
    assert!(mark(&mut group, day(1001)));
    assert!(group.age(&Age::Keep { kept_ms: day(3653) }));
    // And once promised it stays.
    assert!(group.age(&Age::Keep { kept_ms: day(90) }));
    let mark = day(1001) + WINDOW_MS;
    assert_eq!(leave(&mut group, mark + day(3653) - 1), []);
    assert_eq!(leave(&mut group, mark + day(3653)).len(), 1);
}

/// Six years or the limit, whichever is more, and the system's events as long as anybody's.
#[test]
fn hipaa_keeps_events_for_six_years() {
    let (mut group, one, two) = (group(), tenant(1), tenant(2));
    for of in [Some(one), Some(two), None] {
        happens(&mut group, of, 1);
    }
    assert!(mark(&mut group, day(1000)));
    assert_eq!(group.not_known_for_hipaa(&[one, two]), [one, two]);
    assert!(group.age(&Age::Hipaa(vec![one])));
    assert_eq!(group.not_known_for_hipaa(&[one, two]), [two]);
    // Another one does not take its place.
    assert!(group.age(&Age::Hipaa(vec![tenant(3)])));
    assert_eq!(group.not_known_for_hipaa(&[one, two]), [two]);
    let mark = day(1000) + WINDOW_MS;
    assert_eq!(
        leave(&mut group, mark + day(2192) - 1),
        sorted(&[(Some(two), mark)])
    );
    assert_eq!(
        leave(&mut group, mark + day(2192)),
        sorted(&[(None, mark), (Some(one), mark)])
    );
    // Ten years are more than six.
    happens(&mut group, Some(one), 1);
    assert!(group.age(&Age::Keep { kept_ms: day(3650) }));
    assert!(self::mark(&mut group, day(5000)));
    let mark = day(5000) + WINDOW_MS;
    assert_eq!(leave(&mut group, mark + day(3650) - 1), []);
    assert_eq!(leave(&mut group, mark + day(3650)).len(), 1);
}

/// A hold or a pipeline of one tenant keeps its events, and not another's. The system's may be about
/// it, so a hold keeps them, but no tenant's receiver ever gets them.
#[test]
fn a_hold_or_a_pipeline_keeps_events() {
    let (one, two) = (tenant(1), tenant(2));
    let hold = |since_ms| Change::Hold {
        tenant: one,
        by: HeldBy::Cluster,
        since_ms,
    };
    let pipeline = |on, after| Change::Pipeline {
        tenant: one,
        on,
        after,
    };
    for (keep, lift, why, keeps_the_systems) in [
        (hold(Some(5)), hold(None), Stays::Held, true),
        (
            pipeline(true, 0),
            pipeline(false, 1),
            Stays::Pipeline,
            false,
        ),
    ] {
        let mut group = group();
        for of in [Some(one), Some(two), None] {
            happens(&mut group, of, 1);
        }
        assert!(mark(&mut group, day(1000)));
        let mark = day(1000) + WINDOW_MS;
        group.operations.apply(&keep);
        be_at(&mut group, day(2000));
        let first = |group: &AuditSmInner| group.overdue().map(|o| (o.since_ms, o.why, o.by));
        let mut both = vec![(None, mark), (Some(two), mark)];
        let systems = keeps_the_systems.then(|| both.remove(0));
        assert_eq!(leave(&mut group, day(2000)), sorted(&both));
        assert_eq!(first(&group), Some((mark + day(365), why, Some(one))));
        group.operations.apply(&lift);
        assert_eq!(first(&group), Some((mark + day(365), Stays::No, None)));
        assert_eq!(
            leave(&mut group, day(2000)),
            sorted(
                &systems
                    .into_iter()
                    .chain([(Some(one), mark)])
                    .collect::<Vec<_>>()
            )
        );
        assert_eq!(group.overdue(), None);
    }
}

/// So much is never in one command, and what nothing needs any more is forgotten.
#[test]
fn a_year_of_marks_goes_in_steps() {
    let mut group = group();
    for n in 0..EVENT_REMOVALS as u128 + 3 {
        happens(&mut group, Some(tenant(n)), 1);
    }
    assert!(mark(&mut group, day(1000)));
    be_at(&mut group, day(2000));
    assert_eq!(group.removable_events(day(2000)).len(), EVENT_REMOVALS);
    assert_eq!(leave(&mut group, day(2000)).len(), EVENT_REMOVALS + 3);
    assert!(mark(&mut group, day(2000)));
    assert_eq!(group.ages.marks.len(), 1);
    // A day on which nothing happened has no mark in any stream.
    happens(&mut group, None, 1);
    assert!(mark(&mut group, day(2001)));
    assert!(mark(&mut group, day(2002)));
    assert_eq!(group.shards[&ShardKey::System].marks.len(), 1);
    assert_eq!(group.ages.marks.len(), 2);
}

/// `reached_ms` follows a leader whose clock is behind, for it takes no file that is ahead of it.
#[test]
fn a_leader_that_refuses_the_others_does_not_know_the_time() {
    let nodes = [1, 2, 3].map(NodeId);
    let now = Instant::now() + HEARD * 2;
    let ago = |s| now.checked_sub(Duration::from_secs(s)).unwrap();
    let agree = |heard: &[(u64, bool, u64)]| {
        let mut of = Heard::default();
        for (node, is_ahead, s) in heard {
            of.hear(ago(*s), NodeId(*node), *is_ahead);
        }
        of.agree(now, &nodes)
    };
    let (taken, ahead) = (false, true);
    assert!(!agree(&[]));
    assert!(!agree(&[(1, taken, 5)]));
    assert!(agree(&[(1, taken, 5), (2, taken, 119)]));
    // It was a while ago, or it is no node that counts.
    assert!(!agree(&[(1, taken, 5), (2, taken, 120)]));
    assert!(!agree(&[(1, taken, 5), (4, taken, 5)]));
    // One that is wrong itself does not stop the others.
    let one = [(1, taken, 5), (2, taken, 5), (3, taken, 5), (3, ahead, 1)];
    assert!(agree(&one));
    // They are refused, although each is let in from time to time.
    let all = [(1, taken, 5), (1, ahead, 60), (2, taken, 1), (2, ahead, 2)];
    assert!(!agree(&all));
    let long_ago = [(1, taken, 5), (1, ahead, 120), (2, taken, 1)];
    assert!(agree(&long_ago));
}
