use super::super::tests::tenant;
use super::*;

const TB: u64 = 1_000_000_000_000;

fn filled(taken: u64, total: u64) -> Filled {
    Filled {
        device: [7; 16],
        taken,
        total,
        room: Room {
            capacity: total,
            stored_percent: 300,
        },
    }
}

fn listed(nodes: &[u64], kept: &[(u128, u64)]) -> Listed {
    let kept = kept.iter().map(|(t, bytes)| (tenant(*t).0, *bytes));
    Listed {
        nodes: nodes.iter().map(|id| (*id, Some(7 * id))).collect(),
        kept: kept.collect(),
    }
}

fn these(tenants: &[u128]) -> Full {
    let tenants = tenants.iter().copied().map(tenant);
    Full::These(tenants.collect())
}

const SECOND: Duration = Duration::from_secs(1);

/// The fullest device of all counts, for everybody, and it does not go on and off.
#[tokio::test]
async fn nobody_gets_a_place_when_one_device_is_full() {
    let (now, all) = (Instant::now(), listed(&[1, 2, 3], &[]));
    let mut fills = Fills::default();
    fills.hear(now, NodeId(1), filled(0, TB));
    fills.hear(now, NodeId(2), filled(0, 0));
    let mut with = |part: u64| {
        fills.hear(now, NodeId(3), filled(TB / 1000 * part, TB));
        fills.places(now, NodeId(1), &all).full
    };
    assert_eq!(with(89), Some(these(&[])));
    assert_eq!(with(90), Some(Full::All));
    assert_eq!(with(85), Some(Full::All));
    assert_eq!(with(84), Some(these(&[])));
    assert_eq!(with(89), Some(these(&[])));
}

/// One that has just begun to lead does not say that there is room when it does not know.
#[tokio::test]
async fn a_new_leader_waits_for_all_nodes_and_not_for_ever() {
    let (now, all) = (Instant::now(), listed(&[1, 2, 3], &[]));
    let mut fills = Fills::default();
    let of = |fills: &mut Fills, at| {
        fills.hear(at, NodeId(1), filled(0, TB));
        fills.hear(at, NodeId(2), filled(0, TB));
        fills.places(at, NodeId(1), &all).full
    };
    assert_eq!(of(&mut fills, now), None);
    // What it does know is enough for that.
    fills.hear(now, NodeId(2), filled(TB, TB));
    assert_eq!(fills.places(now, NodeId(1), &all).full, Some(Full::All));
    assert_eq!(of(&mut fills, now + SECOND), None);
    assert_eq!(of(&mut fills, now + 59 * SECOND), None);
    assert_eq!(of(&mut fills, now + 60 * SECOND), Some(these(&[])));
    // It did not lead for a while, and does again.
    assert_eq!(of(&mut fills, now + 200 * SECOND), None);
    fills.hear(now + 201 * SECOND, NodeId(3), filled(0, TB));
    assert_eq!(
        fills.places(now + 201 * SECOND, NodeId(1), &all).full,
        Some(these(&[]))
    );
}

/// A node that died when it was full does not stop the others for ever.
#[tokio::test]
async fn the_word_of_a_node_that_is_away_gets_old() {
    let (now, all) = (Instant::now(), listed(&[1, 2], &[]));
    let mut fills = Fills::default();
    fills.hear(now, NodeId(1), filled(TB, TB));
    for second in (0..=60).step_by(10) {
        let at = now + second * SECOND;
        fills.hear(at, NodeId(2), filled(0, TB));
        let full = fills.places(at, NodeId(1), &all).full;
        let expected = if second < 60 {
            Some(Full::All)
        } else {
            Some(these(&[]))
        };
        assert_eq!(full, expected, "{second}");
    }
}

/// `I-A8`: a hold keeps records for ever, and leaves room for others.
#[tokio::test]
async fn a_tenant_with_a_hold_gets_half_of_what_is_free() {
    let now = Instant::now();
    let mut fills = Fills::default();
    for node in [1, 2, 3] {
        fills.hear(now, NodeId(node), filled(0, TB));
    }
    // Three copies on three nodes: 80 GB of a terabyte.
    let part = 80_000_000_000;
    let mut without =
        |kept: &[(u128, u64)]| fills.places(now, NodeId(1), &listed(&[1, 2, 3], kept)).full;
    assert_eq!(without(&[(1, part / 2 - 1)]), Some(these(&[])));
    assert_eq!(without(&[(1, part / 2)]), Some(these(&[1])));
    // The next one gets a place, and the first none.
    assert_eq!(without(&[(1, part / 2), (2, 0)]), Some(these(&[1])));
    assert_eq!(
        without(&[(1, part / 2), (2, part / 4)]),
        Some(these(&[1, 2]))
    );
    // One of them is away, and has room all the same.
    let mut two = Fills::default();
    two.hear(now - LASTS, NodeId(1), filled(0, TB));
    two.hear(now, NodeId(1), filled(0, TB));
    let kept = listed(&[1, 2, 3], &[(1, part / 2 - 1)]);
    two.since = Some(now - LASTS);
    assert_eq!(two.places(now, NodeId(1), &kept).full, Some(these(&[])));
    // Nothing is free: what is not kept gets a place all the same.
    assert_eq!(without(&[(1, 2 * part), (2, 0)]), Some(these(&[1, 2])));
}

/// Every node writes to the disks of all.
#[tokio::test]
async fn the_smallest_node_is_told_when_all_have_said_what_they_have() {
    let now = Instant::now();
    let mut fills = Fills::default();
    let of = |capacity| Room {
        capacity,
        stored_percent: 300,
    };
    fills.hear(now, NodeId(1), filled(0, 4 * TB));
    let all = listed(&[1, 2], &[]);
    assert_eq!(fills.places(now, NodeId(1), &all).smallest, None);
    fills.hear(now, NodeId(2), filled(0, TB));
    assert_eq!(fills.places(now, NodeId(1), &all).smallest, Some(of(TB)));
    // What the group goes by for whoever asks.
    assert_eq!(fills.places(now, NodeId(2), &all).known, Some(14));
    assert_eq!(fills.places(now, NodeId(3), &all).known, None);
    // One that is away is as large as it was, until it is taken out.
    let later = now + 100 * SECOND;
    fills.hear(later, NodeId(1), filled(0, 4 * TB));
    assert_eq!(fills.places(later, NodeId(1), &all).smallest, Some(of(TB)));
    let without = listed(&[1], &[]);
    assert_eq!(
        fills.places(later, NodeId(1), &without).smallest,
        Some(of(4 * TB))
    );
    // One that does not know its size says nothing about it.
    fills.hear(later, NodeId(3), filled(0, 0));
    assert_eq!(
        fills.places(later, NodeId(1), &without).smallest,
        Some(of(4 * TB))
    );
}

#[test]
fn the_spool_has_room_for_the_next_tenant() {
    const PLENTY: u64 = u64::MAX;
    let mut there = InSpool::default();
    let records = |of: &[(u128, u64)]| of.iter().map(|(t, n)| (tenant(*t).0, *n)).collect();
    there.add((1, 1), 400, &records(&[(1, 3), (2, 1)]));
    there.add((1, 2), 100, &records(&[(1, 1)]));
    let room = |may_take, disk_free| SpoolRoom {
        may_take,
        disk_free,
    };
    let of = |there: &InSpool, all, room| there.full(all, room);
    // The first has 400, the second 100, and of 1000 nine tenths count.
    assert_eq!(of(&there, 500, room(1000, PLENTY)), these(&[1]));
    assert_eq!(of(&there, 499, room(1000, PLENTY)), these(&[]));
    assert_eq!(of(&there, 800, room(1000, PLENTY)), these(&[1, 2]));
    assert_eq!(of(&there, 900, room(1000, PLENTY)), Full::All);
    // The disk has less than the rules say.
    assert_eq!(of(&there, 500, room(PLENTY, 100)), these(&[1, 2]));
    assert_eq!(of(&there, 500, room(PLENTY, 0)), Full::All);
    // The first file was handed over.
    there.keep(&HashSet::from([(1, 2)]));
    assert_eq!(of(&there, 800, room(1000, PLENTY)), these(&[1]));
    there.keep(&HashSet::new());
    assert_eq!(of(&there, 899, room(1000, PLENTY)), these(&[]));
}
