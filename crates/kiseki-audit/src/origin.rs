//! `origin_seq` and `origin_incarnation` for forwarded audit records
//! (D29a step 2c; S3c review F3).
//!
//! The audit state machine applies one `(origin_node, origin_incarnation,
//! origin_seq)` once (`AuditCommand::AppendEventFrom`). Each start of the
//! server takes a fresh random, non-zero **incarnation** and counts
//! `origin_seq` from 1 under it. The leader keeps one window per
//! `(origin FQDN, incarnation)`, so one boot's numbers are never compared
//! with another's.
//!
//! Nothing is persisted, deliberately (architect default, 2026-12-21). A
//! key only has to survive the retries of the action that issued it, and
//! the forwarder retries within its own deadline, in-process, with no
//! durable queue. Persisting state instead reopened the collision in every
//! way the state could be lost or copied:
//! - a per-directory epoch reissued numbers after a re-image;
//! - a clock-floored epoch, after a far-future, pre-2026 or crash-looping
//!   boot;
//! - a per-directory incarnation, after a lost epoch file, a restored
//!   backup or a cloned image.
//!
//! **If a durable forward queue is ever added, this must be revisited:** a
//! queued record would outlive its incarnation, and its retry after a
//! restart would carry a key the leader has not seen.

use std::sync::atomic::{AtomicU64, Ordering};

/// Hands out `origin_seq` values unique within this boot's incarnation.
pub struct OriginSequence {
    incarnation: u64,
    counter: AtomicU64,
}

impl Default for OriginSequence {
    fn default() -> Self {
        Self::new()
    }
}

impl OriginSequence {
    /// A new boot: a fresh random, non-zero incarnation, counting from 1.
    #[must_use]
    pub fn new() -> Self {
        Self {
            incarnation: fresh_incarnation(),
            counter: AtomicU64::new(1),
        }
    }

    /// This boot's incarnation: random and non-zero. Part of the leader's
    /// idempotency key.
    #[must_use]
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    /// The value `next` would issue, without issuing it.
    #[must_use]
    pub fn peek(&self) -> u64 {
        self.counter.load(Ordering::Relaxed)
    }

    /// The next `origin_seq`, or `None` once the counter is spent.
    pub fn next(&self) -> Option<u64> {
        // Saturates at u64::MAX, which is never issued: a wrapping add
        // would come round to numbers already handed out.
        // (A compare-exchange loop: `fetch_update` is deprecated and its
        // replacement is above the MSRV.)
        let mut n = self.counter.load(Ordering::Relaxed);
        loop {
            let next = n.checked_add(1)?;
            match self
                .counter
                .compare_exchange_weak(n, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return (n != u64::MAX).then_some(n),
                Err(seen) => n = seen,
            }
        }
    }
}

/// 64 random bits from a v4 UUID, never 0 (proto3's unset value, which the
/// leader refuses).
fn fresh_incarnation() -> u64 {
    let (hi, lo) = uuid::Uuid::new_v4().as_u64_pair();
    let n = hi ^ lo;
    if n == 0 {
        1
    } else {
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S3c review F3: every boot is a new incarnation, so a restarted,
    /// re-imaged, restored or cloned node never shares a window with an
    /// earlier boot, whatever its disk holds.
    #[test]
    fn every_boot_is_a_fresh_nonzero_incarnation() {
        let boots: Vec<u64> = (0..64)
            .map(|_| OriginSequence::new().incarnation())
            .collect();
        assert!(boots.iter().all(|&i| i != 0));
        let mut unique = boots.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), boots.len(), "two boots shared an incarnation");
    }

    /// Within a boot, numbers are distinct and start at 1.
    #[test]
    fn a_boot_hands_out_distinct_numbers_from_one() {
        let s = OriginSequence::new();
        let got: Vec<u64> = (0..100).map(|_| s.next().unwrap()).collect();
        assert_eq!(got, (1..=100).collect::<Vec<_>>());
    }

    /// Exhaustion is reported, never wrapped back onto issued numbers.
    #[test]
    fn an_exhausted_boot_hands_out_nothing() {
        let s = OriginSequence {
            incarnation: 1,
            counter: AtomicU64::new(u64::MAX - 1),
        };
        assert_eq!(s.next(), Some(u64::MAX - 1));
        assert_eq!(s.next(), None);
        assert_eq!(s.next(), None, "a wrapped counter stays refused");
    }
}
