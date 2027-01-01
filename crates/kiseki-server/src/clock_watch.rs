//! Every node compares its clock with those of the others (`I-T6`, `F-NG9`).
//!
//! The question goes to the control plane's group at the Raft address of every other node, on a
//! connection beside Raft's own. What comes of it is told: `kiseki_clock_skew_seconds` by peer,
//! `kiseki_clock_unsync` for a node whose own clock is the one that is off, and the log.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use kiseki_common::{ClockSkewDetector, SkewSeverity};
use kiseki_raft::tcp_transport::{rpc_call_aux, DispatchOutcome, ShardDispatch};
use prometheus::{GaugeVec, IntGauge, Opts};

use crate::cluster_control::CONTROL_RAFT_GROUP_ID;

const CLOCK_TAG: &str = "clock_ms";

/// How often the others are asked.
const EVERY: Duration = Duration::from_secs(10);

/// And until one of them has told its time.
const UNTIL_KNOWN: Duration = Duration::from_secs(1);

/// An answer that took longer says too little: the clock was read at some time in between.
const ANSWER_WITHIN: Duration = Duration::from_millis(500);

/// For so long what a look said counts.
const COUNTS_FOR: Duration = Duration::from_secs(60);

/// Set by a test knob: how far ahead this node's clock is, for the other nodes and this watch.
static AHEAD_MS: AtomicU64 = AtomicU64::new(0);

pub fn set_ahead(ms: u64) {
    AHEAD_MS.store(ms, Ordering::Relaxed);
}

fn clock_ms() -> u64 {
    crate::operation_records::running::now_ms().saturating_add(AHEAD_MS.load(Ordering::Relaxed))
}

/// A peer has none before its first answer, and keeps its last while it gives none.
fn skew_gauge() -> &'static GaugeVec {
    static G: OnceLock<GaugeVec> = OnceLock::new();
    G.get_or_init(|| {
        let about = Opts::new(
            "kiseki_clock_skew_seconds",
            "How far the clock of each other node was from this node's at its last answer",
        );
        prometheus::register_gauge_vec!(about, &["peer"]).expect("metric")
    })
}

fn unsync_gauge() -> &'static IntGauge {
    static G: OnceLock<IntGauge> = OnceLock::new();
    G.get_or_init(|| {
        prometheus::register_int_gauge!(
            "kiseki_clock_unsync",
            "1 while this node's clock differs from those of more than half of the other nodes"
        )
        .expect("metric")
    })
}

/// Answers for this node's clock, and lets `others` answer everything else.
pub fn answering(others: ShardDispatch) -> ShardDispatch {
    Arc::new(move |tag: &str, payload: &[u8]| {
        if tag != CLOCK_TAG {
            return others(tag, payload);
        }
        let said = postcard::to_stdvec(&clock_ms());
        Box::pin(async { said.map_or(DispatchOutcome::NotServed, DispatchOutcome::Ok) })
    })
}

/// What a look at the clocks said the time was, and when that was.
#[derive(Default)]
struct Told(parking_lot::Mutex<Option<(Instant, u64)>>);

impl Told {
    fn tell(&self, at: Instant, ms: u64) {
        *self.0.lock() = Some((at, ms));
    }

    /// In milliseconds since 1970: what was told, and the time since. `None`: nothing was for a
    /// minute.
    fn now_ms(&self) -> Option<u64> {
        let (at, ms) = (*self.0.lock())?;
        let since = at.elapsed();
        let since_ms = u64::try_from(since.as_millis()).ok()?;
        (since <= COUNTS_FOR).then(|| ms.saturating_add(since_ms))
    }
}

/// What the clocks of the nodes say together, for what has to be kept for years (ADR-010, T5): one
/// of them that is wrong neither ends it early, nor says that it began long ago.
#[derive(Default)]
pub struct Clocks {
    /// This node's own, as long as more than half of the others agree with it.
    agreed: Told,
    /// The one in the middle of those that answered and this node's, the later of two.
    middle: Told,
}

/// Gives a time in milliseconds since 1970, or `None`.
pub type Clock = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

/// What to end years with: this node's own clock where there are no others to ask.
pub fn to_end_years(clocks: Option<Arc<Clocks>>) -> Clock {
    Arc::new(move || match &clocks {
        Some(clocks) => clocks.agreed.now_ms(),
        None => Some(clock_ms()),
    })
}

/// What to begin years with.
pub fn to_begin_years(clocks: Arc<Clocks>) -> Clock {
    Arc::new(move || clocks.middle.now_ms())
}

/// The one in the middle of `all`, the later of two.
fn middle(mut all: Vec<u64>) -> Option<u64> {
    all.sort_unstable();
    all.get(all.len() / 2).copied()
}

/// Whether the `peer` agrees with `ms`, which this node's clock said before the peer was asked.
/// `ours` is from when it answered `theirs`: if that is less, `ms` is of a clock that was put back
/// since, and nobody has confirmed it.
fn agrees(
    detector: &mut ClockSkewDetector,
    ms: u64,
    (peer, ours, theirs): (u64, u64, u64),
) -> bool {
    detector.record_observation(peer, ours, theirs);
    detector.agrees(peer) && ours >= ms
}

pub struct ClockWatch {
    pub clocks: Arc<Clocks>,
    /// The other voters of the control plane and their Raft addresses, those that joined later
    /// included.
    pub others: Box<dyn Fn() -> Vec<(u64, String)> + Send + Sync>,
}

impl ClockWatch {
    pub async fn run(self) {
        let mut detector = ClockSkewDetector::with_defaults();
        let mut told = (SkewSeverity::Normal, false);
        loop {
            self.look(&mut detector).await;
            let now = (detector.severity(), detector.own_clock_is_off());
            if now != told {
                tell(&detector);
                told = now;
            }
            let known = self.clocks.middle.now_ms().is_some();
            tokio::time::sleep(if known { EVERY } else { UNTIL_KNOWN }).await;
        }
    }

    async fn look(&self, detector: &mut ClockSkewDetector) {
        let others = (self.others)();
        let peers: Vec<u64> = others.iter().map(|(peer, _)| *peer).collect();
        let asked = others.into_iter().map(|(peer, addr)| async move {
            let (before, sent) = (clock_ms(), Instant::now());
            let call = rpc_call_aux::<_, u64>(&addr, CONTROL_RAFT_GROUP_ID, CLOCK_TAG, None, &());
            let theirs = tokio::time::timeout(ANSWER_WITHIN, call).await.ok()?.ok()?;
            let half = sent.elapsed() / 2;
            let half_ms = u64::try_from(half.as_millis()).ok()?;
            Some((peer, before.saturating_add(half_ms), theirs, sent + half))
        });
        // Before they are asked: if this node's clock leaps meanwhile, they disagree with that.
        let (at, ms) = (Instant::now(), clock_ms());
        let answers: Vec<_> = futures::future::join_all(asked).await;
        let (mut agree, mut all) = (0, vec![ms]);
        for (peer, ours, theirs, when) in answers.into_iter().flatten() {
            agree += usize::from(agrees(detector, ms, (peer, ours, theirs)));
            // What its clock said at `at`.
            let since = u64::try_from((when - at).as_millis()).unwrap_or(0);
            all.push(theirs.saturating_sub(since));
        }
        // The only voter has nobody to ask.
        let alone = peers.is_empty();
        if agree * 2 > peers.len() || alone {
            self.clocks.agreed.tell(at, ms);
        }
        if all.len() > 1 || alone {
            let middle = middle(all).unwrap_or(ms);
            self.clocks.middle.tell(at, middle);
        }
        for (gone, _) in detector.peers_with_skew() {
            if !peers.contains(&gone) {
                let _ = skew_gauge().remove_label_values(&[&gone.to_string()]);
            }
        }
        detector.set_peers(&peers);
        for (peer, skew) in detector.peers_with_skew() {
            let gauge = skew_gauge().with_label_values(&[&peer.to_string()]);
            gauge.set(skew.as_secs_f64());
        }
        unsync_gauge().set(detector.own_clock_is_off().into());
    }
}

fn tell(detector: &ClockSkewDetector) {
    let (most, own) = (detector.max_skew(), detector.own_clock_is_off());
    match detector.severity() {
        SkewSeverity::Normal => tracing::info!("the clocks of the nodes agree again"),
        SkewSeverity::Warning => tracing::warn!(
            ?most,
            this_node_is_off = own,
            "the clocks of the nodes differ: look at their time service (I-T6)"
        ),
        SkewSeverity::Critical => tracing::error!(
            ?most,
            this_node_is_off = own,
            "the clocks of the nodes differ by more than the cluster can take: the slower one \
             refuses the tokens that the faster one gave its clients, and from 20 s on its \
             writes. Look at their time service (I-T6)"
        ),
    }
}

#[cfg(test)]
#[path = "clock_watch_tests.rs"]
mod tests;
