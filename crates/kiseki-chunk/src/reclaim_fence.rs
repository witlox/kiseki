//! The node-local reclaim fence for retention holds (ADR-051 rev 2,
//! decision 4, "Alternative C"; D28e).
//!
//! While any retention hold exists anywhere in the cluster, no node
//! reclaims chunk data. (A chunk is reclaimed when its record is removed. Its
//! space can be free a moment later, when that removal is synced.) Every reclaim path ends in the node's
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
//! - **`appended` / `applied`**: the highest control-log index this node
//!   has been sent for appending (noted by the transport **before** the
//!   entries reach the Raft, so before this node can acknowledge them) and
//!   the highest it has applied. The leader acks a hold once every voter
//!   has appended it; a voter that has appended but not applied it may not
//!   yet count it in `held`, so the fence stays closed while
//!   `applied < appended` (review of the I-C2b build, H1).
//!
//! Reclaim is allowed only when caught up, everything appended has been
//! applied, **and** no hold is present.
//! Over-enforcing is permitted: under the theorem (I) is safety and
//! reclamation is progress (P).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Shared between the control-plane state machine (writes) and the local
/// chunk store (reads).
#[derive(Debug, Default)]
pub struct ReclaimFence {
    held: AtomicUsize,
    caught_up: AtomicBool,
    appended: AtomicU64,
    applied: AtomicU64,
    /// Read side: one reclaim, from its check through its free. Write
    /// side: anything that closes the fence. A follower therefore cannot
    /// ack an entry, nor an apply count a hold, while a free that passed
    /// the check is still running (review of the I-C2b build, H1).
    ///
    /// Lock order: a reclaim takes the chunk store's lock first and this
    /// gate second; a writer takes only this gate. Nothing may hold the
    /// gate while waiting for anything else (re-review, C1).
    gate: parking_lot::RwLock<()>,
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
            appended: AtomicU64::new(0),
            applied: AtomicU64::new(0),
            gate: parking_lot::RwLock::new(()),
        }
    }

    /// Record how many holds the replicated state holds now.
    pub fn set_held(&self, holds: usize) {
        let _closing = self.gate.write();
        self.held.store(holds, Ordering::SeqCst);
    }

    /// Record whether this node has applied everything the current leader
    /// committed.
    pub fn set_caught_up(&self, caught_up: bool) {
        let _closing = (!caught_up).then(|| self.gate.write());
        self.caught_up.store(caught_up, Ordering::SeqCst);
    }

    /// Record that control-log entries up to `index` are about to be
    /// appended here. Called before the Raft sees them, so before this node
    /// can acknowledge them.
    pub fn note_appended(&self, index: u64) {
        let _closing = self.gate.write();
        self.appended.fetch_max(index, Ordering::SeqCst);
    }

    /// Record that this node has applied the control log up to `index`
    /// (set after `held` reflects that apply).
    pub fn set_applied(&self, index: u64) {
        self.applied.fetch_max(index, Ordering::SeqCst);
    }

    /// Run `free` only if reclaim is allowed, holding the fence open until
    /// it returns. Returns whether it ran.
    pub fn reclaim(&self, free: &mut dyn FnMut()) -> bool {
        let _open = self.gate.read();
        if self.reclaim_allowed() {
            free();
            true
        } else {
            false
        }
    }

    /// Whether chunk data may be physically reclaimed on this node now.
    #[must_use]
    pub fn reclaim_allowed(&self) -> bool {
        let holds = u64::try_from(self.held.load(Ordering::SeqCst)).unwrap_or(u64::MAX);
        let unapplied = self.applied.load(Ordering::SeqCst) < self.appended.load(Ordering::SeqCst);
        crate::reclaim_fence_kernel::reclaim_permitted(
            holds,
            !self.caught_up.load(Ordering::SeqCst) || unapplied,
        )
    }

    /// The highest control-log index noted as appended here.
    #[must_use]
    pub fn appended(&self) -> u64 {
        self.appended.load(Ordering::SeqCst)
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

    /// Review of the I-C2b build (H1): the leader acks a hold once every
    /// voter has *appended* it. A follower that has appended the entry but
    /// not applied it must already refuse reclaim, whatever its metrics
    /// say about being caught up.
    #[test]
    fn an_appended_entry_not_yet_applied_closes_the_fence() {
        let f = ReclaimFence::new();
        f.set_caught_up(true);
        f.set_applied(7);
        assert!(f.reclaim_allowed());
        f.note_appended(8);
        assert!(
            !f.reclaim_allowed(),
            "entry 8 may be a hold this node has not applied"
        );
        f.set_applied(8);
        assert!(f.reclaim_allowed());
        f.note_appended(5);
        assert!(
            f.reclaim_allowed(),
            "a retransmitted older append is not new"
        );
    }
}
