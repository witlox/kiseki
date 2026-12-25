//! Whether a key is in a shard's range, over all 256 bits (`I-L17`, `I-L15`;
//! ADR-033 §3a).
//!
//! Three decisions use it, and after a split they must agree: which shard a
//! request goes to, which keys a shard's log takes, and which rows a node
//! gives to the new shard at the cut. A key that they saw on different sides
//! would lose its state.
//!
//! Pure and dependency-free, so that it is verified in place under Anneal
//! (`verification/inplace_shard_range_kernel`). Keys come as four big-endian
//! `u64` words. [`crate::shard_range::key_in_shard_range_bytes32`] makes them
//! and is the only caller.

/// Whether the key `a` comes before the key `b`.
#[allow(clippy::too_many_arguments)] // MIR profile: scalars only
#[must_use]
pub const fn key_before(
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    b0: u64,
    b1: u64,
    b2: u64,
    b3: u64,
) -> bool {
    if a0 != b0 {
        a0 < b0
    } else if a1 != b1 {
        a1 < b1
    } else if a2 != b2 {
        a2 < b2
    } else {
        a3 < b3
    }
}

/// Whether a key is in a range, given whether it comes before the range's
/// start and before its end. The end is exclusive, except for the range
/// `to_the_end` of the key space, which has no end.
#[must_use]
pub const fn key_in_range(before_start: bool, before_end: bool, to_the_end: bool) -> bool {
    !before_start && (to_the_end || before_end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_word_that_differs_decides() {
        assert!(key_before(1, 9, 9, 9, 2, 0, 0, 0));
        assert!(!key_before(2, 0, 0, 0, 1, 9, 9, 9));
        assert!(key_before(1, 1, 9, 9, 1, 2, 0, 0));
        assert!(!key_before(1, 1, 3, 0, 1, 1, 2, 9));
        assert!(key_before(1, 1, 1, 1, 1, 1, 1, 2));
        assert!(!key_before(1, 1, 1, 1, 1, 1, 1, 1));
    }

    #[test]
    fn only_the_last_range_has_no_end() {
        assert!(key_in_range(false, true, false));
        assert!(!key_in_range(false, false, false));
        assert!(key_in_range(false, false, true));
        assert!(!key_in_range(true, true, true));
    }
}
