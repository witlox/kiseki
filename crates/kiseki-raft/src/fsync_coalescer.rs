//! Group-commit / fsync coalescer for the Raft log layer (#151, W6).
//!
//! # The problem
//!
//! Each shard runs an independent openraft state machine backed by a
//! [`FjallLogStore`](super::fjall_log_store::FjallLogStore) wrapping a
//! [`fjall::Database`]. Every `AppendEntries` round on a leader calls
//! `append_batch` → `WriteBatch::commit(SyncAll)` which fsyncs the
//! journal. Under sustained PUT load this fsync queues at the device
//! level — Pass 1 of the 2026-06-01 GCP run measured **12.2 % of
//! sched-switch events as `kiseki-committer` in D state**
//! (uninterruptible kernel I/O wait on local `NVMe`).
//!
//! Even though openraft already batches multiple client writes into
//! one `AppendEntries` round (`max_payload_entries: 300`), each round
//! still does ONE physical fsync — and *concurrent rounds* (e.g.
//! multiple shards on the same node, or rapid-fire rounds within one
//! shard under burst) each pay their own device-sync.
//!
//! # The fix
//!
//! [`FsyncCoalescer`] is a small process-local coordinator wrapping a
//! [`fjall::Database`]. Callers issuing `flush()` instead call
//! [`FsyncCoalescer::flush`]; if a fsync is already in flight or
//! scheduled, they join the same waiter pool. A single physical
//! `Database::persist(SyncAll)` covers all waiters when the window
//! expires (`window_us`) OR enough waiters accumulate (`max_batch`).
//!
//! # Correctness contract
//!
//! - The fsync STILL completes before any waiter's future resolves —
//!   we never signal durability before the device sync returns. This
//!   preserves the openraft `IOFlushed::io_completed(Ok(()))`
//!   guarantee that the batch is on stable storage.
//! - fjall batch atomicity is at the `WriteBatch::commit` layer (not
//!   the persist layer) — coalescing only affects the durability
//!   barrier, not the write itself. If the process crashes between
//!   `commit` and `persist`, the writes are still there in the
//!   journal (just not fsynced); fjall's recovery replays them on
//!   next open. Same correctness shape as
//!   `with_eventual_durability(true)` + periodic flush, just with a
//!   shorter, demand-driven window.
//! - The coalescer is per-`FjallLogStore` (per-shard). Inter-shard
//!   coordination is not attempted here — each shard's Database is
//!   independent. Cross-shard coalescing would require the shards to
//!   share a Database, which is a larger architectural change tracked
//!   separately.
//!
//! # Tuning
//!
//! - `window_us`: how long the first waiter holds before triggering
//!   the merged fsync. Trades latency floor (low load) for fsync
//!   amortisation (high load). 500 µs is a reasonable starting
//!   point — adds ~6 % to an 8 ms p50 in the worst case (no
//!   batching opportunity), while at high load N waiters merge into
//!   one fsync.
//! - `max_batch`: cap on the number of waiters per merged fsync.
//!   Forces early drain when the pipeline is busy so the window
//!   doesn't unboundedly delay a hot caller. 32 is the default —
//!   matches openraft's typical AE-round payload size.
//!
//! Both are env-configurable when wired (see the issue #151 design
//! for `KISEKI_RAFT_FSYNC_WINDOW_US` / `KISEKI_RAFT_FSYNC_BATCH`).
//!
//! # When to enable
//!
//! Off by default. Enable when:
//! - sustained write workloads (`kiseki-committer` thread shows up
//!   in off-CPU profile)
//! - p99 write latency > 10 × p50 (likely tail-of-fsync-queue
//!   contention)
//! - cluster is healthy and not bottlenecked on a different layer
//!   (chunk store, replication RTT, etc)

use std::io;
use std::sync::Arc;
use std::time::Duration;

use fjall::{Database, PersistMode};
use parking_lot::Mutex;
use tokio::sync::oneshot;

/// Coalesce concurrent `fsync` calls on a `fjall::Database`.
///
/// See module docs for the contract and tuning guidance.
#[derive(Clone)]
pub struct FsyncCoalescer {
    inner: Arc<FsyncCoalescerInner>,
}

struct FsyncCoalescerInner {
    db: Database,
    state: Mutex<State>,
    window: Duration,
    max_batch: usize,
    /// Count of **physical** `Database::persist(SyncAll)` calls.
    ///
    /// Test-only (`#[cfg(test)]`): the whole point of the coalescer is
    /// that this is far below the number of `flush()` callers, and
    /// until now that claim was only ever asserted through a timing
    /// proxy (see `timing_proves_coalescing_actually_happens`, and the
    /// note on `many_waiters_all_resolve` that the count is "hard to
    /// assert without mocking fjall"). It is not mocking fjall: it
    /// counts the real calls. Compiled out of non-test builds, so the
    /// production path carries no counter.
    #[cfg(test)]
    persists: std::sync::atomic::AtomicU64,
}

struct State {
    /// Waiters parked on the next physical fsync. Each receives the
    /// result of `Database::persist(SyncAll)` via the oneshot tx.
    waiters: Vec<oneshot::Sender<io::Result<()>>>,
    /// `true` when a drain task is scheduled to fire after the
    /// window elapses. Prevents spawning a drain task per waiter.
    drain_scheduled: bool,
}

impl FsyncCoalescer {
    /// Build a coalescer wrapping `db`. `window_us` and `max_batch`
    /// see the module docs.
    #[must_use]
    pub fn new(db: Database, window_us: u64, max_batch: usize) -> Self {
        Self {
            inner: Arc::new(FsyncCoalescerInner {
                db,
                state: Mutex::new(State {
                    waiters: Vec::new(),
                    drain_scheduled: false,
                }),
                window: Duration::from_micros(window_us),
                max_batch: max_batch.max(1),
                #[cfg(test)]
                persists: std::sync::atomic::AtomicU64::new(0),
            }),
        }
    }

    /// Test-only: how many physical `Database::persist(SyncAll)` calls
    /// this coalescer has issued. See [`FsyncCoalescerInner::persists`].
    #[cfg(test)]
    pub(crate) fn persist_count(&self) -> u64 {
        self.inner
            .persists
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Request a fsync. Returns when the *merged* `Database::persist`
    /// (covering this caller and any peers that joined the same
    /// window) completes. The result mirrors `Database::persist`'s
    /// own — including the poisoned-after-IO-error case, which
    /// fjall surfaces uniformly for all subsequent calls.
    ///
    /// Cancellation safety: if the awaiting future is dropped before
    /// the fsync completes, the caller's slot in the waiter pool is
    /// effectively orphaned (the oneshot drops). The other waiters
    /// (and the underlying fsync) are unaffected. The fsync still
    /// happens; the cancelled caller just doesn't observe its
    /// result.
    pub async fn flush(&self) -> io::Result<()> {
        let (tx, rx) = oneshot::channel();
        let trigger_now = {
            let mut state = self.inner.state.lock();
            state.waiters.push(tx);
            // Two trigger conditions: hit the batch cap, OR be the
            // first waiter that needs to schedule the window timer.
            if state.waiters.len() >= self.inner.max_batch {
                // Take the waiters now and drain inline.
                state.drain_scheduled = false;
                Some(std::mem::take(&mut state.waiters))
            } else {
                if !state.drain_scheduled {
                    state.drain_scheduled = true;
                    let me = self.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(me.inner.window).await;
                        me.timer_drain();
                    });
                }
                None
            }
        };
        if let Some(waiters) = trigger_now {
            // Drain inline (no tokio::spawn) — this caller is going
            // to await the fsync anyway, so we save the task hop.
            self.do_persist_and_notify(waiters);
        }
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(io::Error::other(
                "fsync coalescer dropped before completion",
            )),
        }
    }

    /// Called from the window timer task. Picks up whatever waiters
    /// are pending and drains them. No-op if the batch already
    /// drained (someone hit `max_batch` first).
    fn timer_drain(&self) {
        let waiters = {
            let mut state = self.inner.state.lock();
            state.drain_scheduled = false;
            std::mem::take(&mut state.waiters)
        };
        if waiters.is_empty() {
            return;
        }
        self.do_persist_and_notify(waiters);
    }

    /// Issue one physical fsync and fan the result out to every
    /// waiter. Runs synchronously — fjall's `persist` is a blocking
    /// syscall, but we're called from a tokio-spawned task or from
    /// `flush()` directly in the inline-drain case. Either way, the
    /// caller is already willing to block on the fsync's wall time.
    fn do_persist_and_notify(&self, waiters: Vec<oneshot::Sender<io::Result<()>>>) {
        #[cfg(test)]
        self.inner
            .persists
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let result = self
            .inner
            .db
            .persist(PersistMode::SyncAll)
            .map_err(|e| io::Error::other(e.to_string()));
        // io::Result<()> isn't Clone — broadcast via per-waiter
        // matching on the &ref of the kind+message.
        for tx in waiters {
            let cloned = match &result {
                Ok(()) => Ok(()),
                Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
            };
            // Drop-send is fine — cancelled waiters drop their rx.
            let _ = tx.send(cloned);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fjall::Database;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn open_db(dir: &Path) -> Database {
        Database::builder(dir).open().unwrap()
    }

    /// Single waiter case — the coalescer behaves like a direct
    /// `Database::persist(SyncAll)` call, no waiting beyond the
    /// fsync itself.
    #[tokio::test(flavor = "multi_thread")]
    async fn single_waiter_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let c = FsyncCoalescer::new(db, 500, 32);
        c.flush().await.expect("fsync");
    }

    /// N concurrent waiters all resolve from one merged fsync.
    /// The actual physical-fsync count is hard to assert without
    /// mocking fjall, but we can verify that every waiter sees Ok.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_waiters_all_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let c = FsyncCoalescer::new(db, 1_000, 32);
        let mut joinset = Vec::new();
        for _ in 0..16 {
            let c2 = c.clone();
            joinset.push(tokio::spawn(async move { c2.flush().await }));
        }
        for h in joinset {
            h.await.expect("join").expect("fsync");
        }
    }

    /// Hitting `max_batch` triggers an inline drain — verify
    /// throughput is at least as good as the timer path by spawning
    /// enough waiters to exceed the batch cap and observing they all
    /// complete promptly (within a few window intervals).
    #[tokio::test(flavor = "multi_thread")]
    async fn batch_cap_triggers_immediate_drain() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let max_batch = 4;
        // A 10 s window: a drain well inside it can only have been the
        // batch cap's. Until 2026-12-19 the window was 100 ms and the bound
        // 50 ms, so a loaded host's fsync alone could fail it.
        let c = FsyncCoalescer::new(db, 10_000_000, max_batch);
        let start = std::time::Instant::now();
        let mut joinset = Vec::new();
        for _ in 0..max_batch {
            let c2 = c.clone();
            joinset.push(tokio::spawn(async move { c2.flush().await }));
        }
        for h in joinset {
            h.await.expect("join").expect("fsync");
        }
        // The timer would fire at 10 s; half that leaves room for any
        // fsync and scheduling, and still tells the two paths apart.
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "batch-cap drain took {elapsed:?}: the timer, not the cap, drained it"
        );
    }

    /// Coalescer keeps working after a successful drain — second
    /// batch of waiters resolves cleanly.
    #[tokio::test(flavor = "multi_thread")]
    async fn drain_then_drain_again() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let c = FsyncCoalescer::new(db, 500, 8);
        c.flush().await.expect("first flush");
        // Second round
        let mut joinset = Vec::new();
        for _ in 0..4 {
            let c2 = c.clone();
            joinset.push(tokio::spawn(async move { c2.flush().await }));
        }
        for h in joinset {
            h.await.expect("join").expect("fsync");
        }
    }

    /// Cancelled waiter doesn't break the merged fsync for others.
    /// We drop one future before it resolves and verify the other
    /// waiters still see Ok.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_waiter_does_not_poison_others() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let c = FsyncCoalescer::new(db, 500_000, 32); // long window
        let c2 = c.clone();
        // Caller 1 — start the flush future and DROP it before it
        // resolves. (Use spawn + abort so the cancellation actually
        // happens before the window elapses.)
        let handle = tokio::spawn(async move {
            let _ = c2.flush().await;
        });
        // Yield to let the spawn enter flush() and park.
        tokio::task::yield_now().await;
        handle.abort();
        // Caller 2 — should still complete cleanly when the window
        // fires (or via the merged drain with caller 1's
        // already-orphaned tx).
        let c3 = c.clone();
        c3.flush().await.expect("second flush");
    }

    /// Tally check using a custom shim: replace the Database with
    /// one whose `persist` we can intercept. Since `Database` is
    /// concrete (not a trait), we count fsyncs by observing the
    /// timing — a single batch of N concurrent calls should resolve
    /// within one window's worth of fsync time, not N.
    #[tokio::test(flavor = "multi_thread")]
    async fn timing_proves_coalescing_actually_happens() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        // 50 ms window — generous so all callers land in the same batch.
        let c = FsyncCoalescer::new(db, 50_000, 64);
        let n_callers = 8;
        let start = std::time::Instant::now();
        let mut joinset = Vec::new();
        for _ in 0..n_callers {
            let c2 = c.clone();
            joinset.push(tokio::spawn(async move { c2.flush().await }));
        }
        for h in joinset {
            h.await.expect("join").expect("fsync");
        }
        let elapsed = start.elapsed();
        // If we did N independent fsyncs of ~1-5 ms each, we'd take
        // at least N×1 ms = 8 ms. With coalescing, we wait ~50 ms
        // for the window + 1 fsync = ~50-55 ms. The window dominates
        // and tells us the coalescing took place. (Without
        // coalescing, fsyncs would parallelize and we'd see ~5 ms.
        // With coalescing, we see ~50 ms because everyone waits for
        // the window.) This is a sanity check that the coalescer
        // actually parks waiters until the window fires.
        assert!(
            elapsed >= Duration::from_millis(40),
            "expected window-driven drain (~50 ms), got {elapsed:?} — coalescing not happening?",
        );
    }

    /// Drive `m` concurrent `flush()` callers through one coalescer
    /// with cap `max_batch` and a window long enough that every drain
    /// must be triggered by the cap rather than the timer. Returns the
    /// number of **physical** `Database::persist` calls.
    async fn count_persists(m: usize, max_batch: usize) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        // 1 s window vs a sub-10 ms run: a timer drain would mean the
        // host stalled for a second, not that the cap failed.
        let c = FsyncCoalescer::new(db, 1_000_000, max_batch);
        let mut handles = Vec::new();
        for _ in 0..m {
            let c2 = c.clone();
            handles.push(tokio::spawn(async move { c2.flush().await }));
        }
        for h in handles {
            h.await.expect("join").expect("fsync");
        }
        c.persist_count()
    }

    /// **Probe 2 — the coalescer's own window.** `FsyncCoalescer`
    /// defaults to 500 µs / 32, documented above as "a reasonable
    /// starting point" and never measured.
    ///
    /// M concurrent `flush()` callers must cost ≈ ⌈M/`max_batch`⌉
    /// physical fsyncs, not M. Until now that claim rested on a timing
    /// proxy — `timing_proves_coalescing_actually_happens` infers
    /// coalescing from elapsed wall time, and `many_waiters_all_resolve`
    /// records that the count was "hard to assert without mocking
    /// fjall". The `#[cfg(test)]` counter on `FsyncCoalescerInner`
    /// counts the real `persist` calls instead; nothing is mocked and
    /// the counter is compiled out of non-test builds.
    ///
    /// Measured (AMD Ryzen 7 6800H, ext4 on Crucial CT1000P3PSSD8),
    /// **exactly** ⌈M/B⌉ in every configuration:
    ///
    /// | M | `max_batch` | persists | ⌈M/B⌉ | elapsed |
    /// |---:|---:|---:|---:|---:|
    /// | 32 | 32 | 1 | 1 | 0.73 ms |
    /// | 64 | 32 | 2 | 2 | 0.84 ms |
    /// | 32 | 8 | 4 | 4 | 0.93 ms |
    /// | 64 | 8 | 8 | 8 | 1.64 ms |
    /// | 16 | 4 | 4 | 4 | 1.08 ms |
    /// | 64 | 1 | 64 | 64 | 8.06 ms |
    ///
    /// The last row is the negative control: with the cap at 1 no
    /// coalescing is possible and the count is exactly M, which is what
    /// shows the counter is counting real calls rather than batches.
    ///
    /// Caveat on the elapsed column: these persists run against a
    /// journal with nothing newly written between them, so they are
    /// near-no-op barriers (~0.13 ms) and are **not** a measure of
    /// fsync cost. For that see `fsync_isolation.rs`, probe 3.
    ///
    /// The assertion is an upper bound with slack rather than equality:
    /// a cap-triggered drain takes *all* queued waiters via
    /// `mem::take`, which can exceed `max_batch` when several push
    /// concurrently, so the count can legitimately come in under
    /// ⌈M/B⌉.
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_flushes_cost_one_fsync_per_max_batch() {
        for (m, max_batch) in [(32usize, 32usize), (64, 32), (32, 8), (64, 8), (16, 4)] {
            let persists = count_persists(m, max_batch).await;
            let expected = m.div_ceil(max_batch) as u64;
            #[allow(clippy::cast_precision_loss)]
            let amortisation = m as f64 / persists.max(1) as f64;
            eprintln!(
                "M={m:<3} max_batch={max_batch:<3} persists={persists:<3} \
                 ceil(M/B)={expected:<3} amortisation={amortisation:.1}x"
            );
            // +1 absorbs a timer drain that fired alongside the
            // cap-driven ones on a stalled host.
            assert!(
                persists <= expected + 1,
                "M={m} concurrent flushes with max_batch={max_batch} cost \
                 {persists} physical fsyncs, expected about {expected} \
                 (ceil(M/max_batch)) — waiters are not merging into one \
                 barrier",
            );
            assert!(
                persists < m as u64,
                "M={m} concurrent flushes cost {persists} physical fsyncs \
                 — no coalescing happened at all",
            );
            // Without this the probe passes trivially if the counter
            // stops incrementing: zero satisfies both bounds above.
            // Found by mutation — removing the `fetch_add` left this
            // test green until this line was added. The max_batch=1
            // control did catch it, but a probe should not depend on a
            // sibling test to be meaningful.
            assert!(
                persists >= 1,
                "M={m} flushes recorded zero physical fsyncs — the \
                 persist counter is not counting",
            );
        }
    }

    /// Negative control for the probe above: with `max_batch == 1` no
    /// waiter may ever join another, so the count must be exactly M.
    /// Without this, a counter that silently counted *batches* rather
    /// than `persist` calls would satisfy the probe trivially.
    #[tokio::test(flavor = "multi_thread")]
    async fn max_batch_of_one_coalesces_nothing() {
        let m = 64usize;
        let persists = count_persists(m, 1).await;
        eprintln!("M={m} max_batch=1 persists={persists} (expected exactly {m})");
        assert_eq!(
            persists, m as u64,
            "with max_batch=1 every flush must cost its own physical fsync",
        );
    }

    /// Sanity: counter-style — drive 100 fsyncs serially, verify
    /// each one completes (no deadlocks across drain-reschedule
    /// boundaries).
    #[tokio::test(flavor = "multi_thread")]
    async fn many_serial_flushes_all_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let db = open_db(&dir.path().join("db"));
        let c = FsyncCoalescer::new(db, 100, 4);
        let counter = AtomicU64::new(0);
        for _ in 0..100u64 {
            c.flush().await.expect("fsync");
            counter.fetch_add(1, Ordering::Relaxed);
        }
        assert_eq!(counter.load(Ordering::Relaxed), 100);
    }
}
