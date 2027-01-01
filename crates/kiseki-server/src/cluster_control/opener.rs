//! Opens and closes the shards of splits, in the order of the control
//! plane's log (ADR-033 §3a).
//!
//! To open a shard takes a second or more. The control plane's log must not
//! wait for that: while it does, this node confirms no read (`I-CS2`), and if
//! it leads, no node does.

use std::collections::HashSet;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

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
    /// End a merged shard that no node needs any more, and delete its files (ADR-034 §2b).
    LetGo(ShardId),
}

/// How often a shard is tried that could not be opened.
const EVERY: Duration = Duration::from_secs(1);

/// How often it is tried once the split is in the map. Then this node cannot go on without it.
const TRIES: u32 = 5;

#[derive(Default)]
struct Pending {
    opening: HashSet<ShardId>,
    /// The ones that somebody waits for: their splits are in the map.
    needed: HashSet<ShardId>,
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

    /// Nobody waits for `shard` any more: it is open, or will not be.
    fn over(&self, shard: ShardId) {
        let mut pending = self.pending();
        pending.opening.remove(&shard);
        pending.needed.remove(&shard);
        self.changed.notify_all();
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

/// A shard that could not be opened yet.
struct Failed {
    parent: ShardId,
    new: ShardId,
    /// The tries since its split is in the map.
    tries: u32,
}

/// What the thread is at.
struct Work<W> {
    does: W,
    shared: Arc<Shared>,
    /// In the order in which they were asked for, so none comes before its parent.
    failed: Vec<Failed>,
    /// The merged shards that cannot end yet.
    held: Vec<ShardId>,
}

impl<W: Fn(Job) -> Result<(), String>> Work<W> {
    fn take(&mut self, job: Job) {
        match job {
            Job::Open { parent, new } => self.failed.extend(self.open(parent, new, 0)),
            Job::Close(gone) => {
                self.failed.retain(|f| f.new != gone);
                self.shared.over(gone);
                self.other(job);
            }
            Job::Remove(_) => self.other(job),
            Job::LetGo(gone) => {
                self.failed.retain(|f| f.new != gone);
                self.shared.over(gone);
                self.let_go(gone);
            }
        }
    }

    fn let_go(&mut self, gone: ShardId) {
        self.held.retain(|held| *held != gone);
        if let Err(error) = (self.does)(Job::LetGo(gone)) {
            tracing::debug!(shard_id = %gone.0, error, "a merged shard does not end yet; trying again");
            self.held.push(gone);
        }
    }

    fn other(&self, job: Job) {
        if let Err(error) = (self.does)(job) {
            tracing::warn!(?job, error, "not done");
        }
    }

    fn open(&self, parent: ShardId, new: ShardId, tries: u32) -> Option<Failed> {
        let done = if self.failed.iter().any(|f| f.new == parent) {
            Err(format!("shard {} is not open yet", parent.0))
        } else {
            (self.does)(Job::Open { parent, new })
        };
        let Err(error) = done else {
            self.shared.over(new);
            return None;
        };
        let needed = self.shared.pending().needed.contains(&new);
        let tries = tries + u32::from(needed);
        assert!(
            tries < TRIES,
            "shard {} is in the map and cannot be opened here: {error}",
            new.0
        );
        tracing::warn!(shard_id = %new.0, error, needed, "the new shard of a split cannot be opened; trying again");
        Some(Failed { parent, new, tries })
    }

    /// One more try for each that failed.
    fn try_again(&mut self) {
        for failed in std::mem::take(&mut self.failed) {
            let still = self.open(failed.parent, failed.new, failed.tries);
            self.failed.extend(still);
        }
        for gone in self.held.clone() {
            self.let_go(gone);
        }
    }

    fn run(mut self, todo: &mpsc::Receiver<Job>, every: Duration) {
        let mut next = Instant::now() + every;
        loop {
            let job = if self.failed.is_empty() && self.held.is_empty() {
                next = Instant::now() + every;
                todo.recv().map_err(|_| RecvTimeoutError::Disconnected)
            } else {
                todo.recv_timeout(next.saturating_duration_since(Instant::now()))
            };
            match job {
                Ok(job) => self.take(job),
                Err(RecvTimeoutError::Timeout) => {
                    self.try_again();
                    next = Instant::now() + every;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// The thread that does the jobs, one after the other.
pub(crate) struct ShardOpener {
    jobs: mpsc::Sender<Job>,
    shared: Arc<Shared>,
}

impl ShardOpener {
    /// `work` does a job, and can fail for a shard that is to be opened: it is asked again then,
    /// and does other jobs meanwhile.
    pub(crate) fn start(work: impl Fn(Job) -> Result<(), String> + Send + 'static) -> Self {
        Self::every(EVERY, work)
    }

    fn every(every: Duration, work: impl Fn(Job) -> Result<(), String> + Send + 'static) -> Self {
        let (jobs, todo) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let ended = Ended(Arc::clone(&shared));
        std::thread::spawn(move || {
            let shared = Arc::clone(&ended.0);
            Work {
                does: work,
                shared,
                failed: Vec::new(),
                held: Vec::new(),
            }
            .run(&todo, every);
        });
        Self { jobs, shared }
    }

    /// Do `job` after all that came before it.
    ///
    /// # Panics
    ///
    /// If an earlier job panicked: a shard of the map that cannot be opened stops this
    /// node's control plane, as it does for a new namespace.
    pub(crate) fn push(&self, job: Job) {
        let mut pending = self.shared.pending();
        // The queue of a thread that has ended takes jobs for a moment still.
        assert!(
            !pending.dead,
            "a shard could not be opened here (see the panic before this)"
        );
        if let Job::Open { new, .. } = job {
            pending.opening.insert(new);
        }
        drop(pending);
        let taken = self.jobs.send(job);
        taken.expect("a shard could not be opened here (see the panic before this)");
    }

    /// Wait until `shard` is open, if it is among the jobs. Its split is in the map: from now on
    /// the thread tries a few times more, and then gives up.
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
            pending.needed.insert(shard);
            let changed = self.shared.changed.wait(pending);
            pending = changed.unwrap_or_else(PoisonError::into_inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            Ok(())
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

    /// An opener whose work fails for the shards in the way, and what it did.
    fn blocked(by: &[u128]) -> (ShardOpener, Arc<Mutex<HashSet<u128>>>, mpsc::Receiver<Job>) {
        let in_the_way = Arc::new(Mutex::new(by.iter().copied().collect::<HashSet<_>>()));
        let (did, done) = mpsc::channel();
        let blocks = Arc::clone(&in_the_way);
        let opener = ShardOpener::every(Duration::from_millis(5), move |job| {
            if let Job::Open { new, .. } = job {
                if blocks.lock().unwrap().contains(&new.0.as_u128()) {
                    return Err("the disk is full".into());
                }
            }
            did.send(job).unwrap();
            Ok(())
        });
        (opener, in_the_way, done)
    }

    fn child(parent: u128, new: u128) -> Job {
        Job::Open {
            parent: shard(parent),
            new: shard(new),
        }
    }

    const SOON: Duration = Duration::from_secs(20);

    /// It holds up neither other shards nor the end of its own split.
    #[test]
    fn a_reserved_shard_that_cannot_be_opened_is_tried_until_its_split_is_given_up() {
        let (opener, in_the_way, done) = blocked(&[2, 5]);
        for job in [open(2), child(2, 3), open(5), open(4)] {
            opener.push(job);
        }
        assert_eq!(done.recv_timeout(SOON), Ok(open(4)));
        opener.wait_open(shard(4));
        // Far more tries than one that is needed gets.
        std::thread::sleep(Duration::from_millis(200));
        opener.push(Job::Close(shard(5)));
        assert_eq!(done.recv_timeout(SOON), Ok(Job::Close(shard(5))));
        in_the_way.lock().unwrap().clear();
        assert_eq!(done.recv_timeout(SOON), Ok(open(2)));
        assert_eq!(done.recv_timeout(SOON), Ok(child(2, 3)), "after its parent");
        opener.wait_open(shard(3));
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            done.try_recv().is_err(),
            "a shard is not opened after it is closed"
        );
    }

    /// A merged shard ends when it can, and holds up nobody until then.
    #[test]
    fn a_merged_shard_is_let_go_when_it_can_be() {
        let tries = Arc::new(Mutex::new(0));
        let (did, done) = mpsc::channel();
        let count = Arc::clone(&tries);
        let opener = ShardOpener::every(Duration::from_millis(5), move |job| {
            if job == Job::LetGo(shard(2)) {
                let mut tries = count.lock().unwrap();
                *tries += 1;
                if *tries < 40 {
                    return Err("its hydrator is still at work".into());
                }
            }
            did.send(job).unwrap();
            Ok(())
        });
        // Asked twice, it is done once more and not twice as often for ever.
        opener.push(Job::LetGo(shard(2)));
        opener.push(Job::LetGo(shard(2)));
        opener.push(open(3));
        opener.wait_open(shard(3));
        assert_eq!(done.recv_timeout(SOON), Ok(open(3)));
        assert_eq!(done.recv_timeout(SOON), Ok(Job::LetGo(shard(2))));
        std::thread::sleep(Duration::from_millis(50));
        assert!(done.try_recv().is_err());
        assert_eq!(*tries.lock().unwrap(), 40);
    }

    /// One that waits to be opened is not opened any more.
    #[test]
    fn what_is_let_go_is_not_opened_any_more() {
        let (opener, in_the_way, done) = blocked(&[2]);
        opener.push(child(1, 2));
        opener.push(Job::LetGo(shard(2)));
        assert_eq!(done.recv_timeout(SOON), Ok(Job::LetGo(shard(2))));
        in_the_way.lock().unwrap().clear();
        std::thread::sleep(Duration::from_millis(50));
        assert!(done.try_recv().is_err());
    }

    /// What is in the map has to be open, and this node must not wait for ever.
    #[test]
    fn a_shard_of_the_map_is_tried_a_few_times() {
        let (opener, _in_the_way, _done) = blocked(&[2]);
        opener.push(open(2));
        std::thread::sleep(Duration::from_millis(100));
        let (ended, end) = mpsc::channel();
        std::thread::spawn(move || {
            let waited = std::panic::AssertUnwindSafe(|| opener.wait_open(shard(2)));
            let _ = ended.send(std::panic::catch_unwind(waited).is_err());
        });
        assert_eq!(end.recv_timeout(SOON), Ok(true), "it waits for ever");

        let (opener, in_the_way, _done) = blocked(&[2]);
        opener.push(open(2));
        let frees = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(12));
            in_the_way.lock().unwrap().clear();
        });
        opener.wait_open(shard(2));
        frees.join().unwrap();
    }
}
