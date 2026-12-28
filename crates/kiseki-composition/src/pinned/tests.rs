use super::*;
use crate::composition::CompositionStore;
use crate::look::{Below, Look, Looked};
use crate::naming::testing::{key, sealed, token};
use crate::persistent::{HydrationBatch, NameOp};
use kiseki_common::ids::OrgId;
use kiseki_log::pins::AskedPin;

const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const LOW: ShardId = ShardId(uuid::Uuid::from_u128(10));
/// The namespace's own shard, which is not in its map.
const OWN: ShardId = ShardId(uuid::Uuid::from_u128(1));
const HIGH: ShardId = ShardId(uuid::Uuid::from_u128(11));
/// Where the keys of `LOW` end and those of `HIGH` begin.
const MIDDLE: [u8; 32] = {
    let mut key = [0; 32];
    key[0] = 0x80;
    key
};

fn seq(n: u64) -> SequenceNumber {
    SequenceNumber(n)
}

fn id(n: u128) -> CompositionId {
    CompositionId(uuid::Uuid::from_u128(n))
}

/// The `n`th name whose key the shard has.
fn name_in(shard: ShardId, n: usize) -> String {
    let range = range_of(shard);
    let names = (0..).map(|i| format!("f{i}"));
    let mut its = names.filter(|name| is_in(&token(NS, name).0, &range));
    its.nth(n).unwrap()
}

fn range_of(shard: ShardId) -> KeyRange {
    if shard == LOW {
        ([0; 32], MIDDLE)
    } else {
        (MIDDLE, [0xff; 32])
    }
}

fn entry(shard: ShardId, position: u64) -> (ShardId, PinEntry) {
    let entry = PinEntry {
        asked: AskedPin {
            id: uuid::Uuid::from_u128(1),
            tenant: OrgId(uuid::Uuid::from_u128(1)),
            namespace: NS,
            ttl_ms: 1,
        },
        position: seq(position),
        range: range_of(shard),
        born_of: Vec::new(),
    };
    (shard, entry)
}

/// A row with this name, and as many bytes as say which version it is.
fn row(n: u128, name: &str, size: u64) -> Composition {
    Composition {
        id: id(n),
        tenant_id: OrgId(uuid::Uuid::from_u128(1)),
        namespace_id: NS,
        shard_id: LOW,
        chunks: Vec::new(),
        version: 1,
        size,
        has_inline_data: false,
        content_type: None,
        chunk_plaintext_lens: Vec::new(),
        chunk_locations: Vec::new(),
        node: crate::node::Node::default(),
        hashed_key: token(NS, name).0,
        refs_in: None,
    }
}

fn put(row: Composition, name: &str) -> (Vec<Composition>, Vec<NameOp>) {
    let bind = NameOp::Bind {
        ns: NS,
        name: sealed(NS, name),
        id: row.id,
        file: row.id,
        seq: None,
    };
    (vec![row], vec![bind])
}

fn apply(store: &CompositionStore, shard: ShardId, at: u64, what: (Vec<Composition>, Vec<NameOp>)) {
    let mut batch = HydrationBatch::advance(shard, seq(at));
    (batch.puts, batch.name_ops) = what;
    let done = store.with_storage_locked(|s| s.apply_hydration_batch(batch));
    done.unwrap();
}

fn store() -> CompositionStore {
    let store = CompositionStore::new();
    store.check_name_key(NS, &key(), true).unwrap();
    store
}

/// Keep the state where the shard is now.
fn hold(store: &CompositionStore, shard: ShardId, at: u64) {
    let pins = [entry(shard, at).1];
    let held =
        store.with_storage_locked(|s| store.pinned().hold(shard, seq(at), &pins, Time::now(), s));
    assert_eq!(held.unwrap(), None);
}

fn both(store: &CompositionStore, low: u64, high: u64) -> PinnedView {
    PinnedView::of(store.pinned(), OWN, &[entry(LOW, low), entry(HIGH, high)]).unwrap()
}

fn all(store: &CompositionStore, pin: &PinnedView, seen: &JudgedBy) -> Looked<Below> {
    let below = store.look_below_pinned(pin, NS, "", seen, &key());
    below.unwrap()
}

/// The names and versions in a listing.
fn listed(looked: Looked<Below>) -> Vec<(String, u64)> {
    let Looked::All(below) = looked else {
        panic!("the pin has not got all of it: {looked:?}");
    };
    let things = below.things.into_iter();
    things
        .map(|(name, there)| (name, there.object.size))
        .collect()
}

fn look(store: &CompositionStore, pin: &PinnedView, name: &str) -> Option<u64> {
    let looked = store.look_pinned(pin, NS, name, &JudgedBy::default(), &key());
    let Looked::All(look) = looked.unwrap() else {
        panic!("the pin has not got all of it");
    };
    let Look { there, .. } = *look;
    there.map(|there| there.object.size)
}

/// The store goes on between the states of the two shards: each row is as its own shard's
/// state has it.
#[test]
fn a_row_is_as_its_own_shard_had_it() {
    let store = store();
    let (low, high) = (name_in(LOW, 0), name_in(HIGH, 0));
    apply(&store, LOW, 1, put(row(1, &low, 1), &low));
    apply(&store, HIGH, 1, put(row(2, &high, 1), &high));
    hold(&store, LOW, 1);
    // The state of the other shard has the second version of both, and one more.
    let more = name_in(LOW, 1);
    apply(&store, LOW, 2, put(row(1, &low, 2), &low));
    apply(&store, LOW, 3, put(row(3, &more, 2), &more));
    apply(&store, HIGH, 2, put(row(2, &high, 2), &high));
    hold(&store, HIGH, 2);
    apply(&store, HIGH, 3, put(row(2, &high, 3), &high));

    let pin = both(&store, 1, 2);
    assert_eq!(look(&store, &pin, &low), Some(1));
    assert_eq!(look(&store, &pin, &high), Some(2));
    assert_eq!(look(&store, &pin, &more), None);
    let mut want = vec![(low.clone(), 1), (high.clone(), 2)];
    want.sort();
    assert_eq!(listed(all(&store, &pin, &JudgedBy::default())), want);
    let by_id = |n| pin.object(id(n)).unwrap();
    let (object, name) = by_id(1).unwrap();
    assert_eq!((object.size, name.unwrap().name), (1, sealed(NS, &low)));
    assert_eq!(by_id(2).unwrap().0.size, 2);
    assert!(by_id(3).is_none());

    let nowhere = PinnedView::of(store.pinned(), OWN, &[entry(LOW, 1), entry(HIGH, 3)]);
    assert!(nowhere.is_none(), "no state was kept at 3");
}

/// A shard's log wrote rows that another one has by now: they are the other one's.
#[test]
fn a_row_outside_the_range_of_the_entry_does_not_count() {
    let store = store();
    let (low, high) = (name_in(LOW, 0), name_in(HIGH, 0));
    apply(&store, LOW, 1, put(row(1, &low, 1), &low));
    apply(&store, LOW, 2, put(row(2, &high, 1), &high));
    hold(&store, LOW, 2);
    hold(&store, HIGH, 0);
    let pin = both(&store, 2, 0);
    assert_eq!(look(&store, &pin, &high), None);
    assert!(pin.object(id(2)).unwrap().is_none());
    let names = listed(all(&store, &pin, &JudgedBy::default()));
    assert_eq!(names, [(low, 1)]);
}

/// ADR-060 D6: what a list was judged by has to be in the pin, or nobody is told
/// anything by it.
#[test]
fn a_pin_without_what_its_lists_were_judged_by_tells_nothing() {
    let elsewhere = ShardId(uuid::Uuid::from_u128(12));
    let judged = |shard, at| JudgedBy::of([(shard, seq(at))]);
    let store = store();
    let (low, high) = (name_in(LOW, 0), name_in(HIGH, 0));
    apply(&store, HIGH, 4, put(row(2, &high, 1), &high));
    hold(&store, HIGH, 4);
    let mut opened = row(1, &low, 1);
    opened.node.judged_by = judged(HIGH, 4);
    apply(&store, LOW, 1, put(opened.clone(), &low));
    hold(&store, LOW, 1);
    opened.node.judged_by = judged(HIGH, 5);
    apply(&store, LOW, 2, put(opened, &low));
    hold(&store, LOW, 2);
    // What a removed directory was judged by counts as well.
    let mut batch = HydrationBatch::advance(LOW, seq(3));
    batch.removes = vec![id(1)];
    batch.name_ops = vec![NameOp::Unbind(id(1))];
    batch.gone = judged(HIGH, 5);
    let done = store.with_storage_locked(|s| s.apply_hydration_batch(batch));
    done.unwrap();
    hold(&store, LOW, 3);

    let nothing = JudgedBy::default();
    let whole = |low_at, seen: &JudgedBy| {
        let pin = both(&store, low_at, 4);
        let named = store.look_pinned(&pin, NS, &low, seen, &key()).unwrap();
        let below = all(&store, &pin, seen);
        let whole = matches!(named, Looked::All(_));
        assert_eq!(whole, matches!(below, Looked::All(_)));
        whole
    };
    assert!(whole(1, &nothing));
    assert!(!whole(2, &nothing), "the row was judged by more");
    assert!(!whole(3, &nothing), "the removal was judged by more");
    // The list of the namespace.
    assert!(whole(1, &judged(HIGH, 4)));
    assert!(!whole(1, &judged(HIGH, 5)));
    assert!(!whole(1, &judged(elsewhere, 1)), "it has no entry");
    assert!(
        whole(1, &judged(OWN, 9)),
        "nothing of the namespace is there"
    );
    let pin = both(&store, 1, 4);
    assert!(pin.has(&judged(HIGH, 4)).unwrap());
    assert!(!pin.has(&judged(HIGH, 5)).unwrap());
}

/// If its own shard is one of the pin's, it counts as any other.
#[test]
fn what_was_seen_of_an_own_shard_with_an_entry_counts() {
    let store = store();
    hold_all(&store);
    let entries = [entry(LOW, 1), entry(HIGH, 1)];
    let pin = PinnedView::of(store.pinned(), LOW, &entries).unwrap();
    assert!(pin.has(&JudgedBy::of([(LOW, seq(1))])).unwrap());
    assert!(!pin.has(&JudgedBy::of([(LOW, seq(2))])).unwrap());
}

fn hold_all(store: &CompositionStore) {
    for (shard, n) in [(LOW, 1), (HIGH, 2)] {
        let name = name_in(shard, 0);
        apply(store, shard, 1, put(row(n, &name, 1), &name));
        hold(store, shard, 1);
    }
}

/// A node that is cut off never hears that a pin has ended.
#[test]
fn a_state_is_kept_no_longer_than_a_pin_can_hold() {
    let store = store();
    hold_all(&store);
    let pinned = store.pinned();
    let there = || pinned.at(LOW, seq(1)).is_some();
    let named = |n: u128| {
        let mut pin = entry(LOW, 1).1;
        pin.asked.id = uuid::Uuid::from_u128(n);
        pin
    };
    let start = Time::now() + Duration::from_secs(1);
    let hold = |pins: &[PinEntry], at: Time| {
        store.with_storage_locked(|s| pinned.hold(LOW, seq(1), pins, at, s).unwrap())
    };
    // This one came four minutes after the first, and the shard had not moved.
    let (first, second) = (named(2), named(3));
    let later = start + Duration::from_secs(240);
    hold(std::slice::from_ref(&first), start);
    hold(&[first.clone(), second.clone()], later);
    pinned.keep(LOW, &[first.clone(), second.clone()], start + LONGEST);
    assert!(there(), "somebody may read by the second");
    pinned.keep(LOW, std::slice::from_ref(&first), start + LONGEST);
    assert!(!there());
    hold(std::slice::from_ref(&first), start + LONGEST);
    assert!(!there(), "nor is it kept anew");

    // One pin that is there all the time.
    let stop = |at: Time| {
        let mut ahead = first.clone();
        ahead.position = seq(5);
        hold(&[ahead], at)
    };
    assert_eq!(stop(start), Some(seq(5)));
    let last = start + LONGEST.checked_sub(Duration::from_millis(1)).unwrap();
    assert_eq!(stop(last), Some(seq(5)));
    assert_eq!(stop(start + LONGEST), None, "nobody waits for it");
}
