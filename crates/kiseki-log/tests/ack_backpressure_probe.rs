//! #261 ACK-BACKPRESSURE INTEGRATION PROBE — three shard INSTANCES, one node.
//!
//! The four unit tests in `committer_pipeline::ack_backpressure_tests` prove
//! `await_backlog_headroom` behaves: it releases on the signal, releases at
//! the cap, and no-ops when disabled or under the limit. **None of them
//! drives `put_intent_and_fan`.** Until this file the claim "the gate
//! engages in production" rested on the wiring being right, not on a
//! witness — the exact Specified/Proven/Enforced gap this programme exists
//! to close. A proof does not imply a caller.
//!
//! # Why three INSTANCES and not three nodes
//!
//! Three nodes would drag in a Raft election, whose flakiness this crate
//! already documents (`put_intent_and_fan_reaches_quorum_on_three_nodes`:
//! 600 s watchdog, "240 s+ under CI starvation"), and would measure the
//! whole stack. The gate sits strictly below election: one node, three
//! shards, three committers, three independent backlog cells. That isolates
//! the layer under test, consistent with the rest of this session's probes.
//!
//! # The property that matters
//!
//! The signal lives in `ShardAckPath`, per shard. So a backlogged shard must
//! gate **only itself**. A global gate would also throttle idle shards —
//! converting one slow device into a cluster-wide stall, which is strictly
//! worse than the unbounded backlog #261 set out to fix. Shard B and C
//! carry no load here precisely so their counters can be asserted at zero.

//! # What this measured (2026-12-13, Ryzen 7 6800H, ext4/NVMe)
//!
//! 6 waves x 2,000 = 12,000 intents at `limit=1`, three runs:
//!
//! | wave | 1 | 2 | 3 | 4 | 5 | 6 |
//! |---|---|---|---|---|---|---|
//! | run 1 | 9.7 ms | 5.1 | 4.1 | 4.9 | **66.6** | **216.3** |
//! | run 2 | 10.9 | 6.5 | 5.0 | 4.2 | **63.0** | **216.5** |
//! | run 3 | 11.6 | 5.6 | 4.8 | 3.9 | **77.7** | **218.6** |
//!
//! Wall 306-322 ms, ~39k intent/s, `parked_per_ack` 35.5 ms, 0 errors,
//! 0 exhausted, idle shards 0.000 s parked. Three runs agreed to a few ms.
//!
//! ## THE GATE IS ONE DRAIN TICK LATE
//!
//! Four waves pass ungated before it engages. The signal is published by
//! `observe_backlog` at a drain tick, so backlog must become OBSERVABLE
//! before the gate can act: a burst that fits inside one tick window is
//! never gated, however large.
//!
//! This was found BY this probe, not reasoned out. Its first version
//! asserted the gate had engaged after a single 2,000-intent burst and was
//! **flaky with no code change** — one run finished in 11 ms ungated and
//! failed the assert, the next took 114 ms gated and passed. The unit tests
//! in `committer_pipeline` all passed throughout, because they call
//! `await_backlog_headroom` directly and never go through the drain.
//!
//! The behaviour is sound for what #261 is for — sustained overload always
//! becomes visible, and the production default (`8 * DRAIN_BATCH_CAP`) is
//! chosen NOT to fire on healthy bursts. It is recorded because "the ack
//! path pushes back" is true only of sustained load, and a reader entitled
//! to assume it bounds a single burst would be wrong.
//!
//! ## "Idle" was not idle
//!
//! A second version asserted that BOTH unloaded shards parked zero, and
//! failed on a run where shard B parked 0.106 s. That was the gate working:
//! B takes the 10 baseline writes, and at `limit=1` a single pending intent
//! already exceeds the limit, so B gated on its OWN backlog. Correct
//! behaviour, reported as a cross-instance leak.
//!
//! Only shard C — written to never — can witness a leak. Wall time also
//! varies run to run (221-508 ms across four runs) because WHEN the first
//! drain tick lands shifts which wave gets clamped; `parked > 0` over
//! sustained load is stable, exact timing is not. Assert the invariant, not
//! the schedule.
//!
//! `parked_total` is a SUM over concurrent waiters: 2k parked tasks turn one
//! second of wall time into ~2,000 s. Read `parked_per_ack` instead.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stdout)]

#[path = "common/sealed.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kiseki_common::ids::{ChunkId, NodeId, OrgId, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps};
use kiseki_log::RaftShardStore;

/// Intents per wave.
const WAVE: u64 = 2_000;
/// Waves of sustained load. Four is the measured floor before the gate
/// engages (see the module header); six leaves margin on a slower host.
const WAVES: u64 = 6;

/// Serialises the process-wide env this probe pins. Mirrors
/// `MIN_ACKS_ENV_LOCK` in `intent_put_and_fan.rs` — the established pattern
/// in this crate for a knob with no builder seam.
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn shard(n: u128) -> ShardId {
    ShardId(uuid::Uuid::from_u128(0x0261_0000 + n))
}

fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(0x0475_b07e))
}

/// The `nth` write of the test, sequenced now: the shard takes none from before its
/// settled floor, which follows the clock.
fn intent_for(s: ShardId, nth: u64) -> WriteIntent {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let physical_ms = u64::try_from(now.expect("after 1970").as_millis()).expect("fits");
    let hlc = HybridLogicalClock {
        physical_ms,
        logical: u32::try_from(nth).expect("a small number"),
        node_id: NodeId(1),
    };
    WriteIntent {
        perspective_seq: PerspectiveSeq(hlc),
        idempotency_key: None,
        append: AppendChunkAndDeltaRequest {
            delta: AppendDeltaRequest {
                shard_id: s,
                tenant_id: tenant(),
                operation: OperationType::Update,
                timestamp: DeltaTimestamp {
                    hlc,
                    wall: WallTime {
                        millis_since_epoch: physical_ms,
                        timezone: "UTC".into(),
                    },
                    quality: ClockQuality::Ptp,
                },
                hashed_key: [0x2bu8; 32],
                chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                    [0x11u8; 32],
                ))],
                payload: common::sealed(&[0xde, 0xad, 0xbe, 0xef]),
                has_inline_data: true,
            },
            new_chunks: vec![NewChunkMeta {
                chunk_id: [0x33u8; 32],
                placement: vec![1],
                original_len: 4096,
            }],
            inline_payloads: vec![],
        },
    }
}

/// Read a labelled metric out of the default Prometheus registry via the
/// TEXT exposition format.
///
/// Deliberately not the protobuf accessors: those shift shape between
/// prometheus/protobuf releases (`get_counter().get_value()` does not
/// compile against the version pinned here), while the text format is the
/// stable, documented surface. Returns 0.0 when the metric carries no
/// sample for that shard — which is itself the assertion for the idle
/// instances.
fn metric_for(name: &str, shard_label: &str) -> f64 {
    use prometheus::Encoder as _;
    let mut buf = Vec::new();
    prometheus::TextEncoder::new()
        .encode(&prometheus::gather(), &mut buf)
        .expect("encode metrics");
    let text = String::from_utf8(buf).expect("metrics are utf8");
    let needle = format!(r#"shard="{shard_label}""#);
    text.lines()
        .filter(|l| l.starts_with(name) && l.contains(&needle))
        .filter_map(|l| l.rsplit_once(' '))
        .find_map(|(_, v)| v.trim().parse::<f64>().ok())
        .unwrap_or(0.0)
}

/// Drive a burst at ONE of three shard instances with the gate set to engage
/// on any backlog at all, and show: every write succeeds (it waits, it never
/// fails), the loaded shard parks, and the two idle shards do not.
#[test]
// A probe body is a linear script: spawn, wait, load, measure, assert.
// Splitting it to satisfy the line limit would scatter that sequence across
// helpers and make the measurement harder to follow, not easier.
#[allow(clippy::too_many_lines)]
#[ignore = "slow: perf/integration probe — spawns a durable node with 3 shard committers and drives a 2k-intent burst"]
fn ack_gate_engages_on_a_real_shard_and_only_that_shard() {
    let _env = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Single node: the fan has no peers, so the ack floor must be 1 or every
    // PUT fails `QuorumLost` before reaching the gate.
    std::env::set_var("KISEKI_MIN_ACKS", "1");
    // Engage on ANY backlog. The production default (8 rounds of slack) is
    // deliberately chosen NOT to fire on healthy bursts, so leaving it would
    // make this probe assert nothing.
    std::env::set_var("KISEKI_INTENT_BACKLOG_LIMIT", "1");

    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let addr = format!("127.0.0.1:{port}");
    let peers: BTreeMap<u64, String> = [(1u64, addr.clone())].into_iter().collect();

    let dir = tempfile::tempdir().unwrap();
    // `Arc` because the burst spawns 2k tasks that each need the store and
    // `RaftShardStore` is not `Clone`.
    let store = std::sync::Arc::new(RaftShardStore::new(
        1,
        peers,
        Some(dir.path().to_path_buf()),
    ));

    // THREE instances on one node: three committers, three backlog cells.
    let shards = [shard(1), shard(2), shard(3)];
    for (i, s) in shards.iter().enumerate() {
        store.create_shard(
            *s,
            tenant(),
            NodeId(1),
            ShardConfig::default(),
            // Only the first registers the listener; the rest share the node.
            if i == 0 { Some(addr.as_str()) } else { None },
        );
        store.initialize_shard(*s).expect("init membership");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    // Wait for each shard to have a leader before driving load, so the burst
    // measures the gate and not an election.
    for s in &shards {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            match rt.block_on(store.shard_health(*s)) {
                Ok(info) if info.leader.is_some() => break,
                _ if Instant::now() > deadline => panic!("shard {s:?} never elected a leader"),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    let loaded = shards[0];

    // Baseline: a few writes on an IDLE shard, for comparison.
    let idle_start = Instant::now();
    for i in 0..10u64 {
        rt.block_on(store.put_intent_and_fan(shards[1], intent_for(shards[1], 1_000 + i)))
            .expect("idle-shard write must succeed");
    }
    let idle_per_write = idle_start.elapsed() / 10;

    // SUSTAINED load on ONE shard, spanning several drain-tick windows.
    //
    // A single burst is NOT enough and the first version of this probe was
    // flaky because of it: it asserted the gate had engaged, then failed on
    // one run (burst finished in 11 ms, ungated) and passed on the next
    // (114 ms, gated) with no code change. The gate publishes its signal at
    // drain ticks, so a burst that fits inside one tick window is never
    // gated — see the one-tick-latency note in the module header. Sustained
    // waves guarantee at least one tick observes real backlog, which is also
    // the condition #261 exists to handle.
    let l0 = format!("{}", loaded.0);
    let mut total_errors = 0usize;
    let mut wave_walls = Vec::with_capacity(usize::try_from(WAVES).unwrap_or(8));
    let sustained_start = Instant::now();
    for w in 0..WAVES {
        let t = Instant::now();
        let errs = rt.block_on(async {
            let mut set = tokio::task::JoinSet::new();
            for i in 0..WAVE {
                let s = std::sync::Arc::clone(&store);
                let nth = 10_000 + w * WAVE + i;
                // As the gateway does: wait for room, then take the sequence
                // (ADR-047 R3-4). The put itself does not wait.
                set.spawn(async move {
                    s.await_intent_room(loaded).await;
                    s.put_intent_and_fan(loaded, intent_for(loaded, nth)).await
                });
            }
            let mut e = 0usize;
            while let Some(j) = set.join_next().await {
                if j.expect("task panicked").is_err() {
                    e += 1;
                }
            }
            e
        });
        total_errors += errs;
        wave_walls.push(t.elapsed());
    }
    let sustained_wall = sustained_start.elapsed();

    let l1 = format!("{}", shards[1].0);
    let l2 = format!("{}", shards[2].0);
    let parked = metric_for("kiseki_log_ack_backpressure_seconds_total", &l0);
    let parked_idle_b = metric_for("kiseki_log_ack_backpressure_seconds_total", &l1);
    let parked_idle_c = metric_for("kiseki_log_ack_backpressure_seconds_total", &l2);
    let exhausted = metric_for("kiseki_log_ack_backpressure_exhausted_total", &l0);
    let total = WAVE * WAVES;

    // `parked` is a SUM over concurrent waiters, so it exceeds wall time by
    // roughly the concurrency factor — 2k parked tasks make a second of wall
    // time read as ~2000 s. Report the per-ack mean too, which is the number
    // an operator can actually reason about.
    println!(
        "ACK-GATE 3-instance sustained: {WAVES}x{WAVE}={total} intents          wall={sustained_wall:?} ({:.0} intent/s) errors={total_errors}          parked_total={parked:.1}s parked_per_ack={:.2}ms exhausted={exhausted:.0}          | idle per-write={idle_per_write:?} parked(B)={parked_idle_b:.3}s          parked(C)={parked_idle_c:.3}s",
        f64::from(u32::try_from(total).unwrap_or(u32::MAX)) / sustained_wall.as_secs_f64(),
        (parked / f64::from(u32::try_from(total).unwrap_or(u32::MAX))) * 1_000.0,
    );
    println!("ACK-GATE per-wave walls: {wave_walls:?}");

    // 1. IT WAITS, IT NEVER FAILS — the whole stance of #261.
    assert_eq!(total_errors, 0, "the gate must delay acks, never fail them");

    // 2. The gate engaged on a REAL shard through `await_intent_room` —
    //    the witness the unit tests cannot provide.
    assert!(
        parked > 0.0,
        "gate never engaged across {total} sustained intents at limit=1 —          the signal is not reaching the ack path"
    );

    // 3. PER SHARD, not global. A global gate would turn one slow device
    //    into a cluster-wide stall — strictly worse than the unbounded
    //    backlog #261 set out to fix.
    //
    //    **Shard C is the witness, not B.** B takes the 10 baseline writes,
    //    so at `limit=1` it can legitimately park on its OWN backlog — one
    //    pending intent already exceeds the limit. An earlier version of
    //    this probe asserted B == 0 and failed on a run where a drain tick
    //    landed mid-baseline (B parked 0.106 s), which was correct gate
    //    behaviour reported as a leak. C receives no writes at all, so any
    //    parking there could ONLY come from A's backlog.
    assert_eq!(
        parked_idle_c, 0.0,
        "never-written shard C was gated — the backlog signal is leaking \
         across instances"
    );

    //    B may park on its own 10 writes, but must not park at A's scale:
    //    10 intents cannot produce the parking that 12,000 do.
    assert!(
        parked_idle_b < parked / 10.0,
        "shard B parked {parked_idle_b:.3}s against A's {parked:.3}s — too \
         close to A's scale to be explained by B's own 10 writes"
    );

    // 4. The committer kept draining: nothing was released by the cap.
    assert_eq!(
        exhausted, 0.0,
        "{exhausted} acks released by ACK_BACKPRESSURE_MAX_WAIT — the committer \
         stopped draining; the gate would be masking a wedge, not shaping load"
    );

    store.shutdown();
    std::env::remove_var("KISEKI_INTENT_BACKLOG_LIMIT");
    std::env::remove_var("KISEKI_MIN_ACKS");
}
