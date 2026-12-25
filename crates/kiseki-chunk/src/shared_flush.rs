//! One flush for everybody who waits for one.

use std::sync::{Condvar, Mutex};

use kiseki_common::locks::LockOrDie;

use crate::error::ChunkError;

/// Flushes run one after the other. Who asks while one runs shares the next
/// one: the one that runs may have begun before what the caller wrote.
#[derive(Default)]
pub(crate) struct SharedFlush {
    runs: Mutex<Runs>,
    ended: Condvar,
}

#[derive(Default)]
struct Runs {
    begun: u64,
    running: bool,
    /// What the last one that ended came to.
    error: Option<String>,
}

impl SharedFlush {
    /// Returns what a `flush` came to that began after this call. If it failed,
    /// it did so for all who waited: the system reports data that it could not
    /// write once, and the next sync says that all is well.
    ///
    /// Not to be called from within `flush`.
    pub fn run(&self, flush: impl FnOnce() -> Result<(), ChunkError>) -> Result<(), ChunkError> {
        let mut runs = self.runs.lock().lock_or_die("shared_flush");
        let enough = runs.begun + 1;
        while runs.running {
            runs = self.ended.wait(runs).lock_or_die("shared_flush");
            let ended = runs.begun - u64::from(runs.running);
            if ended >= enough {
                let failed = runs.error.clone();
                return failed.map_or(Ok(()), |e| Err(ChunkError::Io(e)));
            }
        }
        runs.begun += 1;
        runs.running = true;
        drop(runs);
        let mut turn = Turn(self, Some("the flush did not end".into()));
        let result = flush();
        turn.1 = result.as_ref().err().map(ToString::to_string);
        result
    }
}

/// Ends the run, also if it panics.
struct Turn<'a>(&'a SharedFlush, Option<String>);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut runs = self.0.runs.lock().lock_or_die("shared_flush");
        runs.running = false;
        runs.error = self.1.take();
        self.0.ended.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    /// One flush runs, eight callers come, and it ends. Returns how many ran,
    /// and how many of the eight were told that it worked.
    fn eight_beside_one(works: bool) -> (u32, usize) {
        let (shared, ran) = (SharedFlush::default(), AtomicU32::new(0));
        let flush = || {
            ran.fetch_add(1, Ordering::SeqCst);
            let result = works.then_some(());
            result.ok_or_else(|| ChunkError::Io("disk".into()))
        };
        let (begun, has_begun) = mpsc::channel();
        let (end, may_end) = mpsc::channel::<()>();
        let told = std::thread::scope(|s| {
            let (shared, flush) = (&shared, &flush);
            s.spawn(move || {
                shared.run(|| {
                    begun.send(()).unwrap();
                    may_end.recv().unwrap();
                    flush()
                })
            });
            has_begun.recv().unwrap();
            let eight: Vec<_> = (0..8).map(|_| s.spawn(move || shared.run(flush))).collect();
            std::thread::sleep(Duration::from_millis(200));
            assert_eq!(ran.load(Ordering::SeqCst), 0, "none beside the first");
            end.send(()).unwrap();
            let results = eight.into_iter().map(|t| t.join().unwrap());
            results.flatten().count()
        });
        (ran.into_inner(), told)
    }

    /// The flush that ran may have begun before they wrote, so they need
    /// another. They need only one, or two if some of them came late.
    #[test]
    fn who_waits_shares_the_next_flush() {
        let (ran, told) = eight_beside_one(true);
        assert!((2..=3).contains(&ran), "{ran}");
        assert_eq!(told, 8);
    }

    #[test]
    fn a_failed_flush_failed_for_all_who_waited() {
        let (ran, told) = eight_beside_one(false);
        assert!((2..=3).contains(&ran), "{ran}");
        assert_eq!(told, 0);
    }

    #[test]
    fn a_flush_that_panics_does_not_stop_the_next() {
        let shared = SharedFlush::default();
        let panics = || shared.run(|| panic!("disk"));
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(panics)).unwrap_err();
        shared.run(|| Ok(())).unwrap();
    }
}
