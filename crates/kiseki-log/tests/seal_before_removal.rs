//! I-V3 (adversary F2), end to end on a real 4-voter durable shard.
//!
//! The recovery gather's overlap argument covers only ack quorums inside
//! the current voters. Here an intent is held only by two followers, B and
//! C: an ack quorum that excludes the leader, as when the leader's hop
//! failed. If C is removed without first folding the intent into the log,
//! it sits on B alone, and a 3-voter gather `{leader, D}` meets
//! `N − min_acks + 1 = 2` while missing it.
//!
//! `RaftShardStore::seal_and_remove_member` must therefore leave the intent
//! in the log by the time it returns. The test first shows that nothing
//! else incorporates it: the leader's committer drains only its own store,
//! this term's election recovery has already run (the sentinel drained), and
//! the periodic pull is switched off here.
//!
//! What it models: at 4 voters the coalescer needs 3 copies, so an intent
//! on {B, C} alone is one acked at 3 voters before a drain promoted the
//! fourth. What it proves: the barrier runs before the removal. What it
//! does not: the seal itself. Any 3 of 4 views include B or C, so a plain
//! barrier would pass too. The seal's own job is refusing acks after the
//! barrier, which `intent_seal` and `intent_sync` unit tests and their
//! mutants cover. It asserts that the tip advanced, not which key landed.
//!
//! Plain `#[test]` with an owned runtime, as in `intent_put_and_fan.rs`:
//! `OpenRaftLogStore` paths block internally.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::doc_markdown,
    clippy::too_many_lines,
    clippy::cast_possible_truncation
)]

#[path = "common/sealed.rs"]
mod common;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use kiseki_common::ids::{ChunkId, NodeId, OrgId, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps};
use kiseki_log::RaftShardStore;

fn wait_listening(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match std::net::TcpStream::connect(addr) {
            Ok(_) => return,
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("listener at {addr} never came up: {e}"),
        }
    }
}

fn test_shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(0x5ea1_0001_u128))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0x5ea1_0002_u128))
}

fn find_ports(n: usize) -> Vec<u16> {
    (0..n)
        .map(|_| {
            std::net::TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        })
        .collect()
}

fn seq(physical_ms: u64, node: u64) -> PerspectiveSeq {
    PerspectiveSeq(HybridLogicalClock {
        physical_ms,
        logical: 0,
        node_id: NodeId(node),
    })
}

fn intent(s: PerspectiveSeq) -> WriteIntent {
    WriteIntent {
        perspective_seq: s,
        idempotency_key: None,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id: test_shard(),
                tenant_id: test_tenant(),
                operation: OperationType::Create,
                timestamp: DeltaTimestamp {
                    hlc: s.0,
                    wall: WallTime {
                        millis_since_epoch: s.0.physical_ms,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ntp,
                },
                hashed_key: [s.0.physical_ms as u8; 32],
                chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [s.0.physical_ms as u8; 32],
                ))],
                payload: common::sealed(&[0xab]),
                has_inline_data: false,
            },
            new_chunks: vec![NewChunkMeta {
                chunk_id: [s.0.physical_ms as u8; 32],
                placement: vec![1, 2, 3],
                original_len: 64,
            }],
            inline_payloads: vec![],
        },
    }
}

#[test]
#[ignore = "slow: 4-node Raft election, recovery round and membership change"]
fn a_removed_voters_acked_intent_is_in_the_log_before_it_leaves() {
    std::env::remove_var("KISEKI_MIN_ACKS"); // default 2
                                             // The leader's periodic pull (I-L2) would hide what this test isolates.
    std::env::set_var("KISEKI_INTENT_PULL_INTERVAL_MS", "3600000");
    let ports = find_ports(4);
    let peers: BTreeMap<u64, String> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| ((i + 1) as u64, format!("127.0.0.1:{p}")))
        .collect();
    let mut nodes = Vec::new();
    let mut dirs = Vec::new();
    for id in 1..=4u64 {
        let dir = tempfile::tempdir().unwrap();
        let store = RaftShardStore::new(id, peers.clone(), Some(dir.path().to_path_buf()));
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(id),
            ShardConfig::default(),
            Some(&peers[&id]),
        );
        wait_listening(&peers[&id]);
        nodes.push(store);
        dirs.push(dir);
    }
    nodes[0]
        .initialize_shard(test_shard())
        .expect("init membership");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(120);
    let leader_id = loop {
        if let Ok(info) = rt.block_on(LogOps::shard_health(&nodes[0], test_shard())) {
            if let Some(l) = info.leader {
                break l.0;
            }
        }
        assert!(Instant::now() < deadline, "no leader within 120s");
        std::thread::sleep(Duration::from_millis(100));
    };
    let leader = &nodes[(leader_id - 1) as usize];
    let followers: Vec<u64> = (1..=4).filter(|n| *n != leader_id).collect();
    let (b, c) = (followers[0], followers[1]);
    let tip = |store: &RaftShardStore| {
        rt.block_on(LogOps::shard_health(store, test_shard()))
            .map_or(0, |i| i.tip.0)
    };

    // The supervisor is past its election recovery: a sentinel in the
    // leader's own store is incorporated.
    leader
        .intent_store(test_shard())
        .unwrap()
        .put(intent(seq(10, leader_id)))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    while tip(leader) < 1 {
        assert!(Instant::now() < deadline, "sentinel never incorporated");
        std::thread::sleep(Duration::from_millis(25));
    }
    let before = tip(leader);

    // An intent acked on {B, C} only: the leader missed it.
    let stranded = intent(seq(20, b));
    for id in [b, c] {
        nodes[(id - 1) as usize]
            .intent_store(test_shard())
            .unwrap()
            .put(stranded.clone())
            .unwrap();
    }
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        tip(leader),
        before,
        "nothing incorporates a followers-only intent unprompted, so the test can tell"
    );

    rt.block_on(leader.seal_and_remove_member(test_shard(), c))
        .expect("seal and remove C");
    assert!(
        !leader
            .membership_view(test_shard())
            .is_some_and(|v| v.voters.contains(&c)),
        "C is still a voter"
    );
    assert!(
        tip(leader) > before,
        "C was removed while the intent acked on {{B, C}} was not in the log"
    );

    for n in &nodes {
        n.shutdown();
    }
    drop(dirs);
}
