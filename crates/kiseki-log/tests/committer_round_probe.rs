#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::doc_markdown,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::items_after_statements
)]
//! GH #230 step-0 probe — the per-shard committer's incorporate-round
//! latency shape, measured locally against a REAL 3-node Raft group
//! (loopback TCP, fjall persistent log, sync-per-write fsync — the
//! exact multi-node production configuration).
//!
//! The issue's premise (from the 2026-06-10 GCP run): one
//! `committer.sink_incorporate` round ≈ 449 ms per ~608-intent batch,
//! "believed dominated by the 100 ms group-commit log-flush interval
//! (`KISEKI_RAFT_FLUSH_INTERVAL_MS`)". This probe tests that premise:
//!
//! 1. **Code fact (no measurement needed):** `KISEKI_RAFT_FLUSH_INTERVAL_MS`
//!    never reaches the multi-node Raft path. It only gates the
//!    single-node `PersistentShardStore` in `kiseki-server/runtime.rs`.
//!    The per-shard `OpenRaftLogStore` opens `FjallRaftLogStore` with
//!    `sync_per_write = true` (one inline `PersistMode::SyncAll` per
//!    openraft append batch) unless `KISEKI_RAFT_FSYNC_WINDOW_US` +
//!    `KISEKI_RAFT_FSYNC_BATCH` opt into the #151 coalescer. There is
//!    NO 100 ms periodic gate in `client_write`'s completion path.
//! 2. **Round latency vs batch size** (serial `append_intents`, the
//!    production sink call): does a 1000-item batch cost ~the same as
//!    a 76-item batch (latency-bound) or scale with items
//!    (bandwidth/apply-bound)?
//! 3. **Pipelining headroom**: same total intents, but submitted with
//!    2–3 rounds in flight (`client_write_ff` + `ProgressResponder`,
//!    single submitter so log order = submission order). The ratio
//!    serial/pipelined is the depth-N lift the #230 fix can claim.
//!
//! `#[ignore]` — manual perf probes, run with:
//! ```sh
//! cargo nextest run -p kiseki-log --run-ignored=only committer_round
//! ```

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_common::time::HybridLogicalClock;
use kiseki_log::committer_pipeline::DEFAULT_PIPELINE_DEPTH;
use kiseki_log::raft::OpenRaftLogStore;
use kiseki_log::raft_store::{IncorporateItem, InlinePayloadEntry};
use kiseki_raft::tcp_transport::RaftRpcListener;

fn shard_a() -> ShardId {
    ShardId(uuid::Uuid::from_u128(0xc0c0_c0c0_u128))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0xe041_0230_u128))
}

fn find_ports(n: usize) -> Vec<u16> {
    let mut ports = Vec::with_capacity(n);
    for _ in 0..n {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        ports.push(listener.local_addr().unwrap().port());
    }
    ports
}

fn peers_map(ports: &[u16]) -> BTreeMap<u64, String> {
    ports
        .iter()
        .enumerate()
        .map(|(i, port)| ((i + 1) as u64, format!("127.0.0.1:{port}")))
        .collect()
}

fn make_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// One intent shaped like the GCP run's: ~512 B delta payload (the
/// composition record), one chunk ref, no inline payload. `seq_ms`
/// keys uniqueness (the SM dedups on perspective-seq, so every probe
/// item MUST have a distinct seq or later rounds no-op).
fn item(seq_ms: u64, payload_bytes: usize, inline_bytes: usize) -> IncorporateItem {
    let mut hashed_key = [0u8; 32];
    hashed_key[..8].copy_from_slice(&seq_ms.to_be_bytes());
    IncorporateItem {
        tenant_id_bytes: *test_tenant().0.as_bytes(),
        operation: 0, // Create
        hashed_key,
        chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(
            kiseki_common::ids::ChunkId([0xcd; 32]),
        )],
        payload: vec![0xab; payload_bytes],
        has_inline_data: inline_bytes > 0,
        new_chunks: vec![],
        perspective_seq: HybridLogicalClock {
            physical_ms: seq_ms,
            logical: 0,
            node_id: NodeId(1),
        },
        inline_payloads: if inline_bytes > 0 {
            vec![InlinePayloadEntry {
                chunk_id: hashed_key,
                payload: vec![0xee; inline_bytes],
            }]
        } else {
            vec![]
        },
    }
}

fn batch(
    start_ms: u64,
    n: usize,
    payload_bytes: usize,
    inline_bytes: usize,
) -> Vec<IncorporateItem> {
    (0..n as u64)
        .map(|i| item(start_ms + i, payload_bytes, inline_bytes))
        .collect()
}

struct Cluster {
    leader: Arc<OpenRaftLogStore>,
    _followers: Vec<Arc<OpenRaftLogStore>>,
    _tmp: tempfile::TempDir,
}

/// Spin up an N-node Raft group over loopback TCP with fjall
/// persistent log stores — the production multi-node configuration
/// (sync-per-write fsync, no coalescer, no flush interval).
async fn spawn_cluster(nodes: usize) -> Cluster {
    let tmp = tempfile::tempdir().unwrap();
    let ports = find_ports(nodes);
    let peers = peers_map(&ports);
    let mut stores = Vec::with_capacity(nodes);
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
    // Let the election settle and the leader stabilize.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let leader = Arc::clone(&stores[0]);
    Cluster {
        leader,
        _followers: stores.split_off(1),
        _tmp: tmp,
    }
}

fn stats(label: &str, lat: &mut [Duration], items_per_round: usize) {
    lat.sort_unstable();
    let n = lat.len();
    let mean = lat.iter().sum::<Duration>() / u32::try_from(n).unwrap_or(1);
    let per_s = if mean.as_secs_f64() > 0.0 {
        items_per_round as f64 / mean.as_secs_f64()
    } else {
        f64::INFINITY
    };
    println!(
        "COMMITTER-ROUND {label}: rounds={n} batch={items_per_round} \
         mean={mean:?} p50={:?} min={:?} max={:?} → {per_s:.0} intents/s/shard",
        lat[n / 2],
        lat[0],
        lat[n - 1]
    );
}

/// (2) Serial round latency vs batch size — the production
/// `append_intents` call (one `client_write`, awaited to apply),
/// exactly what `RaftLogIncorporationSink::incorporate` drives.
#[test]
#[ignore = "slow: #230 step-0 perf probe — 3-node Raft round latency vs batch size"]
fn measure_incorporate_round_serial_vs_batch_size() {
    let rt = make_runtime();
    let cluster = rt.block_on(spawn_cluster(3));
    let leader = Arc::clone(&cluster.leader);

    rt.block_on(async move {
        // Warmup — populate connections + steady-state fjall.
        for w in 0..5u64 {
            leader
                .append_intents(batch(1_000 + w * 10, 8, 512, 0))
                .await
                .expect("warmup append_intents");
        }

        let mut base_ms = 1_000_000u64;
        for &size in &[76usize, 152, 304, 608, 1000] {
            let rounds = 20usize;
            let mut lat = Vec::with_capacity(rounds);
            for _ in 0..rounds {
                let b = batch(base_ms, size, 512, 0);
                base_ms += size as u64;
                let t0 = Instant::now();
                leader.append_intents(b).await.expect("append_intents");
                lat.push(t0.elapsed());
            }
            stats("serial payload=512B", &mut lat, size);
        }

        // Inline-payload shape (≤4 KiB objects ride IN the intent):
        // each item carries a 3.5 KiB inline payload — a 608-item
        // batch is a ~2.2 MiB Raft entry.
        for &size in &[152usize, 608] {
            let rounds = 10usize;
            let mut lat = Vec::with_capacity(rounds);
            for _ in 0..rounds {
                let b = batch(base_ms, size, 512, 3_584);
                base_ms += size as u64;
                let t0 = Instant::now();
                leader.append_intents(b).await.expect("append_intents");
                lat.push(t0.elapsed());
            }
            stats("serial payload=512B+3.5KiB-inline", &mut lat, size);
        }
    });
}

/// (4) STEP-2 A/B — the actual production drain paths over the same
/// 3-node cluster + the same preloaded intent backlog:
///
/// - **BEFORE**: legacy serial `ShardCommitter::drain_local`
///   (`Committer::run` → sync `RaftLogIncorporationSink` → one
///   awaited `append_intents` per `DRAIN_BATCH_CAP` batch).
/// - **AFTER**: `PipelinedCommitter::drain_tick` at depth 2 and 3
///   (`client_write_ff` ordered submits, ≤ depth rounds in flight),
///   then `flush_in_flight` so the wall includes the last apply —
///   honest end-to-end comparison.
#[test]
#[ignore = "slow: #230 step-2 A/B probe — legacy serial drain vs pipelined drain"]
fn measure_drain_path_before_vs_after() {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, WallTime};
    use kiseki_log::committer_pipeline::PipelinedCommitter;
    use kiseki_log::delta::OperationType;
    use kiseki_log::intent::{InMemIntentStore, IntentStore, PerspectiveSeq, WriteIntent};
    use kiseki_log::raft_intent_sink::{IntentLogAppender, RaftLogIncorporationSink};
    use kiseki_log::shard_committer::ShardCommitter;
    use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
    use kiseki_log::LogError;

    /// Same role as the private `OpenRaftAppender` in
    /// `raft_shard_store.rs` — forwards the sync sink's appends
    /// through the `Arc`.
    struct ArcAppender(Arc<OpenRaftLogStore>);
    impl IntentLogAppender for ArcAppender {
        async fn append_intents(&self, items: Vec<IncorporateItem>) -> Result<(), LogError> {
            IntentLogAppender::append_intents(&*self.0, items).await
        }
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

    let rt = make_runtime();
    let cluster = rt.block_on(spawn_cluster(3));
    let leader = Arc::clone(&cluster.leader);
    let handle = rt.handle().clone();

    // Warmup.
    rt.block_on(async {
        leader
            .append_intents(batch(3_000, 8, 512, 0))
            .await
            .expect("warmup");
    });

    const BACKLOG: usize = 15_000; // 15 DRAIN_BATCH_CAP batches.
    let mut base_ms = 3_000_000u64;

    // BEFORE — legacy serial drain, production thread shape (dedicated
    // std::thread driving block_on, sync sink inside).
    {
        let store = preload(base_ms, BACKLOG);
        base_ms += BACKLOG as u64;
        let sink = RaftLogIncorporationSink::new(ArcAppender(Arc::clone(&leader)), handle.clone());
        let mut committer = ShardCommitter::new(store as Arc<dyn IntentStore>, sink, 3, 2);
        let h = handle.clone();
        let t0 = Instant::now();
        std::thread::spawn(move || {
            h.block_on(async move {
                committer.drain_local().expect("legacy drain");
            });
        })
        .join()
        .unwrap();
        let wall = t0.elapsed();
        println!(
            "DRAIN-AB before(serial drain_local): intents={BACKLOG} wall={wall:?} \
             → {:.0} intents/s/shard",
            BACKLOG as f64 / wall.as_secs_f64()
        );
    }

    // AFTER — pipelined drain at depth 2 and 3.
    for &depth in &[2usize, 3] {
        let store = preload(base_ms, BACKLOG);
        base_ms += BACKLOG as u64;
        let leader2 = Arc::clone(&leader);
        let wall = rt.block_on(async move {
            let mut pc = PipelinedCommitter::new(
                store as Arc<dyn IntentStore>,
                leader2,
                depth,
                "probe-shard".into(),
            );
            let t0 = Instant::now();
            let n = pc.drain_tick().await.expect("pipelined drain");
            assert_eq!(n, BACKLOG, "one tick submits the whole backlog");
            pc.flush_in_flight().await;
            t0.elapsed()
        });
        println!(
            "DRAIN-AB after(pipelined depth={depth}): intents={BACKLOG} wall={wall:?} \
             → {:.0} intents/s/shard",
            BACKLOG as f64 / wall.as_secs_f64()
        );
    }
}

/// (3) Pipelined rounds — single submitter, `client_write_ff` +
/// `ProgressResponder` (submission order = log order), depth 1/2/3.
/// Measures TOTAL wall time for the same number of intents; the
/// serial/pipelined ratio is the lift available to the #230 fix.
#[test]
#[ignore = "slow: #230 step-0 perf probe — pipelined incorporate rounds (depth 1-3)"]
fn measure_incorporate_round_pipelined_depth() {
    use kiseki_log::raft_store::LogCommand;
    use openraft::impls::ProgressResponder;

    let rt = make_runtime();
    let cluster = rt.block_on(spawn_cluster(3));
    let leader = Arc::clone(&cluster.leader);

    rt.block_on(async move {
        let raft = leader.raft_handle();
        // Warmup.
        for w in 0..5u64 {
            leader
                .append_intents(batch(2_000 + w * 10, 8, 512, 0))
                .await
                .expect("warmup");
        }

        let mut base_ms = 2_000_000u64;
        let size = 608usize;
        let total_rounds = 24usize;
        for &depth in &[1usize, 2, 3] {
            let t0 = Instant::now();
            let mut in_flight: std::collections::VecDeque<_> = std::collections::VecDeque::new();
            for _ in 0..total_rounds {
                let b = batch(base_ms, size, 512, 0);
                base_ms += size as u64;
                let cmd = LogCommand::IncorporateIntents { items: b };
                let (responder, _commit_rx, rx) = ProgressResponder::new();
                raft.client_write_ff(cmd, Some(responder))
                    .await
                    .expect("client_write_ff");
                in_flight.push_back(rx);
                while in_flight.len() >= depth {
                    let rx = in_flight.pop_front().unwrap();
                    rx.await
                        .expect("responder dropped")
                        .expect("client_write failed");
                }
            }
            while let Some(rx) = in_flight.pop_front() {
                rx.await
                    .expect("responder dropped")
                    .expect("client_write failed");
            }
            let wall = t0.elapsed();
            let total_intents = size * total_rounds;
            println!(
                "COMMITTER-PIPELINE depth={depth}: rounds={total_rounds} batch={size} \
                 wall={wall:?} → {:.0} intents/s/shard",
                total_intents as f64 / wall.as_secs_f64()
            );
        }
    });
}

/// (4) CPU flamegraph of the pipelined drain — **no docker, no `perf`**.
///
/// Three real Raft nodes over loopback TCP in ONE process, so this adds
/// no container isolation and no bridge-network hop to what it measures.
/// pprof samples via `setitimer`, so it needs neither a `perf` binary
/// nor a relaxed `perf_event_paranoid` (2 on this host).
///
/// **Read the output with one caveat in mind:** all three nodes live in
/// this process, so leader and follower CPU are merged into one
/// flamegraph. Follower append/fsync work appears as its own stacks, not
/// attributed to a node. Separating them needs process-per-node.
///
/// ```sh
/// cargo nextest run -p kiseki-log --release --run-ignored=only \
///     --test committer_round_probe --test-threads=1 flamegraph
/// ```
#[test]
#[ignore = "slow: manual CPU profile — writes target/flamegraph-committer-drain.svg"]
fn profile_pipelined_drain_flamegraph() {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, WallTime};
    use kiseki_log::committer_pipeline::PipelinedCommitter;
    use kiseki_log::delta::OperationType;
    use kiseki_log::intent::{InMemIntentStore, IntentStore, PerspectiveSeq, WriteIntent};
    use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};

    // Same fixture as `measure_drain_path_before_vs_after`, kept local
    // to match this file's per-test style and to leave that measured
    // probe untouched.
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

    let guard = pprof::ProfilerGuardBuilder::default()
        .frequency(999)
        .blocklist(&["libc", "libgcc", "pthread", "vdso"])
        .build()
        .expect("pprof guard");

    let rt = make_runtime();
    let cluster = rt.block_on(spawn_cluster(3));
    let leader = Arc::clone(&cluster.leader);

    // Warmup, so election and fjall file creation stay out of the
    // profile's hot stacks.
    rt.block_on(async {
        leader
            .append_intents(batch(3_000, 8, 512, 0))
            .await
            .expect("warmup");
    });

    const BACKLOG: usize = 15_000;
    // `ITIMER_PROF` only ticks while the process burns CPU, and this
    // path is overwhelmingly off-CPU (fsync + replication wait): one
    // 15k-intent drain yielded 91 samples for 331 ms of wall, ~0.27
    // cores. Repeat the drain so the profile has enough samples to
    // attribute. Each rep gets a fresh backlog; the cluster is reused.
    const REPS: usize = 12;
    let mut total = Duration::ZERO;
    let mut base = 4_000_000u64;
    for _ in 0..REPS {
        let store = Arc::new(InMemIntentStore::new());
        for i in 0..BACKLOG as u64 {
            store.put(write_intent(base + i)).unwrap();
        }
        base += BACKLOG as u64;
        let leader2 = Arc::clone(&leader);
        total += rt.block_on(async move {
            let mut pc = PipelinedCommitter::new(
                store as Arc<dyn IntentStore>,
                leader2,
                DEFAULT_PIPELINE_DEPTH,
                "flame-shard".into(),
            );
            let t0 = Instant::now();
            let n = pc.drain_tick().await.expect("pipelined drain");
            assert_eq!(n, BACKLOG, "one tick submits the whole backlog");
            pc.flush_in_flight().await;
            t0.elapsed()
        });
    }
    let wall = total;

    let report = guard.report().build().expect("pprof report");
    // An integration test's CWD is the CRATE dir, not the workspace
    // root, so a bare "target/..." resolves to crates/kiseki-log/target
    // and fails with NotFound.
    let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/flamegraph-committer-drain.svg");
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).expect("create target dir");
    }
    let file = std::fs::File::create(&out).expect("create svg");
    report.flamegraph(file).expect("render flamegraph");

    println!(
        "FLAMEGRAPH drain depth={DEFAULT_PIPELINE_DEPTH} reps={REPS} \
         intents={} wall={wall:?} → {:.0} intents/s/shard → {}",
        BACKLOG * REPS,
        (BACKLOG * REPS) as f64 / wall.as_secs_f64(),
        out.display()
    );
}

/// (5) Scaling sweep — **does per-node fsync load bind?**
///
/// The escalation
/// `specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`
/// models aggregate write throughput as `B x N x D / RF`, which at the
/// implemented `RF = N` collapses to a node-count-independent constant.
/// That model assumes the binding resource is **per-node fsync capacity**.
/// This probe tests that assumption directly, and it is the half of the
/// node-vs-shard experiment that is honest on one host.
///
/// **Why shard count and not node count.** N nodes here share ONE device,
/// so raising N raises fsyncs against the same disk — whereas on a real
/// cluster those land on N separate devices in parallel. A node-count
/// sweep on one host therefore measures disk contention, not RF coupling,
/// and would "confirm" the hypothesis for the wrong reason. Shard count is
/// different: a node really does host one fjall Database per shard
/// (`openraft_store.rs:217`, `raft/shard-{id}`), so S shards on one node is
/// the production layout, not an artifact.
///
/// Fixed 3 nodes, S shards driven concurrently, R rounds of B intents each.
///
/// **Predictions, stated before running:**
/// - If per-node fsync capacity binds, aggregate throughput **plateaus** as
///   S grows and per-round latency grows roughly in proportion to S.
/// - If it does not, aggregate grows ~linearly in S with **flat** latency,
///   which falsifies the capacity model as the explanation for the GCP
///   round and leaves the unexplained ~424 ms needing a different cause.
///
/// ```sh
/// cargo nextest run -p kiseki-log --release --run-ignored=only \
///     --test committer_round_probe --test-threads=1 shard_count --no-capture
/// ```
#[test]
#[ignore = "slow: scaling sweep — spawns up to 3x16 Raft groups; minutes"]
fn measure_round_latency_vs_shard_count() {
    fn shard_n(i: usize) -> ShardId {
        ShardId(uuid::Uuid::from_u128(0xc0c0_c0c0_u128 + i as u128))
    }

    /// Process CPU seconds (user+sys) from `/proc/self/stat`.
    ///
    /// Answers "is the node CPU-bound?" directly rather than extrapolating
    /// per-intent CPU from the drain flamegraph, which profiles a different
    /// path (pipelined drain, not `append_intents` rounds).
    ///
    /// Fields 14 (utime) and 15 (stime) are in USER_HZ ticks. `comm` can
    /// contain spaces and parens, so parse after the LAST ')': the next
    /// token is field 3, hence utime at index 11. USER_HZ is 100 on every
    /// Linux target this runs on; a wrong value would scale cores linearly,
    /// and ~1 core vs ~16 is not a 100x question.
    fn proc_cpu_seconds() -> f64 {
        let s = std::fs::read_to_string("/proc/self/stat").expect("read /proc/self/stat");
        let rest = &s[s.rfind(')').expect("stat comm paren") + 1..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        let utime: u64 = f[11].parse().expect("utime");
        let stime: u64 = f[12].parse().expect("stime");
        (utime + stime) as f64 / 100.0
    }

    const B: usize = 608; // same batch as probe (1), so figures compare
    const R: usize = 10;
    const NODES: usize = 3;

    let rt = make_runtime();

    println!();
    println!("SHARD-SWEEP nodes={NODES} batch={B} rounds/shard={R} (RF=N=3)");
    println!(
        "  {:>6}  {:>10}  {:>10}  {:>12}  {:>14}  {:>9}",
        "shards", "mean ms", "p50 ms", "agg int/s", "per-shard/s", "stores/node"
    );
    println!(
        "  (plus per-row: CPU cores busy during the measured window, of {} online)",
        std::thread::available_parallelism().map_or(0, std::num::NonZeroUsize::get)
    );

    for &shards in &[1usize, 2, 4, 8, 16] {
        let tmp = tempfile::tempdir().unwrap();
        let ports = find_ports(NODES);
        let peers = peers_map(&ports);

        let (leaders, all_stores) = rt.block_on(async {
            let mut registries = Vec::with_capacity(NODES);
            for port in &ports {
                let listener = RaftRpcListener::new(format!("127.0.0.1:{port}"), None);
                registries.push(listener.registry());
                tokio::spawn(async move {
                    let _ = listener.run().await;
                });
            }
            let mut leaders = Vec::with_capacity(shards);
            let mut all: Vec<Arc<OpenRaftLogStore>> = Vec::new();
            for sh in 0..shards {
                let sid = shard_n(sh);
                let mut stores = Vec::with_capacity(NODES);
                for (i, registry) in registries.iter().enumerate() {
                    let node_id = (i + 1) as u64;
                    let dir = tmp.path().join(format!("n{node_id}"));
                    std::fs::create_dir_all(&dir).unwrap();
                    let store = Arc::new(
                        OpenRaftLogStore::new(
                            node_id,
                            sid,
                            test_tenant(),
                            &peers,
                            Some(&dir),
                            None,
                        )
                        .await
                        .unwrap(),
                    );
                    registry.register_shard(sid, store.raft_handle());
                    stores.push(store);
                }
                stores[0].initialize_membership(&peers).await.unwrap();
                leaders.push(Arc::clone(&stores[0]));
                all.extend(stores);
            }
            // One settle for all groups; elections run concurrently.
            tokio::time::sleep(Duration::from_secs(3 + shards as u64 / 4)).await;
            (leaders, all)
        });

        // Warm each shard so first-touch is outside the measurement.
        rt.block_on(async {
            for (si, l) in leaders.iter().enumerate() {
                let _ = l
                    .append_intents(batch(1_000 + si as u64 * 100, 8, 512, 0))
                    .await;
            }
        });

        let cpu0 = proc_cpu_seconds();
        let t0 = Instant::now();
        let per_shard: Vec<Vec<Duration>> = rt.block_on(async {
            let mut handles = Vec::with_capacity(leaders.len());
            for (si, leader) in leaders.iter().enumerate() {
                let l = Arc::clone(leader);
                handles.push(tokio::spawn(async move {
                    let mut lat = Vec::with_capacity(R);
                    let mut base = 10_000_000u64 + si as u64 * 1_000_000;
                    for _ in 0..R {
                        let b = batch(base, B, 512, 0);
                        base += B as u64;
                        let t = Instant::now();
                        l.append_intents(b).await.expect("append_intents");
                        lat.push(t.elapsed());
                    }
                    lat
                }));
            }
            let mut out = Vec::with_capacity(handles.len());
            for h in handles {
                out.push(h.await.expect("shard task"));
            }
            out
        });
        let wall = t0.elapsed();
        let cpu_s = proc_cpu_seconds() - cpu0;

        let mut all_lat: Vec<Duration> = per_shard.into_iter().flatten().collect();
        all_lat.sort_unstable();
        let mean_ms =
            all_lat.iter().map(Duration::as_secs_f64).sum::<f64>() / all_lat.len() as f64 * 1000.0;
        let p50_ms = all_lat[all_lat.len() / 2].as_secs_f64() * 1000.0;
        let total_intents = (shards * B * R) as f64;
        let agg = total_intents / wall.as_secs_f64();

        println!(
            "  {:>6}  {:>10.2}  {:>10.2}  {:>12.0}  {:>14.0}  {:>9}",
            shards,
            mean_ms,
            p50_ms,
            agg,
            agg / shards as f64,
            shards
        );
        println!(
            "          cpu: {:.2} cores busy over {:.2}s wall ({:.1} us CPU per intent)",
            cpu_s / wall.as_secs_f64(),
            wall.as_secs_f64(),
            cpu_s * 1e6 / (shards * B * R) as f64
        );

        drop(leaders);
        drop(all_stores);
    }
    println!();
}
