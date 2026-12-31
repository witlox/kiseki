//! What makes the entries of a pin whole, and in which order they are made.

use super::*;
use kiseki_common::ids::SequenceNumber;

fn shard(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(n))
}

fn entry(of: u128, (start, end): (u8, u8), born_of: &[u128]) -> (ShardId, PinEntry) {
    let entry = PinEntry {
        asked: AskedPin {
            id: PinId::from_u128(1),
            tenant: OrgId(uuid::Uuid::from_u128(7)),
            namespace: NamespaceId(uuid::Uuid::from_u128(1)),
            ttl_ms: 1,
        },
        position: SequenceNumber(1),
        range: ([start; 32], [end; 32]),
        born_of: born_of.iter().copied().map(shard).collect(),
    };
    (shard(of), entry)
}

#[test]
fn a_pin_has_each_key_once() {
    let is_whole = |entries: &[_]| are_all(entries, &HashSet::new());
    let (low, high) = (entry(1, (0, 0x80), &[]), entry(2, (0x80, 0xff), &[1]));
    assert!(is_whole(&[high.clone(), low.clone()]));
    assert!(!is_whole(&[]));
    assert!(!is_whole(std::slice::from_ref(&low)));
    assert!(!is_whole(&[low.clone(), entry(2, (0x81, 0xff), &[])]));
    assert!(!is_whole(&[low.clone(), entry(2, (0x7f, 0xff), &[])]));
    assert!(!is_whole(&[low.clone(), low.clone(), high.clone()]));
    assert!(!is_whole(&[low, entry(2, (0x80, 0xfe), &[])]));
}

#[test]
fn a_pin_has_an_entry_where_the_rows_came_from() {
    let upper = entry(2, (0, 0xff), &[1]);
    let alone = std::slice::from_ref(&upper);
    assert!(!are_all(alone, &HashSet::new()));
    // It has neither keys nor counts any more.
    assert!(are_all(alone, &HashSet::from([shard(1)])));
    assert!(!are_all(alone, &HashSet::from([shard(3)])));
    // It has no keys any more.
    let lower = entry(1, (0, 0), &[]);
    assert!(are_all(&[upper, lower], &HashSet::new()));
    // It has none any more, but had some when the pin was made.
    let upper = entry(2, (0x80, 0xff), &[]);
    assert!(!are_all(&[upper], &HashSet::from([shard(1)])));
}

#[test]
fn who_gave_rows_away_has_its_entry_first() {
    let of = |pairs: &[(u128, &[u128])]| -> HashMap<ShardId, Vec<ShardId>> {
        let one =
            |(to, from): &(u128, &[u128])| (shard(*to), from.iter().copied().map(shard).collect());
        pairs.iter().map(one).collect()
    };
    let shards = |ids: &[u128]| ids.iter().copied().map(shard).collect::<Vec<_>>();
    let steps = |mapped: &[u128], came_from| in_order(&shards(mapped), &of(came_from));

    assert_eq!(steps(&[2, 1], &[]), [shards(&[2, 1])]);
    // 2 was split off 1, and 3 off 2. 4 has nothing to do with them.
    let split: &[(u128, &[u128])] = &[(2, &[1]), (3, &[2])];
    let one_by_one = [shards(&[1, 4]), shards(&[2]), shards(&[3])];
    assert_eq!(steps(&[1, 2, 3, 4], split), one_by_one);
    // 9 was split off 1, and merged into 3.
    let merged: &[(u128, &[u128])] = &[(3, &[9]), (9, &[1])];
    let ended_first = [shards(&[9]), shards(&[1]), shards(&[3])];
    assert_eq!(steps(&[1, 3], merged), ended_first);
    // Both were split off 9, and 9 was then merged into 2, which counts now for what 3 has.
    let of_one: &[(u128, &[u128])] = &[(2, &[9]), (3, &[9])];
    let counts_first = [shards(&[9]), shards(&[2]), shards(&[3])];
    assert_eq!(steps(&[2, 3], of_one), counts_first);
}

/// ADR-060 D4: a "yes" is good for the 10 s that a pin's chunks outlive it, less what the
/// answer may take.
#[test]
fn how_long_an_answer_about_a_pin_counts() {
    let (there, gone) = (PinId::from_u128(1), PinId::from_u128(2));
    let told = |ago_ms| {
        let told = Told::default();
        let at = Instant::now()
            .checked_sub(Duration::from_millis(ago_ms))
            .unwrap();
        *told.last.lock().unwrap() = Some((at, HashSet::from([there])));
        told
    };
    let now = Instant::now();
    assert_eq!(Told::default().says(there, now, false), None);
    assert_eq!(told(5_000).says(there, now, false), Some(true));
    assert_eq!(told(100).says(there, now, true), None);
    assert_eq!(told(9_000).says(there, now, false), None);
    // It may have been made since.
    assert_eq!(told(100).says(gone, now, false), None);
    assert_eq!(told(0).says(gone, now, false), Some(false));
}
