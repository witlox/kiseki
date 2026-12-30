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

/// An answer that took longer says too little: the clock was read at some time in between.
const ANSWER_WITHIN: Duration = Duration::from_millis(500);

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

pub struct ClockWatch {
    /// The other nodes and their Raft addresses, those that joined later included.
    pub others: Box<dyn Fn() -> Vec<(u64, String)> + Send + Sync>,
}

impl ClockWatch {
    pub async fn run(self) {
        let mut tick = tokio::time::interval(EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut detector = ClockSkewDetector::with_defaults();
        let mut told = (SkewSeverity::Normal, false);
        loop {
            tick.tick().await;
            self.look(&mut detector).await;
            let now = (detector.severity(), detector.own_clock_is_off());
            if now != told {
                tell(&detector);
                told = now;
            }
        }
    }

    async fn look(&self, detector: &mut ClockSkewDetector) {
        let others = (self.others)();
        let peers: Vec<u64> = others.iter().map(|(peer, _)| *peer).collect();
        let asked = others.into_iter().map(|(peer, addr)| async move {
            let (before, sent) = (clock_ms(), Instant::now());
            let call = rpc_call_aux::<_, u64>(&addr, CONTROL_RAFT_GROUP_ID, CLOCK_TAG, None, &());
            let theirs = tokio::time::timeout(ANSWER_WITHIN, call).await.ok()?.ok()?;
            let half = u64::try_from(sent.elapsed().as_millis() / 2).ok()?;
            Some((peer, before.saturating_add(half), theirs))
        });
        let answers: Vec<_> = futures::future::join_all(asked).await;
        for (peer, ours, theirs) in answers.into_iter().flatten() {
            detector.record_observation(peer, ours, theirs);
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
