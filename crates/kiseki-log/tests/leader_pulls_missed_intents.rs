//! I-L2 / ADR-047 Finding D: an acked write must reach the log although the
//! leader never got a copy, with no election and no POSIX read to prompt it.
//!
//! The ack needs `min_acks` replicas, not the leader: when the leader's hop
//! fails, the rescue fan fills the quorum from the followers. The leader's
//! committer drains only its own store, so without a steady-state pull the
//! write stays unreadable for as long as that leader does.
//!
//! Plain `#[test]` with an owned runtime, as in `seal_before_removal.rs`.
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
#[ignore = "slow: 3-node Raft election and a pull round"]
fn an_intent_the_leader_missed_reaches_the_log_unprompted() {
    std::env::remove_var("KISEKI_MIN_ACKS"); // default 2
    let ports = find_ports(3);
    let peers: BTreeMap<u64, String> = ports
        .iter()
        .enumerate()
        .map(|(i, p)| ((i + 1) as u64, format!("127.0.0.1:{p}")))
        .collect();
    let mut nodes = Vec::new();
    let mut dirs = Vec::new();
    for id in 1..=3u64 {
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
    let followers: Vec<u64> = (1..=3).filter(|n| *n != leader_id).collect();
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

    // Acked on both followers, a quorum of 3; the leader's hop failed.
    let stranded = intent(seq(20, b));
    for id in [b, c] {
        nodes[(id - 1) as usize]
            .intent_store(test_shard())
            .unwrap()
            .put(stranded.clone())
            .unwrap();
    }
    // No election, no POSIX read. The bound is well inside the 60 s dedup
    // window, after which election recovery would drop the intent as ancient.
    let deadline = Instant::now() + Duration::from_secs(30);
    while tip(leader) == before {
        assert!(
            Instant::now() < deadline,
            "an acked write the leader missed was never incorporated"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // An election would have incorporated it too. The same leader throughout
    // means the pull did.
    let now = rt
        .block_on(LogOps::shard_health(leader, test_shard()))
        .unwrap();
    assert_eq!(
        now.leader.map(|l| l.0),
        Some(leader_id),
        "leadership moved, so this run proves nothing about the pull"
    );
    let landed = rt
        .block_on(LogOps::read_deltas(
            leader,
            kiseki_log::traits::ReadDeltasRequest {
                shard_id: test_shard(),
                from: kiseki_common::ids::SequenceNumber(before + 1),
                to: kiseki_common::ids::SequenceNumber(before + 1),
            },
        ))
        .unwrap();
    assert_eq!(landed[0].header.hashed_key, [20u8; 32]);

    for n in &nodes {
        n.shutdown();
    }
    drop(dirs);
}
