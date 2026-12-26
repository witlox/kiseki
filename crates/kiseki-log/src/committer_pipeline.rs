//! GH #230 — the pipelined per-shard committer drain.
//!
//! ## The wall (and the premise correction)
//!
//! The 2026-06-10 GCP run measured one `committer.sink_incorporate`
//! round at ~449 ms per ~608-intent batch × 18 shards ≈ 24.4 k
//! intents/s cluster ceiling. The issue's working theory blamed the
//! 100 ms `KISEKI_RAFT_FLUSH_INTERVAL_MS` group-commit interval. The
//! step-0 local measurement REFUTED that: the env var never reaches
//! the multi-node Raft path (it only gates the single-node
//! `PersistentShardStore`); the per-shard `FjallRaftLogStore` fsyncs
//! inline (`PersistMode::SyncAll`) per append batch. Locally
//! (release, 3-node loopback) the round is **content-proportional**
//! — 0.69 ms @ 76 intents → 4.29 ms @ 608 → 7.29 ms @ 1000 (~7
//! µs/intent at 512 B payloads; ~35 µs/intent with 3.5 KiB inline
//! payloads) — there is no 100 ms-class floor to decouple from.
//!
//! What remains is the SERIAL drain: one `client_write`, awaited to
//! apply, then the next. The Raft round spends most of its wall time
//! off-CPU (replication RTT + follower fsync + apply queue), so a
//! second in-flight round overlaps almost for free. The step-0 probe
//! measured the lift at depth 2 ≈ +33 % and depth 3 ≈ +36 % on raw
//! rounds, and +47 % on the full production drain path (serial
//! `drain_local` 103 k → pipelined depth-2 152 k intents/s/shard)
//! locally — where rounds are fast and partly CPU-bound; on GCP's
//! 449 ms latency-dominated rounds the overlap fraction — and
//! therefore the lift — is strictly larger.
//!
//! ## Design
//!
//! - **Single submitter, ordered log.** Rounds are submitted with
//!   [`openraft::Raft::client_write_ff`] from ONE driver (the shard's
//!   committer supervisor thread). `client_write_ff` enqueues the
//!   command into the Raft core's queue *before returning*, so
//!   submission order == log order == ascending perspective-seq
//!   across rounds. Raft then applies entries strictly in log order
//!   on every replica — pipelining changes WHEN entries are appended,
//!   never the order they apply.
//! - **Bounded depth.** At most `depth` rounds in flight per shard
//!   (`KISEKI_COMMITTER_PIPELINE_DEPTH`, default
//!   [`DEFAULT_PIPELINE_DEPTH`]). `0` opts back into the legacy
//!   serial `drain_local` path (the revert lever).
//! - **Batch-aware submission (GH #253).** When ≥ 1 round is already
//!   in flight, an additional round is only submitted if it carries at
//!   least `KISEKI_COMMITTER_MIN_PIPELINE_BATCH` intents (default
//!   [`DEFAULT_MIN_PIPELINE_BATCH`]); smaller leftovers hold and
//!   accumulate across ticks, restoring the serial drain's natural
//!   batching. When NO round is in flight the drain always submits —
//!   the pipeline never stalls. Without this, production arrival
//!   patterns (a few intents per tick, not a saturating backlog)
//!   flooded 2.6× more incorporate rounds at the same ~190 ms
//!   per-round cost, starving follower apply capacity until #228 topup
//!   acks missed their window → sustained `QuorumLost` on acked writes
//!   (the 2026-06-11 A/B halt).
//! - **In-flight seq filter.** The drain re-reads ALL pending each
//!   tick (PART 8 drain-all — no floor). Intents already submitted
//!   but not yet applied are filtered out so they are not re-appended
//!   every tick while their round is in flight. This is an
//!   *efficiency* filter, not a correctness gate: if a seq slips
//!   through (completion/prune race), the SM's gate applies it exactly
//!   once. Unlike the deleted PART-6 global
//!   floor, the filter is transient — a round's seqs leave the set
//!   the moment the round completes (success OR failure), so nothing
//!   can be starved by it.
//! - **Failure = retry next tick.** A failed round (lost leadership,
//!   Raft error) just logs: its intents are still in the local store
//!   (prune is off-band, driven by what the SM has settled) and become
//!   eligible again immediately. If the entry actually committed and
//!   the error was spurious, the SM gate makes the retry a no-op.
//!
//! ## Backpressure honesty (#230 part c)
//!
//! The ack path has no backpressure — PUT op/s can numerically exceed
//! the committer's ceiling, which is unbounded acked-but-
//! unincorporated backlog, not honest throughput. The drain tick now
//! exports per-shard gauges (`kiseki_log_intent_backlog`,
//! `kiseki_log_intent_visibility_lag_seconds`,
//! `kiseki_log_committer_inflight_rounds`) and emits a throttled WARN
//! when the backlog grows monotonically across
//! [`BACKLOG_TREND_WINDOW`] consecutive drains.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::FutureExt;

use crate::error::LogError;
use crate::intent::{IntentError, IntentStore, PerspectiveSeq, WriteIntent};
use crate::intent_committer::DRAIN_BATCH_CAP;
use crate::raft_store::IncorporateItem;

/// Default number of in-flight incorporate rounds per shard. Two is
/// enough to overlap one round's replication/apply wait with the next
/// round's append; the step-0 probe showed depth 3 adds little on top
/// (+36 % vs +33 % locally; flat on the production-drain A/B) while
/// tripling the worst-case re-append window on failure.
pub const DEFAULT_PIPELINE_DEPTH: usize = 2;

/// Hard cap on the configurable depth — beyond this the in-flight
/// payload bytes (entries are MiB-class under inline-payload load)
/// start to matter for follower memory and AE round sizes.
pub const MAX_PIPELINE_DEPTH: usize = 8;

/// GH #253 — minimum batch size for an ADDITIONAL in-flight round.
///
/// The original #230 drain submitted whatever was pending every tick
/// up to `depth` rounds. Under production arrival patterns (a few
/// intents per 50 ms tick per shard, not a pre-built saturating
/// backlog) that floods sub-batch incorporate rounds — the 2026-06-11
/// local A/B measured 2.6× more `sink_incorporate` rounds at the SAME
/// ~190 ms per-round cost, monopolizing follower apply capacity until
/// #228's 100 ms topup acks started missing the window → sustained
/// `QuorumLost` on ACKED writes (~0.2–0.45 % and scaling with run
/// length).
///
/// The fix: when ≥ 1 round is already in flight, only submit another
/// if the batch holds at least this many intents — otherwise hold and
/// let the backlog accumulate exactly as the serial drain did. When NO
/// round is in flight the drain always submits (the pipeline never
/// stalls; visibility latency is bounded by one round + one tick).
/// Deep backlogs still split into full `DRAIN_BATCH_CAP` rounds that
/// all clear the threshold, so depth-2's latency overlap is preserved
/// where it pays.
pub const DEFAULT_MIN_PIPELINE_BATCH: usize = DRAIN_BATCH_CAP / 4;

// Compile-time guard: the default must be a real fraction of the round
// cap — 0 would resurrect the #253 flood; > cap would hold even full
// rounds and silently serialize the pipeline.
const _: () =
    assert!(DEFAULT_MIN_PIPELINE_BATCH > 0 && DEFAULT_MIN_PIPELINE_BATCH <= DRAIN_BATCH_CAP);

/// Consecutive leader drains with strictly-growing backlog before the
/// throttled WARN fires.
pub const BACKLOG_TREND_WINDOW: usize = 10;

/// Throttle for the backlog-growth WARN: at most one per shard per
/// this interval.
const BACKLOG_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Read `KISEKI_COMMITTER_PIPELINE_DEPTH`: `0` = legacy serial drain,
/// `1..=MAX_PIPELINE_DEPTH` = pipelined, larger values clamp.
#[must_use]
pub fn pipeline_depth_from_env() -> usize {
    std::env::var("KISEKI_COMMITTER_PIPELINE_DEPTH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_PIPELINE_DEPTH)
        .min(MAX_PIPELINE_DEPTH)
}

/// Read `KISEKI_COMMITTER_MIN_PIPELINE_BATCH` (GH #253): the minimum
/// pending-batch size required to submit an ADDITIONAL round while one
/// is already in flight. `0` = always submit (the pre-#253 flooding
/// behavior). Clamped to `DRAIN_BATCH_CAP` — above that no batch could
/// ever qualify and the pipeline would degrade to serial.
#[must_use]
pub fn min_pipeline_batch_from_env() -> usize {
    std::env::var("KISEKI_COMMITTER_MIN_PIPELINE_BATCH")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MIN_PIPELINE_BATCH)
        .min(DRAIN_BATCH_CAP)
}

/// Convert one durable [`WriteIntent`] into the wire-side
/// [`IncorporateItem`]. Shared by the legacy sync sink
/// ([`crate::raft_intent_sink::RaftLogIncorporationSink`]) and the
/// pipelined drain.
#[must_use]
pub fn intent_to_item(intent: &WriteIntent) -> IncorporateItem {
    IncorporateItem {
        tenant_id_bytes: *intent.append.delta.tenant_id.0.as_bytes(),
        operation: intent.append.delta.operation.code(),
        hashed_key: intent.append.delta.hashed_key,
        chunk_refs: intent.append.delta.chunk_refs.clone(),
        payload: intent.append.delta.payload.clone(),
        has_inline_data: intent.append.delta.has_inline_data,
        new_chunks: intent.append.new_chunks.clone(),
        perspective_seq: intent.perspective_seq.0,
        inline_payloads: intent
            .append
            .inline_payloads
            .iter()
            .map(|(c, b)| (c.0, b.clone()).into())
            .collect(),
    }
}

/// The async submit seam for the pipelined committer.
///
/// `submit` ENQUEUES one batched `IncorporateIntents` command into
/// the Raft log and returns a *ticket* — a future resolving when the
/// entry has been applied to the state machine (or failed). The
/// contract that makes pipelining safe:
///
/// - **Ordered enqueue:** when `submit` returns, the command is in
///   the Raft core's queue. Two sequential `submit` calls from one
///   task therefore append in call order (log order == submit order).
/// - **Ticket resolution:** `Ok(())` only after the leader's SM has
///   applied the entry. `Err` on Raft failure (deposed leader, core
///   stopped) — the entry MAY still have committed; callers must
///   treat retry-after-error as at-least-once (the SM dedup gate
///   makes that exactly-once).
///
/// Implemented for `Arc<OpenRaftLogStore>` in production; tests use a
/// hand-rolled fake with manually-resolved tickets.
#[allow(async_fn_in_trait)]
pub trait PipelinedIntentAppender: Send + Sync {
    /// Enqueue `items` as one `IncorporateIntents` Raft command.
    ///
    /// # Errors
    /// [`LogError`] when the command cannot be enqueued at all (shard
    /// in maintenance, Raft core gone).
    async fn submit_intents(
        &self,
        items: Vec<IncorporateItem>,
    ) -> Result<BoxFuture<'static, Result<(), LogError>>, LogError>;
}

/// Test-only: when set, this node's committer cannot incorporate (every
/// `submit_intents` round is refused as if the shard were unavailable), so
/// writes it acknowledges on the intent quorum stay pending as intents.
/// Process-wide; the server exposes it only behind its test knobs
/// (`POST /admin/test/incorporate/pause/{0|1}`). Lets a scenario lose the
/// leader between ack and incorporation (I-L2).
static INCORPORATE_PAUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set or clear [`INCORPORATE_PAUSED`].
pub fn set_incorporate_paused(paused: bool) {
    INCORPORATE_PAUSED.store(paused, std::sync::atomic::Ordering::Relaxed);
}

impl PipelinedIntentAppender for Arc<crate::raft::openraft_store::OpenRaftLogStore> {
    async fn submit_intents(
        &self,
        items: Vec<IncorporateItem>,
    ) -> Result<BoxFuture<'static, Result<(), LogError>>, LogError> {
        if INCORPORATE_PAUSED.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(LogError::LeaderUnavailable(self.shard_id()));
        }
        let rx = crate::raft::openraft_store::OpenRaftLogStore::submit_intents(self, items).await?;
        Ok(rx.boxed())
    }
}

/// One submitted-but-not-yet-applied incorporate round.
struct InFlightRound {
    /// The perspective-seqs riding this round — removed from the
    /// in-flight filter set when the round completes.
    seqs: Vec<PerspectiveSeq>,
    /// Resolves when the entry is applied (or the round failed).
    ticket: BoxFuture<'static, Result<(), LogError>>,
    /// RAII hot-path timer — drops (observes) at reap, so the
    /// `committer.sink_incorporate` histogram keeps meaning
    /// "submit → applied" per round, now overlapped. Held purely for
    /// its `Drop` (never read — hence the underscore name).
    _timer: kiseki_tracing::hot_path::HotTimer,
}

/// Strictly-monotonic backlog growth detector (#230 part c). Pure and
/// unit-testable: `push` returns `true` when the WARN should fire.
pub(crate) struct BacklogTrend {
    window: VecDeque<usize>,
    cap: usize,
}

impl BacklogTrend {
    pub(crate) fn new(cap: usize) -> Self {
        Self {
            window: VecDeque::with_capacity(cap),
            cap,
        }
    }

    /// Record one drain-tick backlog observation. Returns `true` when
    /// the last `cap` observations are strictly increasing (the
    /// committer is persistently losing ground). Resets the window
    /// after signalling so the WARN re-arms on fresh evidence.
    pub(crate) fn push(&mut self, backlog: usize) -> bool {
        if let Some(&last) = self.window.back() {
            if backlog <= last {
                self.window.clear();
            }
        }
        self.window.push_back(backlog);
        if self.window.len() >= self.cap {
            self.window.clear();
            return true;
        }
        false
    }
}

/// Default for `KISEKI_INTENT_BACKLOG_LIMIT` (#261): the acked-but-
/// unincorporated backlog at which `put_intent_and_fan` starts waiting
/// before acking another write.
///
/// `8 * DRAIN_BATCH_CAP` — eight full rounds of slack. Below that the
/// backlog clears within a few drain ticks and gating would throttle
/// healthy bursts, which is the failure `DEFAULT_MIN_PIPELINE_BATCH`
/// already documents for over-eager submission (GH #253). Above it the
/// excess is visibility lag rather than throughput, per the module header.
pub const DEFAULT_INTENT_BACKLOG_LIMIT: usize = DRAIN_BATCH_CAP * 8;

/// `0` disables the gate, matching the pre-#261 behaviour exactly.
#[must_use]
pub fn intent_backlog_limit_from_env() -> u64 {
    std::env::var("KISEKI_INTENT_BACKLOG_LIMIT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_INTENT_BACKLOG_LIMIT as u64)
}

/// How long one `put_intent_and_fan` may be parked by the #261 gate before
/// it proceeds anyway.
///
/// **The gate delays an ack; it never fails one** — `intent.rs:709` already
/// fixes that stance for the commit queue ("the backpressure is 'wait',
/// never an error") and a second, contradictory stance on the same path
/// would be worse than either. The cap exists so a wedged committer cannot
/// convert into an unbounded client hang: past it the write proceeds and
/// the backlog gauge plus `kiseki_log_ack_backpressure_exhausted_total`
/// carry the signal instead.
pub const ACK_BACKPRESSURE_MAX_WAIT: Duration = Duration::from_secs(5);

/// Poll interval while parked. One drain tick is the granularity at which
/// `backlog_signal` can change, so polling faster only burns wakeups.
const ACK_BACKPRESSURE_POLL: Duration = Duration::from_millis(25);

/// Seconds spent parked by the #261 ack gate, per shard.
fn ack_backpressure_seconds() -> &'static prometheus::CounterVec {
    static C: std::sync::OnceLock<prometheus::CounterVec> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_counter_vec!(
            prometheus::Opts::new(
                "kiseki_log_ack_backpressure_seconds_total",
                "Seconds PUT acks spent parked waiting for the committer backlog \
                 to fall below KISEKI_INTENT_BACKLOG_LIMIT (#261). Nonzero means \
                 offered load exceeds the incorporation ceiling and the gate is \
                 converting it into latency instead of visibility lag."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register ack_backpressure_seconds counter")
    })
}

/// Acks released by the wait cap rather than by the backlog clearing.
fn ack_backpressure_exhausted() -> &'static prometheus::IntCounterVec {
    static C: std::sync::OnceLock<prometheus::IntCounterVec> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            prometheus::Opts::new(
                "kiseki_log_ack_backpressure_exhausted_total",
                "PUTs that hit ACK_BACKPRESSURE_MAX_WAIT and proceeded with the \
                 backlog still over the limit (#261) — the committer is not \
                 draining, not merely slow."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register ack_backpressure_exhausted counter")
    })
}

/// Park until this shard's acked-but-unincorporated backlog falls below
/// `limit`, or [`ACK_BACKPRESSURE_MAX_WAIT`] elapses (#261).
///
/// Returns the time parked. `limit == 0` and a backlog already under the
/// limit both return immediately, so the uncontended ack path costs one
/// relaxed atomic load.
///
/// `max_wait` is a parameter rather than reading
/// [`ACK_BACKPRESSURE_MAX_WAIT`] directly so the cap behaviour is testable
/// without a 5-second test or tokio's `test-util` time control. Production
/// callers pass that constant.
pub async fn await_backlog_headroom(
    backlog: &std::sync::atomic::AtomicU64,
    limit: u64,
    shard_label: &str,
    max_wait: Duration,
) -> Duration {
    if limit == 0 || backlog.load(std::sync::atomic::Ordering::Relaxed) < limit {
        return Duration::ZERO;
    }
    let start = std::time::Instant::now();
    while backlog.load(std::sync::atomic::Ordering::Relaxed) >= limit {
        if start.elapsed() >= max_wait {
            ack_backpressure_exhausted()
                .with_label_values(&[shard_label])
                .inc();
            break;
        }
        tokio::time::sleep(ACK_BACKPRESSURE_POLL).await;
    }
    let waited = start.elapsed();
    ack_backpressure_seconds()
        .with_label_values(&[shard_label])
        .inc_by(waited.as_secs_f64());
    waited
}

/// Per-shard pending-intent backlog gauge (acked-but-unincorporated,
/// including intents riding in-flight rounds).
fn intent_backlog_gauge() -> &'static prometheus::IntGaugeVec {
    static G: std::sync::OnceLock<prometheus::IntGaugeVec> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        prometheus::register_int_gauge_vec!(
            prometheus::Opts::new(
                "kiseki_log_intent_backlog",
                "Acked-but-unincorporated intents in this shard's local intent \
                 store at the last committer drain tick (#230). Sustained growth \
                 means PUT op/s exceeds the committer's incorporation ceiling — \
                 the excess is visibility lag, not throughput."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register intent_backlog gauge")
    })
}

/// Per-shard visibility lag: age (seconds) of the OLDEST pending
/// intent at the last drain tick.
fn visibility_lag_gauge() -> &'static prometheus::GaugeVec {
    static G: std::sync::OnceLock<prometheus::GaugeVec> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        prometheus::register_gauge_vec!(
            prometheus::Opts::new(
                "kiseki_log_intent_visibility_lag_seconds",
                "Age of the oldest acked-but-unincorporated intent (now − its \
                 perspective-seq HLC physical time) at the last committer drain \
                 tick (#230). The honest 'how stale can an acked write be' number."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register visibility_lag gauge")
    })
}

/// Per-shard in-flight incorporate rounds (0..=depth).
fn inflight_rounds_gauge() -> &'static prometheus::IntGaugeVec {
    static G: std::sync::OnceLock<prometheus::IntGaugeVec> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        prometheus::register_int_gauge_vec!(
            prometheus::Opts::new(
                "kiseki_log_committer_inflight_rounds",
                "Incorporate rounds currently in flight for this shard (#230 \
                 pipelining; bounded by KISEKI_COMMITTER_PIPELINE_DEPTH)."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register inflight_rounds gauge")
    })
}

/// Count of backlog-growth WARNs per shard (so alerting can key on a
/// counter even when the log line is throttled away).
fn backlog_growth_warn_counter() -> &'static prometheus::IntCounterVec {
    static C: std::sync::OnceLock<prometheus::IntCounterVec> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            prometheus::Opts::new(
                "kiseki_log_intent_backlog_growth_total",
                "Times this shard's intent backlog grew strictly monotonically \
                 across N consecutive committer drains (#230). Non-zero and \
                 climbing = the cluster is being driven past the incorporation \
                 wall and acked writes are falling behind visibility."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register backlog_growth counter")
    })
}

/// The pipelined per-shard committer drain (GH #230). Owned and
/// driven by the shard's committer supervisor (one instance per
/// shard, single-threaded driver — the ordering contract).
pub struct PipelinedCommitter<A: PipelinedIntentAppender> {
    store: Arc<dyn IntentStore>,
    appender: A,
    depth: usize,
    /// GH #253 — minimum batch size to submit an ADDITIONAL round
    /// while ≥ 1 round is in flight. See [`DEFAULT_MIN_PIPELINE_BATCH`].
    min_batch: usize,
    in_flight: VecDeque<InFlightRound>,
    in_flight_seqs: HashSet<PerspectiveSeq>,
    trend: BacklogTrend,
    shard_label: String,
    last_backlog_warn: Option<std::time::Instant>,
    /// #261 actuation seam: the backlog this drain last observed, published
    /// for the ack path to read.
    ///
    /// The gauges above are for humans and scrape — reading a Prometheus
    /// gauge back as a control signal would be indirection with no owner.
    /// `None` when no one is gating on this shard (tests, and the legacy
    /// serial path).
    backlog_signal: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl<A: PipelinedIntentAppender> PipelinedCommitter<A> {
    /// Build a drain over the shard's local intent store and the Raft
    /// submit seam. `depth >= 1` (callers map `0` to the legacy serial
    /// path before constructing). The #253 min-batch threshold comes
    /// from [`min_pipeline_batch_from_env`]; tests pin it via
    /// [`Self::with_min_batch`].
    #[must_use]
    pub fn new(
        store: Arc<dyn IntentStore>,
        appender: A,
        depth: usize,
        shard_label: String,
    ) -> Self {
        Self {
            store,
            appender,
            depth: depth.max(1),
            min_batch: min_pipeline_batch_from_env(),
            in_flight: VecDeque::new(),
            in_flight_seqs: HashSet::new(),
            trend: BacklogTrend::new(BACKLOG_TREND_WINDOW),
            shard_label,
            last_backlog_warn: None,
            backlog_signal: None,
        }
    }

    /// Publish this shard's observed backlog into a shared cell so
    /// `put_intent_and_fan` can gate on it (#261). Builder seam, mirroring
    /// [`Self::with_min_batch`].
    #[must_use]
    pub fn with_backlog_signal(mut self, signal: Arc<std::sync::atomic::AtomicU64>) -> Self {
        self.backlog_signal = Some(signal);
        self
    }

    /// Builder seam pinning the #253 min-batch threshold — tests use
    /// this instead of process-wide env mutation. `0` = always submit
    /// (the pre-#253 behavior); clamps to [`DRAIN_BATCH_CAP`].
    #[must_use]
    pub fn with_min_batch(mut self, min_batch: usize) -> Self {
        self.min_batch = min_batch.min(DRAIN_BATCH_CAP);
        self
    }

    /// Rounds currently in flight.
    #[must_use]
    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    /// Await EVERY in-flight round to completion (probe + shutdown
    /// helper — the steady-state drain deliberately leaves rounds in
    /// flight across ticks instead).
    pub async fn flush_in_flight(&mut self) {
        while !self.in_flight.is_empty() {
            self.await_oldest().await;
        }
        self.export_inflight_gauge();
    }

    /// Drop all in-flight bookkeeping (leadership lost / supervisor
    /// parking). The rounds themselves may still commit — that's fine,
    /// the SM gate dedups and the off-band prune cleans the store.
    pub fn clear_in_flight(&mut self) {
        self.in_flight.clear();
        self.in_flight_seqs.clear();
        self.export_inflight_gauge();
    }

    /// Reap rounds that have already completed, front-first
    /// (completions arrive in log order — the front is always the
    /// oldest submission). Non-blocking: stops at the first
    /// still-pending round.
    fn reap_completed(&mut self) {
        while let Some(front) = self.in_flight.front_mut() {
            match (&mut front.ticket).now_or_never() {
                Some(res) => {
                    let round = self
                        .in_flight
                        .pop_front()
                        .expect("front_mut() just returned Some");
                    // `round` (and its RAII hot-path timer) drops here —
                    // the `committer.sink_incorporate` histogram observes
                    // submit → applied for this round.
                    self.finish_round(&round.seqs, res);
                }
                None => break,
            }
        }
    }

    /// Await the OLDEST in-flight round (used when at depth). Errors
    /// are logged, not propagated — the round's intents stay pending
    /// and retry next tick.
    async fn await_oldest(&mut self) {
        if let Some(mut round) = self.in_flight.pop_front() {
            let res = round.ticket.as_mut().await;
            // `round`'s RAII hot-path timer drops at end of scope.
            self.finish_round(&round.seqs, res);
        }
    }

    /// Whether the oldest round under way was applied, once that is known.
    /// Never, if there is none. Can be dropped while it waits.
    pub async fn oldest_applied(&mut self) -> bool {
        let Some(front) = self.in_flight.front_mut() else {
            return std::future::pending().await;
        };
        let res = (&mut front.ticket).await;
        let applied = res.is_ok();
        // Its outcome is taken, so nobody may ask for it again.
        if let Some(round) = self.in_flight.pop_front() {
            self.finish_round(&round.seqs, res);
        }
        applied
    }

    /// Common completion bookkeeping: release the in-flight seq
    /// filter, log failures.
    fn finish_round(&mut self, seqs: &[PerspectiveSeq], res: Result<(), LogError>) {
        for s in seqs {
            self.in_flight_seqs.remove(s);
        }
        if let Err(e) = res {
            // Routine on leadership churn; the intents are still in the
            // local store and re-drain on the next leader (or next tick
            // if the error was transient). The SM gate dedups any round
            // that actually committed before the error surfaced.
            tracing::warn!(
                shard = %self.shard_label,
                error = %e,
                intents = seqs.len(),
                "pipelined incorporate round failed — intents remain pending, retrying next tick",
            );
        }
    }

    /// Run one drain tick (leader only — the supervisor gates):
    ///
    /// 1. reap completed rounds (non-blocking);
    /// 2. read ALL pending, ascending (PART 8 drain-all, no floor);
    /// 3. export backlog / visibility-lag gauges + the trend WARN;
    /// 4. filter out seqs already in flight;
    /// 5. submit remaining intents in `DRAIN_BATCH_CAP` batches,
    ///    awaiting the oldest round whenever `depth` rounds are in
    ///    flight. Returns with up to `depth` rounds still in flight —
    ///    they overlap the supervisor's tick sleep.
    ///
    /// Batch-aware submission (GH #253): when ≥ 1 round is already in
    /// flight, a batch smaller than the min-batch threshold
    /// ([`min_pipeline_batch_from_env`]) is HELD — it stays pending
    /// and accumulates across ticks, exactly as the serial drain's
    /// natural batching did, instead of flooding sub-batch rounds that
    /// monopolize follower apply capacity. When NO round is in flight
    /// the drain always submits, so the pipeline never stalls: held
    /// intents go out at the latest when the in-flight round completes.
    ///
    /// # Returns
    /// The number of intents SUBMITTED this tick (not necessarily yet
    /// applied). Held intents are not counted.
    ///
    /// # Errors
    /// Propagates [`IntentError`] from [`IntentStore::pending`] or a
    /// submit-side enqueue failure ([`IntentError::Incorporate`]).
    pub async fn drain_tick(&mut self) -> Result<usize, IntentError> {
        self.drain(true).await
    }

    /// [`Self::drain_tick`], also between two ticks: then the growth of the
    /// backlog is not looked at, which is judged from tick to tick.
    ///
    /// # Errors
    /// As [`Self::drain_tick`].
    pub async fn drain(&mut self, on_time: bool) -> Result<usize, IntentError> {
        self.reap_completed();

        // Same hot-span label as the legacy path — dashboards keep
        // reading the store-scan cost regardless of drain mode.
        let pending_res =
            kiseki_tracing::hot_span!("committer.read_pending", { self.store.pending() });
        let mut pending = pending_res?;

        self.observe_backlog(&pending, on_time);

        if pending.is_empty() {
            return Ok(0);
        }
        kiseki_tracing::hot_span!("committer.sort_and_filter", {
            pending.sort_by_key(|i| i.perspective_seq);
            pending.retain(|i| !self.in_flight_seqs.contains(&i.perspective_seq));
        });

        let mut submitted = 0usize;
        for batch in pending.chunks(DRAIN_BATCH_CAP) {
            // GH #253 — batch-aware submission: with a round already
            // in flight, hold sub-min-batch leftovers and let them
            // accumulate (only the LAST chunk can be under the cap, so
            // this breaks at most once, at the tail). Never holds when
            // the pipeline is idle — submission is guaranteed at the
            // latest one tick after the in-flight rounds complete.
            if !self.in_flight.is_empty() && batch.len() < self.min_batch {
                break;
            }
            while self.in_flight.len() >= self.depth {
                self.await_oldest().await;
            }
            let items: Vec<IncorporateItem> = batch.iter().map(intent_to_item).collect();
            // The round timer starts at submit and observes at reap —
            // `committer.sink_incorporate` stays "one Raft round,
            // submit → applied", now measured overlapped.
            let timer = kiseki_tracing::hot_path::HotTimer::new("committer.sink_incorporate");
            let ticket = match self.appender.submit_intents(items).await {
                Ok(t) => t,
                Err(e) => {
                    // Keep the in-flight gauge honest on the early
                    // return — rounds submitted earlier this tick (or
                    // left over from previous ticks) are still in
                    // flight; without this the gauge reads a stale
                    // value until the next tick.
                    self.export_inflight_gauge();
                    return Err(IntentError::Incorporate(e.to_string()));
                }
            };
            let seqs: Vec<PerspectiveSeq> = batch.iter().map(|i| i.perspective_seq).collect();
            for s in &seqs {
                self.in_flight_seqs.insert(*s);
            }
            self.in_flight.push_back(InFlightRound {
                seqs,
                ticket,
                _timer: timer,
            });
            submitted += batch.len();
        }
        self.export_inflight_gauge();
        Ok(submitted)
    }

    /// Export the current in-flight round count to the per-shard gauge.
    fn export_inflight_gauge(&self) {
        inflight_rounds_gauge()
            .with_label_values(&[&self.shard_label])
            .set(i64::try_from(self.in_flight.len()).unwrap_or(i64::MAX));
    }

    /// Gauge + trend bookkeeping for one tick's pending snapshot.
    fn observe_backlog(&mut self, pending: &[WriteIntent], on_time: bool) {
        let backlog = pending.len();
        // #261: publish before the gauges. The ack path polls this; a stale
        // value only delays the gate by one drain tick, never wedges it.
        if let Some(ref sig) = self.backlog_signal {
            sig.store(backlog as u64, std::sync::atomic::Ordering::Relaxed);
        }
        intent_backlog_gauge()
            .with_label_values(&[&self.shard_label])
            .set(i64::try_from(backlog).unwrap_or(i64::MAX));

        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis(),
        )
        .unwrap_or(u64::MAX);
        let oldest_ms = pending
            .iter()
            .map(|i| i.perspective_seq.0.physical_ms)
            .min();
        // Clamp the age to u32 ms (~49 days) before the f64 conversion —
        // any real lag is seconds-class; the clamp only protects the cast.
        let lag_s = oldest_ms.map_or(0.0, |o| {
            f64::from(u32::try_from(now_ms.saturating_sub(o)).unwrap_or(u32::MAX)) / 1_000.0
        });
        visibility_lag_gauge()
            .with_label_values(&[&self.shard_label])
            .set(lag_s);

        // Trend WARN: only meaningful when there is real backlog —
        // ignore sub-batch noise (a backlog under one round's cap
        // clears in a single tick).
        if on_time && backlog > DRAIN_BATCH_CAP && self.trend.push(backlog) {
            backlog_growth_warn_counter()
                .with_label_values(&[&self.shard_label])
                .inc();
            let now = std::time::Instant::now();
            if self
                .last_backlog_warn
                .is_none_or(|t| now.duration_since(t) >= BACKLOG_WARN_INTERVAL)
            {
                self.last_backlog_warn = Some(now);
                tracing::warn!(
                    shard = %self.shard_label,
                    backlog,
                    visibility_lag_s = lag_s,
                    window = BACKLOG_TREND_WINDOW,
                    "intent backlog grew monotonically across the last N drains — \
                     ingest rate exceeds the committer's incorporation ceiling; \
                     acked writes are falling behind visibility (#230)",
                );
            }
        } else if backlog <= DRAIN_BATCH_CAP {
            // Below one batch the committer is keeping up — reset the
            // trend so stale growth evidence doesn't accumulate.
            self.trend = BacklogTrend::new(BACKLOG_TREND_WINDOW);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    use kiseki_common::ids::{NodeId, OrgId, ShardId};
    use kiseki_common::locks::LockOrDie;
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    use crate::delta::OperationType;
    use crate::intent::{InMemIntentStore, PerspectiveSeq, PutOutcome};
    use crate::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};

    fn seq(physical_ms: u64, logical: u32, node: u64) -> PerspectiveSeq {
        PerspectiveSeq(HybridLogicalClock {
            physical_ms,
            logical,
            node_id: NodeId(node),
        })
    }

    fn intent(s: PerspectiveSeq) -> WriteIntent {
        WriteIntent {
            perspective_seq: s,
            idempotency_key: None,
            append: AppendChunkAndDeltaRequest {
                delta: AppendDeltaRequest {
                    shard_id: ShardId(uuid::Uuid::from_u128(1)),
                    tenant_id: OrgId(uuid::Uuid::from_u128(100)),
                    operation: OperationType::Create,
                    timestamp: DeltaTimestamp {
                        hlc: s.0,
                        wall: WallTime {
                            millis_since_epoch: s.0.physical_ms,
                            timezone: "UTC".into(),
                        },
                        quality: ClockQuality::Ntp,
                    },
                    hashed_key: [0u8; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                },
                new_chunks: vec![],
                inline_payloads: vec![],
            },
        }
    }

    fn fill(store: &InMemIntentStore, seqs: &[PerspectiveSeq]) {
        for s in seqs {
            assert_eq!(store.put(intent(*s)).unwrap(), PutOutcome::Recorded);
        }
    }

    /// A fake appender whose tickets the TEST resolves manually —
    /// deterministic control over round completion for pipelining
    /// assertions. Records every submitted batch's seqs in order.
    #[derive(Clone, Default)]
    struct ManualAppender {
        inner: Arc<ManualInner>,
    }

    type TicketTx = tokio::sync::oneshot::Sender<Result<(), LogError>>;

    #[derive(Default)]
    struct ManualInner {
        /// Seqs of each submitted batch, in submission order.
        batches: Mutex<Vec<Vec<HybridLogicalClock>>>,
        /// Senders resolving each batch's ticket, same order.
        ticket_txs: Mutex<Vec<Option<TicketTx>>>,
    }

    impl ManualAppender {
        fn batches(&self) -> Vec<Vec<HybridLogicalClock>> {
            self.inner
                .batches
                .lock()
                .lock_or_die("manual_appender.batches")
                .clone()
        }

        /// Resolve the `idx`-th submitted round.
        fn resolve(&self, idx: usize, res: Result<(), LogError>) {
            let tx = self
                .inner
                .ticket_txs
                .lock()
                .lock_or_die("manual_appender.ticket_txs")[idx]
                .take()
                .expect("round already resolved");
            tx.send(res).ok();
        }
    }

    impl PipelinedIntentAppender for ManualAppender {
        async fn submit_intents(
            &self,
            items: Vec<IncorporateItem>,
        ) -> Result<BoxFuture<'static, Result<(), LogError>>, LogError> {
            let (tx, rx) = tokio::sync::oneshot::channel();
            self.inner
                .batches
                .lock()
                .lock_or_die("manual_appender.batches")
                .push(items.iter().map(|i| i.perspective_seq).collect());
            self.inner
                .ticket_txs
                .lock()
                .lock_or_die("manual_appender.ticket_txs")
                .push(Some(tx));
            Ok(async move { rx.await.map_err(|_| LogError::Unavailable).and_then(|r| r) }.boxed())
        }
    }

    /// Test committer with the min-batch threshold PINNED to the
    /// shipped default (no process-wide env dependence). Tests that
    /// exercise the in-flight machinery with tiny batches override via
    /// `.with_min_batch(0)` (the pre-#253 always-submit behavior).
    fn committer(
        store: &Arc<InMemIntentStore>,
        appender: &ManualAppender,
        depth: usize,
    ) -> PipelinedCommitter<ManualAppender> {
        PipelinedCommitter::new(
            Arc::clone(store) as Arc<dyn IntentStore>,
            appender.clone(),
            depth,
            "test-shard".into(),
        )
        .with_min_batch(DEFAULT_MIN_PIPELINE_BATCH)
    }

    /// Depth 2: a tick submits the whole backlog as one round and
    /// leaves it in flight (no blocking on an idle pipeline). Also the
    /// #253 policy's first leg: NO round in flight → always submit,
    /// even far below the min-batch threshold (2 ≪ 250) — the pipeline
    /// never stalls on an idle shard.
    #[tokio::test]
    async fn drain_submits_without_awaiting_when_below_depth() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1), seq(2, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        let n = pc.drain_tick().await.unwrap();
        assert_eq!(n, 2);
        assert_eq!(pc.in_flight_len(), 1, "round left in flight, not awaited");
        assert_eq!(
            appender.batches(),
            vec![vec![seq(1, 0, 1).0, seq(2, 0, 1).0]],
            "ascending perspective order within the round",
        );
    }

    /// #253 policy, second leg: a round in flight + sub-min-batch
    /// pending → HOLD. Nothing submits; the backlog accumulates for a
    /// later, bigger round instead of flooding sub-batch rounds.
    #[tokio::test]
    async fn inflight_plus_small_pending_holds() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2).with_min_batch(4);

        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        assert_eq!(pc.in_flight_len(), 1);
        // Three new intents arrive — below the min-batch of 4.
        fill(&store, &[seq(2, 0, 1), seq(3, 0, 1), seq(4, 0, 1)]);
        assert_eq!(pc.drain_tick().await.unwrap(), 0, "held, not submitted");
        assert_eq!(appender.batches().len(), 1, "no second round");
        assert_eq!(pc.in_flight_len(), 1);
    }

    /// #253 policy, third leg: a round in flight + pending ≥ min-batch
    /// → submit (depth-2 latency overlap preserved for real backlogs).
    #[tokio::test]
    async fn inflight_plus_big_pending_submits() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2).with_min_batch(4);

        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        // Four new intents — exactly the min-batch.
        fill(
            &store,
            &[seq(2, 0, 1), seq(3, 0, 1), seq(4, 0, 1), seq(5, 0, 1)],
        );
        assert_eq!(pc.drain_tick().await.unwrap(), 4, "min-batch met, submits");
        assert_eq!(appender.batches().len(), 2);
        assert_eq!(pc.in_flight_len(), 2);
    }

    /// #253 liveness: held intents are NOT starved — once the
    /// in-flight round completes (reaped at the next tick), the
    /// accumulated backlog submits even though it is still below the
    /// min-batch threshold (idle pipeline → always submit).
    #[tokio::test]
    async fn held_intents_submit_once_pipeline_idles() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2).with_min_batch(4);

        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        fill(&store, &[seq(2, 0, 1), seq(3, 0, 1)]);
        assert_eq!(pc.drain_tick().await.unwrap(), 0, "held while in flight");
        // Round 0 completes; its seq is pruned off-band.
        appender.resolve(0, Ok(()));
        tokio::task::yield_now().await;
        store.remove_seqs(&[seq(1, 0, 1)]).unwrap();

        assert_eq!(
            pc.drain_tick().await.unwrap(),
            2,
            "idle pipeline submits the held backlog despite < min_batch"
        );
        assert_eq!(appender.batches()[1], vec![seq(2, 0, 1).0, seq(3, 0, 1).0]);
    }

    /// The in-flight filter: while a round is unresolved, a re-drain
    /// does NOT resubmit its seqs; NEW seqs still go out (in a new
    /// round), so nothing is starved behind the in-flight round.
    /// (`min_batch = 0` so the #253 hold doesn't mask the filter
    /// behavior under test.)
    #[tokio::test]
    async fn in_flight_seqs_are_not_resubmitted() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1), seq(2, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 3).with_min_batch(0);

        assert_eq!(pc.drain_tick().await.unwrap(), 2);
        // Round 0 unresolved; two new intents arrive (one OLDER-seq
        // late arrival from another writer, one newer).
        fill(&store, &[seq(0, 0, 2), seq(3, 0, 1)]);
        assert_eq!(
            pc.drain_tick().await.unwrap(),
            2,
            "only the two new seqs submit"
        );
        assert_eq!(pc.in_flight_len(), 2);
        let batches = appender.batches();
        assert_eq!(batches.len(), 2);
        assert_eq!(
            batches[1],
            vec![seq(0, 0, 2).0, seq(3, 0, 1).0],
            "late-arriving OLDER seq still drains (no PART-6 floor) — \
             just in a later log entry",
        );
    }

    /// Depth bound: with depth 2 and a backlog of 3 batches, the
    /// drain awaits the oldest round before submitting the third —
    /// never more than `depth` in flight.
    #[tokio::test]
    async fn depth_bound_awaits_oldest_round() {
        let store = Arc::new(InMemIntentStore::new());
        // 2.5 batches worth of seqs.
        let seqs: Vec<PerspectiveSeq> = (1..=2_500u64).map(|i| seq(i, 0, 1)).collect();
        fill(&store, &seqs);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        // Resolve round 0 the moment it exists, from a parallel task —
        // the drain blocks awaiting it before submitting batch 3.
        let resolver = appender.clone();
        let resolve_task = tokio::spawn(async move {
            loop {
                let n = resolver
                    .inner
                    .ticket_txs
                    .lock()
                    .lock_or_die("test resolver")
                    .len();
                if n >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            resolver.resolve(0, Ok(()));
        });

        let n = pc.drain_tick().await.unwrap();
        resolve_task.await.unwrap();
        assert_eq!(n, 2_500, "all three batches submitted");
        assert_eq!(
            appender.batches().len(),
            3,
            "split at DRAIN_BATCH_CAP into 3 rounds"
        );
        assert_eq!(pc.in_flight_len(), 2, "depth bound held");
        // Cross-batch ordering: batch 2 starts after batch 1 ends.
        let b = appender.batches();
        assert!(b[0].last().unwrap() < b[1].first().unwrap());
        assert!(b[1].last().unwrap() < b[2].first().unwrap());
    }

    /// Round completion releases the filter: after resolve + reap, the
    /// (still unpruned) seqs are eligible again and resubmit — the SM
    /// gate is the dedup, the filter is only an in-flight guard.
    #[tokio::test]
    async fn completed_round_seqs_become_eligible_again() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        appender.resolve(0, Ok(()));
        // Yield so the oneshot send lands before the reap polls.
        tokio::task::yield_now().await;
        // Store NOT pruned (prune is off-band) — the seq re-reads as
        // pending and, with its round complete, resubmits.
        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        assert_eq!(appender.batches().len(), 2, "resubmitted after completion");
        assert_eq!(pc.in_flight_len(), 1);
    }

    /// A FAILED round releases its seqs for retry (and only logs —
    /// `drain_tick` itself succeeds).
    #[tokio::test]
    async fn failed_round_retries_next_tick() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1), seq(2, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        assert_eq!(pc.drain_tick().await.unwrap(), 2);
        appender.resolve(0, Err(LogError::Unavailable));
        tokio::task::yield_now().await;

        assert_eq!(
            pc.drain_tick().await.unwrap(),
            2,
            "failed round's intents resubmit"
        );
        assert_eq!(appender.batches().len(), 2);
        assert_eq!(
            appender.batches()[1],
            vec![seq(1, 0, 1).0, seq(2, 0, 1).0],
            "same seqs, ascending",
        );
    }

    /// `clear_in_flight` (leadership loss) drops the filter so a
    /// re-elected leader's fresh drain re-submits everything pending —
    /// at-least-once, SM-deduped.
    #[tokio::test]
    async fn clear_in_flight_resets_filter() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        assert_eq!(pc.drain_tick().await.unwrap(), 1);
        assert_eq!(pc.in_flight_len(), 1);
        pc.clear_in_flight();
        assert_eq!(pc.in_flight_len(), 0);
        assert_eq!(pc.drain_tick().await.unwrap(), 1, "resubmits after clear");
    }

    /// Off-band prune semantics under pipelining: once the supervisor
    /// prunes applied seqs from the store, the drain stops seeing
    /// them — no resubmission, in-flight bookkeeping unaffected.
    #[tokio::test]
    async fn pruned_seqs_do_not_resubmit() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1), seq(2, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);

        assert_eq!(pc.drain_tick().await.unwrap(), 2);
        appender.resolve(0, Ok(()));
        tokio::task::yield_now().await;
        // Supervisor's off-band per-intent prune (SM recent set).
        store.remove_seqs(&[seq(1, 0, 1), seq(2, 0, 1)]).unwrap();

        assert_eq!(pc.drain_tick().await.unwrap(), 0, "nothing pending");
        assert_eq!(appender.batches().len(), 1, "no resubmission");
        assert_eq!(pc.in_flight_len(), 0);
    }

    /// The outcome of a round is told once, and a round that failed is sent
    /// again. Reads that wait for the log listen to this (I-V3).
    #[tokio::test]
    async fn a_round_tells_whether_it_was_applied() {
        let store = Arc::new(InMemIntentStore::new());
        fill(&store, &[seq(1, 0, 1)]);
        let appender = ManualAppender::default();
        let mut pc = committer(&store, &appender, 2);
        let soon = Duration::from_millis(20);
        let none = tokio::time::timeout(soon, pc.oldest_applied()).await;
        assert!(none.is_err(), "there is none");

        for (n, outcome) in [Err(LogError::Unavailable), Ok(())].into_iter().enumerate() {
            assert_eq!(pc.drain(false).await.unwrap(), 1);
            // Asked and given up, as a `select!` does.
            let early = tokio::time::timeout(soon, pc.oldest_applied()).await;
            assert!(early.is_err());
            let applied = outcome.is_ok();
            appender.resolve(n, outcome);
            assert_eq!(pc.oldest_applied().await, applied);
            assert_eq!(pc.in_flight_len(), 0);
        }
    }

    /// The backlog's growth is judged from tick to tick. Reads that wake the
    /// drain in between do not make ten ticks of a short burst (GH #230).
    #[tokio::test]
    async fn a_drain_between_two_ticks_says_nothing_of_growth() {
        let store = Arc::new(InMemIntentStore::new());
        let many: Vec<_> = (1..=DRAIN_BATCH_CAP as u64 + 1)
            .map(|n| seq(n, 0, 1))
            .collect();
        fill(&store, &many);
        let mut pc = committer(&store, &ManualAppender::default(), 4);
        pc.drain(false).await.unwrap();
        assert_eq!(pc.trend.window.len(), 0);
        pc.drain(true).await.unwrap();
        assert_eq!(pc.trend.window.len(), 1);
    }

    /// Backlog trend detector: strictly-increasing observations fire
    /// at the window cap; any non-increase resets.
    #[test]
    fn backlog_trend_fires_only_on_monotonic_growth() {
        let mut t = BacklogTrend::new(4);
        assert!(!t.push(10));
        assert!(!t.push(20));
        assert!(!t.push(30));
        assert!(t.push(40), "4th strictly-increasing observation fires");
        // Window reset after firing.
        assert!(!t.push(50));
        // A plateau resets the window (50 → [50] again).
        assert!(!t.push(50));
        assert!(!t.push(60));
        assert!(!t.push(70));
        assert!(
            t.push(80),
            "4 strictly-increasing observations after the plateau reset fire again"
        );
        // And a decrease resets too.
        assert!(!t.push(10));
        assert!(!t.push(20));
    }

    /// The default depth must sit inside the clamp range (a config
    /// regression here would silently serialize the drain).
    #[test]
    fn default_depth_is_pipelined_and_within_clamp() {
        // NOTE: no env mutation here (process-wide) — exercise the
        // constants' relationship instead.
        assert_eq!(DEFAULT_PIPELINE_DEPTH.clamp(1, MAX_PIPELINE_DEPTH), 2);
    }

    /// #253 — the builder seam must clamp oversized thresholds to the
    /// round cap (bounds of the DEFAULT are a compile-time `const`
    /// assert next to the constant).
    #[test]
    fn default_min_batch_within_bounds_and_clamped() {
        let store = Arc::new(InMemIntentStore::new());
        let appender = ManualAppender::default();
        let pc = committer(&store, &appender, 2).with_min_batch(usize::MAX);
        assert_eq!(
            pc.min_batch, DRAIN_BATCH_CAP,
            "oversized threshold clamps to the round cap"
        );
    }
}

#[cfg(test)]
mod ack_backpressure_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// `limit == 0` is the documented opt-out and must cost nothing.
    #[tokio::test]
    async fn limit_zero_never_parks() {
        let b = AtomicU64::new(u64::MAX);
        let waited = await_backlog_headroom(&b, 0, "s", ACK_BACKPRESSURE_MAX_WAIT).await;
        assert_eq!(waited, Duration::ZERO, "limit 0 must not gate");
    }

    /// Backlog under the limit is the common case: one atomic load.
    #[tokio::test]
    async fn under_limit_never_parks() {
        let b = AtomicU64::new(10);
        let waited = await_backlog_headroom(&b, 100, "s", ACK_BACKPRESSURE_MAX_WAIT).await;
        assert_eq!(waited, Duration::ZERO);
    }

    /// The gate releases when the drain publishes headroom — proving it
    /// waits on the SIGNAL, not merely on a timer.
    #[tokio::test]
    async fn parks_until_the_drain_publishes_headroom() {
        let b = Arc::new(AtomicU64::new(500));
        let writer = Arc::clone(&b);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            writer.store(1, Ordering::Relaxed);
        });
        let waited = await_backlog_headroom(&b, 100, "s", ACK_BACKPRESSURE_MAX_WAIT).await;
        assert!(
            waited >= Duration::from_millis(100),
            "must have parked while over the limit, waited {waited:?}"
        );
        assert!(
            waited < ACK_BACKPRESSURE_MAX_WAIT,
            "must release on the signal, not the cap — waited {waited:?}"
        );
    }

    /// A wedged committer must NOT become an unbounded client hang: the
    /// cap releases the ack. This is the half that keeps "wait, never an
    /// error" from turning into "wait forever".
    #[tokio::test]
    async fn a_wedged_committer_releases_at_the_cap() {
        let b = AtomicU64::new(u64::MAX);
        let cap = Duration::from_millis(150);
        let waited = await_backlog_headroom(&b, 1, "s", cap).await;
        assert!(waited >= cap, "must hold until the cap, waited {waited:?}");
        assert!(
            waited < cap * 4,
            "must RELEASE at the cap, not hang — waited {waited:?}"
        );
    }
}
