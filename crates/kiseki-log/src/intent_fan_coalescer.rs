//! L4 (2026-06-02) — producer-side intent-fan coalescer, Mutex+Notify shape.
//!
//! Replaces the W12 spawned-task / mpsc design. The 2026-06-02 W12 GCP
//! A/B measured `kiseki_intent_coalesce_wait_seconds` at ~2.1 ms with
//! a 500 µs configured timeout. The L1/L2/L3 experiments confirmed
//! the floor is tokio scheduler park/unpark latency (~1.6 ms), not the
//! configured timeout or the per-shard vs per-node placement.
//!
//! This redesign attacks that floor by removing the spawned task
//! entirely. The first submitter to find no active flusher *becomes*
//! the flusher: it does the timeout-wait inline in its own task, then
//! runs the local put + fan + ack distribution synchronously.
//!
//! GH #228 (2026-06-10) revised the flush itself:
//! - The local durable copy goes through `IntentStore::submit_batch`
//!   (the store's dedicated commit thread): UNDER CONTENTION the fjall
//!   commit moves off the tokio worker and cross-flush group commit
//!   kicks in; the uncontended fast path still commits inline on the
//!   caller (identical to pre-#228 — the hop is only paid when there
//!   is something to batch with, per the task-hop regression ledger).
//! - The min-acks top-up is TARGETED: leader-first (unchanged), then
//!   ONE rotation-picked candidate at a time under the short
//!   `KISEKI_INTENT_TOPUP_TIMEOUT_MS` budget with fallback to the next
//!   candidate — replacing the all-peers broadcast whose cancelled
//!   in-flight RPCs measured 39 % redundant `intent_put` traffic and
//!   ~1.9 k/s/ingress TCP redial churn.
//!
//! GH #253 (2026-06-11) added the RESCUE stage: when the targeted walk
//! ends short of `min_acks`, the flush does NOT declare `QuorumLost`
//! yet — it re-fans to every non-acked peer in PARALLEL under the full
//! `peer_rpc_timeout` budget first. The 2026-06-11 local 3-node A/B
//! showed the short sequential windows alone (≤ 2 × 100 ms of total
//! quorum budget) spuriously fail 0.2–0.45 % of PUTs under follower
//! fsync pressure, with the errors scaling with run length; the rescue
//! restores the pre-#228 broadcast's robustness while paying its RPC
//! cost only on the rare shortfall path. `kiseki_intent_topup_rescue_
//! total` / `_saved_total` count entries and saves.
//!
//! ## Submitter paths
//!
//! - **Flusher path** (first arrival in a fresh batch):
//!   1. Acquire mutex, push intent, set `flusher_running = true`.
//!   2. Drop mutex.
//!   3. `select!` between `sleep(deadline)` and `cap_reached.notified()`.
//!   4. Re-acquire mutex, take pending batch, clear `flusher_running`.
//!   5. Drop mutex.
//!   6. Run local `submit_batch` + fan; per-input ack via each
//!      submitter's oneshot.
//!   7. Await own oneshot for the result. (Note: the flusher sends
//!      itself an ack as part of step 6.)
//!
//! - **Waiter path** (joins an existing batch):
//!   1. Acquire mutex, push intent.
//!   2. If `pending.len() >= cap_max`, signal `cap_reached.notify_one()`.
//!   3. Drop mutex.
//!   4. Await own oneshot for the result.
//!
//! ## Why this saves on the W12 floor
//!
//! - **No spawned task** = no per-shard task spawn at creation, no
//!   per-batch mpsc.send → recv park/unpark cycle. The flusher runs
//!   the timer in its own already-running task.
//! - **`Notify::notify_one`** to break out of the timer on cap-reached
//!   is cheaper than mpsc-send + select-unpark.
//! - **Mutex<State> on the hot path** is ~10 ns uncontended (std
//!   mutex). The cross-submitter coordination becomes a quick
//!   lock-push-drop on the waiter path.
//!
//! ## Crash safety
//!
//! Unchanged from W12. The local batch commit is atomic and the local
//! copy commits before the fan starts (`submit_batch` resolves only
//! after the durable commit). A panic mid-flush leaves submitters'
//! oneshots dropped → they see `Err(Unavailable)`; the gateway
//! retries.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::locks::LockOrDie;
use kiseki_raft::VoterChanges;
use openraft::alias::LogIdOf;
use tokio::sync::{oneshot, Notify};

use crate::error::LogError;
use crate::intent::{IntentError, IntentStore, PerspectiveSeq, WriteIntent};
use crate::intent_metrics;
use crate::intent_sync::{PutAnswer, WireIntent, INTENT_PUT_TAG};
use crate::raft::types::LogTypeConfig as C;

/// One submitted PUT awaiting a coalesced ack.
struct CoalesceReq {
    intent: WriteIntent,
    submitted_at: Instant,
    /// ADR-047 hot-path timer (`pif.enqueue_wait`) — started at submit,
    /// ended by the flusher the moment it TAKES the batch (set to
    /// `None` in [`run_flush_cycle`]), so it measures submit →
    /// batch-taken, not submit → ack. Held as a struct field (the
    /// `hot_timer!` macro can't span two functions), which is why this
    /// uses `HotTimer::new` directly — the off-feature `HotTimer` is a
    /// ZST with a no-op `Drop`, so production builds pay nothing.
    enqueue_wait: Option<kiseki_tracing::hot_path::HotTimer>,
    /// Resolves when the batch this intent belongs to has finished
    /// its fan. `Ok(())` once durable copies reach `min_acks` for this
    /// intent; otherwise `Err(QuorumLost)` or `Err(Unavailable)`.
    ack: oneshot::Sender<Result<(), LogError>>,
}

/// Shared mutable state across all submitters for this shard.
#[derive(Default)]
struct State {
    /// PUTs queued for the current batch.
    pending: Vec<CoalesceReq>,
    /// True while a flusher is waiting for the timer / cap or running
    /// the fan. A new submitter that finds this `true` joins the
    /// existing batch as a waiter.
    flusher_running: bool,
}

/// Handle for `put_intent_and_fan` to submit intents and await acks.
#[derive(Clone)]
pub struct IntentFanCoalescer {
    inner: Arc<CoalescerInner>,
}

struct CoalescerInner {
    cfg: CoalescerConfig,
    runtime: tokio::runtime::Handle,
    state: Mutex<State>,
    /// Waiter submitters signal this when they push an intent that
    /// brings pending up to `cap_max`. The flusher's `select!`
    /// listens on this to break out of the deadline `sleep` early.
    cap_reached: Notify,
    /// GH #228 — per-flush rotation counter for the targeted top-up.
    /// `fetch_add` per top-up round picks the starting candidate among
    /// the non-leader voters, so steady-state top-up load spreads
    /// evenly instead of always hammering the first peer in the
    /// resolver's order.
    topup_seq: AtomicU64,
}

/// What a flush counts by (ADR-047 R3-4). Voters, floor and `min_acks` are of
/// one applied state: a voter added after a round promised nothing, so a node
/// that knows it must know the floor of that round too.
#[derive(Clone, Debug, Default)]
pub struct Quorum {
    /// How many voters the shard has.
    pub voters: usize,
    /// This node, if it is one. A learner keeps a copy that does not count,
    /// because recovery asks voters only (D28g).
    pub local: Option<NodeId>,
    /// The other voters, those whose address is known.
    pub peers: Vec<(NodeId, String)>,
    /// The leader, if known. It is asked first.
    pub leader: Option<u64>,
    /// The copies an acknowledgement needs. `None`: not known here yet, so
    /// nothing is acknowledged.
    pub min_acks: Option<usize>,
    /// The last entry of the shard's Raft log that this node has applied: what
    /// is above is as of this entry.
    pub applied: Option<LogIdOf<C>>,
    /// Nothing at or below it is acknowledged.
    pub floor: Option<PerspectiveSeq>,
    /// The shard's first key and the first one behind it (`None`: it has all).
    /// Nothing outside is acknowledged: the shard may have been split since
    /// the write was sent (ADR-033 §3a).
    pub range: Option<([u8; 32], [u8; 32])>,
}

impl Quorum {
    fn takes(&self, intent: &WriteIntent) -> bool {
        let delta = &intent.append.delta;
        let within = |(start, end)| {
            let key = &delta.hashed_key;
            kiseki_common::shard_range::key_in_shard_range_bytes32(key, &start, &end)
        };
        !delta.operation.goes_by_key() || self.range.is_none_or(within)
    }
}

/// Asked on every flush, so that a change of membership or leader counts at
/// once.
pub type QuorumResolver = Arc<dyn Fn() -> BoxFuture<'static, Quorum> + Send + Sync>;

/// Configuration for the coalescer — same fields as the W12 version
/// so wiring sites in `RaftShardStore` don't change.
pub struct CoalescerConfig {
    /// The shard this coalescer fans for. One coalescer per shard.
    pub shard_id: ShardId,
    /// Per-shard durable intent store.
    pub store: Arc<dyn IntentStore>,
    /// When the shard's voters changed, by this node's Raft log.
    pub voter_changes: VoterChanges<C>,
    /// What a flush counts by.
    pub resolver: QuorumResolver,
    /// Max intents per batch (`KISEKI_INTENT_FAN_BATCH_MAX`).
    pub cap_max: usize,
    /// Max wait from first submission to flush
    /// (`KISEKI_INTENT_FAN_BATCH_TIMEOUT_US`).
    pub cap_timeout: Duration,
    /// Per-peer RPC timeout for the leader-first hop (MF-3) — the
    /// generous budget (3 s at the `RaftShardStore` wiring site).
    pub peer_rpc_timeout: Duration,
    /// GH #228 — per-attempt timeout for the targeted top-up
    /// (`KISEKI_INTENT_TOPUP_TIMEOUT_MS`, default 100 ms — deliberately
    /// SHORT relative to `peer_rpc_timeout`'s 3 s): a slow candidate
    /// costs one short stall before the walk falls back to the NEXT
    /// candidate, preserving the `min_acks` guarantee without the old
    /// broadcast's redundant RPCs.
    pub topup_rpc_timeout: Duration,
}

/// Create a new coalescer for `cfg`. Unlike W12 there is **no spawned
/// task** — the first submitter to arrive becomes the flusher inline.
///
/// The flush of a submitter that goes away ends on `runtime`.
#[must_use]
pub fn spawn(runtime: &tokio::runtime::Handle, cfg: CoalescerConfig) -> IntentFanCoalescer {
    IntentFanCoalescer {
        inner: Arc::new(CoalescerInner {
            cfg,
            runtime: runtime.clone(),
            state: Mutex::new(State::default()),
            cap_reached: Notify::new(),
            topup_seq: AtomicU64::new(0),
        }),
    }
}

impl IntentFanCoalescer {
    /// Submit one intent for fanning. Returns once the batch this
    /// intent belongs to has finished and the per-intent ack count
    /// has been compared against `min_acks`.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] if the coalescer dropped the ack
    /// channel mid-flush (panic / runtime shutdown). [`LogError::
    /// QuorumLost`] when the batch's durable copies fall short of
    /// `min_acks`.
    pub async fn submit(&self, intent: WriteIntent) -> Result<(), LogError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        let req = CoalesceReq {
            intent,
            submitted_at: Instant::now(),
            enqueue_wait: Some(kiseki_tracing::hot_path::HotTimer::new("pif.enqueue_wait")),
            ack: ack_tx,
        };

        // Push under the mutex; decide flusher vs waiter.
        let im_flusher = {
            let mut s = self
                .inner
                .state
                .lock()
                .lock_or_die("intent_fan_coalescer.state");
            s.pending.push(req);
            if s.flusher_running {
                // Cap-reached short-circuit for the flusher.
                if s.pending.len() >= self.inner.cfg.cap_max {
                    drop(s);
                    self.inner.cap_reached.notify_one();
                }
                false
            } else {
                s.flusher_running = true;
                true
            }
        };

        if im_flusher {
            let cycle = Box::pin(run_flush_cycle(Arc::clone(&self.inner)));
            Finished {
                cycle: Some(cycle),
                runtime: self.inner.runtime.clone(),
            }
            .await;
        }

        ack_rx.await.unwrap_or(Err(LogError::Unavailable))
    }
}

/// A flush that comes to its end. It runs in the task of the submitter that
/// began it, which is dropped if its client goes away. The others of the batch
/// still wait then, and all that come later: they leave the flush to the one
/// that is running.
struct Finished {
    cycle: Option<BoxFuture<'static, ()>>,
    runtime: tokio::runtime::Handle,
}

impl Future for Finished {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let Some(cycle) = &mut self.cycle else {
            return Poll::Ready(());
        };
        std::task::ready!(cycle.as_mut().poll(cx));
        self.cycle = None;
        Poll::Ready(())
    }
}

impl Drop for Finished {
    fn drop(&mut self) {
        if let Some(cycle) = self.cycle.take() {
            self.runtime.spawn(cycle);
        }
    }
}

async fn run_flush_cycle(inner: Arc<CoalescerInner>) {
    // Wait for either the per-batch timeout OR a waiter signalling
    // that the cap has been reached.
    let deadline = tokio::time::Instant::now() + inner.cfg.cap_timeout;
    tokio::select! {
        () = tokio::time::sleep_until(deadline) => {}
        () = inner.cap_reached.notified() => {}
    }

    // Take the accumulated batch and re-arm the slot for the next one.
    let mut batch: Vec<CoalesceReq> = {
        let mut s = inner.state.lock().lock_or_die("intent_fan_coalescer.state");
        let taken = std::mem::take(&mut s.pending);
        s.flusher_running = false;
        taken
    };

    // Observe the per-intent wait + batch size BEFORE the flush.
    let flushed_at = Instant::now();
    for req in &mut batch {
        intent_metrics::observe_coalesce_wait(
            flushed_at.saturating_duration_since(req.submitted_at),
        );
        // ADR-047 (pif.enqueue_wait) ends HERE — the flusher has taken
        // the batch; everything after this point is flush wall time
        // (pif.flush_total), not queueing.
        req.enqueue_wait = None;
    }
    // Batch-size distribution — the direct evidence for the conc128
    // batch-cap convoy hypothesis (KISEKI_INTENT_FAN_BATCH_MAX=16
    // default pinning batches at the cap under load). The always-on
    // `kiseki_intent_put_batch_size` histogram is the canonical view;
    // the debug line below gives a scrape-free read on a live run.
    intent_metrics::observe_intent_put_batch_size(batch.len());
    tracing::debug!(
        shard_id = %inner.cfg.shard_id.0,
        batch_size = batch.len(),
        "intent fan coalescer: batch taken for flush",
    );

    flush_batch(&inner, batch).await;
}

/// The intents of a flush that are not acknowledged yet, each with the voters
/// known to hold it.
struct Count {
    shard_id: ShardId,
    voters: usize,
    min_acks: usize,
    /// The voters that hold each intent.
    copies: Vec<Vec<u64>>,
    /// The voters that any answer named as fenced (ADR-047 R3-9).
    fenced: BTreeSet<u64>,
    acks: Vec<Option<oneshot::Sender<Result<(), LogError>>>>,
    /// What this node had applied when the count began.
    applied: Option<LogIdOf<C>>,
    /// The newest change of voters that an answer named and this node had not
    /// applied. Such an answer counts for nothing: the voters may be others, and
    /// the copy in no quorum of theirs (ADR-047 R3-13).
    newer: Option<LogIdOf<C>>,
}

impl Count {
    /// Voter `node` answered. Acknowledge what has enough copies now (I-CS1,
    /// by the verified kernel: `min_acks` of them, and a majority of the
    /// voters). The copy of a fenced voter is none, whoever answered first.
    fn answered(&mut self, node: NodeId, answer: &PutAnswer) {
        let as_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        if answer.held.len() != self.copies.len() {
            return;
        }
        self.fenced.extend(&answer.fenced);
        if answer.voters > self.applied {
            self.newer = self.newer.max(answer.voters);
            return;
        }
        for (i, held) in answer.held.iter().enumerate() {
            if *held {
                self.copies[i].push(node.0);
            }
            let met = crate::shard_kernel::intent_quorum_met(
                as_u64(self.counted(i)),
                as_u64(self.min_acks),
                as_u64(self.voters),
            );
            if met {
                if let Some(ack) = self.acks[i].take() {
                    let _ = ack.send(Ok(()));
                }
            }
        }
    }

    /// How many copies of intent `i` count.
    fn counted(&self, i: usize) -> usize {
        let counts = |node: &&u64| !self.fenced.contains(node);
        self.copies[i].iter().filter(counts).count()
    }

    fn done(&self) -> bool {
        self.acks.iter().all(Option::is_none)
    }

    /// Too few copies: the caller must not acknowledge the write.
    fn shortfall(self) {
        tracing::warn!(
            shard_id = %self.shard_id.0,
            copies = (0..self.copies.len()).map(|i| self.counted(i)).min(),
            fenced = ?self.fenced,
            refused = self.acks.iter().flatten().count(),
            min_acks = self.min_acks,
            voters = self.voters,
            "intent fan coalescer: quorum shortfall — refusing to ack",
        );
        let shard_id = self.shard_id;
        self.refuse(|| LogError::QuorumLost(shard_id));
    }

    /// What is left is not acknowledged.
    fn refuse(self, error: impl Fn() -> LogError) {
        for ack in self.acks.into_iter().flatten() {
            let _ = ack.send(Err(error()));
        }
    }
}

/// How often a node that has heard of a newer membership looks whether it has
/// got there.
const VOTERS_POLL: Duration = Duration::from_millis(5);

/// A batch's intents, and who waits for each.
type Asked = (
    Vec<WriteIntent>,
    Vec<Option<oneshot::Sender<Result<(), LogError>>>>,
);

async fn flush_batch(inner: &CoalescerInner, batch: Vec<CoalesceReq>) {
    let cfg = &inner.cfg;

    // ADR-047 hot-path timer (pif.flush_total): wall time of the whole flush.
    // RAII, so every early return still observes. Together with
    // pif.enqueue_wait this partitions pif.total.
    kiseki_tracing::hot_timer_guard!(_ht_pif_flush_total = "pif.flush_total");

    let mut quorum = (cfg.resolver)().await;
    let asked = batch.into_iter().map(|req| (req.intent, Some(req.ack)));
    let mut asked: Asked = asked.unzip();
    let mut sent = false;
    loop {
        let (intents, acks) = admitted(cfg.shard_id, &quorum, asked, sent);
        if intents.is_empty() {
            return;
        }
        let mut count = Count {
            shard_id: cfg.shard_id,
            voters: quorum.voters,
            min_acks: quorum.min_acks.unwrap_or(usize::MAX),
            copies: vec![Vec::new(); intents.len()],
            fenced: BTreeSet::new(),
            acks,
            applied: quorum.applied,
            newer: None,
        };
        let wire: Vec<WireIntent> = intents.iter().map(WireIntent::from).collect();
        let walked = walk(inner, quorum, intents, &wire, &mut count).await;
        if walked.is_err() {
            return count.refuse(|| LogError::Unavailable);
        }
        if count.done() {
            return;
        }
        // The voters have changed, and this node is about to hear of it. The
        // write goes to those of now, under its sequence.
        let Some(newer) = count.newer else {
            return count.shortfall();
        };
        let known = known_voters(cfg, newer);
        let Ok(now) = tokio::time::timeout(cfg.peer_rpc_timeout, known).await else {
            return count.shortfall();
        };
        (quorum, sent) = (now, true);
        let Ok(intents) = wire.into_iter().map(WireIntent::into_intent).collect() else {
            return count.refuse(|| LogError::Unavailable);
        };
        asked = (intents, count.acks);
    }
}

/// What to count by when this node has applied the entry `newer`.
async fn known_voters(cfg: &CoalescerConfig, newer: LogIdOf<C>) -> Quorum {
    loop {
        let now = (cfg.resolver)().await;
        if now.applied >= Some(newer) {
            return now;
        }
        tokio::time::sleep(VOTERS_POLL).await;
    }
}

/// Without those that need no copy any more, or may have none. If they were
/// `sent` before, voters may have them, and the log may take them yet: then
/// nobody may hear that the shard kept nothing of it (I-L16).
fn admitted(shard_id: ShardId, quorum: &Quorum, (intents, acks): Asked, sent: bool) -> Asked {
    let mut admitted = Asked::default();
    for (intent, ack) in intents.into_iter().zip(acks) {
        let Some(ack) = ack else { continue };
        let settled = Some(intent.perspective_seq) <= quorum.floor;
        if settled || quorum.min_acks.is_none() {
            let _ = ack.send(Err(LogError::Unavailable));
        } else if !quorum.takes(&intent) {
            let _ = ack.send(Err(if sent {
                LogError::Unavailable
            } else {
                LogError::KeyOutOfRange(shard_id)
            }));
        } else {
            admitted.0.push(intent);
            admitted.1.push(Some(ack));
        }
    }
    admitted
}

/// One linear quorum walk: local put, leader first, targeted top-up, rescue.
/// Ends early when all of `count` is done.
///
/// # Errors
/// The batch could not be sent or stored here.
async fn walk(
    inner: &CoalescerInner,
    quorum: Quorum,
    intents: Vec<WriteIntent>,
    wire: &[WireIntent],
    count: &mut Count,
) -> Result<(), LogError> {
    let cfg = &inner.cfg;

    // Only if one copy is not enough.
    let needs_peers = count.min_acks.max(count.voters / 2 + 1) > 1 || quorum.local.is_none();
    let outer_bytes = if needs_peers {
        match kiseki_raft::tcp_transport::encode_aux_outer_tuple(
            cfg.shard_id,
            INTENT_PUT_TAG,
            &wire,
        ) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(
                    shard_id = %cfg.shard_id.0,
                    error = %e,
                    "intent fan coalescer: wire encode failed; refusing batch",
                );
                return Err(LogError::Unavailable);
            }
        }
    } else {
        Vec::new()
    };

    // 1. The local copy. ADR-047 hot-path timer (pif.local_put): submit to
    // complete. GH #228: `submit_batch` commits on the store's own thread,
    // together with the batches peers send, and resolves once that is done.
    let put = kiseki_tracing::hot_span!("pif.local_put", { cfg.store.submit_batch(intents).await });
    match put {
        Ok(outcomes) => {
            if let Some(local) = quorum.local {
                let held: Vec<bool> = outcomes.iter().map(|o| o.is_held()).collect();
                let fenced = cfg.store.fenced();
                let voters = cfg.voter_changes.newest();
                let answer = PutAnswer {
                    held,
                    fenced,
                    voters,
                };
                count.answered(local, &answer);
            }
        }
        // This voter is about to go, or may go (ADR-047 R3-9): it holds
        // nothing, and the others can. What it knows of them counts.
        Err(IntentError::Sealed) if needs_peers => {
            if let Some(local) = quorum.local {
                let answer = PutAnswer {
                    held: vec![false; wire.len()],
                    fenced: cfg.store.fenced(),
                    voters: cfg.voter_changes.newest(),
                };
                count.answered(local, &answer);
            }
        }
        Err(error) => {
            tracing::warn!(
                shard_id = %cfg.shard_id.0,
                %error,
                "intent fan coalescer: local put_batch failed; refusing batch",
            );
            return Err(LogError::Unavailable);
        }
    }
    if count.done() {
        return Ok(());
    }

    // 2. The leader first (MF-3): it incorporates, so what it holds needs no
    // pull. GH #253: a peer that did not answer goes to the rescue pool.
    let mut rescue_pool: Vec<(NodeId, String)> = Vec::new();
    let is_leader = |(node, _): &(NodeId, String)| quorum.leader == Some(node.0);
    let (leader, mut candidates): (Vec<_>, Vec<_>) = quorum.peers.into_iter().partition(is_leader);
    if let Some(leader) = leader.into_iter().next() {
        // ADR-047 hot-path timer (pif.leader_first_hop).
        let held = kiseki_tracing::hot_span!("pif.leader_first_hop", {
            fan_one_batch(&leader, cfg.shard_id, &outer_bytes, cfg.peer_rpc_timeout).await
        });
        match held {
            Some(answer) => count.answered(leader.0, &answer),
            None => rescue_pool.push(leader),
        }
        if count.done() {
            return Ok(());
        }
    }

    // 3. Targeted top-up (GH #228): one candidate at a time, in a rotation
    // per flush so that the load spreads over the voters, each under the
    // short `KISEKI_INTENT_TOPUP_TIMEOUT_MS`, the next one on a timeout. A
    // fan to all of them at once cost 39 % redundant RPCs. A peer that timed
    // out may still store the batch.
    //
    // ADR-047 hot-path timer (pif.topup): from here to the end of the flush.
    kiseki_tracing::hot_timer_guard!(_ht_pif_topup = "pif.topup");
    if !candidates.is_empty() {
        let start = usize::try_from(inner.topup_seq.fetch_add(1, Ordering::Relaxed)).unwrap_or(0)
            % candidates.len();
        candidates.rotate_left(start);
    }
    for peer in candidates {
        match fan_one_batch(&peer, cfg.shard_id, &outer_bytes, cfg.topup_rpc_timeout).await {
            Some(answer) => count.answered(peer.0, &answer),
            None => rescue_pool.push(peer),
        }
        if count.done() {
            return Ok(());
        }
    }

    // 4. Those that did not answer, once more.
    if !rescue_pool.is_empty() {
        rescue(cfg, &rescue_pool, &outer_bytes, count).await;
    }
    Ok(())
}

/// Rescue broadcast (GH #253): each candidate had one short window, and
/// stalls of their disks are correlated. So before the write is refused,
/// ask all that did not answer again, at once, under the full
/// `peer_rpc_timeout`. The batch is idempotent on the receiver.
/// It ends when this node has applied a change of voters that was named: then
/// the voters of now are to be asked.
async fn rescue(cfg: &CoalescerConfig, pool: &[(NodeId, String)], bytes: &[u8], count: &mut Count) {
    intent_metrics::inc_topup_rescue();
    kiseki_tracing::hot_timer_guard!(_ht_pif_rescue = "pif.rescue_fan");
    let ask = |peer: &(NodeId, String)| {
        let peer = peer.clone();
        async move {
            let answer = fan_one_batch(&peer, cfg.shard_id, bytes, cfg.peer_rpc_timeout).await;
            (peer.0, answer)
        }
    };
    let mut answers: FuturesUnordered<_> = pool.iter().map(ask).collect();
    let newer = count.newer;
    let caught_up = async {
        match newer {
            Some(newer) => drop(known_voters(cfg, newer).await),
            None => std::future::pending().await,
        }
    };
    tokio::pin!(caught_up);
    loop {
        let answer = tokio::select! {
            answer = answers.next() => answer,
            () = &mut caught_up => None,
        };
        let Some((node, answer)) = answer else { break };
        count.answered(node, &answer.unwrap_or_default());
        if count.done() {
            intent_metrics::inc_topup_rescue_saved();
            break;
        }
    }
}

/// Fan ONE `intent_put` RPC to one peer, carrying the whole batch. Answers
/// which intents the peer holds, `None` if it did not answer.
///
/// Rides the request_id-multiplexed aux transport (GH #228 PR-1c): fans to one
/// peer share a connection, and dropping this future on a timeout only
/// abandons the request (see `rpc_call_aux`).
async fn fan_one_batch(
    (node_id, addr): &(NodeId, String),
    shard_id: ShardId,
    outer_bytes: &[u8],
    timeout: Duration,
) -> Option<PutAnswer> {
    let call = kiseki_raft::tcp_transport::rpc_call_aux_raw::<PutAnswer>(
        addr,
        shard_id,
        None,
        outer_bytes,
    );
    match tokio::time::timeout(timeout, call).await {
        Ok(Ok(held)) => Some(held),
        Ok(Err(e)) => {
            tracing::debug!(node = node_id.0, addr = %addr, error = %e, "intent_put fan: peer non-ack");
            None
        }
        Err(_) => {
            tracing::debug!(node = node_id.0, addr = %addr, "intent_put fan: peer timed out");
            None
        }
    }
}

/// Read the coalescer batch-max from `KISEKI_INTENT_FAN_BATCH_MAX`.
///
/// Defaults to **64** (#226 100k attempt; was 16). The cap only
/// short-circuits the 500 µs flush timer — `run_flush_cycle` takes
/// ALL pending regardless — so the default governs how early a
/// burst flushes, and 16 caused 4× more flush cycles (each with its
/// per-batch fixed costs: local group-commit submit, per-peer RPC,
/// quorum walk) than necessary at saturation. 64 was unsafe before
/// the GH #228 PR-1c aux mux (per-peer connection blowout at
/// batch=128, 2026-06-10). The wire bound on a fan frame is
/// `max_raft_rpc_size` (enforced in the aux send path) — and note
/// the cap never bounds batch SIZE anyway (`run_flush_cycle` takes
/// ALL pending); it only short-circuits the flush timer.
#[must_use]
pub fn batch_max_from_env() -> usize {
    std::env::var("KISEKI_INTENT_FAN_BATCH_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &usize| *n >= 1)
        .unwrap_or(64)
}

/// Read the coalescer batch-timeout from `KISEKI_INTENT_FAN_BATCH_TIMEOUT_US`.
///
/// Defaults to **500 µs** (the W12 default). The L4 Mutex+Notify design
/// removes the spawned-task wake-up overhead but does NOT change the
/// effective lower bound on the timer wake-up itself, so the timeout
/// configuration is unchanged.
#[must_use]
pub fn batch_timeout_from_env() -> Duration {
    let us = std::env::var("KISEKI_INTENT_FAN_BATCH_TIMEOUT_US")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &u64| *n >= 1)
        .unwrap_or(500);
    Duration::from_micros(us)
}

/// Read the targeted top-up per-attempt timeout from
/// `KISEKI_INTENT_TOPUP_TIMEOUT_MS` (GH #228).
///
/// Defaults to **100 ms** — deliberately SHORT next to the 3 s
/// leader-first per-RPC budget (`INTENT_FAN_PEER_TIMEOUT` at the
/// `RaftShardStore` wiring site): the top-up walk falls back to the
/// next candidate on expiry, so the timeout bounds the added tail when
/// one peer is slow rather than bounding the whole flush.
#[must_use]
pub fn topup_timeout_from_env() -> Duration {
    let ms = std::env::var("KISEKI_INTENT_TOPUP_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|n: &u64| *n >= 1)
        .unwrap_or(100);
    Duration::from_millis(ms)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::intent::InMemIntentStore;
    use crate::traits::{AppendChunkAndDeltaRequest, AppendDeltaRequest};
    use kiseki_common::ids::{NodeId, OrgId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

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
                    operation: crate::delta::OperationType::Create,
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

    /// A shard whose only voter is this node.
    fn alone() -> Quorum {
        Quorum {
            voters: 1,
            local: Some(NodeId(1)),
            min_acks: Some(1),
            ..Quorum::default()
        }
    }

    fn quorum(is: Quorum) -> QuorumResolver {
        Arc::new(move || Box::pin(std::future::ready(is.clone())))
    }

    /// I-L16: what the applied floor has passed is not acknowledged, and what
    /// was sent with it is. Without the shard's `min_acks` nothing is.
    #[tokio::test(flavor = "current_thread")]
    async fn an_intent_below_the_applied_floor_is_refused_alone() {
        let submit = |is: Quorum| async move {
            let cfg = CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                store: Arc::new(InMemIntentStore::new()),
                voter_changes: VoterChanges::default(),
                resolver: quorum(is),
                cap_max: 3,
                cap_timeout: Duration::from_secs(10),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            };
            let fan = spawn(&tokio::runtime::Handle::current(), cfg);
            let send = |ms| fan.submit(intent(seq(ms, 0, 1)));
            let answers = futures::future::join_all([4, 5, 6].map(send)).await;
            answers.iter().map(Result::is_ok).collect::<Vec<_>>()
        };
        let floor = Some(seq(5, 0, 1));
        assert_eq!(
            submit(Quorum { floor, ..alone() }).await,
            [false, false, true]
        );
        // ADR-033 §3a: the shard was split after the write was sent to it.
        let range = Some(([1; 32], [2; 32]));
        assert_eq!(submit(Quorum { range, ..alone() }).await, [false; 3]);
        let unknown = Quorum {
            min_acks: None,
            ..alone()
        };
        assert_eq!(submit(unknown).await, [false; 3]);
    }

    /// Each intent is counted by itself, and an answer that does not fit the
    /// batch counts for none.
    #[test]
    fn copies_are_counted_for_each_intent() {
        let (acks, mut answers): (Vec<_>, Vec<_>) = (0..3).map(|_| oneshot::channel()).unzip();
        let mut count = Count {
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            voters: 3,
            min_acks: 2,
            copies: vec![Vec::new(); 3],
            fenced: BTreeSet::new(),
            acks: acks.into_iter().map(Some).collect(),
            applied: None,
            newer: None,
        };
        let held = |held: &[bool]| PutAnswer {
            held: held.to_vec(),
            ..PutAnswer::default()
        };
        count.answered(NodeId(1), &held(&[true, true, false]));
        count.answered(NodeId(2), &held(&[true, true]));
        count.answered(NodeId(3), &held(&[true, false, false]));
        assert!(answers[0].try_recv().unwrap().is_ok());
        assert!(!count.done());
        count.refuse(|| LogError::Unavailable);
        assert!(answers[1].try_recv().unwrap().is_err());
        assert!(answers[2].try_recv().unwrap().is_err());
    }

    /// ADR-047 R3-9: a fenced voter's copy counts for nothing, also if it was
    /// counted before the answer that names it.
    #[test]
    fn the_copy_of_a_fenced_voter_does_not_count() {
        let acknowledged = |answers: &[(u64, &[u64])]| {
            let (ack, mut answer) = oneshot::channel();
            let mut count = Count {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                voters: 3,
                min_acks: 2,
                copies: vec![Vec::new()],
                fenced: BTreeSet::new(),
                acks: vec![Some(ack)],
                applied: None,
                newer: None,
            };
            for (node, fenced) in answers {
                let held = vec![true];
                let fenced = fenced.to_vec();
                let answer = PutAnswer {
                    held,
                    fenced,
                    voters: None,
                };
                count.answered(NodeId(*node), &answer);
            }
            answer.try_recv().is_ok()
        };
        assert!(acknowledged(&[(1, &[]), (2, &[])]));
        assert!(!acknowledged(&[(1, &[]), (2, &[1])]));
        assert!(!acknowledged(&[(2, &[1]), (1, &[])]));
        assert!(acknowledged(&[(1, &[]), (2, &[1]), (3, &[1])]));
    }

    /// ADR-047 R3-13: a voter that has a change of voters in its log which this
    /// node has not applied is not counted, whatever the order of the answers.
    /// What this node has applied, or what a later leader took back, is no reason.
    #[test]
    fn a_voter_that_knows_of_newer_voters_does_not_count() {
        let entry = |term, index| {
            let leader = openraft::vote::leader_id_adv::LeaderId { term, node_id: 1 };
            Some(openraft::LogId::new(leader, index))
        };
        let count_of = |answers: &[Option<LogIdOf<C>>]| {
            let (ack, mut answer) = oneshot::channel();
            let mut count = Count {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                voters: 3,
                min_acks: 2,
                copies: vec![Vec::new()],
                fenced: BTreeSet::new(),
                acks: vec![Some(ack)],
                applied: entry(2, 7),
                newer: None,
            };
            for (node, voters) in (1..).zip(answers) {
                let answer = PutAnswer {
                    held: vec![true],
                    fenced: Vec::new(),
                    voters: *voters,
                };
                count.answered(NodeId(node), &answer);
            }
            (answer.try_recv().is_ok(), count.newer)
        };
        let newer = entry(2, 8);
        assert_eq!(count_of(&[None, newer]), (false, newer));
        assert_eq!(count_of(&[newer, None]), (false, newer));
        assert_eq!(count_of(&[newer, entry(3, 1), None]), (false, entry(3, 1)));
        assert_eq!(count_of(&[None, newer, entry(2, 7)]), (true, newer));
        assert_eq!(count_of(&[None, entry(1, 9)]), (true, None));
    }

    /// The write that meets a change of voters is counted again when this node has
    /// applied it, and by the voters of then. Without that it is refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_write_is_counted_again_when_the_voters_are_known() {
        let leader = openraft::vote::leader_id_adv::LeaderId {
            term: 1,
            node_id: 1,
        };
        let submit = |known_after: u64, voters: usize, range| async move {
            let voter_changes = VoterChanges::default();
            let change = openraft::LogId::new(leader, 5);
            voter_changes.installed(change);
            let began = tokio::time::Instant::now();
            let resolver: QuorumResolver = Arc::new(move || {
                let known = began.elapsed() >= Duration::from_millis(known_after);
                let index = if known { 5 } else { 4 };
                Box::pin(std::future::ready(Quorum {
                    applied: Some(openraft::LogId::new(leader, index)),
                    voters: if known { voters } else { 1 },
                    range: if known { range } else { None },
                    ..alone()
                }))
            });
            let cfg = CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                store: Arc::new(InMemIntentStore::new()),
                voter_changes,
                resolver,
                cap_max: 1,
                cap_timeout: Duration::from_micros(100),
                peer_rpc_timeout: Duration::from_millis(400),
                topup_rpc_timeout: Duration::from_millis(100),
            };
            let fan = spawn(&tokio::runtime::Handle::current(), cfg);
            let mut write = intent(seq(1, 0, 1));
            write.append.delta.payload = crate::test_sealed::sealed(b"name");
            fan.submit(write).await
        };
        assert!(submit(100, 1, None).await.is_ok());
        let short = submit(100, 3, None).await;
        assert!(short.is_err(), "one copy of three voters");
        let unknown = submit(3000, 1, None).await;
        assert!(unknown.is_err(), "it never heard who the voters are");
        // The key has gone to another shard meanwhile, and maybe the write too.
        let gone = submit(100, 1, Some(([1; 32], [2; 32]))).await;
        assert!(matches!(gone, Err(LogError::Unavailable)), "{gone:?}");
    }

    /// D28g stage 1: on a learner the local copy is not a voter's copy, so
    /// with no voter reachable nothing is acked, even at `min_acks=1`.
    #[tokio::test(flavor = "current_thread")]
    async fn a_learners_local_copy_does_not_count_toward_quorum() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                store: Arc::clone(&store),
                voter_changes: VoterChanges::default(),
                resolver: quorum(Quorum {
                    local: None,
                    ..alone()
                }),
                cap_max: 16,
                cap_timeout: Duration::from_micros(100),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            },
        );
        assert!(
            coalescer.submit(intent(seq(1, 0, 1))).await.is_err(),
            "a learner alone must not ack"
        );
    }

    /// `min_acks=1` → local put alone satisfies quorum; every submitter
    /// sees Ok.
    #[tokio::test(flavor = "current_thread")]
    async fn single_copy_quorum_no_fan_needed() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(1)),
                store: Arc::clone(&store),
                voter_changes: VoterChanges::default(),
                resolver: quorum(alone()),
                cap_max: 16,
                cap_timeout: Duration::from_micros(100),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            },
        );
        let mut handles = Vec::new();
        for i in 0..8u32 {
            let c = coalescer.clone();
            handles.push(tokio::spawn(
                async move { c.submit(intent(seq(1, i, 1))).await },
            ));
        }
        for h in handles {
            assert!(h.await.unwrap().is_ok(), "every submitter must see Ok");
        }
        assert_eq!(store.pending_len().unwrap(), 8);
    }

    /// I-CS1 (Phase 25): a configured `min_acks` below a majority of the
    /// shard's voters does not lower the quorum. Three voters, `min_acks=1`,
    /// both peers unreachable: the write is refused, never acked on one copy.
    #[tokio::test(flavor = "current_thread")]
    async fn minority_min_acks_still_needs_a_voter_majority() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let peers = [2, 3].map(|n| (NodeId(n), "127.0.0.1:1".to_owned()));
        let resolver = quorum(Quorum {
            voters: 3,
            peers: peers.to_vec(),
            leader: Some(1),
            ..alone()
        });
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(9)),
                store,
                voter_changes: VoterChanges::default(),
                resolver,
                cap_max: 1,
                cap_timeout: Duration::from_micros(100),
                peer_rpc_timeout: Duration::from_millis(200),
                topup_rpc_timeout: Duration::from_millis(50),
            },
        );
        let r = coalescer.submit(intent(seq(1, 0, 1))).await;
        assert!(
            matches!(r, Err(LogError::QuorumLost(_))),
            "one copy of three voters must not ack: {r:?}"
        );
    }

    /// Cap-reached short-circuits the timeout: 4 concurrent submitters
    /// with cap=4 + huge timeout must all complete fast.
    #[tokio::test(flavor = "current_thread")]
    async fn batch_flushes_on_cap_reached() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(2)),
                store: Arc::clone(&store),
                voter_changes: VoterChanges::default(),
                resolver: quorum(alone()),
                cap_max: 4,
                cap_timeout: Duration::from_secs(10),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            },
        );
        let mut handles = Vec::new();
        for i in 0..4u32 {
            let c = coalescer.clone();
            handles.push(tokio::spawn(
                async move { c.submit(intent(seq(2, i, 1))).await },
            ));
        }
        let started = Instant::now();
        for h in handles {
            assert!(h.await.unwrap().is_ok());
        }
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must flush on cap, not wait the 10s timeout"
        );
        assert_eq!(store.pending_len().unwrap(), 4);
    }

    /// A writer whose client goes away takes nobody with it: neither those that
    /// wait for the same flush, nor all that come later.
    #[tokio::test(flavor = "current_thread")]
    async fn a_writer_that_goes_away_leaves_the_flush_running() {
        let cfg = CoalescerConfig {
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            store: Arc::new(InMemIntentStore::new()),
            voter_changes: VoterChanges::default(),
            resolver: quorum(alone()),
            cap_max: 16,
            cap_timeout: Duration::from_millis(50),
            peer_rpc_timeout: Duration::from_secs(1),
            topup_rpc_timeout: Duration::from_millis(100),
        };
        let fan = spawn(&tokio::runtime::Handle::current(), cfg);
        let (first, second) = (fan.clone(), fan.clone());
        let first = tokio::spawn(async move { first.submit(intent(seq(1, 0, 1))).await });
        let second = tokio::spawn(async move { second.submit(intent(seq(2, 0, 1))).await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let within = Duration::from_secs(5);
        let second = tokio::time::timeout(within, second).await;
        assert!(second.expect("the same flush").unwrap().is_ok());
        let later = tokio::time::timeout(within, fan.submit(intent(seq(3, 0, 1)))).await;
        assert!(later.expect("a later flush").is_ok());
    }

    /// I-L16: once a write was sent, voters may have it, and the log may take it.
    /// So the shard may not say any more that it kept nothing of it, which would
    /// make the gateway write it a second time elsewhere.
    #[test]
    fn a_write_that_was_sent_is_never_out_of_range() {
        let refused = |sent: bool| {
            let (ack, mut answer) = oneshot::channel();
            let quorum = Quorum {
                range: Some(([1; 32], [2; 32])),
                ..alone()
            };
            let asked = (vec![intent(seq(1, 0, 1))], vec![Some(ack)]);
            let shard_id = ShardId(uuid::Uuid::from_u128(1));
            assert!(admitted(shard_id, &quorum, asked, sent).0.is_empty());
            answer.try_recv().unwrap().unwrap_err()
        };
        assert!(matches!(refused(false), LogError::KeyOutOfRange(_)));
        assert!(matches!(refused(true), LogError::Unavailable));
    }

    /// Sequential single-submitter calls work — each one becomes its
    /// own flusher; previous batches don't deadlock the next one.
    #[tokio::test(flavor = "current_thread")]
    async fn sequential_submits_complete_independently() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(3)),
                store: Arc::clone(&store),
                voter_changes: VoterChanges::default(),
                resolver: quorum(alone()),
                cap_max: 16,
                cap_timeout: Duration::from_micros(50),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            },
        );
        for i in 0..3u32 {
            assert!(coalescer.submit(intent(seq(3, i, 1))).await.is_ok());
        }
        assert_eq!(store.pending_len().unwrap(), 3);
    }

    /// Instrumented flush path (`pif.enqueue_wait` / `pif.flush_total` /
    /// `pif.local_put` sub-spans) still acks every submitter across
    /// MULTIPLE flush cycles: 8 submitters with cap=3 forces at least
    /// three batches (cap-reached + timer flushes mixed), so the
    /// enqueue-timer reset in `run_flush_cycle` runs on both the
    /// flusher and waiter paths repeatedly.
    #[tokio::test(flavor = "current_thread")]
    async fn multi_cycle_flush_acks_every_submitter() {
        let store: Arc<dyn IntentStore> = Arc::new(InMemIntentStore::new());
        let coalescer = spawn(
            &tokio::runtime::Handle::current(),
            CoalescerConfig {
                shard_id: ShardId(uuid::Uuid::from_u128(4)),
                store: Arc::clone(&store),
                voter_changes: VoterChanges::default(),
                resolver: quorum(alone()),
                cap_max: 3,
                cap_timeout: Duration::from_micros(100),
                peer_rpc_timeout: Duration::from_secs(1),
                topup_rpc_timeout: Duration::from_millis(100),
            },
        );
        let mut handles = Vec::new();
        for i in 0..8u32 {
            let c = coalescer.clone();
            handles.push(tokio::spawn(
                async move { c.submit(intent(seq(4, i, 1))).await },
            ));
        }
        for h in handles {
            assert!(h.await.unwrap().is_ok(), "every submitter must see Ok");
        }
        assert_eq!(store.pending_len().unwrap(), 8);
    }
}
