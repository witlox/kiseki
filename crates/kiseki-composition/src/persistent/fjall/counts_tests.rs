//! What the objects of a namespace add up to (`I-T2`), beside the rows themselves.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;

use proptest::prelude::*;
use uuid::Uuid;

use super::*;
use crate::node::{Node, NodeKind};

const NS: [NamespaceId; 2] = [
    NamespaceId(Uuid::from_u128(1)),
    NamespaceId(Uuid::from_u128(2)),
];
const SHARDS: [ShardId; 2] = [ShardId(Uuid::from_u128(10)), ShardId(Uuid::from_u128(11))];

fn row(id: u128, ns: NamespaceId, size: u64, over: bool) -> Composition {
    let id = CompositionId(Uuid::from_u128(id));
    Composition {
        id,
        tenant_id: kiseki_common::ids::OrgId(Uuid::from_u128(7)),
        namespace_id: ns,
        shard_id: SHARDS[0],
        chunks: Vec::new(),
        version: 1,
        size,
        has_inline_data: false,
        content_type: None,
        chunk_plaintext_lens: Vec::new(),
        chunk_locations: Vec::new(),
        node: Node {
            replaced_by: over.then_some(id),
            ..Node::default()
        },
        hashed_key: [0; 32],
        refs_in: None,
    }
}

fn batch(shard: ShardId, to: u64) -> HydrationBatch {
    HydrationBatch::advance(shard, SequenceNumber(to))
}

fn open() -> (tempfile::TempDir, FjallStorage) {
    let dir = tempfile::tempdir().unwrap();
    let store = FjallStorage::open(dir.path()).unwrap();
    (dir, store.with_eventual_durability(true))
}

/// The numbers of a namespace, and what its rows say.
fn both(store: &FjallStorage, ns: NamespaceId) -> [(u64, u64); 2] {
    let rows = store.list_in_namespace(ns).unwrap();
    let small = rows
        .iter()
        .filter(|row| row.node.is_file() && row.size <= 65536);
    let told = store.counts(ns).unwrap();
    assert_eq!(told.rows(), rows.len() as u64);
    assert_eq!(told.small(), small.map(|row| row.size).sum::<u64>());
    let sum = |over: bool| {
        let rows = rows.iter().filter(|row| row.node.is_file());
        let rows = rows.filter(|row| row.node.replaced_by.is_some() == over);
        rows.map(|row| row.size).sum()
    };
    let told = store.counts(ns).unwrap();
    [(told.there(), told.replaced()), (sum(false), sum(true))]
}

fn right(store: &FjallStorage) {
    for ns in NS {
        let [told, rows] = both(store, ns);
        assert_eq!(told, rows, "{ns:?}");
    }
}

/// Make the store say `counts` of `ns`.
fn tell(store: &FjallStorage, ns: NamespaceId, counts: Counts) {
    let bytes = postcard::to_stdvec(&counts).unwrap();
    store.meta.insert(meta_keys::counted(ns), bytes).unwrap();
    store.counted.write().insert(ns, counts);
}

#[derive(Clone, Debug)]
enum Step {
    /// One batch of a shard's hydrator: rows that it writes, and rows that it removes.
    Batch(usize, Vec<(u128, usize, u64, bool)>, Vec<u128>),
    /// A row that is written past the log.
    Put(u128, usize, u64),
    Remove(u128),
    /// The rows of a shard are replaced by what another node has.
    Base(usize, Vec<(u128, usize, u64, bool)>),
    CountAnew,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let size = || prop_oneof![0..1000u64, 65_530..65_543u64];
    let some_row = move || (0..12u128, 0..2usize, size(), any::<bool>());
    let rows = move || prop::collection::vec(some_row(), 0..6);
    let step = prop_oneof![
        5 => (0..2usize, rows(), prop::collection::vec(0..12u128, 0..4))
            .prop_map(|(s, put, gone)| Step::Batch(s, put, gone)),
        1 => (0..12u128, 0..2usize, 0..1000u64).prop_map(|(id, ns, n)| Step::Put(id, ns, n)),
        1 => (0..12u128).prop_map(Step::Remove),
        1 => (0..2usize, rows()).prop_map(|(s, rows)| Step::Base(s, rows)),
        1 => Just(Step::CountAnew),
    ];
    prop::collection::vec(step, 1..25)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 48, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn the_numbers_are_what_the_rows_add_up_to(steps in steps()) {
        let (dir, store) = open();
        for (n, step) in steps.into_iter().enumerate() {
            let at = SequenceNumber(n as u64 + 1);
            let rows = |rows: Vec<(u128, usize, u64, bool)>| -> Vec<Composition> {
                let rows = rows.into_iter();
                rows.map(|(id, ns, size, over)| row(id, NS[ns], size, over)).collect()
            };
            match step {
                Step::Batch(shard, put, gone) => {
                    let mut batch = batch(SHARDS[shard], at.0);
                    batch.puts = rows(put);
                    batch.removes = gone.into_iter().map(|id| CompositionId(Uuid::from_u128(id))).collect();
                    store.apply_hydration_batch(batch).unwrap();
                }
                Step::Put(id, ns, size) => store.put(row(id, NS[ns], size, false)).unwrap(),
                Step::Remove(id) => {
                    store.remove(CompositionId(Uuid::from_u128(id))).unwrap();
                }
                Step::Base(shard, there) => {
                    // Each id once, as from a store.
                    let there: HashMap<_, _> = rows(there).into_iter().map(|r| (r.id, r)).collect();
                    let base = ShardBase {
                        compositions: there.into_values().collect(),
                        last_applied: at,
                        ..store.export_shard_base(SHARDS[shard]).unwrap()
                    };
                    let names = Vec::new();
                    store.install_shard_base(ShardBase { names, ..base }, &[]).unwrap();
                }
                Step::CountAnew => {
                    let wrong = store.count_anew(&|| true).unwrap();
                    prop_assert!(wrong.is_empty(), "{wrong:?}");
                }
            }
            for ns in NS {
                let [told, rows] = both(&store, ns);
                prop_assert_eq!(told, rows);
            }
        }
        // And what is on disk is the same.
        let told = NS.map(|ns| both(&store, ns)[0]);
        store.flush().unwrap();
        drop(store);
        let store = FjallStorage::open(dir.path()).unwrap();
        prop_assert_eq!(NS.map(|ns| both(&store, ns)[0]), told);
    }
}

/// Only what has content counts: the length of a link is that of its target.
#[test]
fn a_link_and_a_directory_count_nothing() {
    let (_dir, store) = open();
    let mut dir = row(1, NS[0], 5, false);
    dir.node.kind = NodeKind::Directory;
    store.put(dir).unwrap();
    assert_eq!(both(&store, NS[0])[0], (0, 0));
    assert_eq!(store.counts(NS[0]).unwrap().rows(), 1);
}

/// Two shards have rows of one namespace, and each has its own hydrator.
#[test]
fn two_hydrators_add_to_the_same_namespace() {
    const EACH: u64 = 300;
    let (_dir, store) = open();
    std::thread::scope(|s| {
        for (n, shard) in SHARDS.into_iter().enumerate() {
            let store = &store;
            s.spawn(move || {
                for i in 0..EACH {
                    let mut batch = batch(shard, i + 1);
                    let id = u128::from(i) + 1000 * (n as u128 + 1);
                    batch.puts = vec![row(id, NS[0], 10, false)];
                    store.apply_hydration_batch(batch).unwrap();
                }
            });
        }
    });
    assert_eq!(both(&store, NS[0])[0], (2 * EACH * 10, 0));
    right(&store);
}

/// A wrong number is corrected, also while rows come and go.
#[test]
fn to_count_anew_corrects_the_numbers_beside_batches() {
    let (_dir, store) = open();
    for id in 0..3000 {
        store.put(row(id, NS[0], 10, false)).unwrap();
    }
    tell(&store, NS[0], Counts::default());
    // And one of a namespace that has no rows.
    tell(&store, NS[1], Counts::of(&row(1, NS[1], 77, false)));
    let seq = std::cell::Cell::new(0u64);
    // One that is told to end corrects nothing.
    assert_eq!(store.count_anew(&|| false).unwrap(), []);
    assert_eq!(store.counts(NS[0]).unwrap(), Counts::default());
    // In the middle of the count one row comes, one goes and one is replaced.
    let meanwhile = || {
        let n = seq.get() + 1;
        seq.set(n);
        let mut batch = batch(SHARDS[0], n);
        let n = u128::from(n);
        batch.puts = vec![
            row(5000 + n, NS[0], 1, false),
            row(2000 + n, NS[0], 10, true),
        ];
        batch.removes = vec![CompositionId(Uuid::from_u128(n))];
        store.apply_hydration_batch(batch).unwrap();
        true
    };
    let corrected = store.count_anew(&meanwhile).unwrap();
    assert!(seq.get() >= 3, "nothing came between");
    assert_eq!(corrected.len(), 2);
    right(&store);
    assert_eq!(store.count_anew(&|| true).unwrap(), []);
}

/// The version before this one kept two numbers. It reads the new ones, and what it wrote is
/// counted anew, also if only some of them are its own.
#[test]
fn the_numbers_of_an_older_version_are_counted_at_open() {
    for marked in [1u8, COUNTS] {
        let (dir, store) = open();
        store.put(row(1, NS[0], 10, false)).unwrap();
        store.put(row(2, NS[1], 70_000, false)).unwrap();
        let new = store.meta.get(meta_keys::counted(NS[0])).unwrap().unwrap();
        assert_eq!(postcard::from_bytes::<(i128, i128)>(&new).unwrap(), (10, 0));
        let old = postcard::to_stdvec(&(99i128, 0i128)).unwrap();
        store.meta.insert(meta_keys::counted(NS[0]), old).unwrap();
        store
            .meta
            .insert(meta_keys::COUNTS_SINCE, [marked])
            .unwrap();
        store.flush().unwrap();
        drop(store);
        let store = FjallStorage::open(dir.path()).unwrap();
        right(&store);
        assert_eq!(store.counts(NS[0]).unwrap().rows(), 1);
        assert_eq!(store.counts(NS[1]).unwrap().small(), 0);
        let marked = store.meta.get(meta_keys::COUNTS_SINCE).unwrap().unwrap();
        assert_eq!(marked.as_ref(), [COUNTS]);
    }
}

/// What was written before a store noted how a namespace is used, says it at the first open:
/// a directory by the older mark, a file of NFS or a mount by its row.
#[test]
fn an_older_store_knows_the_file_systems_that_it_has() {
    let (dir, store) = open();
    let mut file = row(1, NS[0], 10, false);
    file.node.verifier = Some(Default::default());
    store.put(file).unwrap();
    store.put(row(2, NS[1], 10, false)).unwrap();
    let other = NamespaceId(Uuid::from_u128(99));
    store
        .meta
        .insert(meta_keys::directories(other), Vec::new())
        .unwrap();
    store.meta.remove(meta_keys::as_files(NS[0])).unwrap();
    store.meta.remove(meta_keys::COUNTS_SINCE).unwrap();
    let known =
        |store: &FjallStorage| [NS[0], NS[1], other].map(|ns| store.used_as_files(ns).unwrap());
    assert_eq!(known(&store), [false, false, true]);
    store.flush().unwrap();
    drop(store);
    let store = FjallStorage::open(dir.path()).unwrap();
    assert_eq!(known(&store), [true, false, true]);
}

/// A store from before the numbers gets them when it is opened.
#[test]
fn a_store_without_numbers_is_counted_at_open() {
    let (dir, store) = open();
    store.put(row(1, NS[0], 10, false)).unwrap();
    store.put(row(2, NS[0], 5, true)).unwrap();
    store.meta.remove(meta_keys::counted(NS[0])).unwrap();
    store.meta.remove(meta_keys::COUNTS_SINCE).unwrap();
    store.flush().unwrap();
    drop(store);
    let store = FjallStorage::open(dir.path()).unwrap();
    assert_eq!(both(&store, NS[0])[0], (10, 5));
    // Only then: after it, a difference is for the count to find.
    store.meta.remove(meta_keys::counted(NS[0])).unwrap();
    store.flush().unwrap();
    drop(store);
    let store = FjallStorage::open(dir.path()).unwrap();
    assert_eq!(store.counts(NS[0]).unwrap(), Counts::default());
}
