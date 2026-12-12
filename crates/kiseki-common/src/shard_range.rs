//! Replica-local shard key-range membership (`I-L10`, `I-L15`).
//!
//! Lives in `kiseki-common` because both sides of the decision need it and
//! neither may depend on the other: `kiseki-control` owns the namespace
//! shard map and routes with it, while `kiseki-log`'s Raft store holds only
//! its *own* replicated range and must refuse a key that is not its own.
//! `kiseki-log` carries `kiseki-control` as a dev-dependency only -- the log
//! layer sits below the control plane and must stay there.

/// Does `hashed_key` fall inside `[range_start, range_end)` at full 256-bit
/// width, with the key-space tail absorbed inclusively?
///
/// This is the membership half of the decision
/// `kiseki_control::shard_topology::route_to_shard` makes, in the form a
/// replica can evaluate: that function selects a candidate from the map and
/// then applies this same comparison, whereas a shard replica already knows
/// which shard it is and only needs to confirm the key belongs to it.
///
/// # Width: why not the verified kernel
///
/// Deliberately **not**
/// `kiseki_control::shard_topology_kernel::key_in_shard_range_u64`, which is
/// the Anneal-verified predicate for this rule but takes `u64` prefixes.
/// `compute_shard_ranges` subdivides the 256-bit space uniformly, so
/// boundaries carry significant bytes far past the first eight -- for three
/// shards the first boundary is `0x55` repeated in all 32 bytes. A key
/// sharing a boundary's leading 8 bytes but lower in the remaining 24 is
/// inside the lower shard by the routing comparison, yet a `u64`-prefix
/// comparison sees `key_prefix == range_end_prefix` and rejects it. Wiring
/// the verified predicate here would make the shipped path refuse writes the
/// router had just assigned to this very shard. Escalated in
/// `specs/escalations/2026-12-12-il15-range-kernel-domain-mismatch.md`;
/// the fix is a 256-bit predicate appended in Phase 19, after which this
/// body becomes a call to it.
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
/// full range `[0x00..00, 0xFF..FF]`, so this returns `true` for every key:
/// single-shard namespaces are unaffected.
#[must_use]
pub fn key_in_shard_range_bytes32(
    hashed_key: &[u8; 32],
    range_start: &[u8; 32],
    range_end: &[u8; 32],
) -> bool {
    if hashed_key.as_slice() < range_start.as_slice() {
        return false;
    }
    if range_end.iter().all(|b| *b == 0xFF) {
        return true;
    }
    hashed_key.as_slice() < range_end.as_slice()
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
