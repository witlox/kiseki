//! The reclaim fence's decision (`I-C2b`; ADR-051 rev 2, Alternative C):
//! chunk data may be physically reclaimed on a node only while the
//! replicated control-plane state holds no retention hold and the node is
//! not behind its leader.
//!
//! Pure and dependency-free so it is verified in place under Anneal
//! (`verification/inplace_reclaim_fence_kernel`), and called by
//! [`crate::ReclaimFence::reclaim_allowed`], which every reclaim path on a
//! node reaches.

/// Whether a node may reclaim chunk data, given the number of retention
/// holds in the replicated state it has applied and whether it is behind
/// the leader (`I-C2b`).
#[must_use]
pub const fn reclaim_permitted(holds: u64, behind: bool) -> bool {
    holds == 0 && !behind
}

#[cfg(test)]
mod tests {
    use super::reclaim_permitted;

    #[test]
    fn any_hold_or_lag_refuses_reclaim() {
        assert!(reclaim_permitted(0, false));
        assert!(!reclaim_permitted(1, false));
        assert!(!reclaim_permitted(u64::MAX, false));
        assert!(!reclaim_permitted(0, true));
        assert!(!reclaim_permitted(3, true));
    }
}
