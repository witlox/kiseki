use std::sync::Arc;

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use proptest::prelude::*;

use super::*;

pub fn tenant(n: u128) -> OrgId {
    OrgId(uuid::Uuid::from_u128(n))
}

pub fn record(sequence: u64) -> Record {
    Record {
        sequence,
        at_ms: 1000 + sequence,
        surface: Surface::S3,
        operation: Operation::Write,
        outcome: Outcome::Done,
        begun: None,
        tenant: tenant(1),
        who: Who {
            principal: Arc::from("spiffe://cluster/org/1"),
            identity: None,
        },
        namespace: Some(NamespaceId(uuid::Uuid::from_u128(4))),
        object: Some(CompositionId(uuid::Uuid::from_u128(u128::from(sequence)))),
        workflow: None,
        bytes: 4096,
        token: None,
    }
}

fn any_record() -> impl Strategy<Value = Record> {
    let kinds = (
        prop::sample::select(vec![
            Surface::S3,
            Surface::Native,
            Surface::Nfs3,
            Surface::Nfs4,
            Surface::DataServer,
        ]),
        prop::sample::select(vec![
            Operation::Read,
            Operation::Delete,
            Operation::AbortUpload,
        ]),
        prop::sample::select(vec![Outcome::Done, Outcome::NotPermitted, Outcome::Unknown]),
    );
    let ids = (
        1..4_u128,
        prop::option::of(1..3_u128),
        prop::option::of(any::<u128>()),
        prop::option::of(1..5_u128),
    );
    let who = ("[a-z]{0,3}", prop::option::of("[a-z]{1,3}"));
    let token = prop::option::of(1..9_u64);
    let numbers = (any::<u64>(), any::<u64>(), token);
    (kinds, ids, who, numbers).prop_map(|(kinds, ids, who, (at_ms, bytes, token))| Record {
        sequence: 0,
        at_ms,
        surface: kinds.0,
        operation: kinds.1,
        outcome: kinds.2,
        begun: None,
        tenant: tenant(ids.0),
        who: Who {
            principal: who.0.into(),
            identity: who.1.map(Into::into),
        },
        namespace: ids.1.map(|n| NamespaceId(uuid::Uuid::from_u128(n))),
        object: ids.2.map(|n| CompositionId(uuid::Uuid::from_u128(n))),
        workflow: ids.3.map(uuid::Uuid::from_u128),
        bytes,
        token,
    })
}

/// In the order of their sequences, which have holes.
pub fn any_records() -> impl Strategy<Value = Vec<Record>> {
    prop::collection::vec((any_record(), 1..5_u64, any::<bool>()), 0..40).prop_map(|records| {
        let mut sequence = 0;
        let numbered = records.into_iter().map(|(mut r, step, after)| {
            sequence += step;
            r.sequence = sequence;
            r.begun = after.then(|| sequence - step).filter(|n| *n > 0);
            r
        });
        numbered.collect()
    })
}
