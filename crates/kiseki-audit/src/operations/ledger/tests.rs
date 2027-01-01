use super::super::tests::{record, tenant};
use super::*;

pub const NODE: NodeId = NodeId(7);

pub fn of(owner: u128, sequence: u64) -> Record {
    Record {
        tenant: tenant(owner),
        ..record(sequence)
    }
}

pub fn segment(owner: u128, sequences: (u64, u64)) -> Stored {
    Stored {
        tenant: tenant(owner),
        object: CompositionId(Uuid::from_u128(u128::from(sequences.0) << 64 | owner)),
        hash: [0; 32],
        ended_ms: sequences,
        sequences,
        level: 0,
        records: sequences.1 + 1 - sequences.0,
        bytes: 100,
    }
}

pub const SPOOL: Uuid = Uuid::from_u128(70);

pub const fn start(count: u64) -> Start {
    Start {
        spool: SPOOL,
        before: count.checked_sub(2),
        // The records of the second start begin with 1000.
        incarnation: count - 1,
    }
}

const fn file(number: u64) -> FileId {
    FileId {
        start: start(1),
        number,
    }
}

/// File `number`, which follows the one before it.
pub fn handed(number: u64, segments: Vec<Stored>) -> HandOver {
    HandOver {
        node: NODE,
        after: (number > 1).then(|| file(number - 1)),
        file: file(number),
        complete_to_ms: number * 10,
        ended: false,
        damaged: false,
        segments,
        left: Vec::new(),
        lost: Vec::new(),
        missing_ms: None,
    }
}

fn lost(from_ms: u64, to_ms: u64) -> Lost {
    Lost {
        tenant: tenant(1),
        from_ms,
        to_ms,
        count: 2,
    }
}

#[test]
fn files_are_taken_in_order_and_once() {
    let mut ledger = Ledger::default();
    let first = handed(1, vec![segment(1, (1, 5))]);
    ledger.hand_over(&first).unwrap();
    // Again, because the answer was lost.
    ledger.hand_over(&first).unwrap();
    // One was left out, and one is late.
    assert_eq!(ledger.hand_over(&handed(3, vec![])), Err(NotNext));
    let second = handed(2, vec![segment(1, (6, 9)), segment(2, (1, 1))]);
    ledger.hand_over(&second).unwrap();
    assert_eq!(ledger.hand_over(&first), Err(NotNext));
    let position = ledger.position(NODE, start(1));
    assert_eq!(
        (position.last, position.complete_to_ms),
        (Some(file(2)), 20)
    );
    let told = &ledger.of(tenant(1))[0];
    assert_eq!(told.segments, [segment(1, (1, 5)), segment(1, (6, 9))]);
    assert_eq!(ledger.of(tenant(2))[0].segments, [segment(2, (1, 1))]);
    // Another node goes its own way.
    let other = HandOver {
        node: NodeId(8),
        ..first
    };
    ledger.hand_over(&other).unwrap();
    assert_eq!(ledger.of(tenant(1)).len(), 2);
}

#[test]
fn a_record_of_a_begun_request_stays_until_a_segment_has_it() {
    let mut ledger = Ledger::default();
    let records = [of(1, 4), of(1, 6), of(2, 4)];
    assert_eq!(ledger.begun(NODE, SPOOL, &records), []);
    ledger
        .hand_over(&handed(1, vec![segment(1, (1, 5))]))
        .unwrap();
    assert_eq!(ledger.of(tenant(1))[0].begun, [of(1, 6)]);
    assert_eq!(ledger.of(tenant(2))[0].begun, [of(2, 4)]);
    // Carried out late: the segment has it already.
    assert_eq!(ledger.begun(NODE, SPOOL, &[of(1, 4)]), []);
    assert_eq!(ledger.of(tenant(1))[0].begun, [of(1, 6)]);
    // Those of an earlier start are what the node asks for.
    assert_eq!(ledger.position(NODE, start(1)).begun, []);
    let position = ledger.position(NODE, start(2));
    assert_eq!(position.begun, [(SPOOL, of(1, 6)), (SPOOL, of(2, 4))]);
}

/// Otherwise a cluster that cannot store segments would fill every voter's memory; and one
/// tenant would shut the others out.
#[test]
fn the_group_takes_so_many_begun_requests_and_not_all_of_one_tenant() {
    let mut ledger = Ledger::default();
    let each = size(&of(1, 1));
    let mut took = 0;
    while ledger.begun(NODE, SPOOL, &[of(1, took + 1)]).is_empty() {
        took += 1;
    }
    assert!(took * each >= BEGUN_MAX / 2, "{took} of {each}");
    assert!((took - 1) * each < BEGUN_MAX / 2, "{took} of {each}");
    // One is refused, and the other is not.
    let refused = ledger.begun(NODE, SPOOL, &[of(1, 900), of(2, 1)]);
    assert_eq!(refused, [tenant(1)]);
    assert_eq!(ledger.of(tenant(2))[0].begun, [of(2, 1)]);
    // More than there is at once.
    let many: Vec<_> = (1..=BEGUN_MAX / each).map(|n| of(3, n)).collect();
    assert_eq!(ledger.begun(NODE, SPOOL, &many), [tenant(3)]);
    assert_eq!(ledger.of(tenant(3))[0].begun, []);
    // A segment makes room.
    ledger
        .hand_over(&handed(1, vec![segment(1, (1, took))]))
        .unwrap();
    assert_eq!(ledger.begun(NODE, SPOOL, &[of(1, took + 1)]), []);
    assert_eq!(ledger.begun[&tenant(1).0], each);
}

#[test]
fn segments_are_merged_where_they_are_or_not_at_all() {
    let mut ledger = Ledger::default();
    let each = [(1, 5), (6, 9), (10, 11), (12, 12)].map(|s| segment(1, s));
    for (number, stored) in (1..).zip(each) {
        ledger.hand_over(&handed(number, vec![stored])).unwrap();
    }
    let into = Stored {
        object: CompositionId(Uuid::from_u128(99)),
        ..segment(1, (6, 11))
    };
    let of = |which: &[usize]| which.iter().map(|i| each[*i].object).collect::<Vec<_>>();
    for wrong in [vec![], of(&[1, 3]), of(&[2, 1]), of(&[3, 0])] {
        assert!(!ledger.merge(NODE, &wrong, &into), "{wrong:?}");
    }
    let theirs = Stored {
        tenant: tenant(2),
        ..into
    };
    assert!(!ledger.merge(NODE, &of(&[1, 2]), &theirs));
    assert!(!ledger.merge(NodeId(8), &of(&[1, 2]), &into));
    assert_eq!(ledger.of(tenant(1))[0].segments, each);
    assert!(ledger.merge(NODE, &of(&[1, 2]), &into));
    assert_eq!(ledger.of(tenant(1))[0].segments, [each[0], into, each[3]]);
}

/// A tenant without room loses something every few seconds, for a month.
#[test]
fn gaps_that_follow_each_other_are_one() {
    let mut ledger = Ledger::default();
    let far = 25 + ONE_GAP_MS + 1;
    let gaps = [lost(10, 20), lost(21, 25), lost(far, far + 1)];
    for (number, gap) in (1..).zip(gaps) {
        let file = HandOver {
            lost: vec![gap],
            missing_ms: Some((number, number + 1)),
            ..handed(number, vec![])
        };
        ledger.hand_over(&file).unwrap();
    }
    let told = &ledger.of(tenant(1))[0];
    let first = Lost {
        count: 4,
        ..lost(10, 25)
    };
    assert_eq!(told.lost, [first, lost(far, far + 1)]);
    // Each from the last millisecond of which all was thought to be known.
    assert_eq!(told.missing_ms, [(0, 2), (1, 3), (2, 4)]);
    // Everybody learns of a crash, also who has nothing there.
    assert_eq!(ledger.of(tenant(9))[0].missing_ms.len(), 3);
}

/// The group's snapshot is JSON.
#[test]
fn a_snapshot_has_all_of_it() {
    let mut ledger = Ledger::default();
    ledger.begun(NODE, SPOOL, &[of(1, 9)]);
    let file = HandOver {
        lost: vec![lost(1, 2)],
        missing_ms: Some((1, 2)),
        ..handed(1, vec![segment(1, (1, 5))])
    };
    ledger.hand_over(&file).unwrap();
    let bytes = serde_json::to_vec(&ledger).unwrap();
    assert_eq!(serde_json::from_slice::<Ledger>(&bytes).unwrap(), ledger);
}

/// The answer to a command can get lost, and the node gives it again.
#[test]
fn a_command_that_is_repeated_changes_nothing_more() {
    let mut ledger = Ledger::default();
    let begun = [of(1, 6), of(1, 7)];
    assert_eq!(ledger.begun(NODE, SPOOL, &begun), []);
    let once = ledger.clone();
    assert_eq!(ledger.begun(NODE, SPOOL, &begun), []);
    assert_eq!(ledger, once);

    let each = [segment(1, (1, 2)), segment(1, (3, 4))];
    for (number, stored) in (1..).zip(each) {
        ledger.hand_over(&handed(number, vec![stored])).unwrap();
    }
    let into = Stored {
        object: CompositionId(Uuid::from_u128(99)),
        ..segment(1, (1, 4))
    };
    let from = each.map(|s| s.object);
    assert!(ledger.merge(NODE, &from, &into));
    let once = ledger.clone();
    // A "no" would have the node delete what the list names now.
    assert!(ledger.merge(NODE, &from, &into));
    assert_eq!(ledger, once);
}

/// One node could name any tenant.
#[test]
fn one_node_leaves_room_for_the_others() {
    let mut ledger = Ledger::default();
    let mut took = 0;
    while ledger.begun(NODE, SPOOL, &[of(took + 1, 1)]).is_empty() {
        took += 1;
    }
    let there = u64::try_from(took).unwrap() * size(&of(1, 1));
    assert!((BEGUN_MAX / 2..BEGUN_MAX).contains(&there), "{there}");
    let other = Uuid::from_u128(80);
    assert_eq!(ledger.begun(NodeId(8), other, &[of(1, 1)]), []);
    // A file makes room, also at the node.
    let first = handed(1, (1..=took).map(|t| segment(t, (1, 1))).collect());
    ledger.hand_over(&first).unwrap();
    assert_eq!(ledger.nodes[&NODE.0].begun, 0);
    assert_eq!(ledger.begun(NODE, SPOOL, &[of(took + 1, 1)]), []);
}

/// What is counted when it comes is what is given back when it goes.
#[test]
fn a_record_that_is_twice_in_a_command_counts_once() {
    let mut ledger = Ledger::default();
    assert_eq!(ledger.begun(NODE, SPOOL, &[of(1, 6), of(1, 6)]), []);
    assert_eq!(ledger.begun[&tenant(1).0], size(&of(1, 6)));
    assert_eq!(ledger.nodes[&NODE.0].begun, size(&of(1, 6)));
}

/// A disk was replaced and the clock is behind: the new spool gives numbers again.
#[test]
fn the_numbers_of_another_spool_are_other_numbers() {
    let mut ledger = Ledger::default();
    ledger.begun(NODE, SPOOL, &[of(1, 7)]);
    let first = handed(1, vec![segment(1, (1, 5))]);
    ledger.hand_over(&first).unwrap();
    let new = Start {
        spool: Uuid::from_u128(71),
        ..start(1)
    };
    // The segment has a record 3, and not this one.
    assert_eq!(ledger.begun(NODE, new.spool, &[of(1, 3)]), []);
    let position = ledger.position(NODE, new);
    assert_eq!((position.taken, position.last), (None, Some(file(1))));
    assert_eq!(position.begun, [(SPOOL, of(1, 7))]);
    // Its first file has what the old one lost.
    let next = HandOver {
        after: Some(file(1)),
        file: FileId {
            start: new,
            number: 1,
        },
        left: vec![segment(1, (7, 7))],
        ..handed(1, vec![segment(1, (1, 2))])
    };
    ledger.hand_over(&next).unwrap();
    let told = &ledger.of(tenant(1))[0];
    assert_eq!(told.begun, [of(1, 3)]);
    // In the order of their time, which is the number here.
    let all = [(1, 2), (1, 5), (7, 7)].map(|s| segment(1, s));
    assert_eq!(told.segments, all);
}

/// A loss of power can bring back files that were removed.
#[test]
fn a_file_that_was_taken_is_not_taken_after_a_later_one() {
    let mut ledger = Ledger::default();
    for number in 1..=3 {
        let segments = vec![segment(1, (number, number))];
        ledger.hand_over(&handed(number, segments)).unwrap();
    }
    let before = ledger.clone();
    let again = HandOver {
        after: Some(file(3)),
        ..handed(2, vec![segment(1, (2, 2))])
    };
    assert_eq!(ledger.hand_over(&again), Err(NotNext));
    assert_eq!(ledger, before);
    assert_eq!(ledger.position(NODE, start(1)).taken, Some((0, 3)));
}

/// The group had the record, and the node's copy was in the part that cannot be read.
#[test]
fn a_begun_record_between_two_segments_stays() {
    let mut ledger = Ledger::default();
    ledger.begun(NODE, SPOOL, &[of(1, 6)]);
    for (number, sequences) in [(1, (1, 5)), (2, (7, 9))] {
        let file = handed(number, vec![segment(1, sequences)]);
        ledger.hand_over(&file).unwrap();
    }
    assert_eq!(ledger.of(tenant(1))[0].begun, [of(1, 6)]);
}

/// A segment frees the begun records of its own spool, by their numbers.
#[test]
fn a_segment_frees_nothing_of_another_spool() {
    let mut ledger = Ledger::default();
    ledger.hand_over(&handed(1, vec![])).unwrap();
    // It comes late: the start that has it is over.
    let other = Uuid::from_u128(71);
    ledger.begun(NODE, other, &[of(1, 3)]);
    ledger
        .hand_over(&handed(2, vec![segment(1, (1, 5))]))
        .unwrap();
    assert_eq!(ledger.of(tenant(1))[0].begun, [of(1, 3)]);
}

fn gone(ledger: &Ledger, node: NodeId) -> Gone {
    super::super::ship::close(node, &ledger.remains(node).unwrap(), 500, 500).0
}

/// It may have handed over what the gap would say is lost.
#[test]
fn a_node_that_was_heard_of_meanwhile_is_not_gone() {
    let mut ledger = Ledger::default();
    ledger.hand_over(&handed(1, vec![])).unwrap();
    let old = gone(&ledger, NODE);
    ledger.hand_over(&handed(2, vec![])).unwrap();
    let before = ledger.clone();
    assert!(!ledger.gone(&old));
    assert_eq!(ledger, before);
    let old = gone(&ledger, NODE);
    ledger.begun(NODE, SPOOL, &[of(1, 4)]);
    let before = ledger.clone();
    assert!(!ledger.gone(&old));
    assert_eq!(ledger, before);
    let now = gone(&ledger, NODE);
    assert!(ledger.gone(&now));
    // One that is on its way for so long is not lost either.
    ledger.begun(NODE, SPOOL, &[of(1, 5)]);
    assert_eq!(ledger.remains(NODE).unwrap().begun, [(SPOOL, of(1, 5))]);
}

#[test]
fn a_node_that_is_gone_takes_no_room() {
    let mut ledger = Ledger::default();
    ledger.begun(NodeId(8), SPOOL, &[of(1, 1)]);
    let before = ledger.begun.clone();
    ledger.begun(NODE, SPOOL, &[of(1, 4), of(2, 4)]);
    let now = gone(&ledger, NODE);
    assert_eq!(now.left.len(), 2);
    assert!(ledger.gone(&now));
    assert_eq!(ledger.begun, before);
    assert_eq!(ledger.nodes[&NODE.0].begun, 0);
}

/// It never reached the group.
#[test]
fn a_node_that_nobody_heard_of_leaves_a_gap() {
    let mut ledger = Ledger::default();
    let now = gone(&ledger, NODE);
    assert!(ledger.gone(&now));
    assert_eq!(ledger.of(tenant(1))[0].missing_ms, [(0, 500)]);
    assert_eq!(ledger.remains(NODE), None);
}

/// Whoever reads the log is told of a node that never handed anything over: what was done there
/// is not in it.
#[test]
fn a_node_that_never_said_anything_is_told_of() {
    let mut ledger = Ledger::default();
    ledger.hand_over(&handed(1, vec![])).unwrap();
    let members = [1, NODE.0, 9];
    let told = ledger.of_all(tenant(1), members);
    let nodes = told.iter().map(|t| (t.node.0, t.complete_to_ms > 0));
    let nodes: Vec<_> = nodes.collect();
    assert_eq!(nodes, [(1, false), (NODE.0, true), (9, false)]);
}
