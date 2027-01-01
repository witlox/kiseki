//! Which rows say that their object was replaced (ADR-040 §D12).

use super::split::{at, delta, hydrator, log_of, stores, NS, S};
use super::*;
use crate::node::NodeKind;

pub(super) fn id(n: u128) -> CompositionId {
    CompositionId(uuid::Uuid::from_u128(n))
}

pub(super) fn put(of: u128, name: Option<&str>, at_ms: Option<u64>) -> (OperationType, Vec<u8>) {
    let seq = at_ms.map(|physical_ms| {
        PerspectiveSeq(kiseki_common::time::HybridLogicalClock {
            physical_ms,
            logical: 0,
            node_id: NodeId(1),
        })
    });
    let payload = encode_composition_create_payload(id(of), NS, 1, name, &[], seq);
    (OperationType::Create, payload)
}

pub(super) fn next(of: u128, file: u128, from: u128) -> (OperationType, Vec<u8>) {
    let payload = enc_file(id(of), "", continues(file, from));
    (OperationType::Create, payload)
}

pub(super) fn directory(of: u128, name: &str) -> (OperationType, Vec<u8>) {
    let payload = enc_node(id(of), name, NodeKind::Directory);
    (OperationType::Create, payload)
}

pub(super) fn rename(file: u128, name: &str, to: &str) -> (OperationType, Vec<u8>) {
    (OperationType::Rename, enc_change(file, name, Some(to)))
}

pub(super) fn delete(of: u128) -> (OperationType, Vec<u8>) {
    let payload = encode_composition_delete_payload(id(of));
    (OperationType::Delete, payload)
}

fn replaced(store: &CompositionStore) -> Vec<u128> {
    // One at a time.
    let mut ids: Vec<CompositionId> = Vec::new();
    while let [id] = store.with_storage_locked(|s| s.replaced(ids.last().copied(), 1).unwrap())[..]
    {
        ids.push(id);
    }
    ids.iter().map(|id| id.0.as_u128()).collect()
}

/// After `said`, the rows of `over` are marked and no others: in both backends,
/// entry by entry and all at once, and in a node that takes a base.
async fn marks(said: &[(OperationType, Vec<u8>)], over: &[u128]) {
    for one_by_one in [false, true] {
        let ((_kept, from), (_dir, to)) = (stores(), stores());
        for (store, other) in from.iter().zip(&to) {
            let deltas = said.iter().zip(1..);
            let deltas: Vec<_> = deltas
                .map(|((kind, payload), seq)| delta(seq, *kind, [0; 32], payload.clone()))
                .collect();
            let mut hydrator = hydrator(store, S);
            let first = if one_by_one { 1 } else { deltas.len() };
            for upto in first..=deltas.len() {
                hydrator
                    .poll(&log_of(S, &[], deltas[..upto].to_vec()))
                    .await;
            }
            assert_eq!(at(store, S), said.len() as u64);
            assert_eq!(replaced(store), over, "one by one: {one_by_one}");
            let base = store.with_storage_locked(|s| s.export_shard_base(S).unwrap());
            other
                .with_storage_locked(|s| s.install_shard_base(base, &[]))
                .unwrap();
            assert_eq!(replaced(other), over, "from a base");
        }
    }
}

#[tokio::test]
async fn an_object_that_loses_its_name_to_another_is_marked() {
    marks(&[put(1, Some("n"), None), put(2, Some("n"), None)], &[1]).await;
    let both = [put(1, Some("n"), Some(5)), put(2, Some("n"), Some(9))];
    marks(&both, &[1]).await;
    let over_another = [
        put(1, Some("n"), None),
        put(2, Some("m"), None),
        rename(2, "m", "n"),
    ];
    marks(&over_another, &[1]).await;
    marks(&[put(1, Some("n"), None), next(2, 1, 1)], &[1]).await;
    // The second version is empty: its row goes with the third one.
    let versions = [put(1, Some("n"), None), next(2, 1, 1), next(3, 1, 2)];
    marks(&versions, &[1]).await;
}

#[tokio::test]
async fn an_object_that_does_not_get_its_name_is_marked() {
    let late = [put(1, Some("n"), Some(9)), put(2, Some("n"), Some(5))];
    marks(&late, &[2]).await;
}

/// Nobody but its tenant ends it (ADR-059 D1), also if it met a directory.
#[tokio::test]
async fn an_object_that_never_had_a_name_is_not_marked() {
    marks(&[put(1, None, None), put(2, Some("n"), None)], &[]).await;
    marks(&[directory(1, "n"), put(2, Some("n"), None)], &[]).await;
    let moved = [put(1, Some("n"), None), rename(1, "n", "m")];
    marks(&moved, &[]).await;
}

#[tokio::test]
async fn a_row_that_is_removed_takes_its_mark_along() {
    let ends = [
        put(1, Some("n"), None),
        put(2, Some("n"), None),
        put(3, Some("n"), None),
        delete(1),
    ];
    marks(&ends, &[2]).await;
}

/// It does not come back, whatever its Create says the second time.
#[tokio::test]
async fn the_same_create_again_does_not_end_the_one_that_replaced_it() {
    let again = [
        put(1, Some("n"), Some(5)),
        put(2, Some("n"), Some(9)),
        put(1, Some("n"), Some(5)),
    ];
    marks(&again, &[1]).await;
    let twice = [put(1, Some("n"), Some(5)), put(1, Some("n"), Some(5))];
    marks(&twice, &[]).await;
}

/// A removal after which the row stays (ADR-010, T3): of the file `file` if it has `name`, and
/// without one of the object with that id.
fn stays(file: u128, name: &str, at_ms: u64) -> (OperationType, Vec<u8>) {
    let change = crate::node::NamedChange {
        id: uuid::Uuid::new_v4(),
        namespace_id: NS,
        file: id(file),
        name: name.into(),
        to: None,
    };
    let note = RightsNote {
        at_ms: Some(at_ms),
        stays: true,
        ..RightsNote::default()
    };
    let payload = crate::encode_named_change(&change, &note).unwrap();
    (OperationType::Delete, payload)
}

/// What is in the log, in both backends. Checks that each ends as the other.
async fn after(
    said: &[(OperationType, Vec<u8>)],
) -> (tempfile::TempDir, [Arc<CompositionStore>; 2]) {
    let (kept, stores) = stores();
    for store in &stores {
        let deltas = said.iter().zip(1..);
        let deltas: Vec<_> = deltas
            .map(|((kind, payload), seq)| delta(seq, *kind, [0; 32], payload.clone()))
            .collect();
        hydrator(store, S).poll(&log_of(S, &[], deltas)).await;
        assert_eq!(at(store, S), said.len() as u64);
    }
    (kept, stores)
}

/// By what the object is replaced, and since when.
fn ended(store: &CompositionStore, of: u128) -> Option<(u128, u64)> {
    let row = store.get(id(of)).unwrap();
    let by = row.node.replaced_by?;
    Some((by.0.as_u128(), row.node.ended_ms))
}

fn object_named(store: &CompositionStore, name: &str) -> Option<u128> {
    let found = store.lookup_by_name(NS, name, &key()).unwrap();
    found.map(|object| object.0.as_u128())
}

#[tokio::test]
async fn a_removal_that_keeps_the_row_takes_the_name_only() {
    for named in ["n", ""] {
        let said = [put(1, Some("n"), Some(5)), stays(1, named, 70)];
        marks(&said, &[1]).await;
        let (_kept, stores) = after(&said).await;
        for store in &stores {
            assert_eq!(ended(store, 1), Some((1, 70)), "{named:?}");
            assert_eq!(object_named(store, "n"), None);
            // Nobody has to give up a reference.
            assert_eq!(store.get(id(1)).unwrap().size, 1);
        }
    }
}

#[tokio::test]
async fn a_removal_by_id_takes_no_name_of_another() {
    // The file has another version by now. By its name that one goes, as in any removal.
    let over = [put(1, Some("n"), Some(5)), put(2, Some("n"), Some(9))];
    for (late, other) in [(stays(1, "n", 70), Some((2, 70))), (stays(1, "", 70), None)] {
        let said = [over[0].clone(), over[1].clone(), late];
        let (_kept, stores) = after(&said).await;
        for store in &stores {
            assert_eq!(ended(store, 1), Some((2, 9)), "as it ended first");
            assert_eq!(ended(store, 2), other);
            let named = other.is_none().then_some(2);
            assert_eq!(object_named(store, "n"), named);
        }
    }
}

/// An object that never had a name is over by its id, and a name that is taken again is not its.
#[tokio::test]
async fn an_object_without_a_name_is_over_by_its_id() {
    let said = [
        put(1, None, Some(5)),
        stays(1, "", 70),
        stays(1, "", 90),
        put(2, Some("n"), Some(99)),
    ];
    let (_kept, stores) = after(&said).await;
    for store in &stores {
        assert_eq!(ended(store, 1), Some((1, 70)));
        assert_eq!(ended(store, 2), None);
    }
}

#[tokio::test]
async fn only_files_stay() {
    let said = [directory(1, "d"), stays(1, "d", 70)];
    let (_kept, stores) = after(&said).await;
    for store in &stores {
        assert!(store.get(id(1)).is_err());
        assert_eq!(object_named(store, "d"), None);
    }
}

/// What ends an object says since when, and never before it was written.
#[tokio::test]
async fn a_row_says_since_when_it_is_over() {
    let note = RightsNote {
        at_ms: Some(40),
        ..RightsNote::default()
    };
    let change = crate::node::NamedChange {
        id: uuid::Uuid::new_v4(),
        namespace_id: NS,
        file: id(2),
        name: "m".into(),
        to: Some("n".into()),
    };
    let moved = crate::encode_named_change(&change, &note).unwrap();
    let moved = (OperationType::Rename, moved);
    let one = |name, ms| put(1, Some(name), Some(ms));
    let two = |name, ms| put(2, Some(name), Some(ms));
    for (said, over, since) in [
        (vec![one("n", 5), two("n", 9)], 1, 9),
        // The later one comes first.
        (vec![one("n", 9), two("n", 5)], 2, 9),
        (vec![one("n", 5), two("m", 6), moved.clone()], 1, 40),
        // A clock that is behind.
        (vec![one("n", 50), two("m", 6), moved], 1, 50),
        (vec![one("n", 50), stays(1, "n", 7)], 1, 50),
    ] {
        let (_kept, stores) = after(&said).await;
        for store in &stores {
            assert_eq!(ended(store, over).map(|(_, ms)| ms), Some(since));
        }
    }
}

/// A Create says when it was written, and its note says it if that was too early.
#[tokio::test]
async fn a_note_corrects_when_a_create_was_written() {
    for (note, written) in [(Some(u64::MAX), u64::MAX), (Some(3), 0)] {
        let note = RightsNote {
            at_ms: note,
            ..RightsNote::default()
        };
        let empty = crate::node::NodeCreate::default();
        let payload = crate::encode_node_create_payload(id(1), NS, "n", &empty, &note).unwrap();
        let (_kept, stores) = after(&[(OperationType::Create, payload)]).await;
        for store in &stores {
            let at_ms = store.get(id(1)).unwrap().node.at_ms;
            assert!(at_ms > 3);
            assert_eq!(at_ms == u64::MAX, written == u64::MAX);
        }
    }
}

#[tokio::test]
async fn rows_that_are_set_aside_are_told_by_their_time() {
    let said = [
        put(1, Some("a"), Some(5)),
        put(2, Some("b"), Some(5)),
        put(3, Some("c"), Some(5)),
        stays(3, "c", 10),
        stays(1, "a", 20),
        stays(2, "b", 30),
    ];
    let (_kept, stores) = after(&said).await;
    for store in &stores {
        let aside = |until, from, n| {
            let aside = store.with_storage_locked(|s| s.aside(until, from, n).unwrap());
            let of = |(ms, id): (u64, CompositionId)| (ms, id.0.as_u128());
            aside.into_iter().map(of).collect::<Vec<_>>()
        };
        let set_aside = |ids: &[u128]| {
            let ids: Vec<_> = ids.iter().copied().map(id).collect();
            store.with_storage_locked(|s| s.set_aside(&ids).unwrap());
        };
        assert_eq!(replaced(store), [1, 2, 3]);
        set_aside(&[1, 3]);
        assert_eq!(replaced(store), [2], "the others are read no more");
        set_aside(&[2]);
        assert_eq!(aside(u64::MAX, None, 9), [(10, 3), (20, 1), (30, 2)]);
        assert_eq!(aside(20, None, 9), [(10, 3), (20, 1)]);
        assert_eq!(aside(19, None, 9), [(10, 3)]);
        assert_eq!(aside(u64::MAX, None, 1), [(10, 3)]);
        assert_eq!(aside(30, Some((10, id(3))), 1), [(20, 1)]);
        assert_eq!(aside(20, Some((30, id(2))), 9), []);

        // One that leaves is told no more.
        store.with_storage_locked(|s| s.remove(id(1)).unwrap());
        assert_eq!(aside(u64::MAX, None, 9), [(10, 3), (30, 2)]);
        store.with_storage_locked(|s| s.not_aside(10, id(3)).unwrap());
        assert_eq!(aside(u64::MAX, None, 9), [(30, 2)]);
        // A node that takes the rows from another one reads them all once.
        let base = store.with_storage_locked(|s| s.export_shard_base(S).unwrap());
        store
            .with_storage_locked(|s| s.install_shard_base(base, &[]))
            .unwrap();
        assert!(replaced(store).contains(&3));
    }
}
