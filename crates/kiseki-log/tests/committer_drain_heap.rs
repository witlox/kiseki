#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::doc_markdown,
    clippy::cast_precision_loss
)]
//! GH #230 — **heap** profile of the pipelined committer drain, the
//! companion to `committer_round_probe.rs`'s CPU flamegraph.
//!
//! # Why this is a separate test binary
//!
//! dhat needs `#[global_allocator]`, which is crate-scoped. An integration
//! test file is its own crate, so declaring it here confines the
//! instrumented allocator to this binary. Putting it in
//! `committer_round_probe.rs` would have added allocator overhead to the
//! latency and throughput numbers that file reports — those are published
//! in `specs/performance/2026-12-13-local-3node-committer-probe.md` and
//! must not be measured through a profiling allocator.
//!
//! The cost of that isolation is a duplicated 3-node harness (below). It is
//! a deliberate trade: duplication in a manual probe, against contaminating
//! a measurement of record. Keep it in sync with `spawn_cluster` in
//! `committer_round_probe.rs` if that one changes.
//!
//! ```sh
//! cargo nextest run -p kiseki-log --release --run-ignored=only \
//!     --test committer_drain_heap --test-threads=1 --no-capture
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::committer_pipeline::{PipelinedCommitter, DEFAULT_PIPELINE_DEPTH};
use kiseki_log::delta::OperationType;
use kiseki_log::intent::{InMemIntentStore, IntentStore, PerspectiveSeq, WriteIntent};
use kiseki_log::raft::OpenRaftLogStore;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
use kiseki_raft::tcp_transport::RaftRpcListener;

#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

fn shard_a() -> ShardId {
    ShardId(uuid::Uuid::from_u128(0xc0c0_c0c0_u128))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0xe041_0230_u128))
}

/// Bind-then-drop to get free loopback ports, as the CPU probe does.
fn find_ports(n: usize) -> Vec<u16> {
    let mut socks = Vec::with_capacity(n);
    for _ in 0..n {
        socks.push(std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    }
    socks
        .iter()
        .map(|s| s.local_addr().unwrap().port())
        .collect()
}

fn peers_map(ports: &[u16]) -> BTreeMap<u64, String> {
    ports
        .iter()
        .enumerate()
        .map(|(i, p)| ((i + 1) as u64, format!("127.0.0.1:{p}")))
        .collect()
}

fn write_intent(seq_ms: u64) -> WriteIntent {
    let mut hashed_key = [0u8; 32];
    hashed_key[..8].copy_from_slice(&seq_ms.to_be_bytes());
    let hlc = HybridLogicalClock {
        physical_ms: seq_ms,
        logical: 0,
        node_id: NodeId(1),
    };
    WriteIntent {
        perspective_seq: PerspectiveSeq(hlc),
        idempotency_key: None,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id: shard_a(),
                tenant_id: test_tenant(),
                operation: OperationType::Create,
                timestamp: DeltaTimestamp {
                    hlc,
                    wall: WallTime {
                        millis_since_epoch: seq_ms,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ntp,
                },
                hashed_key,
                chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(
                    kiseki_common::ChunkId([0xcd; 32]),
                )],
                payload: vec![0xab; 512],
                has_inline_data: false,
            },
            new_chunks: vec![],
            inline_payloads: vec![],
        },
    }
}

fn preload(start_ms: u64, n: usize) -> Arc<InMemIntentStore> {
    let store = Arc::new(InMemIntentStore::new());
    for i in 0..n as u64 {
        store.put(write_intent(start_ms + i)).unwrap();
    }
    store
}

/// Heap profile of one depth-2 drain against a real 3-node Raft group.
///
/// The profiler is built AFTER cluster bootstrap and warmup, so election,
/// fjall file creation and first-touch allocations are outside the
/// measurement window — what it reports is the drain's own allocation
/// behaviour.
///
/// Writes `target/dhat-committer-drain.json`, loadable in the DHAT viewer
/// (<https://nnethercote.github.io/dh_view/dh_view.html>) for the
/// allocation call-stacks; the printed summary is the headline.
#[test]
#[ignore = "slow: manual heap profile — runs a 3-node Raft group under dhat's \
            instrumented global allocator; writes target/dhat-committer-drain.json"]
fn profile_pipelined_drain_heap() {
    const BACKLOG: usize = 15_000;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    // ---- bootstrap a real 3-node group (outside the profile window) ----
    let tmp = tempfile::tempdir().unwrap();
    let ports = find_ports(3);
    let peers = peers_map(&ports);
    let leader = rt.block_on(async {
        let mut stores = Vec::with_capacity(3);
        for (i, port) in ports.iter().enumerate() {
            let node_id = (i + 1) as u64;
            let listener = RaftRpcListener::new(format!("127.0.0.1:{port}"), None);
            let registry = listener.registry();
            tokio::spawn(async move {
                let _ = listener.run().await;
            });
            let dir = tmp.path().join(format!("n{node_id}"));
            std::fs::create_dir_all(&dir).unwrap();
            let store = Arc::new(
                OpenRaftLogStore::new(node_id, shard_a(), test_tenant(), &peers, Some(&dir), None)
                    .await
                    .unwrap(),
            );
            registry.register_shard(shard_a(), store.raft_handle());
            stores.push(store);
        }
        stores[0].initialize_membership(&peers).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        Arc::clone(&stores[0])
    });

    // Warmup drain — keeps first-touch and lazy-init allocations out of
    // the window.
    {
        let warm = preload(2_000_000, 500);
        let l = Arc::clone(&leader);
        rt.block_on(async move {
            let mut pc = PipelinedCommitter::new(
                warm as Arc<dyn IntentStore>,
                l,
                DEFAULT_PIPELINE_DEPTH,
                "heap-warm".into(),
            );
            pc.drain_tick().await.expect("warmup drain");
            pc.flush_in_flight().await;
        });
    }

    // Build the backlog BEFORE the profiler so the fixture's own
    // allocations (15k WriteIntents) are not attributed to the drain.
    let store = preload(4_000_000, BACKLOG);

    // ---- profile window: the drain only ----
    let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/dhat-committer-drain.json");
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).expect("create target dir");
    }
    let profiler = dhat::Profiler::builder()
        .file_name(&out)
        .trim_backtraces(Some(24))
        .build();

    let l = Arc::clone(&leader);
    rt.block_on(async move {
        let mut pc = PipelinedCommitter::new(
            store as Arc<dyn IntentStore>,
            l,
            DEFAULT_PIPELINE_DEPTH,
            "heap-shard".into(),
        );
        let n = pc.drain_tick().await.expect("pipelined drain");
        assert_eq!(n, BACKLOG, "one tick submits the whole backlog");
        pc.flush_in_flight().await;
    });

    let stats = dhat::HeapStats::get();
    drop(profiler); // writes the JSON

    println!();
    println!("HEAP pipelined drain, depth={DEFAULT_PIPELINE_DEPTH}, intents={BACKLOG}");
    println!(
        "  peak heap        : {:>12} bytes ({:.2} MiB) in {} blocks",
        stats.max_bytes,
        stats.max_bytes as f64 / (1024.0 * 1024.0),
        stats.max_blocks
    );
    println!(
        "  total allocated  : {:>12} bytes ({:.2} MiB) in {} blocks",
        stats.total_bytes,
        stats.total_bytes as f64 / (1024.0 * 1024.0),
        stats.total_blocks
    );
    println!(
        "  per intent       : {:>12.1} bytes, {:.1} allocations",
        stats.total_bytes as f64 / BACKLOG as f64,
        stats.total_blocks as f64 / BACKLOG as f64
    );
    println!(
        "  still live at end: {:>12} bytes in {} blocks",
        stats.curr_bytes, stats.curr_blocks
    );
    println!("  dhat json        : {}", out.display());
    println!();
}
