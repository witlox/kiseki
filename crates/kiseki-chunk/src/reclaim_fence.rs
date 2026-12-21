//! The node-local reclaim fence for retention holds (ADR-051 rev 2,
//! decision 4, "Alternative C"; D28e).
//!
//! While any retention hold exists anywhere in the cluster, no node
//! physically reclaims chunk data. Every reclaim path ends in the node's
//! local store ([`crate::SyncBridge`]) through `delete_fragment` or `gc`,
//! so the fence is consulted there and nothing can go around it.
//!
//! Two inputs, both written by the server, never by a client:
//!
//! - **`held`**: the number of holds in the replicated control-plane
//!   state. The control state machine sets it on every apply and every
//!   snapshot install, so it is always a reading of that state, not a
//!   separate count kept in step with it.
//! - **`caught_up`**: whether this node has applied everything the
//!   current leader committed. Until then the local hold set may be
//!   missing a hold (after a restart it starts empty and fills as the log
//!   replays), so the fence is **closed** until the server says it is
//!   caught up, and closes again whenever it stops being so.
//!
//! Reclaim is allowed only when caught up **and** no hold is present.
//! Over-enforcing is permitted: under the theorem (I) is safety and
//! reclamation is progress (P).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Shared between the control-plane state machine (writes) and the local
/// chunk store (reads).
#[derive(Debug, Default)]
pub struct ReclaimFence {
    held: AtomicUsize,
    caught_up: AtomicBool,
}

impl ReclaimFence {
    /// A closed fence: reclaim refused until [`Self::set_caught_up`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A fence for a node with no control-plane Raft (single node): it
    /// can hold no replicated hold, and `SetRetentionHold` refuses there,
    /// so reclaim is allowed.
    #[must_use]
    pub fn open_without_holds() -> Self {
        Self {
            held: AtomicUsize::new(0),
            caught_up: AtomicBool::new(true),
        }
    }

    /// Record how many holds the replicated state holds now.
    pub fn set_held(&self, holds: usize) {
        self.held.store(holds, Ordering::SeqCst);
    }

    /// Record whether this node has applied everything the current leader
    /// committed.
    pub fn set_caught_up(&self, caught_up: bool) {
        self.caught_up.store(caught_up, Ordering::SeqCst);
    }

    /// Whether chunk data may be physically reclaimed on this node now.
    #[must_use]
    pub fn reclaim_allowed(&self) -> bool {
        let holds = u64::try_from(self.held.load(Ordering::SeqCst)).unwrap_or(u64::MAX);
        crate::reclaim_fence_kernel::reclaim_permitted(
            holds,
            !self.caught_up.load(Ordering::SeqCst),
        )
    }

    /// Holds the replicated state held at the last apply.
    #[must_use]
    pub fn held(&self) -> usize {
        self.held.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_until_caught_up_and_closed_while_any_hold_exists() {
        let f = ReclaimFence::new();
        assert!(!f.reclaim_allowed(), "a new fence must be closed");
        f.set_caught_up(true);
        assert!(f.reclaim_allowed());
        f.set_held(1);
        assert!(!f.reclaim_allowed(), "a hold must close the fence");
        f.set_held(0);
        assert!(f.reclaim_allowed());
        f.set_caught_up(false);
        assert!(!f.reclaim_allowed(), "lagging must close the fence");
        assert!(ReclaimFence::open_without_holds().reclaim_allowed());
    }
}
