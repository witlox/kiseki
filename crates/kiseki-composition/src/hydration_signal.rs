//! Lets a read that waits for this node's hydrator shorten the wait.
//!
//! An idle hydrator looks at its shard's log every `KISEKI_HYDRATOR_POLL_MS`
//! (100 ms). A read under I-V2's or I-V3's floor cannot be answered before
//! the hydrator has caught up, so without a signal it pays that interval.
//! Here a waiting read wakes the hydrators and keeps them polling quickly
//! for as long as it waits, and every applied batch wakes the reads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// The hydrators' poll interval while a read waits, and a read's first pause.
const EAGER_POLL: Duration = Duration::from_millis(5);

/// A waiting read's longest pause: it checks again even if it was not woken.
const MAX_PAUSE: Duration = Duration::from_millis(100);

/// How many outcomes a node remembers. Who sent a change asks when it was
/// applied, and again if a client repeats it; then it may be forgotten.
const OUTCOMES: usize = 8192;

/// One per [`crate::CompositionStore`], shared by its shards' hydrators and
/// the reads that wait for them.
#[derive(Debug, Default)]
pub struct HydrationSignal {
    waiting: AtomicUsize,
    wanted: Notify,
    applied: Notify,
    outcomes: parking_lot::Mutex<VecDeque<(uuid::Uuid, bool)>>,
}

/// Counts one waiting read, also when its future is dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl HydrationSignal {
    /// Wait until `done`, or `deadline`. Returns whether `done` held.
    pub async fn wait_until(&self, deadline: Instant, done: impl Fn() -> bool) -> bool {
        if done() {
            return true;
        }
        // Only the first waiting read wakes the hydrators: from then on they
        // poll every `EAGER_POLL`, however many reads wait.
        if self.waiting.fetch_add(1, Ordering::SeqCst) == 0 {
            self.wanted.notify_waiters();
        }
        let _waiting = Waiting(&self.waiting);
        let mut pause = EAGER_POLL;
        loop {
            // Listen before looking, so a batch applied in between is seen.
            let applied = self.applied.notified();
            tokio::pin!(applied);
            applied.as_mut().enable();
            if done() {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            tokio::select! {
                () = applied => {}
                () = tokio::time::sleep(pause.min(left)) => {}
            }
            pause = (pause * 2).min(MAX_PAUSE);
        }
    }

    /// The log judges a change that has a condition, and its hydrator says here
    /// whether each was made. Before the batch is applied: who waited for
    /// that finds it.
    pub(crate) fn note_outcomes(&self, judged: impl IntoIterator<Item = (uuid::Uuid, bool)>) {
        let mut outcomes = self.outcomes.lock();
        for judged in judged {
            if outcomes.len() == OUTCOMES {
                outcomes.pop_front();
            }
            outcomes.push_back(judged);
        }
    }

    /// Whether a change was made: a Create, by its object's id, or a
    /// [`crate::node::NamedChange`]. One that is in the log twice was made if
    /// either was. `None`: this node did not judge it, or no longer knows.
    #[must_use]
    pub fn outcome(&self, change: uuid::Uuid) -> Option<bool> {
        let outcomes = self.outcomes.lock();
        let found = outcomes.iter().filter(|o| o.0 == change).map(|o| o.1);
        found.reduce(|a, b| a || b)
    }

    /// What a node does that has judged this many other changes since.
    #[doc(hidden)]
    pub fn forget_outcomes(&self) {
        self.outcomes.lock().clear();
    }

    /// Something a read may wait for has changed.
    pub fn notify_applied(&self) {
        self.applied.notify_waiters();
    }

    /// A hydrator's pause after a poll that found nothing: `interval`, cut
    /// short while a read waits.
    pub async fn idle(&self, interval: Duration) {
        let wanted = self.wanted.notified();
        tokio::pin!(wanted);
        wanted.as_mut().enable();
        if self.waiting.load(Ordering::SeqCst) > 0 {
            tokio::time::sleep(EAGER_POLL.min(interval)).await;
            return;
        }
        tokio::select! {
            () = wanted => {}
            () = tokio::time::sleep(interval) => {}
        }
    }
}
