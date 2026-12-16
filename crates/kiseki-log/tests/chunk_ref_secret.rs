#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 3 (ADR-003 Rev 2): a chunk reference carries its
//! tenant-wrapped object secret, and the log copies it opaque.
//!
//! The log never interprets the blob: it must come back from a
//! Raft-committed, fjall-persisted delta byte for byte, and must not
//! change refcounting, which keys on the chunk id alone.

use kiseki_common::ids::{ChunkId, ChunkRef, OrgId, SequenceNumber, ShardId};
use kiseki_log::raft::OpenRaftLogStore;
use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};
use kiseki_log::OperationType;

fn shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(1))
}

fn req(chunk_refs: Vec<ChunkRef>) -> AppendDeltaRequest {
    AppendDeltaRequest {
        shard_id: shard(),
        tenant_id: OrgId(uuid::Uuid::from_u128(100)),
        operation: OperationType::Create,
        timestamp: kiseki_common::time::DeltaTimestamp {
            hlc: kiseki_common::time::HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(1),
            },
            wall: kiseki_common::time::WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: kiseki_common::time::ClockQuality::Ntp,
        },
        hashed_key: [5; 32],
        chunk_refs,
        payload: vec![0xab; 64],
        has_inline_data: false,
    }
}

#[tokio::test]
async fn raft_committed_delta_keeps_each_wrapped_secret() {
    let dir = tempfile::tempdir().unwrap();
    let mut peers = std::collections::BTreeMap::new();
    peers.insert(1u64, "localhost:9201".to_owned());
    let store = OpenRaftLogStore::new(
        1,
        shard(),
        OrgId(uuid::Uuid::from_u128(100)),
        &peers,
        Some(dir.path()),
        None,
    )
    .await
    .unwrap();
    store.initialize_membership(&peers).await.unwrap();

    let refs = vec![
        ChunkRef::new(ChunkId([1; 32]), vec![0x11; 68]),
        ChunkRef::new(ChunkId([2; 32]), (0u8..68).collect()),
    ];
    store.append_delta(req(refs.clone())).await.unwrap();

    let got = store
        .read_deltas(ReadDeltasRequest {
            shard_id: shard(),
            from: SequenceNumber(1),
            to: SequenceNumber(1),
        })
        .await
        .unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].header.chunk_refs, refs,
        "the log changed or dropped a wrapped secret"
    );
}

/// The blob is opaque: two references to one chunk with different
/// tenants' wrappings are the same chunk for refcounting.
#[test]
fn chunk_ref_identity_for_refcounting_is_the_chunk_id() {
    let a = ChunkRef::new(ChunkId([9; 32]), vec![1; 68]);
    let b = ChunkRef::new(ChunkId([9; 32]), vec![2; 68]);
    assert_eq!(a.chunk_id, b.chunk_id);
    assert_ne!(a, b);
    // Debug never prints the blob (I-K8 hygiene for key material).
    assert!(!format!("{a:?}").contains("[1, 1"));
}
