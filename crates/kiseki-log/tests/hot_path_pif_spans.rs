#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]
//! Does the `pif.*` decomposition actually EXPORT?
//!
//! `specs/escalations/2026-08-27-write-path-to-half-read.md` says of the
//! 12.0 ms intent fan: *"No finer `pif.*` sub-spans were exported in this
//! build (only `pif.total`); in-fan attribution … is the first task of
//! the next pass."* The sub-spans are not missing from the source —
//! `intent_fan_coalescer.rs` carries all six — so either they emit and
//! that snapshot did not scrape them, or there is an export defect.
//! This test settles which, and it is the only thing it is for.
//!
//! ## How to run it — it is NOT in any CI lane
//!
//! ```text
//! TMPDIR=/home/witlox/src/kiseki/target/bdd-tmp \
//!   cargo nextest run -p kiseki-log --features hot-path-trace \
//!   --test hot_path_pif_spans --no-capture
//! ```
//!
//! The whole file is behind `#![cfg(feature = "hot-path-trace")]`, so
//! without `--features hot-path-trace` it compiles to nothing and
//! reports zero tests. **Nothing in `Makefile`, `.config/nextest.toml`
//! or `.github/workflows/` enables that feature** (verified by grep —
//! zero matches in all three), so no CI lane compiles this file or any
//! `hot_timer!` call site. That is reported as a finding in its own
//! right, not worked around here.
//!
//! ## The registration trap
//!
//! `hot_path.rs:75-82` holds the `HistogramVec` in a **process-wide**
//! `OnceLock`, and `HotTimer::drop` is a silent no-op until
//! [`kiseki_tracing::hot_path::register`] latches it. A test that never
//! calls `register` sees an empty registry — and would pass trivially if
//! it asserted only "no unexpected labels". So:
//!
//! * `register` is called first, against this test's own `Registry`.
//! * Every assertion here is a POSITIVE one (label present, count > 0),
//!   so an unregistered histogram fails the test rather than passing it.
//!   Verified by mutation: skipping the `register` call fails on the
//!   first `pif.total` assertion.
//! * Because the `OnceLock` is process-wide and first-`register`-wins,
//!   both phases run inside ONE test function against ONE registry. Two
//!   `#[test]` fns would work under nextest (process per test) but the
//!   second would see an empty registry under plain `cargo test`.

// Gated on the MODULE, not the crate root: a crate-level
// `#![cfg(...)]` strips the `//!` docs above along with everything
// else, and the workspace's `missing_docs` lint then fails the
// feature-off `cargo clippy -- -D warnings` that CI actually runs.
#[cfg(feature = "hot-path-trace")]
#[path = "common/sealed.rs"]
mod common;

#[cfg(feature = "hot-path-trace")]
mod pif_spans {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use kiseki_common::ids::{ChunkId, NodeId, OrgId, ShardId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    use kiseki_log::delta::OperationType;
    use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
    use kiseki_log::raft_store::NewChunkMeta;
    use kiseki_log::shard::ShardConfig;
    use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
    use kiseki_log::RaftShardStore;

    const HISTOGRAM: &str = "kiseki_hotpath_step_duration_seconds";

    /// Slack on the decomposition inequalities. See the comment at the
    /// assertion site for why 15 % and why an inequality at all.
    const SLACK: f64 = 1.15;

    fn test_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(0x0475_b0fa_u128))
    }

    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(0x0475_b07e_u128))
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

    fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    fn rich_intent(s: PerspectiveSeq) -> WriteIntent {
        WriteIntent {
            perspective_seq: s,
            idempotency_key: None,
            append: AppendChunkAndDeltaRequest {
                delta: AppendDeltaRequest {
                    shard_id: test_shard(),
                    tenant_id: test_tenant(),
                    operation: OperationType::Update,
                    timestamp: DeltaTimestamp {
                        hlc: s.0,
                        wall: WallTime {
                            millis_since_epoch: s.0.physical_ms,
                            timezone: "UTC".into(),
                        },
                        quality: ClockQuality::Ptp,
                    },
                    hashed_key: [0x2bu8; 32],
                    chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(ChunkId(
                        [0x11u8; 32],
                    ))],
                    payload: crate::common::sealed(&[0xde, 0xad, 0xbe, 0xef]),
                    has_inline_data: true,
                },
                new_chunks: vec![NewChunkMeta {
                    chunk_id: [0x33u8; 32],
                    placement: vec![2, 3],
                    original_len: 4096,
                }],
                inline_payloads: vec![],
            },
        }
    }

    /// A durable single-node `RaftShardStore`. `KISEKI_MIN_ACKS` is read in
    /// `RaftShardStore::new`, so the caller sets it BEFORE calling this.
    fn spawn_durable_node(
        node_id: u64,
        addr: &str,
        peers: &BTreeMap<u64, String>,
    ) -> (RaftShardStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store = RaftShardStore::new(node_id, peers.clone(), Some(dir.path().to_path_buf()));
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(node_id),
            ShardConfig::default(),
            Some(addr),
        );
        (store, dir)
    }

    /// `(sample_count, sample_sum_seconds)` per `step` label currently in
    /// `registry`, for the hotpath histogram only.
    fn gather_steps(registry: &prometheus::Registry) -> BTreeMap<String, (u64, f64)> {
        let mut out = BTreeMap::new();
        for family in registry.gather() {
            if family.name() != HISTOGRAM {
                continue;
            }
            for m in family.get_metric() {
                let Some(step) = m
                    .get_label()
                    .iter()
                    .find(|l| l.name() == "step")
                    .map(|l| l.value().to_string())
                else {
                    continue;
                };
                let h = m.get_histogram();
                out.insert(step, (h.get_sample_count(), h.get_sample_sum()));
            }
        }
        out
    }

    fn sum_of(steps: &BTreeMap<String, (u64, f64)>, label: &str) -> f64 {
        steps.get(label).map_or(0.0, |(_, s)| *s)
    }

    fn count_of(steps: &BTreeMap<String, (u64, f64)>, label: &str) -> u64 {
        steps.get(label).map_or(0, |(c, _)| *c)
    }

    fn report(phase: &str, steps: &BTreeMap<String, (u64, f64)>) {
        eprintln!("--- {phase} ---");
        for (step, (count, sum)) in steps {
            eprintln!("  {step:<24} count={count:<4} sum={:.3} ms", sum * 1e3);
        }
    }

    /// Every `pif.*` label the single-node path can legitimately reach must
    /// be present with a non-zero observation count, and the decomposition
    /// the `raft_shard_store.rs:498-536` comment claims must add up.
    ///
    /// Two phases, because which labels are reachable is a function of
    /// `min_acks` — and that is a property of the code path, not of the
    /// test:
    ///
    /// * **Phase 1, `min_acks = 1`.** `flush_batch` takes the single-copy
    ///   fast path (`if local_acks >= cfg.min_acks` → ack + `return`), which
    ///   returns *before* peer resolution. Reaches `pif.total`,
    ///   `pif.enqueue_wait`, `pif.flush_total`, `pif.local_put`.
    /// * **Phase 2, `min_acks = 2`, no reachable peers.** Falls past the
    ///   fast path into the top-up walk and ends in a shortfall (`Err`).
    ///   Adds `pif.topup`.
    ///
    /// Two labels are deliberately asserted ABSENT, and both are findings
    /// about the path rather than gaps in the test:
    ///
    /// * `pif.leader_first_hop` — the block is guarded by `if
    ///   !leader_is_local`. On a single-node shard the local node *is* the
    ///   leader, so the hop is skipped by construction. It needs a shard
    ///   whose leader is a remote voter.
    /// * `pif.rescue_fan` — `rescue_fan_until` is called only when
    ///   `!rescue_pool.is_empty()`, and the pool is filled only by a
    ///   leader-first hop that FAILED. Unreachable without a remote leader
    ///   that does not ack.
    ///
    /// So five of the seven `pif.*` labels are reachable in-process, and the
    /// two that are not both require a multi-node shard with a remote
    /// leader.
    #[test]
    fn pif_subspans_export_with_the_documented_decomposition() {
        // Registry FIRST: `HotTimer::drop` is a no-op until this latches the
        // process-wide OnceLock (hot_path.rs:75-82). Everything below
        // asserts presence, so a missed registration fails rather than
        // passes.
        let registry = prometheus::Registry::new();
        kiseki_tracing::hot_path::register(&registry).expect("register hotpath histogram");

        let baseline = gather_steps(&registry);
        assert!(
            baseline.is_empty(),
            "registry already had hotpath samples before any work ran: {baseline:?} — \
             another test in this process latched the OnceLock first, so these \
             numbers would not be ours",
        );

        // ---- Phase 1: min_acks = 1, single-copy fast path -----------------
        std::env::set_var("KISEKI_MIN_ACKS", "1");
        let ports = find_ports(1);
        let peers = peers_map(&ports);
        let addr = format!("127.0.0.1:{}", ports[0]);
        let (n1, _d1) = spawn_durable_node(1, &addr, &peers);
        n1.initialize_shard(test_shard()).expect("init membership");
        std::thread::sleep(Duration::from_secs(2));

        let rt = make_runtime();
        rt.block_on(n1.put_intent_and_fan(test_shard(), rich_intent(seq(30, 0, 1))))
            .expect("min_acks=1 on a durable single-node shard must ack");

        let p1 = gather_steps(&registry);
        report("phase 1: min_acks=1 (single-copy fast path)", &p1);

        for label in [
            "pif.total",
            "pif.enqueue_wait",
            "pif.flush_total",
            "pif.local_put",
        ] {
            assert!(
                count_of(&p1, label) >= 1,
                "{label} was not exported after a real put_intent_and_fan. \
                 Exported labels: {:?}. Either the span does not emit or the \
                 histogram is not registered.",
                p1.keys().collect::<Vec<_>>(),
            );
        }

        // The fast path returns before peer resolution, so neither of these
        // is reachable at min_acks=1 — if one appears, the fast path is no
        // longer short-circuiting and that is worth knowing.
        for label in ["pif.leader_first_hop", "pif.topup", "pif.rescue_fan"] {
            assert_eq!(
                count_of(&p1, label),
                0,
                "{label} fired on the min_acks=1 fast path, which returns at \
                 single-copy quorum before peer resolution",
            );
        }

        // ---- Phase 2: min_acks = 2, shortfall past the fast path ----------
        std::env::set_var("KISEKI_MIN_ACKS", "2");
        let ports2 = find_ports(1);
        let peers2 = peers_map(&ports2);
        let addr2 = format!("127.0.0.1:{}", ports2[0]);
        let (n2, _d2) = spawn_durable_node(1, &addr2, &peers2);
        n2.initialize_shard(test_shard()).expect("init membership");
        std::thread::sleep(Duration::from_secs(2));

        let res = rt.block_on(n2.put_intent_and_fan(test_shard(), rich_intent(seq(31, 0, 1))));
        assert!(
            res.is_err(),
            "a single durable copy below min_acks=2 must not report success",
        );
        std::env::remove_var("KISEKI_MIN_ACKS");

        let p2 = gather_steps(&registry);
        report("phase 2: cumulative, after min_acks=2 shortfall", &p2);

        assert!(
            count_of(&p2, "pif.topup") >= 1,
            "pif.topup was not exported even after a min_acks=2 shortfall \
             walked the top-up path. Exported labels: {:?}",
            p2.keys().collect::<Vec<_>>(),
        );

        // Still unreachable single-node: the local node is the leader, so
        // the leader-first hop is skipped and the rescue pool stays empty.
        for label in ["pif.leader_first_hop", "pif.rescue_fan"] {
            assert_eq!(
                count_of(&p2, label),
                0,
                "{label} fired on a single-node shard, where the local node is \
                 the leader — the guard that skips it must have changed",
            );
        }

        // ---- The arithmetic the raft_shard_store.rs comment claims --------
        //
        // `pif.total` = `pif.enqueue_wait` + `pif.flush_total`, and
        // `pif.flush_total` = `pif.local_put` + `pif.leader_first_hop` +
        // `pif.topup`. Asserted as `<=` with slack, not equality, because:
        //
        //  * The sub-spans are strictly nested inside their parents, so the
        //    inequality is the real invariant; the parents additionally
        //    cover work no child times (the durability guard, the coalescer
        //    map lookup, encode, ack distribution), which only makes the
        //    parent larger.
        //  * `sample_sum` is the exact sum of observed values, so there is
        //    no bucket quantisation to absorb.
        //
        // The 15 % slack is therefore for ONE thing: `pif.flush_total` is
        // observed once per BATCH while `pif.enqueue_wait` and `pif.total`
        // are once per INTENT. At batch size 1 (one submitter, as here) they
        // are 1:1 and the inequality is exact; the slack keeps the probe
        // honest if a future coalescing change makes a batch carry two.
        let total = sum_of(&p2, "pif.total");
        let enqueue_wait = sum_of(&p2, "pif.enqueue_wait");
        let flush_total = sum_of(&p2, "pif.flush_total");
        let local_put = sum_of(&p2, "pif.local_put");
        let leader_first_hop = sum_of(&p2, "pif.leader_first_hop");
        let topup = sum_of(&p2, "pif.topup");

        eprintln!(
            "--- decomposition (cumulative sums, ms) ---\n  \
             total            = {:.3}\n  \
             enqueue_wait     = {:.3}\n  \
             flush_total      = {:.3}\n  \
             enqueue+flush    = {:.3}  ({:.1}% of total)\n  \
             local_put        = {:.3}\n  \
             leader_first_hop = {:.3}\n  \
             topup            = {:.3}\n  \
             children of flush= {:.3}  ({:.1}% of flush_total)",
            total * 1e3,
            enqueue_wait * 1e3,
            flush_total * 1e3,
            (enqueue_wait + flush_total) * 1e3,
            100.0 * (enqueue_wait + flush_total) / total.max(1e-12),
            local_put * 1e3,
            leader_first_hop * 1e3,
            topup * 1e3,
            (local_put + leader_first_hop + topup) * 1e3,
            100.0 * (local_put + leader_first_hop + topup) / flush_total.max(1e-12),
        );

        assert!(
            enqueue_wait + flush_total <= total * SLACK,
            "pif.enqueue_wait + pif.flush_total ({:.3} ms) exceeds pif.total \
             ({:.3} ms) beyond {SLACK}x slack — the two sub-spans are supposed \
             to partition pif.total (raft_shard_store.rs:498-536)",
            (enqueue_wait + flush_total) * 1e3,
            total * 1e3,
        );
        assert!(
            local_put + leader_first_hop + topup <= flush_total * SLACK,
            "pif.local_put + pif.leader_first_hop + pif.topup ({:.3} ms) exceeds \
             pif.flush_total ({:.3} ms) beyond {SLACK}x slack — these are \
             supposed to decompose the flush",
            (local_put + leader_first_hop + topup) * 1e3,
            flush_total * 1e3,
        );

        // The decomposition is only useful for attribution if the children
        // actually account for most of the parent. A parent far above the
        // sum of its children means unattributed time INSIDE the fan — which
        // is exactly the 12.0 ms question the escalation asks.
        let attributed = (enqueue_wait + flush_total) / total.max(1e-12);
        assert!(
            attributed > 0.5,
            "pif.enqueue_wait + pif.flush_total account for only {:.1}% of \
             pif.total — more than half the fan is unattributed, so the \
             decomposition cannot answer the escalation's question",
            attributed * 100.0,
        );
    }
}
