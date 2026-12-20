#![allow(clippy::unwrap_used, clippy::expect_used, clippy::doc_markdown)]
//! Integration test: single-node Raft log store.
//!
//! Exercises the full path: `Raft::new` -> initialize -> `client_write` ->
//! state machine apply -> read from shared state.

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId};
use kiseki_log::raft::OpenRaftLogStore;
use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};
use kiseki_log::OperationType;

fn test_shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(1))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

/// Build a single-node `OpenRaftLogStore` and initialize its
/// membership. Mirrors what every test in this file used to expect
/// from the now-deprecated `OpenRaftLogStore::new` bootstrap path —
/// Phase B of #4 split handle creation from membership setup.
async fn bootstrap_single(data_dir: Option<&std::path::Path>) -> OpenRaftLogStore {
    let mut peers = std::collections::BTreeMap::new();
    peers.insert(1u64, "localhost:9201".to_owned());
    let store = OpenRaftLogStore::new(1, test_shard(), test_tenant(), &peers, data_dir, None)
        .await
        .unwrap();
    store.initialize_membership(&peers).await.unwrap();
    store
}

fn make_append_req(key_byte: u8) -> AppendDeltaRequest {
    AppendDeltaRequest {
        shard_id: test_shard(),
        tenant_id: test_tenant(),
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
        hashed_key: [key_byte; 32],
        chunk_refs: vec![],
        payload: vec![0xab; 64],
        has_inline_data: false,
    }
}

#[tokio::test]
async fn bootstrap_and_verify() {
    let store = bootstrap_single(None).await;

    // Initial tip should be 0 (no deltas appended).
    let tip = store.current_tip().await;
    assert_eq!(tip, SequenceNumber(0));

    // Should not be in maintenance mode.
    assert!(!store.is_maintenance().await);

    // Health should report healthy with zero deltas.
    let health = store.shard_health().await;
    assert_eq!(health.delta_count, 0);
    assert_eq!(health.tip, SequenceNumber(0));
    assert_eq!(health.state, kiseki_log::ShardState::Healthy);
    assert_eq!(health.shard_id, test_shard());
    assert_eq!(health.tenant_id, test_tenant());
}

#[tokio::test]
async fn append_through_raft() {
    let store = bootstrap_single(None).await;

    let seq = store.append_delta(make_append_req(0x50)).await.unwrap();
    assert_eq!(seq, SequenceNumber(1));

    // Tip should advance to 1.
    let tip = store.current_tip().await;
    assert_eq!(tip, SequenceNumber(1));

    // Health should reflect the append.
    let health = store.shard_health().await;
    assert_eq!(health.delta_count, 1);
    assert_eq!(health.tip, SequenceNumber(1));
}

#[tokio::test]
async fn append_and_read_deltas_round_trip() {
    let store = bootstrap_single(None).await;

    // Append 3 deltas with different keys.
    for i in 0u8..3 {
        store
            .append_delta(make_append_req(i * 10 + 5))
            .await
            .unwrap();
    }

    // Read all 3 back.
    let deltas = store
        .read_deltas(ReadDeltasRequest {
            shard_id: test_shard(),
            from: SequenceNumber(1),
            to: SequenceNumber(3),
        })
        .await
        .unwrap();

    assert_eq!(deltas.len(), 3);
    for (i, d) in deltas.iter().enumerate() {
        assert_eq!(d.header.sequence, SequenceNumber(i as u64 + 1));
        assert_eq!(d.header.shard_id, test_shard());
        assert_eq!(d.header.operation, OperationType::Create);
        assert_eq!(d.payload.ciphertext, vec![0xab; 64]);
    }

    // Read a subset.
    let subset = store
        .read_deltas(ReadDeltasRequest {
            shard_id: test_shard(),
            from: SequenceNumber(2),
            to: SequenceNumber(2),
        })
        .await
        .unwrap();
    assert_eq!(subset.len(), 1);
    assert_eq!(subset[0].header.sequence, SequenceNumber(2));
}

#[tokio::test]
async fn maintenance_through_raft() {
    let store = bootstrap_single(None).await;

    // Enable maintenance.
    store.set_maintenance(true).await.unwrap();
    assert!(store.is_maintenance().await);

    let health = store.shard_health().await;
    assert_eq!(health.state, kiseki_log::ShardState::Maintenance);

    // Append should be rejected in maintenance mode.
    let result = store.append_delta(make_append_req(0x50)).await;
    assert!(result.is_err());

    // Disable maintenance.
    store.set_maintenance(false).await.unwrap();
    assert!(!store.is_maintenance().await);

    let health = store.shard_health().await;
    assert_eq!(health.state, kiseki_log::ShardState::Healthy);
}

/// Write admission follows the replicated lifecycle state through the
/// proven `shard_code_accepts_writes` kernel, not only the maintenance flag.
/// Before 2026-12-20 the production store checked `maintenance` alone, so a
/// merge source moved to `Retiring` (`raft_shard_store::merge_shards`) went
/// on accepting writes the kernel, the in-memory store and the legacy store
/// all refuse.
#[tokio::test]
async fn write_admission_follows_the_lifecycle_state() {
    use kiseki_log::ShardState;
    let store = bootstrap_single(None).await;
    for (i, state) in [
        ShardState::Splitting,
        ShardState::Merging,
        ShardState::Healthy,
    ]
    .into_iter()
    .enumerate()
    {
        store.set_shard_state(state).await.unwrap();
        let key = 0x60 + u8::try_from(i).unwrap();
        store
            .append_delta(make_append_req(key))
            .await
            .unwrap_or_else(|e| panic!("{state:?} must accept writes: {e:?}"));
    }
    store.set_shard_state(ShardState::Retiring).await.unwrap();
    let result = store.append_delta(make_append_req(0x70)).await;
    assert!(
        matches!(result, Err(kiseki_log::error::LogError::MaintenanceMode(_))),
        "a retiring shard must refuse writes: {result:?}"
    );
    // The committer's intent path is admitted the same way.
    assert!(
        matches!(
            store.submit_intents(Vec::new()).await,
            Err(kiseki_log::error::LogError::MaintenanceMode(_))
        ),
        "a retiring shard must refuse incorporated intents"
    );
    store.set_shard_state(ShardState::Healthy).await.unwrap();
    store.set_maintenance(true).await.unwrap();
    assert!(
        matches!(
            store.submit_intents(Vec::new()).await,
            Err(kiseki_log::error::LogError::MaintenanceMode(_))
        ),
        "a shard in maintenance must refuse incorporated intents"
    );
    store.set_maintenance(false).await.unwrap();
    assert!(store.submit_intents(Vec::new()).await.is_ok());
}

#[tokio::test]
async fn multiple_appends() {
    let store = bootstrap_single(None).await;

    for i in 0u8..5 {
        let seq = store
            .append_delta(make_append_req(i * 20 + 10))
            .await
            .unwrap();
        assert_eq!(seq, SequenceNumber(u64::from(i) + 1));
    }

    // Tip should be 5 after 5 appends.
    let tip = store.current_tip().await;
    assert_eq!(tip, SequenceNumber(5));

    // Health should reflect 5 deltas.
    let health = store.shard_health().await;
    assert_eq!(health.delta_count, 5);
}

#[tokio::test]
async fn watermark_advancement() {
    let store = bootstrap_single(None).await;

    // Append some deltas.
    for i in 0u8..5 {
        store.append_delta(make_append_req(i * 10)).await.unwrap();
    }

    // Register BOTH consumers before advancing: the state machine
    // prunes deltas below the consumer GC boundary on every applied
    // `AdvanceWatermark` (P3a), and the boundary is the min over the
    // consumers registered SO FAR — registering a slower consumer
    // after a faster one advanced cannot resurrect pruned deltas.
    store
        .register_consumer("view-nfs", SequenceNumber(1))
        .await
        .unwrap();
    store
        .register_consumer("audit", SequenceNumber(2))
        .await
        .unwrap();
    store
        .advance_watermark("view-nfs", SequenceNumber(3))
        .await
        .unwrap();

    // Truncate should use minimum watermark (audit at 2).
    let gc_boundary = store.truncate_log().await.unwrap();
    assert_eq!(gc_boundary, SequenceNumber(2));

    // Deltas below 2 should be gone; 2..=5 should remain.
    let remaining = store
        .read_deltas(ReadDeltasRequest {
            shard_id: test_shard(),
            from: SequenceNumber(1),
            to: SequenceNumber(5),
        })
        .await
        .unwrap();
    assert_eq!(remaining.len(), 4); // seq 2, 3, 4, 5
    assert_eq!(remaining[0].header.sequence, SequenceNumber(2));
}

#[tokio::test]
async fn compact_shard_deduplicates() {
    let store = bootstrap_single(None).await;

    // Append two deltas with the same key — second supersedes first.
    store.append_delta(make_append_req(0x42)).await.unwrap();
    store.append_delta(make_append_req(0x42)).await.unwrap();
    // And one with a different key.
    store.append_delta(make_append_req(0x99)).await.unwrap();

    assert_eq!(store.current_tip().await, SequenceNumber(3));

    let removed = store.compact_shard().await.unwrap();
    assert_eq!(removed, 1); // the first 0x42 delta was removed

    // Should have 2 deltas left (latest 0x42 and 0x99).
    let remaining = store
        .read_deltas(ReadDeltasRequest {
            shard_id: test_shard(),
            from: SequenceNumber(1),
            to: SequenceNumber(3),
        })
        .await
        .unwrap();
    assert_eq!(remaining.len(), 2);
}

/// Binary-search range read (read_deltas O(log N + range) fix, #133):
/// pins the boundary cases `partition_point` + `take_while` must get
/// exactly right. A wrong search would make the hydrator miss deltas
/// (composition divergence), so these are correctness-critical:
/// full range, strict subset, single, to-past-last (clamp), tail, and
/// from-past-last (empty).
#[tokio::test]
async fn read_deltas_range_binary_search_boundaries() {
    let store = bootstrap_single(None).await;
    // 20 deltas → seqs 1..=20 (the membership entry is not a delta).
    for i in 0u8..20 {
        store.append_delta(make_append_req(i)).await.unwrap();
    }

    let cases: Vec<(u64, u64, Vec<u64>)> = vec![
        (1, 20, (1..=20).collect()),
        (5, 10, (5..=10).collect()),
        (7, 7, vec![7]),
        (1, 100, (1..=20).collect()),
        (15, 100, (15..=20).collect()),
        (100, 200, vec![]),
    ];
    for (from, to, expected) in cases {
        let got: Vec<u64> = store
            .read_deltas(ReadDeltasRequest {
                shard_id: test_shard(),
                from: SequenceNumber(from),
                to: SequenceNumber(to),
            })
            .await
            .unwrap()
            .iter()
            .map(|d| d.header.sequence.0)
            .collect();
        assert_eq!(got, expected, "read_deltas range [{from}, {to}]");
    }
}

// --- P3 adversary BLOCKER: membership-add gate under delta GC -------------

/// `guard_replica_add` refuses once the consumer GC boundary passes 1
/// — a fresh replica's hydrator could no longer replay history from
/// sequence 1 and would halt permanently (ADR-040 §D6.3) — and passes
/// at bootstrap (no consumers, boundary 0) and at boundary 1 (full
/// history intact).
#[tokio::test]
async fn guard_replica_add_refuses_once_history_pruned() {
    let store = bootstrap_single(None).await;

    // Bootstrap shape: no consumer registered → boundary 0 → allowed.
    store
        .guard_replica_add()
        .await
        .expect("bootstrap-time membership-add must pass (boundary 0)");

    for i in 0u8..5 {
        store.append_delta(make_append_req(i)).await.unwrap();
    }

    // Boundary exactly 1: prune is `sequence < 1` — nothing dropped,
    // a fresh replica still replays everything → allowed.
    store
        .advance_watermark("hydrator", SequenceNumber(1))
        .await
        .unwrap();
    store
        .guard_replica_add()
        .await
        .expect("boundary 1 keeps full history — membership-add must pass");

    // Boundary 4 (> 1): deltas 1-3 pruned → REFUSE with DeltaLogPruned.
    store
        .advance_watermark("hydrator", SequenceNumber(4))
        .await
        .unwrap();
    match store.guard_replica_add().await {
        Err(kiseki_log::LogError::DeltaLogPruned {
            shard_id,
            gc_boundary,
        }) => {
            assert_eq!(gc_boundary, 4);
            assert_eq!(shard_id, test_shard());
        }
        other => panic!("expected DeltaLogPruned refusal, got {other:?}"),
    }
}

/// ADR-040 §D6.2 / §D6.3 (#370): once pruning has removed every delta, the
/// log still reports where its visible history starts. Before, an empty
/// delta list answered 0 ("no compaction"), so a replica that lost its
/// composition store saw a steady state at position 0 and served 404s
/// instead of halting and pulling the shard base.
#[tokio::test]
async fn a_fully_pruned_log_reports_where_its_history_starts() {
    let store = bootstrap_single(None).await;
    // Nothing pruned yet: no consumer, no boundary.
    assert_eq!(store.earliest_visible_seq().await, SequenceNumber(0));
    for i in 0u8..5 {
        store.append_delta(make_append_req(i)).await.unwrap();
    }
    // Boundary past the tip: deltas 1-5 all pruned, the next is 6.
    store
        .advance_watermark("hydrator", SequenceNumber(9))
        .await
        .unwrap();
    let left = store
        .read_deltas(ReadDeltasRequest {
            shard_id: test_shard(),
            from: SequenceNumber(1),
            to: SequenceNumber(5),
        })
        .await
        .unwrap();
    assert!(left.is_empty(), "every delta is pruned");
    assert_eq!(
        store.earliest_visible_seq().await,
        SequenceNumber(6),
        "a reader at 1 must see that 1-5 are gone"
    );
}
