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
