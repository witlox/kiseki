#![allow(clippy::unwrap_used, clippy::expect_used)]
//! #372: a shard restarted after openraft purged its Raft log.
//!
//! The shard state machine is in memory, so after a restart it is empty
//! and must be rebuilt from the log; once openraft has purged a prefix of
//! that log there is nothing to rebuild the prefix from. This test drives
//! enough appends past a small snapshot threshold for a purge, then
//! restarts the shard over the same data dir.
//!
//! **This test pins the defect, it does not pass it.** Reproduced
//! 2026-12-17: the restart is refused with openraft's "Cannot re-apply
//! logs ... purged up to ...". The test asserts that refusal so Tier 2
//! stays green while the fix waits on D28a (persist the shard snapshot,
//! or `SnapshotPolicy::Never`). The fix makes this test fail: invert it
//! then to require every delta back after the restart.
//!
//! Its own binary: it sets `KISEKI_RAFT_SNAPSHOT_LOGS`.

use std::collections::BTreeMap;
use std::time::Duration;

use kiseki_common::ids::{OrgId, ShardId};
use kiseki_log::raft::OpenRaftLogStore;
use kiseki_log::traits::AppendDeltaRequest;
use kiseki_log::OperationType;

fn shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(0x372))
}

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn req(i: u32) -> AppendDeltaRequest {
    let mut key = [0u8; 32];
    key[..4].copy_from_slice(&i.to_be_bytes());
    AppendDeltaRequest {
        shard_id: shard(),
        tenant_id: tenant(),
        operation: OperationType::Create,
        timestamp: kiseki_common::time::DeltaTimestamp {
            hlc: kiseki_common::time::HybridLogicalClock {
                physical_ms: 1000 + u64::from(i),
                logical: 0,
                node_id: kiseki_common::ids::NodeId(1),
            },
            wall: kiseki_common::time::WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: kiseki_common::time::ClockQuality::Ntp,
        },
        hashed_key: key,
        chunk_refs: vec![],
        payload: vec![0xab; 16],
        has_inline_data: false,
    }
}

async fn open(dir: &std::path::Path, init: bool) -> Result<OpenRaftLogStore, String> {
    let mut peers = BTreeMap::new();
    peers.insert(1u64, "localhost:9372".to_owned());
    let store = OpenRaftLogStore::new(1, shard(), tenant(), &peers, Some(dir), None)
        .await
        .map_err(|e| format!("{e:?}"))?;
    if init {
        store
            .initialize_membership(&peers)
            .await
            .map_err(|e| format!("{e:?}"))?;
    }
    Ok(store)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "slow: #372 (2,000 Raft appends with fsync, then a restart)"]
async fn a_restart_over_a_purged_log_is_refused_today_372() {
    // This binary holds one test, and the variable is set before any thread
    // reads it.
    std::env::set_var("KISEKI_RAFT_SNAPSHOT_LOGS", "10");
    let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
    let dir = tempfile::tempdir_in(base).unwrap();

    let n: u32 = 2_000;
    let store = open(dir.path(), true).await.unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    for i in 0..n {
        store.append_delta(req(i)).await.unwrap();
    }
    // Let openraft build a snapshot and purge behind it.
    tokio::time::sleep(Duration::from_secs(2)).await;
    store.shutdown().await;

    let restarted = tokio::time::timeout(Duration::from_secs(20), open(dir.path(), false))
        .await
        .expect("restart hung");
    match restarted {
        Err(e) => assert!(
            e.contains("Cannot re-apply logs"),
            "#372 pinned: expected openraft's purged-log refusal, got {e}"
        ),
        Ok(_) => panic!(
            "#372 appears fixed: the shard restarted over a purged log. \
             Invert this test to require all {n} deltas back."
        ),
    }
}
