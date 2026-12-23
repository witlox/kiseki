//! Lets a read that waits for this node's hydrator shorten the wait.
//!
//! An idle hydrator looks at its shard's log every `KISEKI_HYDRATOR_POLL_MS`
//! (100 ms). A read under I-V2's or I-V3's floor cannot be answered before
//! the hydrator has caught up, so without a signal it pays that interval.
//! Here a waiting read wakes the hydrators and keeps them polling quickly
//! for as long as it waits, and every applied batch wakes the reads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// The hydrators' poll interval while a read waits, and a read's first pause.
const EAGER_POLL: Duration = Duration::from_millis(5);

/// A waiting read's longest pause: it checks again even if it was not woken.
const MAX_PAUSE: Duration = Duration::from_millis(100);

/// One per [`crate::CompositionStore`], shared by its shards' hydrators and
/// the reads that wait for them.
#[derive(Debug, Default)]
pub struct HydrationSignal {
    waiting: AtomicUsize,
    wanted: Notify,
    applied: Notify,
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

    /// Something a read may wait for has changed.
    pub(crate) fn notify_applied(&self) {
        self.applied.notify_waiters();
    }

    /// A hydrator's pause after a poll that found nothing: `interval`, cut
    /// short while a read waits.
    pub(crate) async fn idle(&self, interval: Duration) {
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
