//! I-CC12, I-CC6: a client keeps plaintext only while its tenant's key is
//! known to exist (ADR-031 §7).
//!
//! [`watch`] asks its gateway for the key's state and tells a
//! [`PlaintextCache`] when to wipe. The verified kernel decides:
//! at once when the key is destroyed, and otherwise once the last question
//! that got a healthy answer lies further back than
//! `shred_detection_latency_bound_ms`.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::TenantKeyState;
use tokio::time::Instant;

use crate::client_cache_kernel::{
    disconnect_requires_cache_wipe, key_health_requires_cache_wipe,
    shred_detection_latency_bound_ms, KEY_HEALTH_DESTROYED, KEY_HEALTH_HEALTHY,
    KEY_HEALTH_UNREACHABLE,
};

/// How often to ask, and how long to do without an answer.
#[derive(Clone, Copy, Debug)]
pub struct CacheLimits {
    /// Time between questions (ADR-031 `key_health_interval_ms`).
    pub key_health_interval_ms: u64,
    /// Time a client that gets no answer may keep its cache (`I-CC6`).
    pub max_disconnect_seconds: u64,
}

impl Default for CacheLimits {
    fn default() -> Self {
        Self {
            key_health_interval_ms: 30_000,
            max_disconnect_seconds: 300,
        }
    }
}

impl CacheLimits {
    /// The defaults, or `KISEKI_KEY_HEALTH_INTERVAL_MS` and
    /// `KISEKI_MAX_DISCONNECT_SECONDS` where those ask for less. They never
    /// lengthen a limit: that would keep plaintext past the bound the
    /// cluster promises its tenants.
    #[must_use]
    pub fn from_env() -> Self {
        let read = |name| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
        Self::default().shortened(
            read("KISEKI_KEY_HEALTH_INTERVAL_MS"),
            read("KISEKI_MAX_DISCONNECT_SECONDS"),
        )
    }

    fn shortened(self, interval_ms: Option<u64>, disconnect_s: Option<u64>) -> Self {
        let shorter = |own: u64, asked: Option<u64>| asked.map_or(own, |a| a.clamp(1, own));
        Self {
            key_health_interval_ms: shorter(self.key_health_interval_ms, interval_ms),
            max_disconnect_seconds: shorter(self.max_disconnect_seconds, disconnect_s),
        }
    }
}

/// Holds a tenant's plaintext on a client.
pub trait PlaintextCache: Send + Sync + 'static {
    /// Drop all plaintext and serve none until [`Self::resume`]. Called
    /// again for as long as the reason lasts. `destroyed`: the key is gone
    /// for good. May block.
    fn wipe(&self, destroyed: bool);
    /// The key was confirmed again after a wipe that was not final.
    fn resume(&self);
}

/// How long the cache may go on, from the last healthy answer.
struct Lease {
    /// When the question was asked that got the last healthy answer, less
    /// the age of that answer. `None`: there was no such answer yet.
    asked: Option<Instant>,
    bound_ms: u64,
}

impl Lease {
    fn new(limits: CacheLimits, asked: Option<Instant>) -> Self {
        Self {
            asked,
            bound_ms: shred_detection_latency_bound_ms(
                limits.key_health_interval_ms,
                limits.max_disconnect_seconds,
            ),
        }
    }

    /// The first instant at which [`Self::must_wipe`] holds with no answer.
    fn ends(&self) -> Option<Instant> {
        self.asked
            .map(|at| at + Duration::from_millis(self.bound_ms.saturating_add(1)))
    }

    fn must_wipe(&self, health: u8, now: Instant) -> bool {
        let elapsed = self.asked.map_or(u64::MAX, |at| {
            u64::try_from(now.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)
        });
        key_health_requires_cache_wipe(health)
            || disconnect_requires_cache_wipe(elapsed, self.bound_ms)
    }
}

/// How long an answer may take while the cache is closed, whatever the
/// interval. Each wipe closes the connections, so the question may need a new
/// one first, and with less time than that takes the cache never opened again.
const REOPEN_LIMIT: Duration = Duration::from_secs(10);

/// Asks once, for at most ten seconds or one interval. The instant from which a cache may
/// be kept, or `None` if the key is not confirmed.
pub async fn first_answer<F, Fut>(ask: F, limits: CacheLimits) -> Option<Instant>
where
    F: Fn() -> Fut + Send,
    Fut: Future<Output = Result<TenantKeyState, GatewayError>> + Send,
{
    let asked = Instant::now();
    let limit = Duration::from_millis(limits.key_health_interval_ms.min(10_000));
    match tokio::time::timeout(limit, ask()).await {
        Ok(Ok(TenantKeyState::Healthy { age })) => asked.checked_sub(age),
        _ => None,
    }
}

/// Keep `cache` within I-CC12 for as long as the returned future is polled.
/// `ask` puts the question to the gateway. `confirmed` is what
/// [`first_answer`] returned; without it the cache must refuse from the
/// start, and [`PlaintextCache::resume`] opens it.
pub async fn watch<F, Fut>(
    ask: F,
    limits: CacheLimits,
    cache: Arc<dyn PlaintextCache>,
    confirmed: Option<Instant>,
) where
    F: Fn() -> Fut + Send,
    Fut: Future<Output = Result<TenantKeyState, GatewayError>> + Send,
{
    let interval = Duration::from_millis(limits.key_health_interval_ms.max(1));
    let mut lease = Lease::new(limits, confirmed);
    let mut wiped = confirmed.is_none();
    let mut destroyed = false;
    loop {
        let asked = Instant::now();
        // An answer may take as long as it likes, but not past the point
        // where the cache has to go without one.
        let due = |lease: &Lease, wiped: bool| {
            let next = asked + interval;
            match lease.ends() {
                Some(ends) if !wiped => next.min(ends),
                _ => next,
            }
        };
        let mut limit = due(&lease, wiped);
        if wiped && !destroyed {
            limit = limit.max(asked + REOPEN_LIMIT);
        }
        let health = match tokio::time::timeout_at(limit, ask()).await {
            Ok(Ok(TenantKeyState::Healthy { age })) => {
                if let Some(at) = asked.checked_sub(age) {
                    lease.asked = lease.asked.max(Some(at));
                }
                KEY_HEALTH_HEALTHY
            }
            Ok(Ok(TenantKeyState::Destroyed)) => {
                destroyed = true;
                KEY_HEALTH_DESTROYED
            }
            Ok(Err(e)) => {
                tracing::debug!(error = %e, "no answer about the tenant's key");
                KEY_HEALTH_UNREACHABLE
            }
            Err(_) => KEY_HEALTH_UNREACHABLE,
        };
        // Destroyed is final, whatever a later answer says.
        let health = if destroyed {
            KEY_HEALTH_DESTROYED
        } else {
            health
        };
        if lease.must_wipe(health, Instant::now()) {
            if !wiped {
                tracing::warn!(
                    destroyed,
                    "dropping the tenant's cached plaintext (I-CC12): its key is {}",
                    if destroyed {
                        "destroyed"
                    } else {
                        "not confirmed"
                    },
                );
            }
            wiped = true;
            let cache = Arc::clone(&cache);
            if let Err(e) = tokio::task::spawn_blocking(move || cache.wipe(destroyed)).await {
                tracing::error!(error = %e, "the cache wipe failed; it is tried again");
            }
        } else if wiped {
            tracing::info!("the tenant's key is confirmed again; the cache resumes");
            wiped = false;
            cache.resume();
        }
        tokio::time::sleep_until(due(&lease, wiped)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Seen(Mutex<Vec<(&'static str, Duration)>>, Mutex<Option<Instant>>);

    impl Seen {
        fn note(&self, what: &'static str) {
            let start = self.1.lock().unwrap().unwrap();
            self.0.lock().unwrap().push((what, start.elapsed()));
        }
        fn first(&self, what: &str) -> Option<Duration> {
            let seen = self.0.lock().unwrap();
            seen.iter().find(|(w, _)| *w == what).map(|(_, t)| *t)
        }
    }

    impl PlaintextCache for Seen {
        fn wipe(&self, destroyed: bool) {
            self.note(if destroyed {
                "destroyed"
            } else {
                "unconfirmed"
            });
        }
        fn resume(&self) {
            self.note("resumed");
        }
    }

    const LIMITS: CacheLimits = CacheLimits {
        key_health_interval_ms: 30_000,
        max_disconnect_seconds: 300,
    };
    const S: Duration = Duration::from_secs(1);

    /// Run the watch for `run` of paused time; `answer` gets the time since
    /// the start, and `None` never answers.
    async fn run(
        run: Duration,
        answer: impl Fn(Duration) -> Answer + Send + Sync + 'static,
    ) -> Arc<Seen> {
        let seen = Arc::new(Seen::default());
        let start = Instant::now();
        *seen.1.lock().unwrap() = Some(start);
        let ask = || {
            let a = answer(start.elapsed());
            async move {
                match a {
                    Some(a) => a,
                    None => std::future::pending().await,
                }
            }
        };
        let cache: Arc<dyn PlaintextCache> = Arc::clone(&seen) as _;
        let confirmed = first_answer(&ask, LIMITS).await;
        let _ = tokio::time::timeout(run, watch(ask, LIMITS, cache, confirmed)).await;
        seen
    }

    type Answer = Option<Result<TenantKeyState, GatewayError>>;

    #[allow(clippy::unnecessary_wraps)] // `None` is "no answer"
    fn healthy(age: Duration) -> Answer {
        Some(Ok(TenantKeyState::Healthy { age }))
    }
    #[allow(clippy::unnecessary_wraps)]
    fn down() -> Answer {
        Some(Err(GatewayError::ServiceUnavailable("down".into())))
    }

    #[tokio::test(start_paused = true)]
    async fn a_healthy_key_keeps_the_cache() {
        let seen = run(3600 * S, |_| healthy(Duration::ZERO)).await;
        assert!(seen.0.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_destroyed_key_wipes_within_one_interval_and_for_good() {
        let seen = run(1000 * S, |t| {
            if (100 * S..200 * S).contains(&t) {
                Some(Ok(TenantKeyState::Destroyed))
            } else {
                healthy(Duration::ZERO)
            }
        })
        .await;
        assert!(seen.first("destroyed").unwrap() <= 130 * S);
        assert_eq!(seen.first("resumed"), None);
    }

    /// I-CC6: kept through a short cut, gone after a long one, and back once
    /// the key is confirmed.
    #[tokio::test(start_paused = true)]
    async fn a_client_that_is_cut_off_wipes_at_its_limit() {
        for hang in [false, true] {
            let seen = run(1000 * S, move |t| match t.as_secs() {
                0..100 | 600.. => healthy(Duration::ZERO),
                _ if hang => None,
                _ => down(),
            })
            .await;
            // The last healthy answer was asked for at 90 s.
            let at = seen.first("unconfirmed").unwrap();
            assert!(at > 390 * S && at < 391 * S, "hang={hang}: wiped at {at:?}");
            let back = seen.first("resumed").unwrap();
            assert!(back >= 600 * S && back < 631 * S, "back at {back:?}");
        }
        let seen = run(1000 * S, |t| match t.as_secs() {
            100..380 => down(),
            _ => healthy(Duration::ZERO),
        })
        .await;
        assert!(seen.0.lock().unwrap().is_empty(), "wiped after a short cut");
    }

    /// A tenant may be shredded before the mount, out of the gateway's
    /// sight. Without one healthy answer nothing is ever served.
    #[tokio::test(start_paused = true)]
    async fn an_unconfirmed_key_opens_nothing_until_it_is_confirmed() {
        let seen = run(1000 * S, |t| match t.as_secs() {
            0..200 => down(),
            _ => healthy(Duration::ZERO),
        })
        .await;
        assert_eq!(seen.first("unconfirmed"), Some(Duration::ZERO));
        let back = seen.first("resumed").unwrap();
        assert!(back >= 200 * S && back < 231 * S, "opened at {back:?}");
        let seen = run(1000 * S, |_| down()).await;
        assert_eq!(seen.first("resumed"), None);
    }

    /// An answer that takes longer than the interval opens the cache too.
    #[tokio::test(start_paused = true)]
    async fn a_slow_answer_opens_the_cache_again() {
        let seen = Arc::new(Seen::default());
        *seen.1.lock().unwrap() = Some(Instant::now());
        let ask = || async {
            tokio::time::sleep(5 * S).await;
            healthy(Duration::ZERO).unwrap()
        };
        let often = CacheLimits {
            key_health_interval_ms: 1000,
            ..LIMITS
        };
        let cache: Arc<dyn PlaintextCache> = Arc::clone(&seen) as _;
        let _ = tokio::time::timeout(60 * S, watch(ask, often, cache, None)).await;
        assert_eq!(seen.first("resumed"), Some(5 * S));
        assert_eq!(seen.0.lock().unwrap().len(), 1, "closed again");
    }

    /// The time counts from when the key source was asked.
    #[tokio::test(start_paused = true)]
    async fn an_old_answer_counts_for_less() {
        let seen = run(1000 * S, |t| {
            if t.is_zero() {
                healthy(Duration::ZERO)
            } else {
                healthy(t.min(299 * S) + 10 * S)
            }
        })
        .await;
        assert!(seen.first("unconfirmed").is_some());
    }

    #[test]
    fn the_environment_only_shortens_a_limit() {
        let l = LIMITS.shortened(Some(500), Some(9000));
        assert_eq!(
            (l.key_health_interval_ms, l.max_disconnect_seconds),
            (500, 300)
        );
        let l = LIMITS.shortened(None, Some(0));
        assert_eq!(
            (l.key_health_interval_ms, l.max_disconnect_seconds),
            (30_000, 1)
        );
    }
}
