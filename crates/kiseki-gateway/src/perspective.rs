//! The clock that gives writes their perspective sequence (ADR-047 §1, R3-0).

use kiseki_common::ids::NodeId;
use kiseki_common::time::HybridLogicalClock;
use kiseki_log::intent::PerspectiveSeq;

/// The low bits of a sequence's `logical` part are the node's start. The bits
/// above them count within a millisecond.
const START_BITS: u32 = 12;

/// Mints every sequence at most once, also across restarts.
///
/// The clock is in memory only. After a restart it can come by the same
/// millisecond again: the wall clock was set back, or the clock had been ahead
/// of it. The shard's log recognises a write by its sequence (`I-L16`), so a
/// second write under one would be acknowledged and dropped. So a sequence
/// also carries the number of the start it was minted in.
#[derive(Debug)]
pub(crate) struct PerspectiveClock {
    /// `logical` is the count without the start.
    hlc: HybridLogicalClock,
    start: u32,
}

impl PerspectiveClock {
    /// `starts` is how often the node has started, this time included.
    pub(crate) fn new(node: NodeId, starts: u32) -> Self {
        Self {
            hlc: HybridLogicalClock::zero(node),
            start: starts % (1 << START_BITS),
        }
    }

    /// The next sequence, higher than all before it.
    pub(crate) fn mint(&mut self, now_ms: u64) -> PerspectiveSeq {
        let next = self.hlc.tick(now_ms).unwrap_or(self.hlc);
        self.hlc = if next.logical <= u32::MAX >> START_BITS {
            next
        } else {
            self.at(next.physical_ms + 1, 0)
        };
        PerspectiveSeq(HybridLogicalClock {
            logical: (self.hlc.logical << START_BITS) | self.start,
            ..self.hlc
        })
    }

    /// Every sequence minted from now on is higher than `seq`: its count is
    /// higher, or its millisecond. The count and not the millisecond moves,
    /// or a busy node, which is shown its own sequences all the time, would
    /// run ahead of the wall clock.
    pub(crate) fn observe(&mut self, seq: PerspectiveSeq) {
        let seen = self.at(seq.0.physical_ms, seq.0.logical >> START_BITS);
        self.hlc = self.hlc.max(seen);
    }

    fn at(&self, physical_ms: u64, logical: u32) -> HybridLogicalClock {
        HybridLogicalClock {
            physical_ms,
            logical,
            node_id: self.hlc.node_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: NodeId = NodeId(7);

    /// A node that starts again and comes by the same time again.
    #[test]
    fn a_restarted_node_mints_no_sequence_again() {
        let mint = |starts| {
            let mut clock = PerspectiveClock::new(NODE, starts);
            let times = [1000, 1000, 1001, 900];
            times.map(|now| clock.mint(now))
        };
        let (before, after) = (mint(1), mint(2));
        assert!(before.is_sorted_by(|a, b| a < b), "{before:?}");
        assert!(after.is_sorted_by(|a, b| a < b), "{after:?}");
        assert!(before.iter().all(|s| !after.contains(s)));
    }

    #[test]
    fn a_sequence_is_higher_than_all_that_were_observed() {
        let mut old = PerspectiveClock::new(NODE, 1);
        let mut later = PerspectiveClock::new(NodeId(8), 4095);
        for now in [1000, 1000, 1000, 990] {
            for _ in 0..3 {
                later.mint(now);
            }
            let seen = later.mint(now);
            old.observe(seen);
            assert!(old.mint(now) > seen);
        }
    }

    /// Clients that present what they were given do not push the clocks ahead.
    #[test]
    fn observed_sequences_do_not_move_the_time() {
        let mut clocks = [1, 2].map(|n| PerspectiveClock::new(NodeId(n), 5));
        let mut last = clocks[0].mint(1000);
        for n in 0..10_000 {
            let clock = &mut clocks[n % 2];
            clock.observe(last);
            last = clock.mint(1000);
        }
        assert_eq!(last.0.physical_ms, 1000);
    }

    /// More sequences in one millisecond than its count holds.
    #[test]
    fn a_full_millisecond_runs_into_the_next() {
        let mut clock = PerspectiveClock::new(NODE, 3);
        let mut last = clock.mint(1000);
        clock.hlc.logical = (u32::MAX >> START_BITS) - 2;
        for _ in 0..5 {
            let next = clock.mint(1000);
            assert!(next > last, "{next:?} after {last:?}");
            assert_eq!(next.0.logical % (1 << START_BITS), 3);
            last = next;
        }
        assert_eq!(last.0.physical_ms, 1001);
    }
}
