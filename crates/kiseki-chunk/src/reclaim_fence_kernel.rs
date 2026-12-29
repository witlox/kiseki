//! The reclaim fence's decision (`I-C2b`; ADR-051 rev 2, Alternative C):
//! chunk data may be physically reclaimed on a node only while the
//! replicated control-plane state holds no retention hold and the node is
//! not behind its leader.
//!
//! Pure and dependency-free so it is verified in place under Anneal
//! (`verification/inplace_reclaim_fence_kernel`), and called by
//! [`crate::ReclaimFence::reclaim_allowed`], which every reclaim path on a
//! node reaches. The second function is what the sweep of a chunk store asks
//! for each chunk before that.

/// Whether a node may reclaim chunk data, given the number of retention
/// holds in the replicated state it has applied and whether it is behind
/// the leader (`I-C2b`).
#[must_use]
pub const fn reclaim_permitted(holds: u64, behind: bool) -> bool {
    holds == 0 && !behind
}

/// Whether a chunk store's sweep may take a chunk out: nothing refers to it any more, and no
/// hold of its own is on it (`I-C2`, `I-C2b`).
#[must_use]
pub const fn can_gc_chunk_with_hold(refcount: u64, is_held: bool) -> bool {
    refcount == 0 && !is_held
}

#[cfg(test)]
mod tests {
    use super::{can_gc_chunk_with_hold, reclaim_permitted};

    #[test]
    fn a_chunk_that_is_used_or_held_stays() {
        assert!(can_gc_chunk_with_hold(0, false));
        assert!(!can_gc_chunk_with_hold(1, false));
        assert!(!can_gc_chunk_with_hold(0, true));
        assert!(!can_gc_chunk_with_hold(u64::MAX, true));
    }

    #[test]
    fn any_hold_or_lag_refuses_reclaim() {
        assert!(reclaim_permitted(0, false));
        assert!(!reclaim_permitted(1, false));
        assert!(!reclaim_permitted(u64::MAX, false));
        assert!(!reclaim_permitted(0, true));
        assert!(!reclaim_permitted(3, true));
    }
}
