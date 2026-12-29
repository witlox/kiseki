//! Whether this node is being drained (`I-NG14`), for the leases that it would give and for
//! what it tells clients of itself.

use std::sync::atomic::{AtomicU64, Ordering};

use parking_lot::Mutex;

/// How long a node goes on giving leases once its drain began.
const WINDOW_MS: u64 = 60_000;

/// See the module.
#[derive(Debug, Default)]
pub struct LeaseDrain {
    /// The end of the window, by this node's clock.
    until_ms: Mutex<Option<u64>>,
    /// How often a drain began or was cancelled.
    changes: AtomicU64,
}

impl LeaseDrain {
    /// The node is being drained.
    ///
    /// Idempotent: a drain already begun keeps its deadline. The same
    /// drain can reach a node more than once (a repeated
    /// `SetNodeDraining`, a snapshot install, the sync at attach), and
    /// resetting the deadline each time would postpone it.
    pub fn begin(&self, now_ms: u64) {
        let mut until = self.until_ms.lock();
        if until.is_none() {
            *until = Some(now_ms.saturating_add(WINDOW_MS));
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The drain was cancelled. New leases are given as on any node.
    pub fn end(&self) {
        let mut until = self.until_ms.lock();
        if until.take().is_some() {
            self.changes.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// How often that changed, and what is left of the window if this node drains.
    #[must_use]
    pub fn now(&self, now_ms: u64) -> (u64, Option<u64>) {
        let until = self.until_ms.lock();
        let changes = self.changes.load(Ordering::SeqCst);
        (changes, until.map(|until| until.saturating_sub(now_ms)))
    }

    /// What is left of the window now if this node drains.
    #[must_use]
    pub fn left(&self) -> Option<u64> {
        self.now(super::server::now_ms()).1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A drain that reaches the node twice keeps its first deadline; a
    /// reset would postpone the window. A cancel clears it.
    #[test]
    fn a_repeated_drain_keeps_its_first_deadline() {
        let drain = LeaseDrain::default();
        assert_eq!(drain.now(0), (0, None));
        drain.begin(1_000);
        drain.begin(9_000);
        assert_eq!(drain.now(9_000), (1, Some(WINDOW_MS - 8_000)));
        assert_eq!(drain.now(1_000 + 2 * WINDOW_MS), (1, Some(0)));
        drain.end();
        drain.end();
        assert_eq!(drain.now(9_000), (2, None));
    }
}
