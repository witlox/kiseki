//! Whether this node's copy of the control plane is recent enough to decide by.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwapOption;
use tokio::time::Instant;

use super::{ControlStateMachine, OpenRaftControlStore};

/// How long to wait for this node to have applied what is committed.
pub(crate) const CATCH_UP_WAIT: Duration = Duration::from_secs(5);

/// How old this node's copy may be. A node that is cut off takes a revoked access
/// key (ADR-058 D5), or goes by rights that were changed (ADR-059 D7), no longer
/// than this.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(60);

/// How often the age is set back while nobody asks.
const CONFIRM_EVERY: Duration = Duration::from_secs(10);

/// The least time between two confirmations: anybody can ask for a key that
/// does not exist.
const CONFIRM_PAUSE: Duration = Duration::from_secs(1);

/// This node cannot tell now whether its copy is recent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outdated;

/// This node's copy, and since when it is known to be current.
pub struct Current {
    store: Arc<OpenRaftControlStore>,
    confirmed: Confirmed,
}

impl Current {
    /// The copy in `store`. As long as this is there it keeps confirming that the
    /// copy is current. Needs a Tokio runtime.
    #[must_use]
    pub fn watch(store: Arc<OpenRaftControlStore>) -> Arc<Self> {
        let current = Arc::new(Self {
            store,
            confirmed: Confirmed::default(),
        });
        let watched = Arc::downgrade(&current);
        tokio::spawn(async move {
            while let Some(current) = watched.upgrade() {
                current.confirm(Instant::now()).await;
                drop(current);
                tokio::time::sleep(CONFIRM_EVERY).await;
            }
        });
        current
    }

    /// The copy, not older than `within`, nor than [`MAX_AGE`].
    pub(crate) async fn recent(
        self: &Arc<Self>,
        within: Duration,
    ) -> Result<ControlStateMachine, Outdated> {
        if !self.confirmed.is_recent(within) {
            self.confirm_now().await?;
        }
        Ok(self.store.state())
    }

    /// A copy that nobody confirms by itself.
    #[cfg(test)]
    pub(crate) fn unconfirmed(store: Arc<OpenRaftControlStore>) -> Arc<Self> {
        Arc::new(Self {
            store,
            confirmed: Confirmed::default(),
        })
    }

    /// Whose copy it is.
    pub(crate) fn store(&self) -> &Arc<OpenRaftControlStore> {
        &self.store
    }

    /// Whether the copy is not older than [`MAX_AGE`]. This waits for nobody, and asks nobody.
    pub(crate) fn is_recent(&self) -> bool {
        self.confirmed.is_recent(MAX_AGE)
    }

    /// Whether it was ever confirmed since this node started. Before, it can lack what was in
    /// the log long ago.
    pub(crate) fn was_confirmed(&self) -> bool {
        self.confirmed.as_of.load().is_some()
    }

    async fn confirm(&self, since: Instant) -> bool {
        let current = || async { self.store.catch_up(CATCH_UP_WAIT).await.is_ok() };
        self.confirmed.since(since, current).await
    }

    /// Bring the copy up to now. This goes on to the end also if the client hangs
    /// up: others wait for the same answer.
    pub(crate) async fn confirm_now(self: &Arc<Self>) -> Result<(), Outdated> {
        let (current, now) = (Arc::clone(self), Instant::now());
        let asked = tokio::spawn(async move { current.confirm(now).await });
        matches!(asked.await, Ok(true))
            .then_some(())
            .ok_or(Outdated)
    }
}

/// When this node's copy was last known to be current.
#[derive(Default)]
struct Confirmed {
    /// When the last confirmation that succeeded began.
    as_of: ArcSwapOption<Instant>,
    /// When the last one began, and whether it succeeded.
    last: tokio::sync::Mutex<Option<(Instant, bool)>>,
}

impl Confirmed {
    fn is_recent(&self, within: Duration) -> bool {
        let as_of = self.as_of.load();
        as_of
            .as_ref()
            .is_some_and(|t| t.elapsed() <= within.min(MAX_AGE))
    }

    /// Whether the copy was confirmed by an `ask` that began at `came` or
    /// later. All who wait share one.
    async fn since<F>(&self, came: Instant, ask: impl FnOnce() -> F) -> bool
    where
        F: Future<Output = bool>,
    {
        let mut last = self.last.lock().await;
        if let Some((began, confirmed)) = *last {
            if began >= came {
                return confirmed;
            }
            tokio::time::sleep_until(began + CONFIRM_PAUSE).await;
        }
        let began = Instant::now();
        let confirmed = ask().await;
        *last = Some((began, confirmed));
        if confirmed {
            self.as_of.store(Some(Arc::new(began)));
        }
        confirmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D5: a copy is good for a minute from when its confirmation began, and
    /// one that never was confirmed is not good at all.
    #[tokio::test(start_paused = true)]
    async fn a_copy_of_the_keys_is_good_for_a_minute() {
        let confirmed = Confirmed::default();
        assert!(!confirmed.is_recent(MAX_AGE));
        assert!(!confirmed.since(Instant::now(), || async { false }).await);
        assert!(!confirmed.is_recent(MAX_AGE));
        let slow = || async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            true
        };
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(confirmed.since(Instant::now(), slow).await);
        // 4 s have gone by since it began.
        assert!(confirmed.is_recent(Duration::from_secs(4)));
        assert!(!confirmed.is_recent(Duration::from_secs(3)), "whoever asks");
        tokio::time::advance(Duration::from_secs(56)).await;
        assert!(confirmed.is_recent(MAX_AGE));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(!confirmed.is_recent(MAX_AGE));
        assert!(!confirmed.is_recent(MAX_AGE * 2));
    }

    /// D5: a hundred who ask for keys that do not exist cost one question,
    /// and the next question waits for a second to pass.
    #[tokio::test(start_paused = true)]
    async fn who_asks_at_the_same_time_shares_the_answer() {
        let confirmed = Arc::new(Confirmed::default());
        let asked = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let ask = |answer: bool| {
            let (confirmed, asked) = (Arc::clone(&confirmed), Arc::clone(&asked));
            let came = Instant::now();
            tokio::spawn(async move {
                let one = || async {
                    asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    answer
                };
                confirmed.since(came, one).await
            })
        };
        let began = Instant::now();
        for one in (0..100).map(|_| ask(true)).collect::<Vec<_>>() {
            assert!(one.await.unwrap());
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(began.elapsed() < CONFIRM_PAUSE);
        // Who comes later is not answered from before: a new key may be there.
        for one in (0..100).map(|_| ask(false)).collect::<Vec<_>>() {
            assert!(!one.await.unwrap());
        }
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(began.elapsed() >= CONFIRM_PAUSE);
    }
}
