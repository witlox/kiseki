//! Replica-local shard key-range membership (`I-L10`, `I-L15`).
//!
//! Lives in `kiseki-common` because both sides of the decision need it and
//! neither may depend on the other: `kiseki-control` owns the namespace
//! shard map and routes with it, while `kiseki-log`'s Raft store holds only
//! its *own* replicated range and must refuse a key that is not its own.
//! `kiseki-log` carries `kiseki-control` as a dev-dependency only -- the log
//! layer sits below the control plane and must stay there.

use crate::shard_range_kernel::{key_before, key_in_range};

/// Does `hashed_key` fall inside `[range_start, range_end)` at full 256-bit
/// width, with the key-space tail absorbed inclusively?
///
/// This is the membership half of the decision
/// `kiseki_control::shard_topology::route_to_shard` makes, in the form a
/// replica can evaluate: that function selects a candidate from the map and
/// then applies this same comparison, whereas a shard replica already knows
/// which shard it is and only needs to confirm the key belongs to it.
///
/// # The verified kernel
///
/// The decision is [`crate::shard_range_kernel`]'s, proven over all 256 bits.
/// This function only cuts the keys into words. The older
/// `kiseki_control::shard_topology_kernel::key_in_shard_range_u64` compares
/// eight bytes and is not the rule: `compute_shard_ranges` makes boundaries
/// with significant bytes far past the eighth
/// (`specs/escalations/2026-12-12-il15-range-kernel-domain-mismatch.md`).
///
/// # Last shard
///
/// `route_to_shard` decides "last" positionally (`idx == shards.len()`),
/// which it can because it holds the map. A replica cannot, so it uses the
/// value form: the final range's `range_end` is `[0xFF; 32]`, which
/// `compute_shard_ranges` guarantees and its own tests assert. The two
/// agree by construction.
///
/// A shard that has never received an `UpdateShardRange` carries the default
/// full range `[0x00..00, 0xFF..FF]`, so this returns `true` for every key.
/// That is right for the only shard of a namespace. For one of several it
/// means that the shard's own check refuses nothing: its range in the map is
/// smaller (ADR-033 §3a, step 1).
#[must_use]
pub fn key_in_shard_range_bytes32(
    hashed_key: &[u8; 32],
    range_start: &[u8; 32],
    range_end: &[u8; 32],
) -> bool {
    let [k0, k1, k2, k3] = words(hashed_key);
    let [s0, s1, s2, s3] = words(range_start);
    let [e0, e1, e2, e3] = words(range_end);
    key_in_range(
        key_before(k0, k1, k2, k3, s0, s1, s2, s3),
        key_before(k0, k1, k2, k3, e0, e1, e2, e3),
        *range_end == [0xFF; 32],
    )
}

/// A key as four big-endian words, which compare as its bytes do.
fn words(key: &[u8; 32]) -> [u64; 4] {
    let mut words = [0; 4];
    for (word, bytes) in words.iter_mut().zip(key.chunks_exact(8)) {
        *word = bytes.iter().fold(0, |w, b| (w << 8) | u64::from(*b));
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_END: [u8; 32] = [0xFF; 32];
    const ZERO: [u8; 32] = [0x00; 32];

    fn key(first: u8, rest: u8) -> [u8; 32] {
        let mut k = [rest; 32];
        k[0] = first;
        k
    }

    /// The words must compare as the bytes do, wherever the first
    /// difference is.
    #[test]
    fn every_byte_of_a_key_counts() {
        let start = [0x55; 32];
        for at in 0..32 {
            let (mut below, mut above) = (start, start);
            below[at] = 0x54;
            above[at] = 0x56;
            // What follows the first difference must not matter.
            below[at + 1..].fill(0xFF);
            above[at + 1..].fill(0x00);
            assert!(
                !key_in_shard_range_bytes32(&below, &start, &FULL_END),
                "{at}"
            );
            assert!(
                key_in_shard_range_bytes32(&above, &start, &FULL_END),
                "{at}"
            );
            assert!(key_in_shard_range_bytes32(&below, &ZERO, &start), "{at}");
            assert!(!key_in_shard_range_bytes32(&above, &ZERO, &start), "{at}");
        }
    }

    #[test]
    fn scenario_shard_range_default_full_range_accepts_every_key() {
        // A shard that never received UpdateShardRange must behave exactly
        // as it did before this check existed.
        assert!(key_in_shard_range_bytes32(&ZERO, &ZERO, &FULL_END));
        assert!(key_in_shard_range_bytes32(&FULL_END, &ZERO, &FULL_END));
        assert!(key_in_shard_range_bytes32(
            &key(0x7F, 0x42),
            &ZERO,
            &FULL_END
        ));
    }

    #[test]
    fn scenario_shard_range_rejects_below_start() {
        let start = key(0x40, 0x00);
        let end = key(0x80, 0x00);
        assert!(!key_in_shard_range_bytes32(&key(0x3F, 0xFF), &start, &end));
        assert!(
            key_in_shard_range_bytes32(&start, &start, &end),
            "start is inclusive"
        );
    }

    #[test]
    fn scenario_shard_range_upper_bound_is_exclusive() {
        let start = key(0x40, 0x00);
        let end = key(0x80, 0x00);
        assert!(!key_in_shard_range_bytes32(&end, &start, &end));
        let mut just_under = end;
        just_under[31] = 0x00;
        just_under[0] = 0x7F;
        assert!(key_in_shard_range_bytes32(&just_under, &start, &end));
    }

    #[test]
    fn scenario_shard_range_last_shard_absorbs_the_tail_inclusively() {
        let start = key(0x80, 0x00);
        assert!(
            key_in_shard_range_bytes32(&FULL_END, &start, &FULL_END),
            "the all-ones key must land somewhere; the final shard takes it"
        );
    }

    /// The case that rules out the `u64`-prefix kernel. Documented here so
    /// that if someone later swaps this body for the verified predicate,
    /// this test fails and explains why.
    #[test]
    fn scenario_shard_range_distinguishes_keys_sharing_a_boundary_prefix() {
        // Reproduces `compute_shard_ranges(3, _)`'s first boundary: 0x55 in
        // every one of the 32 bytes.
        let boundary = [0x55u8; 32];
        let start = ZERO;
        // Same leading 8 bytes as the boundary, lower in byte 8. Below the
        // boundary at 256-bit width, so it belongs to this (lower) shard.
        let mut inside = boundary;
        inside[8] = 0x00;
        assert!(
            key_in_shard_range_bytes32(&inside, &start, &boundary),
            "a key below the boundary at full width belongs to the lower shard; \
             a u64-prefix comparison would wrongly reject it"
        );
        // And one above the boundary in byte 8 is genuinely outside.
        let mut outside = boundary;
        outside[8] = 0xAA;
        assert!(!key_in_shard_range_bytes32(&outside, &start, &boundary));
    }
}
