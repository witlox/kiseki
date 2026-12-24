#![allow(clippy::unwrap_used, clippy::expect_used)]
//! `RaftShardStore` topology integration tests — split / merge / mutations.
//!
//! These tests exercise the `LogOps` trait surface on
//! `RaftShardStore` — the production multi-node wrapper that the
//! BDD `@library` scenarios never touch (they all run against
//! `MemShardStore`). The shape mirrors `MemShardStore`'s algorithm
//! tests but on the real Raft-replicated path:
//!
//! - `split_shard` / `merge_shards` per ADR-033 §3 / ADR-034
//! - `create_shard` (trait method) delegates to the inherent one
//! - `update_shard_range` / `set_shard_state` / `set_shard_config`
//!   persist via Raft consensus
//!
//! Tests use plain `#[test]` (not `#[tokio::test]`) because
//! `RaftShardStore` owns its own tokio runtime; nesting it inside an
//! outer tokio runtime panics on drop. Each test builds a Runtime
//! explicitly and `block_on`s the async assertions.
//!
//! Initially RED (the trait stubs returned `ShardNotFound` /
//! no-op'd). Now GREEN — `LogCommand::SetShardState`,
//! `UpdateShardRange`, `SetShardConfig` carry the mutations through
//! Raft, and the `LogOps` trait impl on `RaftShardStore` calls the
//! corresponding `OpenRaftLogStore::set_*` setters via the Raft
//! runtime.

use std::collections::BTreeMap;
use std::time::Duration;

use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_log::error::LogError;
use kiseki_log::shard::{ShardConfig, ShardState};
use kiseki_log::traits::LogOps;
use kiseki_log::RaftShardStore;

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0x0073_a4d5_102e_u128))
}

fn make_shard_id(low: u128) -> ShardId {
    #[allow(clippy::unusual_byte_groupings)] // canonical UUID byte boundaries
    let base: u128 = 0x05ad_0000u128;
    ShardId(uuid::Uuid::from_u128(base + low))
}

/// Bind a TCP listener and return its port (releases the listener
/// before the Raft RPC server claims the port — there's a small
/// reuse race but acceptable for tests).
fn find_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Build a single-node `RaftShardStore` with one shard and wait for
/// the Raft group to elect itself leader. Caller drives async
/// assertions against the returned store via the `tokio::runtime::Runtime`
/// it provides.
fn single_node_store_with_shard(rt: &tokio::runtime::Runtime) -> (RaftShardStore, ShardId) {
    let port = find_port();
    let mut peers = BTreeMap::new();
    peers.insert(1u64, format!("127.0.0.1:{port}"));

    let store = RaftShardStore::new(1, peers, None);
    let shard_id = make_shard_id(1);
    store.create_shard(
        shard_id,
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
        Some(&format!("127.0.0.1:{port}")),
    );
    store.initialize_shard(shard_id).expect("initialize");
    // Wait for leader election.
    rt.block_on(async { tokio::time::sleep(Duration::from_secs(2)).await });
    (store, shard_id)
}

fn make_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// `LogOps::split_shard` on `RaftShardStore` must NOT return
/// `ShardNotFound` for a shard that we just created via
/// `RaftShardStore::create_shard`. Was RED while the trait default
/// fell through; now wired to a real impl that creates a new Raft
/// group, computes the midpoint, splits the range.
#[test]
fn split_shard_does_not_return_shard_not_found_for_existing_shard() {
    let rt = make_runtime();
    let (store, shard_id) = single_node_store_with_shard(&rt);
    let new_shard = make_shard_id(2);
    let result = LogOps::split_shard(&store, shard_id, new_shard, NodeId(1));
    assert!(
        !matches!(result, Err(LogError::ShardNotFound(_))),
        "RaftShardStore::split_shard returned ShardNotFound for a shard \
         that exists. The trait default is being used because \
         RaftShardStore doesn't override split_shard. \
         Implement the override per ADR-033 §3."
    );
}

/// `LogOps::merge_shards` on `RaftShardStore` must NOT return
/// `ShardNotFound` for two shards that we just created. Was RED
/// while the trait default fell through; now wired to a real impl
/// that extends the target's range to the union and marks the
/// source as `Retiring`.
#[test]
fn merge_shards_does_not_return_shard_not_found_for_existing_shards() {
    let rt = make_runtime();
    let port_a = find_port();
    let port_b = find_port();
    let mut peers = BTreeMap::new();
    peers.insert(1u64, format!("127.0.0.1:{port_a}"));

    let store = RaftShardStore::new(1, peers, None);
    let shard_a = make_shard_id(10);
    let shard_b = make_shard_id(11);
    store.create_shard(
        shard_a,
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
        Some(&format!("127.0.0.1:{port_a}")),
    );
    store.create_shard(
        shard_b,
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
        Some(&format!("127.0.0.1:{port_b}")),
    );
    store.initialize_shard(shard_a).expect("initialize a");
    store.initialize_shard(shard_b).expect("initialize b");
    rt.block_on(async { tokio::time::sleep(Duration::from_secs(2)).await });

    let result = LogOps::merge_shards(&store, shard_a, shard_b);
    assert!(
        !matches!(result, Err(LogError::ShardNotFound(_))),
        "RaftShardStore::merge_shards returned ShardNotFound for two \
         shards that exist. The trait default is being used because \
         RaftShardStore doesn't override merge_shards. \
         Implement the override per ADR-034."
    );
}

/// `LogOps::create_shard` on `RaftShardStore` (the trait method) was
/// a no-op stub. After the fix, it delegates to the inherent
/// `create_shard` (which spawns a real Raft group) so subsequent
/// `shard_health` finds the shard.
#[test]
fn logops_create_shard_makes_shard_visible_to_shard_health() {
    let rt = make_runtime();
    let port = find_port();
    let mut peers = BTreeMap::new();
    peers.insert(1u64, format!("127.0.0.1:{port}"));

    let store = RaftShardStore::new(1, peers, None);
    let shard_id = make_shard_id(20);

    LogOps::create_shard(
        &store,
        shard_id,
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );
    rt.block_on(async { tokio::time::sleep(Duration::from_secs(2)).await });

    let result = rt.block_on(store.shard_health(shard_id));
    assert!(
        result.is_ok(),
        "RaftShardStore::create_shard (LogOps trait) failed to make \
         the shard visible: shard_health returned {result:?}. The \
         trait method must spawn a real Raft group via the inherent \
         create_shard.",
    );
}

/// `LogOps::update_shard_range` was `let _ = shard_id;` — a no-op.
/// Now wired through `LogCommand::UpdateShardRange` so the new range
/// is Raft-replicated and visible to subsequent `shard_health`.
#[test]
fn logops_update_shard_range_persists_change() {
    let rt = make_runtime();
    let (store, shard_id) = single_node_store_with_shard(&rt);

    let mut new_start = [0u8; 32];
    new_start[0] = 0x80; // upper half
    let new_end = [0xFFu8; 32];

    LogOps::update_shard_range(&store, shard_id, new_start, new_end);

    let info = rt.block_on(store.shard_health(shard_id)).unwrap();
    assert_eq!(
        info.range_start, new_start,
        "update_shard_range did not persist range_start through Raft.",
    );
    assert_eq!(
        info.range_end, new_end,
        "update_shard_range did not persist range_end through Raft.",
    );
}

/// ADR-033 §3 step 3 — delta redistribution. After
/// `LogOps::split_shard`, deltas in the upper half of the original
/// range MUST appear in the new shard's log. Pre-redistribution
/// (commit f60d5fc and earlier) the new shard started empty and
/// reads against upper-half keys returned `NotFound` regardless of
/// what the source had previously committed.
///
/// Test shape:
/// 1. Create a shard and append two deltas: one with `hashed_key`
///    in the lower half and one in the upper half (relative to the
///    midpoint that `split_shard` will compute).
/// 2. Call `split_shard`.
/// 3. Verify the original shard still has the lower-half delta
///    (it stays in the now-restricted range) AND the new shard has
///    the upper-half delta replayed.
#[test]
#[allow(clippy::too_many_lines)] // Multi-phase setup + retry loop + post-split shard health verification.
fn split_shard_redistributes_upper_half_deltas_to_new_shard() {
    use kiseki_common::ids::ChunkId;
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    use kiseki_log::traits::{AppendDeltaRequest, ReadDeltasRequest};
    use kiseki_log::OperationType;

    let rt = make_runtime();
    let (store, shard_id) = single_node_with_shard_and_addr(&rt);

    let make_req = |hashed_key: [u8; 32]| AppendDeltaRequest {
        shard_id,
        tenant_id: test_tenant(),
        operation: OperationType::Create,
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        hashed_key,
        chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
            [0xab; 32],
        ))],
        payload: vec![0xab; 64],
        has_inline_data: false,
    };

    // Default range is [0; 32]..[0xff; 32]. Midpoint (per the
    // big-endian average formula) starts at 0x7f. Lower-half key
    // < 0x7f, upper-half >= 0x80.
    let lower_half_key = [0x10u8; 32];
    let upper_half_key = [0xa0u8; 32];

    rt.block_on(async {
        LogOps::append_delta(&store, make_req(lower_half_key))
            .await
            .expect("append lower-half delta");
        LogOps::append_delta(&store, make_req(upper_half_key))
            .await
            .expect("append upper-half delta");
        // About a namespace, whose shard this is and stays.
        let mut of_namespace = make_req([0xb0; 32]);
        of_namespace.operation = OperationType::NamespaceCreate;
        of_namespace.chunk_refs.clear();
        LogOps::append_delta(&store, of_namespace)
            .await
            .expect("append namespace delta");
    });

    let new_shard = make_shard_id(50);
    // Retry split with a 15-s budget — on contended CI runners the
    // shard's Raft leader can take a few seconds longer to settle
    // after init than the preceding `append_delta` calls (those went
    // through a leader that may have stepped down before the split
    // call). LeaderUnavailable is the retriable signal.
    let mut attempts = 0u32;
    loop {
        match LogOps::split_shard(&store, shard_id, new_shard, NodeId(1)) {
            Ok(_) => break,
            Err(LogError::LeaderUnavailable(_)) if attempts < 30 => {
                attempts += 1;
                rt.block_on(async { tokio::time::sleep(Duration::from_millis(500)).await });
            }
            Err(e) => panic!("split_shard failed (attempt {attempts}): {e:?}"),
        }
    }
    rt.block_on(async { tokio::time::sleep(Duration::from_secs(2)).await });

    // Original shard: read its full log via the trait. The
    // lower-half delta MUST still be there.
    let orig_health = rt
        .block_on(store.shard_health(shard_id))
        .expect("orig health");
    let orig_deltas = rt
        .block_on(LogOps::read_deltas(
            &store,
            ReadDeltasRequest {
                shard_id,
                from: kiseki_common::ids::SequenceNumber(1),
                to: orig_health.tip,
            },
        ))
        .expect("orig read");
    assert!(
        orig_deltas
            .iter()
            .any(|d| d.header.hashed_key == lower_half_key),
        "original shard lost the lower-half delta during split — \
         redistribution should NOT touch lower-half deltas",
    );

    // New shard: read its log. The upper-half delta MUST be there
    // (replayed from the source).
    let new_health = rt
        .block_on(store.shard_health(new_shard))
        .expect("new shard health");
    assert!(
        new_health.tip.0 >= 1,
        "new shard tip is {}; expected ≥ 1 after upper-half delta \
         redistribution. ADR-033 §3 step 3.",
        new_health.tip.0,
    );
    let new_deltas = rt
        .block_on(LogOps::read_deltas(
            &store,
            ReadDeltasRequest {
                shard_id: new_shard,
                from: kiseki_common::ids::SequenceNumber(1),
                to: new_health.tip,
            },
        ))
        .expect("new shard read");
    assert!(
        new_deltas
            .iter()
            .any(|d| d.header.hashed_key == upper_half_key),
        "new shard does not have the upper-half delta after split — \
         redistribution failed. ADR-033 §3 step 3 requires source's \
         upper-half deltas to be replayed into the new shard.",
    );
    assert!(
        !new_deltas
            .iter()
            .any(|d| d.header.hashed_key == lower_half_key),
        "new shard has a lower-half delta — redistribution leaked \
         a delta that should have stayed in source.",
    );
    // A copy there could put an old policy over a newer one on a node that
    // applies the two logs one after the other.
    assert_eq!(new_deltas.len(), 1, "the namespace's entry was copied");
}

/// Helper: build a `RaftShardStore` + a single shard with a real
/// listener address (so `split_shard` can spawn a new Raft group
/// on the multiplexed listener).
fn single_node_with_shard_and_addr(rt: &tokio::runtime::Runtime) -> (RaftShardStore, ShardId) {
    let port = find_port();
    let mut peers = BTreeMap::new();
    peers.insert(1u64, format!("127.0.0.1:{port}"));

    let store = RaftShardStore::new(1, peers, None);
    let shard_id = make_shard_id(40);
    store.create_shard(
        shard_id,
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
        Some(&format!("127.0.0.1:{port}")),
    );
    store.initialize_shard(shard_id).expect("initialize");
    rt.block_on(async { tokio::time::sleep(Duration::from_secs(2)).await });
    (store, shard_id)
}

/// `LogOps::set_shard_state` was a no-op stub. Now wired through
/// `LogCommand::SetShardState` so cutover transitions
/// (`Healthy` → `Splitting`/`Merging` → `Healthy`/`Retiring`) are
/// Raft-replicated.
#[test]
fn logops_set_shard_state_persists_change() {
    let rt = make_runtime();
    let (store, shard_id) = single_node_store_with_shard(&rt);

    LogOps::set_shard_state(&store, shard_id, ShardState::Splitting);

    let info = rt.block_on(store.shard_health(shard_id)).unwrap();
    assert_eq!(
        info.state,
        ShardState::Splitting,
        "set_shard_state did not transition the shard through Raft. \
         ADR-033 splits cannot complete without this state machine \
         working."
    );
}

/// I-L15: an append whose `hashed_key` lies outside the shard's replicated
/// range must be refused, on the Raft path as well as the in-memory one.
///
/// Before this landed, `OpenRaftLogStore::append_delta` pre-checked only
/// maintenance mode -- its docstring claimed it checked the key range too,
/// and nothing on either side did: the state machine stores `range_start` /
/// `range_end` from `UpdateShardRange` and never read them. So a misrouted
/// write was *committed through consensus and replicated*, while
/// `MemShardStore::append_delta` rejected the identical request. The window
/// that matters is post-split: `split_shard` narrows the source's range and
/// gives the new shard the upper half, so a client writing through a stale
/// topology map lands on the wrong half.
#[test]
fn append_delta_outside_the_shard_range_is_refused() {
    use kiseki_common::ids::ChunkId;
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    use kiseki_log::traits::AppendDeltaRequest;
    use kiseki_log::OperationType;

    let rt = make_runtime();
    let (store, shard_id) = single_node_store_with_shard(&rt);

    // Narrow the shard to the upper half, exactly as `split_shard` does to
    // the new shard (`raft_shard_store.rs:2125`).
    let mut range_start = [0u8; 32];
    range_start[0] = 0x80;
    LogOps::update_shard_range(&store, shard_id, range_start, [0xFFu8; 32]);

    let make_req = |hashed_key: [u8; 32]| AppendDeltaRequest {
        shard_id,
        tenant_id: test_tenant(),
        operation: OperationType::Create,
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        hashed_key,
        chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
            [0xab; 32],
        ))],
        payload: vec![0xab; 64],
        has_inline_data: false,
    };

    rt.block_on(async {
        let err = LogOps::append_delta(&store, make_req([0x10u8; 32]))
            .await
            .expect_err(
                "a lower-half key must not be committed to a shard that owns \
                 only the upper half -- this is the misrouted-write case",
            );
        assert!(
            matches!(err, LogError::KeyOutOfRange(s) if s == shard_id),
            "expected KeyOutOfRange for the owning shard, got {err:?}",
        );

        // Discriminator: an in-range key still commits. Without this, a
        // guard that rejected every append would satisfy the assertion
        // above.
        LogOps::append_delta(&store, make_req([0xa0u8; 32]))
            .await
            .expect("an in-range key must still commit");

        // An entry about a namespace belongs in the namespace's shard,
        // whatever its key is.
        let mut of_namespace = make_req([0x10u8; 32]);
        of_namespace.operation = OperationType::NamespaceCreate;
        of_namespace.chunk_refs.clear();
        LogOps::append_delta(&store, of_namespace)
            .await
            .expect("a namespace entry is not judged by its key");
    });
}

/// #374 item 4: the multi-node split path admits only a Healthy shard
/// (I-O6, ADR-034 §5), and a refused split leaves the source as it was.
#[test]
fn split_is_refused_in_maintenance_and_mid_merge() {
    let rt = make_runtime();
    let (store, shard_id) = single_node_store_with_shard(&rt);

    rt.block_on(store.set_maintenance(shard_id, true)).unwrap();
    let r = LogOps::split_shard(&store, shard_id, make_shard_id(40), NodeId(1));
    assert!(matches!(r, Err(LogError::MaintenanceMode(_))), "{r:?}");
    rt.block_on(store.set_maintenance(shard_id, false)).unwrap();

    LogOps::set_shard_state(&store, shard_id, ShardState::Merging);
    let r = LogOps::split_shard(&store, shard_id, make_shard_id(41), NodeId(1));
    assert!(matches!(r, Err(LogError::ShardBusy { .. })), "{r:?}");
    let info = rt.block_on(store.shard_health(shard_id)).unwrap();
    assert_eq!(
        info.state,
        ShardState::Merging,
        "a refused split changes nothing"
    );
    assert!(
        !store.has_shard(make_shard_id(41)),
        "no target shard was created"
    );
}
