//! The threads that touch the disk of a pool: what waits for them is bounded (K8).

use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::Arc;

use parking_lot::Mutex;

/// How many there are.
pub(crate) const THREADS: usize = 16;
/// How many jobs may wait for one.
const WAITING: usize = 256;

type Job = Box<dyn FnOnce() + Send>;

/// Does jobs that block.
pub struct Workers(SyncSender<Job>);

impl Workers {
    /// Starts them. They end with this.
    ///
    /// # Errors
    /// No thread could be made.
    pub fn start() -> std::io::Result<Self> {
        Self::with(THREADS, WAITING)
    }

    fn with(threads: usize, waiting: usize) -> std::io::Result<Self> {
        let (tell, jobs) = sync_channel(waiting);
        let jobs = Arc::new(Mutex::new(jobs));
        for _ in 0..threads {
            let jobs = Arc::clone(&jobs);
            let name = "kiseki-cache".to_owned();
            let thread = std::thread::Builder::new().name(name);
            thread.spawn(move || work(&jobs))?;
        }
        Ok(Self(tell))
    }

    /// Has one do `job`. `false`: too many wait, and nobody does it.
    #[must_use]
    pub fn try_do(&self, job: impl FnOnce() + Send + 'static) -> bool {
        self.0.try_send(Box::new(job)).is_ok()
    }
}

fn work(jobs: &Mutex<Receiver<Job>>) {
    loop {
        // One waits with the lock, the others for it.
        let job = jobs.lock().recv();
        match job {
            Ok(job) => job(),
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::channel;

    use super::*;

    #[test]
    fn several_work_at_once_and_what_does_not_fit_is_refused() {
        let workers = Workers::with(2, 1).unwrap();
        let (went, seen) = channel();
        let mut holds = Vec::new();
        for _ in 0..2 {
            let (hold, wait) = channel::<()>();
            let went = went.clone();
            holds.push(hold);
            let job = move || {
                went.send(()).unwrap();
                let _ = wait.recv();
            };
            // The place in the queue is free once the job before was taken.
            assert!(workers.try_do(job));
            seen.recv().unwrap();
        }
        let last = went.clone();
        assert!(workers.try_do(move || last.send(()).unwrap()));
        assert!(!workers.try_do(|| ()), "nobody is free and one waits");
        drop(holds);
        seen.recv().unwrap();
    }
}
