//! Clock skew detection across cluster peers (I-T6).
//!
//! Tracks how far each peer's clock was from this node's when it was last asked, and says how bad
//! that is: Normal, Warning (soft limit) or Critical (hard limit). A clock that is put right is
//! fine again with the next answer.
//!
//! It refuses nothing. Who takes a write or a client's token does, if its time is too far ahead of
//! the taker's clock ([`crate::time::is_too_far_ahead`], ADR-047 O1): 20 s for a write, 5 s for a
//! token. So no node has to know that its own clock is wrong.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::time_kernel::{classify_skew_code, skew_abs_ms};

/// Severity of observed clock skew.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkewSeverity {
    /// Skew is within acceptable bounds.
    Normal,
    /// Skew exceeds the soft limit: operators should be alerted.
    Warning,
    /// Skew exceeds the hard limit: the slower of the two nodes refuses the
    /// tokens that the faster one gave its clients, and from 20 s on its writes.
    Critical,
}

/// Detects and classifies clock skew across cluster peers.
pub struct ClockSkewDetector {
    /// Skew above this triggers a warning.
    soft_limit: Duration,
    /// Skew above this is critical.
    hard_limit: Duration,
    /// How far each peer was at its last answer, in milliseconds.
    peers: BTreeMap<u64, u64>,
    /// How many there are, those that never answered included.
    asked: usize,
}

fn whole_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

impl ClockSkewDetector {
    /// Create a new detector with the given thresholds.
    #[must_use]
    pub fn new(soft_limit: Duration, hard_limit: Duration) -> Self {
        Self {
            soft_limit,
            hard_limit,
            peers: BTreeMap::new(),
            asked: 0,
        }
    }

    /// Create a detector with default thresholds (500 ms soft, 5 s hard).
    #[must_use]
    pub fn with_defaults() -> Self {
        Self::new(Duration::from_millis(500), Duration::from_secs(5))
    }

    /// `peer`'s clock said `remote_ms` when this node's said `local_ms`.
    pub fn record_observation(&mut self, peer: u64, local_ms: u64, remote_ms: u64) {
        self.peers.insert(peer, skew_abs_ms(local_ms, remote_ms));
    }

    /// These are the peers from now on. One that gives no answer keeps its last
    /// one: silence does not put a clock right.
    pub fn set_peers(&mut self, peers: &[u64]) {
        self.peers.retain(|peer, _| peers.contains(peer));
        self.asked = peers.len();
    }

    /// The largest skew of all peers, zero without any.
    #[must_use]
    pub fn max_skew(&self) -> Duration {
        Duration::from_millis(self.peers.values().copied().max().unwrap_or(0))
    }

    /// How bad [`Self::max_skew`] is.
    #[must_use]
    pub fn severity(&self) -> SkewSeverity {
        self.how_bad(whole_ms(self.max_skew()))
    }

    fn how_bad(&self, skew_ms: u64) -> SkewSeverity {
        match classify_skew_code(
            skew_ms,
            whole_ms(self.soft_limit),
            whole_ms(self.hard_limit),
        ) {
            2 => SkewSeverity::Critical,
            1 => SkewSeverity::Warning,
            _ => SkewSeverity::Normal,
        }
    }

    /// Whether the clock that is wrong is this node's own: more than half of
    /// the peers differ from it, where one that never answered does not. Of two
    /// nodes both say so, since neither can tell.
    #[must_use]
    pub fn own_clock_is_off(&self) -> bool {
        let differs = |ms: &&u64| self.how_bad(**ms) != SkewSeverity::Normal;
        self.peers.values().filter(differs).count() * 2 > self.asked
    }

    /// Whether `peer`'s clock agreed with this node's at its last answer.
    #[must_use]
    pub fn agrees(&self, peer: u64) -> bool {
        let skew = self.peers.get(&peer);
        skew.is_some_and(|ms| self.how_bad(*ms) == SkewSeverity::Normal)
    }

    /// Each peer's skew at its last answer, in order of the peers.
    pub fn peers_with_skew(&self) -> impl Iterator<Item = (u64, Duration)> + '_ {
        let of = |(peer, ms): (&u64, &u64)| (*peer, Duration::from_millis(*ms));
        self.peers.iter().map(of)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(skews: &[u64]) -> ClockSkewDetector {
        let mut detector = ClockSkewDetector::with_defaults();
        let peers: Vec<u64> = (2..).take(skews.len()).collect();
        detector.set_peers(&peers);
        for (peer, skew) in peers.into_iter().zip(skews) {
            detector.record_observation(peer, 10_000, 10_000 + skew);
        }
        detector
    }

    #[test]
    fn the_worst_peer_says_how_bad_it_is() {
        for (skews, want) in [
            (&[][..], SkewSeverity::Normal),
            (&[200], SkewSeverity::Normal),
            (&[500, 0], SkewSeverity::Normal),
            (&[501, 0], SkewSeverity::Warning),
            (&[0, 5000], SkewSeverity::Warning),
            (&[0, 5001, 0], SkewSeverity::Critical),
        ] {
            assert_eq!(with(skews).severity(), want, "{skews:?}");
        }
    }

    #[test]
    fn a_clock_that_is_behind_counts_as_one_that_is_ahead() {
        let mut detector = ClockSkewDetector::with_defaults();
        detector.record_observation(2, 10_000, 4_000);
        assert_eq!(detector.max_skew(), Duration::from_secs(6));
        assert_eq!(detector.severity(), SkewSeverity::Critical);
    }

    #[test]
    fn a_clock_that_was_put_right_is_fine_with_the_next_answer() {
        let mut detector = with(&[6000, 20]);
        detector.record_observation(2, 10_000, 10_010);
        assert_eq!(detector.severity(), SkewSeverity::Normal);
        let peers: Vec<_> = detector.peers_with_skew().collect();
        let ms = Duration::from_millis;
        assert_eq!(peers, vec![(2, ms(10)), (3, ms(20))]);
    }

    #[test]
    fn a_peer_that_left_does_not_count() {
        let mut detector = with(&[6000, 20]);
        detector.set_peers(&[2, 3]);
        assert_eq!(detector.max_skew(), Duration::from_secs(6));
        detector.set_peers(&[3]);
        assert_eq!(detector.max_skew(), Duration::from_millis(20));
    }

    /// With one node down and another off, the healthy one hears of one clock
    /// only, which differs.
    #[test]
    fn one_answer_of_two_is_not_most() {
        let mut detector = with(&[6000]);
        detector.set_peers(&[2, 3]);
        assert!(!detector.own_clock_is_off());
    }

    #[test]
    fn who_differs_from_most_is_the_one_that_is_off() {
        assert!(!with(&[]).own_clock_is_off());
        assert!(!with(&[6000, 0]).own_clock_is_off(), "the other one is");
        assert!(with(&[6000, 6010]).own_clock_is_off());
        assert!(!with(&[600, 600, 0, 0]).own_clock_is_off());
        assert!(with(&[600]).own_clock_is_off(), "of two, nobody can tell");
    }
}
