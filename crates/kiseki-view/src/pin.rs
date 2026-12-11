//! MVCC read pins (I-V4).
//!
//! A read pin holds a snapshot at a specific sequence position.
//! Pins have a bounded TTL to prevent long-running reads from
//! blocking compaction/GC.

use kiseki_common::ids::SequenceNumber;

/// An MVCC read pin — holds a consistent snapshot.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReadPin {
    /// Pin identifier.
    pub pin_id: u64,
    /// Snapshot position (sequence number).
    pub position: SequenceNumber,
    /// TTL in milliseconds. After this, the pin expires and the
    /// snapshot guarantee is revoked.
    pub ttl_ms: u64,
    /// When the pin was acquired (wall-clock ms since epoch).
    pub acquired_at_ms: u64,
}

impl ReadPin {
    /// Check if the pin has expired given the current wall-clock time (`I-V4`).
    #[must_use]
    pub const fn is_expired(&self, now_ms: u64) -> bool {
        crate::view_pin_kernel::is_pin_expired(self.acquired_at_ms, self.ttl_ms, now_ms)
    }

    /// Check whether this pin actively protects `candidate_seq` from compaction/GC (`I-V4`, `I-L4`).
    #[must_use]
    pub const fn protects_sequence(&self, candidate_seq: u64, now_ms: u64) -> bool {
        crate::view_pin_kernel::pin_protects_sequence(
            self.position.0,
            self.is_expired(now_ms),
            candidate_seq,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_expiry() {
        let pin = ReadPin {
            pin_id: 1,
            position: SequenceNumber(100),
            ttl_ms: 5000,
            acquired_at_ms: 1000,
        };

        assert!(!pin.is_expired(3000)); // 2s < 5s TTL
        assert!(!pin.is_expired(6000)); // 5s == 5s TTL (not strictly expired)
        assert!(pin.is_expired(6001)); // 5.001s > 5s TTL
    }
}
