//! Which namespaces a node knows to be used as a file system (ADR-033 §3b).

use super::replaced::{delete, directory, next, put, rename};
use super::split::{delta, hydrator, log_of, stores, NS, S};
use super::*;

type Said = (OperationType, Vec<u8>);

/// What is known of `NS` after `said`, by the node that applied it and by one that took a base of it.
/// Both backends say the same, entry by entry and all at once.
async fn known(said: &[Said]) -> [bool; 2] {
    let mut all = Vec::new();
    for one_by_one in [false, true] {
        let ((_kept, from), (_dir, to)) = (stores(), stores());
        for (store, other) in from.iter().zip(&to) {
            let deltas = said.iter().zip(1..).map(|((kind, payload), seq)| {
                // As the gateway does: by the name that it is made with, and a file's next
                // version by the one that the file has, which is "a" here.
                let made_as = crate::composition::decode_composition_create_payload(payload)
                    .and_then(|c| c.3)
                    .map_or([0; 32], |name| {
                        let name = if name.is_empty() { "a" } else { &name };
                        key().token(NS, name).0
                    });
                delta(seq, *kind, made_as, payload.clone())
            });
            let deltas: Vec<_> = deltas.collect();
            let mut hydrator = hydrator(store, S);
            let first = if one_by_one { 1 } else { deltas.len() };
            for upto in first..=deltas.len() {
                let log = log_of(S, &[], deltas[..upto].to_vec());
                hydrator.poll(&log).await;
            }
            assert!(!store
                .used_as_files(NamespaceId(uuid::Uuid::from_u128(77)))
                .unwrap());
            let base = store.with_storage_locked(|s| s.export_shard_base(S).unwrap());
            other
                .with_storage_locked(|s| s.install_shard_base(base, &[]))
                .unwrap();
            all.push([store, other].map(|s| s.used_as_files(NS).unwrap()));
        }
    }
    assert!(all.iter().all(|one| *one == all[0]), "{all:?}");
    all[0]
}

#[tokio::test]
async fn what_s3_does_is_no_use_as_a_file_system() {
    let said = [
        put(1, Some("a"), None),
        put(2, Some("a"), None),
        put(3, None, None),
        put(4, Some("b"), Some(5)),
        delete(4),
    ];
    assert_eq!(known(&said).await, [false; 2]);
}

#[tokio::test]
async fn a_rename_is_one() {
    let said = [put(1, Some("a"), None), rename(1, "a", "b")];
    assert_eq!(known(&said).await, [true; 2]);
}

#[tokio::test]
async fn a_rename_that_was_refused_is_none() {
    let said = [put(1, Some("a"), None), rename(1, "c", "b")];
    assert_eq!(known(&said).await, [false; 2]);
}

#[tokio::test]
async fn a_directory_is_one() {
    assert_eq!(known(&[directory(1, "d")]).await, [true; 2]);
}

/// NFS and a mount make a file with a verifier, and S3 an object without.
#[tokio::test]
async fn a_file_that_a_mount_made_is_one() {
    let made = |verifier| {
        let create = crate::node::NodeCreate {
            condition: NameCondition::Absent,
            verifier,
            ..Default::default()
        };
        let note = RightsNote::default();
        let payload =
            crate::encode_node_create_payload(super::replaced::id(1), NS, "a", &create, &note);
        (OperationType::Create, payload.unwrap())
    };
    assert_eq!(known(&[made(Some([7; 8]))]).await, [true; 2]);
    assert_eq!(known(&[made(None)]).await, [false; 2]);
}

/// What wrote the file is not in its row, so a base does not tell it.
#[tokio::test]
async fn a_file_that_was_written_again_is_one() {
    let said = [put(1, Some("a"), None), next(2, 1, 1)];
    assert_eq!(known(&said).await, [true, false]);
    // Also when nothing of it is left.
    let said = [put(1, Some("a"), None), next(2, 1, 1), delete(2)];
    assert_eq!(known(&said).await, [true, false]);
}
