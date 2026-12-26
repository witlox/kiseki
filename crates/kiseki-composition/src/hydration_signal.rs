//! Lets a read that waits for this node's hydrator shorten the wait.
//!
//! An idle hydrator looks at its shard's log every `KISEKI_HYDRATOR_POLL_MS`
//! (100 ms). A read under I-V2's or I-V3's floor cannot be answered before
//! the hydrator has caught up, so without a signal it pays that interval.
//! Here a waiting read wakes the hydrators and keeps them polling quickly
//! for as long as it waits, and every applied batch wakes the reads.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::ids::{ChunkId, SequenceNumber, ShardId};
use tokio::sync::Notify;

/// The hydrators' poll interval while a read waits, and a read's first pause.
const EAGER_POLL: Duration = Duration::from_millis(5);

/// A waiting read's longest pause: it checks again even if it was not woken.
const MAX_PAUSE: Duration = Duration::from_millis(100);

/// How often one looks that does not hurry the hydrators, beside being told.
const QUIET_PAUSE: Duration = Duration::from_secs(1);

/// How many outcomes a node remembers. Who sent a change asks when it was
/// applied, and again if a client repeats it; then it may be forgotten. More
/// than one batch can have ([`crate::hydrator::MAX_HYDRATOR_BATCH`]).
const OUTCOMES: usize = 32_768;

/// How many chunks of removed objects a node remembers, of all objects
/// together. One object is remembered whatever it has.
const REMOVED_CHUNKS: usize = 1 << 18;

/// What an outcome is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Judged {
    /// A Create with a condition, by its object's id, or a
    /// [`crate::node::NamedChange`]. It can be in the log twice.
    Change(uuid::Uuid),
    /// A Delete of an object, by its place in the log.
    Entry(ShardId, SequenceNumber),
}

/// What an entry did. Of two for one change, the greater counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Outcome {
    /// Nothing, because the row is another shard's (ADR-033 §3a). This says
    /// nothing about the object: the change has to go to that shard.
    Elsewhere,
    /// Nothing: it was made from a version of the file, or of its rights list,
    /// that was replaced meanwhile. The file is there.
    Outdated,
    /// Nothing: the condition did not hold, or the object was gone.
    Refused,
    /// The change.
    Made,
}

/// The references that went with a row, to be given up by whoever sent the
/// entry that removed it (I-C2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    /// The object's chunks.
    pub chunks: Vec<ChunkId>,
    /// The shard that counts them.
    pub counted_in: ShardId,
}

/// What entries removed. Most of it is never taken: every node notes it, and
/// one sent the entry.
#[derive(Debug, Default)]
struct RemovedLately {
    by: HashMap<Judged, Removed>,
    /// The oldest first. What was taken is still here.
    order: VecDeque<Judged>,
    chunks: usize,
}

impl RemovedLately {
    fn note(&mut self, by: Judged, removed: Removed) {
        self.take(by);
        self.chunks += removed.chunks.len();
        self.by.insert(by, removed);
        self.order.push_back(by);
        while self.order.len() > OUTCOMES || (self.chunks > REMOVED_CHUNKS && self.by.len() > 1) {
            let Some(oldest) = self.order.pop_front() else {
                return;
            };
            self.take(oldest);
        }
    }

    fn take(&mut self, by: Judged) -> Option<Removed> {
        let removed = self.by.remove(&by)?;
        self.chunks -= removed.chunks.len();
        Some(removed)
    }
}

/// One per [`crate::CompositionStore`], shared by its shards' hydrators and
/// the reads that wait for them.
#[derive(Debug, Default)]
pub struct HydrationSignal {
    waiting: AtomicUsize,
    wanted: Notify,
    applied: Notify,
    outcomes: parking_lot::Mutex<VecDeque<(Judged, Outcome)>>,
    kept: Kept,
    removed: parking_lot::Mutex<RemovedLately>,
}

type Kept = Arc<parking_lot::Mutex<HashMap<uuid::Uuid, Option<Outcome>>>>;

/// While somebody has this, the outcome of the change is not forgotten.
#[derive(Debug)]
pub struct KeptOutcome {
    change: uuid::Uuid,
    kept: Kept,
}

impl Drop for KeptOutcome {
    fn drop(&mut self) {
        self.kept.lock().remove(&self.change);
    }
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
        self.listen(deadline, EAGER_POLL, MAX_PAUSE, done).await
    }

    /// As [`Self::wait_until`], but the hydrators do not hurry for it.
    pub async fn wait_quietly(&self, deadline: Instant, done: impl Fn() -> bool) -> bool {
        self.listen(deadline, QUIET_PAUSE, QUIET_PAUSE, done).await
    }

    async fn listen(
        &self,
        deadline: Instant,
        mut pause: Duration,
        max_pause: Duration,
        done: impl Fn() -> bool,
    ) -> bool {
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
            pause = (pause * 2).min(max_pause);
        }
    }

    /// The log judges a delete and a change that has a condition, and its
    /// hydrator says here what became of each. Before the batch is applied: who waited for
    /// that finds it.
    pub(crate) fn note_outcomes(&self, judged: impl IntoIterator<Item = (Judged, Outcome)>) {
        let mut outcomes = self.outcomes.lock();
        let mut kept = self.kept.lock();
        for judged in judged {
            if let (Judged::Change(id), outcome) = judged {
                if let Some(of) = kept.get_mut(&id) {
                    *of = (*of).max(Some(outcome));
                }
            }
            if outcomes.len() == OUTCOMES {
                outcomes.pop_front();
            }
            outcomes.push_back(judged);
        }
    }

    /// As [`Self::note_outcomes`]. A batch that is tried again says it again.
    pub(crate) fn note_removed(&self, of: Vec<(Judged, Removed)>) {
        if of.is_empty() {
            return;
        }
        let mut removed = self.removed.lock();
        for (by, what) in of {
            removed.note(by, what);
        }
    }

    /// The references of what `by` removed. They are handed out once.
    pub fn take_removed(&self, by: Judged) -> Option<Removed> {
        self.removed.lock().take(by)
    }

    /// What became of it. `None`: this node did not judge it, or no longer
    /// knows.
    #[must_use]
    pub fn outcome(&self, of: Judged) -> Option<Outcome> {
        let outcomes = self.outcomes.lock();
        let mut found = outcomes.iter().rev().filter(|o| o.0 == of).map(|o| o.1);
        match of {
            // A place in the log is judged one way.
            Judged::Entry(..) => found.next(),
            Judged::Change(id) => {
                let kept = self.kept.lock().get(&id).copied().flatten();
                found.max().max(kept)
            }
        }
    }

    /// Remember what becomes of `change`, however many others are judged, for
    /// as long as its sender may send it again.
    #[must_use]
    pub fn keep(&self, change: uuid::Uuid) -> KeptOutcome {
        let known = self.outcome(Judged::Change(change));
        self.kept.lock().insert(change, known);
        KeptOutcome {
            change,
            kept: Arc::clone(&self.kept),
        }
    }

    /// `change` goes to another shard as another send. That the first shard could
    /// not judge it says nothing of that one, of which this node may never
    /// hear: its base can come from another node.
    pub fn forget_elsewhere(&self, change: uuid::Uuid) {
        let of = (Judged::Change(change), Outcome::Elsewhere);
        self.outcomes.lock().retain(|known| *known != of);
        if let Some(kept) = self.kept.lock().get_mut(&change) {
            kept.take_if(|kept| *kept == Outcome::Elsewhere);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_removed_is_bounded_and_handed_out_once() {
        let shard = ShardId(uuid::Uuid::from_u128(1));
        let entry = |n: usize| Judged::Entry(shard, SequenceNumber(n as u64));
        let removed = |chunks| Removed {
            chunks: vec![ChunkId([1; 32]); chunks],
            counted_in: shard,
        };
        let mut lately = RemovedLately::default();
        // One object is remembered whatever it has.
        lately.note(entry(1), removed(1));
        lately.note(entry(2), removed(REMOVED_CHUNKS + 1));
        assert_eq!(lately.take(entry(1)), None);
        // A batch that is tried again.
        lately.note(entry(2), removed(3));
        assert_eq!(lately.take(entry(2)), Some(removed(3)));
        assert_eq!((lately.take(entry(2)), lately.chunks), (None, 0));

        let mut lately = RemovedLately::default();
        for n in 0..=OUTCOMES {
            lately.note(entry(n), removed(1));
        }
        assert_eq!(lately.take(entry(0)), None);
        assert_eq!(lately.take(entry(1)), Some(removed(1)));
        assert_eq!(lately.chunks, OUTCOMES - 1);
        assert_eq!(lately.order.len(), OUTCOMES);
    }
}
