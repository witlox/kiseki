//! Opens and closes the shards of splits, in the order of the control
//! plane's log (ADR-033 §3a).
//!
//! To open a shard takes a second or more. The control plane's log must not
//! wait for that: while it does, this node confirms no read (`I-CS2`), and if
//! it leads, no node does.

use std::collections::HashSet;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, PoisonError};

use kiseki_common::ids::ShardId;

/// What the thread does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Job {
    /// Open `new`, which a split makes out of `parent`.
    Open { parent: ShardId, new: ShardId },
    /// Close a shard whose split was given up.
    Close(ShardId),
    /// Delete the files of such a shard.
    Remove(ShardId),
}

#[derive(Default)]
struct Pending {
    opening: HashSet<ShardId>,
    /// The thread is gone, so nothing will be opened any more.
    dead: bool,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<Pending>,
    changed: Condvar,
}

impl Shared {
    fn pending(&self) -> MutexGuard<'_, Pending> {
        // A set of ids is never half changed.
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Tells the ones who wait that the thread has ended, also if it panicked.
struct Ended(Arc<Shared>);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.pending().dead = true;
        self.0.changed.notify_all();
    }
}

/// The thread that does the jobs, one after the other.
pub(crate) struct ShardOpener {
    jobs: mpsc::Sender<Job>,
    shared: Arc<Shared>,
}

impl ShardOpener {
    pub(crate) fn start(work: impl Fn(Job) + Send + 'static) -> Self {
        let (jobs, todo) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let ended = Ended(Arc::clone(&shared));
        std::thread::spawn(move || {
            for job in todo {
                work(job);
                if let Job::Open { new, .. } = job {
                    ended.0.pending().opening.remove(&new);
                    ended.0.changed.notify_all();
                }
            }
        });
        Self { jobs, shared }
    }

    /// Do `job` after all that came before it.
    ///
    /// # Panics
    ///
    /// If an earlier job panicked: a shard that cannot be opened stops this
    /// node's control plane, as it does for a new namespace.
    pub(crate) fn push(&self, job: Job) {
        if let Job::Open { new, .. } = job {
            self.shared.pending().opening.insert(new);
        }
        let taken = self.jobs.send(job);
        taken.expect("a shard could not be opened here (see the panic before this)");
    }

    /// Wait until `shard` is open, if it is among the jobs.
    ///
    /// # Panics
    ///
    /// As [`Self::push`].
    pub(crate) fn wait_open(&self, shard: ShardId) {
        let mut pending = self.shared.pending();
        while pending.opening.contains(&shard) {
            assert!(
                !pending.dead,
                "shard {} could not be opened here (see the panic before this)",
                shard.0
            );
            let changed = self.shared.changed.wait(pending);
            pending = changed.unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn shard(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn open(new: u128) -> Job {
        Job::Open {
            parent: shard(1),
            new: shard(new),
        }
    }

    /// The control plane's log goes on while a shard is opened, and waits for
    /// that shard only.
    #[test]
    fn a_job_is_waited_for_only_when_asked() {
        let (go, gate) = mpsc::channel::<()>();
        let (did, done) = mpsc::channel();
        let opener = ShardOpener::start(move |job| {
            gate.recv().unwrap();
            did.send(job).unwrap();
        });
        // None of this waits: the thread stands at the gate.
        opener.push(open(2));
        opener.push(Job::Close(shard(2)));
        opener.push(open(3));
        opener.wait_open(shard(9));
        assert!(done.try_recv().is_err());

        let opener = Arc::new(opener);
        let (woke, wakes) = mpsc::channel();
        let waiting = Arc::clone(&opener);
        std::thread::spawn(move || {
            waiting.wait_open(shard(3));
            woke.send(()).unwrap();
        });
        go.send(()).unwrap();
        go.send(()).unwrap();
        let still = wakes.recv_timeout(Duration::from_millis(100));
        assert!(still.is_err(), "shard 3 is not open yet");
        go.send(()).unwrap();
        let woken = wakes.recv_timeout(Duration::from_secs(20));
        woken.expect("shard 3 is open");
        // A shard is not closed before it is opened.
        let order: Vec<Job> = done.try_iter().collect();
        assert_eq!(order, [open(2), Job::Close(shard(2)), open(3)]);
    }

    /// Nobody waits for ever for a shard that cannot be opened.
    #[test]
    fn a_shard_that_cannot_be_opened_stops_the_one_who_waits() {
        let opener = ShardOpener::start(|_| panic!("the disk is full"));
        opener.push(open(2));
        let waited = std::panic::AssertUnwindSafe(|| opener.wait_open(shard(2)));
        assert!(std::panic::catch_unwind(waited).is_err());
        let next = std::panic::AssertUnwindSafe(|| opener.push(open(3)));
        assert!(std::panic::catch_unwind(next).is_err());
    }
}
