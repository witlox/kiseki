use super::super::ship::tests::There;
use super::super::ship::{Group as _, HandOver};
use super::super::tests::{record, tenant};
use super::*;

const NODE: NodeId = NodeId(7);
const HEAD: Head = Head {
    node: NODE,
    tenant: kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1)),
};

/// `count` files with a segment of two records each.
async fn handed(there: &There, count: u64) {
    for number in 1..=count {
        let records = [record(2 * number - 1), record(2 * number)];
        let (stored, bytes) = store(HEAD, &records, 0).unwrap();
        there.put(stored.object, bytes).await.unwrap();
        let mut told = handed_file(number);
        told.segments.push(stored);
        there.hand_over(told).await.unwrap();
    }
}

fn handed_file(number: u64) -> HandOver {
    super::super::ledger::tests::handed(number, Vec::new())
}

fn levels(there: &There) -> Vec<u8> {
    let state = there.0.lock().unwrap();
    let told = &state.ledger.of(tenant(1))[0];
    told.segments.iter().map(|s| s.level).collect()
}

/// A month of ten-second segments is a quarter of a million. The records are all there.
#[tokio::test]
async fn many_small_segments_become_a_few_large_ones() {
    let there = There::default();
    let count = 16 * 16 + 16 + 3;
    handed(&there, count).await;
    assert_eq!(round(NODE, &there, &there).await, Ok(16 + 1 + 1));
    assert_eq!(levels(&there), [2, 1, 0, 0, 0]);
    let wanted: Vec<_> = (1..=2 * count).map(record).collect();
    assert_eq!(there.records(tenant(1)), wanted);
    // And no bytes are left that nobody knows of.
    assert_eq!(there.0.lock().unwrap().objects.len(), 5);
    assert_eq!(round(NODE, &there, &there).await, Ok(0));
}

/// They were removed while they were merged: what was removed does not come back.
#[tokio::test]
async fn what_was_removed_meanwhile_does_not_come_back() {
    let there = There::default();
    handed(&there, 16).await;
    there.0.lock().unwrap().merge_refused = true;
    assert_eq!(round(NODE, &there, &there).await, Ok(0));
    assert_eq!(levels(&there), [0; 16]);
    assert_eq!(there.0.lock().unwrap().objects.len(), 16);
}

/// A segment that somebody changed is not made part of another.
#[tokio::test]
async fn a_changed_segment_is_not_merged() {
    let there = There::default();
    handed(&there, 16).await;
    {
        let mut state = there.0.lock().unwrap();
        let which = state.ledger.of(tenant(1))[0].segments[3].object.0;
        let (_, other) = store(HEAD, &[record(7)], 0).unwrap();
        state.objects.insert(which, other);
    }
    assert!(round(NODE, &there, &there).await.is_err());
    assert_eq!(levels(&there), [0; 16]);
}

fn first(segments: &[Stored]) -> Option<&[Stored]> {
    rows(segments).next()
}

/// One segment that is damaged keeps its own row, and no other: not of the same tenant, and
/// not of another one.
#[tokio::test]
async fn a_segment_that_cannot_be_read_stops_nobody_else() {
    let there = There::default();
    handed(&there, 48).await;
    {
        let mut state = there.0.lock().unwrap();
        let which = state.ledger.of(tenant(1))[0].segments[3].object.0;
        state.objects.remove(&which);
    }
    assert!(round(NODE, &there, &there).await.is_err());
    let mut wanted = vec![0; 16];
    wanted.extend([1, 1]);
    assert_eq!(levels(&there), wanted);
}

/// The sources are deleted when a loss of power cannot take the merged one away.
#[tokio::test]
async fn the_sources_stay_until_the_merged_one_is_safe() {
    let there = There::default();
    handed(&there, 16).await;
    there.0.lock().unwrap().unsettled = usize::MAX;
    assert!(round(NODE, &there, &there).await.is_err());
    assert_eq!(levels(&there), [0; 16]);
    assert_eq!(there.0.lock().unwrap().objects.len(), 17);
}

#[test]
fn only_what_lies_together_and_fits_is_merged() {
    let each = |n: u64| {
        let (stored, _) = store(HEAD, &[record(n)], 0).unwrap();
        stored
    };
    let row: Vec<_> = (1..=16).map(each).collect();
    assert_eq!(first(&row), Some(row.as_slice()));
    assert_eq!(first(&row[1..]), None);
    let with = |at: usize, change: fn(&mut Stored)| {
        let mut row = row.clone();
        change(&mut row[at]);
        first(&row).is_some()
    };
    assert!(with(3, |s| s.bytes = 9));
    assert!(!with(3, |s| s.level = 1), "another level between them");
    assert!(!with(3, |s| s.records = RECORDS_MAX), "too many");
    assert!(!with(3, |s| s.sequences = (90, 91)), "out of order");
    let mut last = row.clone();
    for stored in &mut last {
        stored.level = LEVEL_MAX;
    }
    assert_eq!(first(&last), None);
}

#[test]
fn a_segment_of_another_is_told() {
    let (stored, bytes) = store(HEAD, &[record(1)], 0).unwrap();
    assert!(checked(HEAD, &stored, bytes.clone()).is_ok());
    let other = Head {
        node: NodeId(8),
        ..HEAD
    };
    assert!(checked(other, &stored, bytes).is_err());
}

/// As many tenants as are looked at in one go have something that cannot be read. The
/// others are merged all the same.
#[tokio::test]
async fn many_segments_that_cannot_be_read_stop_nobody_else() {
    let there = There::default();
    let tenants = 100;
    for number in 1..=16 {
        let mut told = handed_file(number);
        for owner in 1..=tenants {
            let head = Head {
                tenant: tenant(owner),
                ..HEAD
            };
            let mut one = record(number);
            one.tenant = tenant(owner);
            let (stored, bytes) = store(head, &[one], 0).unwrap();
            if owner > 90 {
                there.put(stored.object, bytes).await.unwrap();
            }
            told.segments.push(stored);
        }
        there.hand_over(told).await.unwrap();
    }
    assert!(round(NODE, &there, &there).await.is_err());
    let state = there.0.lock().unwrap();
    let count = |owner| state.ledger.of(tenant(owner))[0].segments.len();
    assert_eq!((count(90), count(91), count(100)), (16, 1, 1));
}

/// The group does not take one of them now.
#[tokio::test]
async fn a_row_that_is_not_replaced_stops_nobody_else() {
    let there = There::default();
    handed(&there, 32).await;
    there.0.lock().unwrap().deletes_fail = 1;
    assert!(round(NODE, &there, &there).await.is_err());
    assert_eq!(levels(&there), [1, 1]);
    // The one that was not deleted stays, and no other.
    assert_eq!(there.0.lock().unwrap().objects.len(), 3);
}
