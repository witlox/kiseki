//! What protects a node from who connects to its sealed link (`I-NG26`, ADR-056 L5). The decision
//! is the proven `cxi_pre_decode_dos_admitted`.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::OrgId;
use kiseki_proto::attestation::Head;
use kiseki_proto::native_gateway_kernel::cxi_pre_decode_dos_admitted;
use parking_lot::Mutex;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;

/// The settings. ADR-042 §2.4.2.1 names them.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Attempts of a source in a minute.
    pub rate: u32,
    /// So many failures one after another park a source.
    pub failures: u32,
    /// For so long.
    pub cooldown: Duration,
    /// Checks at once.
    pub workers: u32,
    /// Checks that wait beside them.
    pub queue: u32,
    /// Connections of a source with a good ticket.
    pub links: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rate: 100,
            failures: 10,
            cooldown: Duration::from_secs(60),
            workers: 16,
            queue: 64,
            links: 32,
        }
    }
}

const WINDOW: Duration = Duration::from_secs(60);
const MAX_SOURCES: usize = 100_000;

/// Why somebody is not served now, or not at all. It labels a metric.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    RateLimit,
    SourceCooldown,
    QueueFull,
    TooManyLinks,
    Oversize,
}

impl Refusal {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::RateLimit => "rate_limit",
            Self::SourceCooldown => "source_cooldown",
            Self::QueueFull => "queue_full",
            Self::TooManyLinks => "too_many_links",
            Self::Oversize => "oversize",
        }
    }
}

/// A peer's address, as it is counted: one host has all of an IPv6 /64.
#[must_use]
pub fn host(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => {
            let net = u128::from(v6) & !u128::from(u64::MAX);
            IpAddr::V6(Ipv6Addr::from(net))
        }
        v4 @ IpAddr::V4(_) => v4,
    }
}

/// From where, and with a ticket of which tenant.
type Source = (IpAddr, OrgId);

struct Seen {
    attempts: VecDeque<Instant>,
    failures: u32,
    parked_until: Option<Instant>,
    links: u32,
    last: Instant,
}

#[derive(Default)]
struct State {
    sources: HashMap<Source, Seen>,
    waiting: u32,
}

/// Who connected with a good ticket, and the checks that go on.
pub struct Sources {
    limits: Limits,
    most: usize,
    workers: Semaphore,
    state: Mutex<State>,
}

/// One connection of a source, until it is dropped.
pub(crate) struct Attempt {
    of: Arc<Sources>,
    source: Source,
    /// How many there had been before it.
    before: u32,
}

/// A place among the checks that wait.
struct Waits<'a>(&'a Sources);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        self.0.state.lock().waiting -= 1;
    }
}

impl Sources {
    /// None yet.
    #[must_use]
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            most: MAX_SOURCES,
            workers: Semaphore::new(limits.workers.max(1) as usize),
            state: Mutex::default(),
        })
    }

    /// The question of `I-NG26`, before anything is done for `head`. `before`: attempts of the
    /// source in the last minute.
    fn admits(
        &self,
        before: u32,
        is_parked: bool,
        waiting: u32,
        head: &Head,
    ) -> Result<(), Refusal> {
        let limits = &self.limits;
        let (total, chain, signature) = (head.total(), head.chain, head.signature);
        let is_admitted = cxi_pre_decode_dos_admitted(
            before,
            limits.rate,
            total,
            chain,
            signature,
            is_parked,
            waiting,
            limits.queue,
        );
        if is_admitted {
            return Ok(());
        }
        Err(if is_parked {
            Refusal::SourceCooldown
        } else if before >= limits.rate {
            Refusal::RateLimit
        } else if waiting >= limits.queue {
            Refusal::QueueFull
        } else {
            Refusal::Oversize
        })
    }

    /// Somebody at `address` presents a good ticket of `tenant`, and says how long the rest of
    /// their message is. What is refused here is no attempt.
    pub(crate) fn attempt(
        self: &Arc<Self>,
        address: IpAddr,
        tenant: OrgId,
        head: &Head,
    ) -> Result<Attempt, Refusal> {
        let source = (host(address), tenant);
        let now = Instant::now();
        let mut state = self.state.lock();
        let waiting = state.waiting;
        if !state.sources.contains_key(&source) {
            self.make_place(&mut state.sources, now)?;
        }
        let seen = state.sources.entry(source).or_insert_with(|| Seen {
            attempts: VecDeque::new(),
            failures: 0,
            parked_until: None,
            links: 0,
            last: now,
        });
        while seen.attempts.front().is_some_and(|at| now - *at >= WINDOW) {
            seen.attempts.pop_front();
        }
        let before = u32::try_from(seen.attempts.len()).unwrap_or(u32::MAX);
        let is_parked = seen.parked_until.is_some_and(|until| until > now);
        self.admits(before, is_parked, waiting, head)?;
        if seen.links >= self.limits.links {
            return Err(Refusal::TooManyLinks);
        }
        seen.attempts.push_back(now);
        seen.links += 1;
        seen.last = now;
        Ok(Attempt {
            of: Arc::clone(self),
            source,
            before,
        })
    }

    /// Forgets those of which nothing is counted any more, and if there are none, the oldest that
    /// is not parked.
    fn make_place(&self, sources: &mut HashMap<Source, Seen>, now: Instant) -> Result<(), Refusal> {
        if sources.len() < self.most {
            return Ok(());
        }
        let keep = WINDOW.max(self.limits.cooldown);
        sources.retain(|_, seen| seen.links > 0 || now - seen.last < keep);
        if sources.len() < self.most {
            return Ok(());
        }
        let may_go = sources.iter().filter(|(_, seen)| {
            seen.links == 0 && seen.parked_until.is_none_or(|until| until <= now)
        });
        let oldest = may_go.min_by_key(|(_, seen)| seen.last);
        let oldest = oldest.map(|(source, _)| *source);
        sources.remove(&oldest.ok_or(Refusal::TooManyLinks)?);
        Ok(())
    }

    /// How many checks wait.
    pub(crate) fn waiting(&self) -> u32 {
        self.state.lock().waiting
    }
}

impl Attempt {
    /// All of the message is there. The same question again, and a place for its check in the
    /// same step: others may have taken the places since. The attempts are those of the first
    /// time, or others that came since would count against this one.
    pub(crate) async fn turn(&self, head: &Head) -> Result<SemaphorePermit<'_>, Refusal> {
        let waits = {
            let mut state = self.of.state.lock();
            let now = Instant::now();
            let seen = state.sources.get(&self.source);
            let parked = seen.and_then(|seen| seen.parked_until);
            let is_parked = parked.is_some_and(|until| until > now);
            self.of
                .admits(self.before, is_parked, state.waiting, head)?;
            state.waiting += 1;
            Waits(&self.of)
        };
        let turn = self.of.workers.acquire().await;
        drop(waits);
        // Nobody closes it.
        turn.map_err(|_| Refusal::QueueFull)
    }

    /// Its message was not one, or did not hold.
    pub(crate) fn failed(&self) {
        let limits = self.of.limits;
        self.seen(|seen| {
            seen.failures += 1;
            if seen.failures >= limits.failures {
                seen.failures = 0;
                seen.parked_until = Some(Instant::now() + limits.cooldown);
            }
        });
    }

    /// It holds.
    pub(crate) fn succeeded(&self) {
        self.seen(|seen| seen.failures = 0);
    }

    fn seen(&self, change: impl FnOnce(&mut Seen)) {
        if let Some(seen) = self.of.state.lock().sources.get_mut(&self.source) {
            change(seen);
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.seen(|seen| {
            seen.links -= 1;
            seen.last = Instant::now();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEAD: Head = Head {
        chain: 1000,
        signature: 70,
        name: 60,
        issued_at_ms: 0,
        nonce: [0; 32],
    };

    fn from(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    fn tenant(n: u128) -> OrgId {
        OrgId(uuid::Uuid::from_u128(n))
    }

    fn with(change: impl FnOnce(&mut Limits)) -> Arc<Sources> {
        let mut limits = Limits::default();
        change(&mut limits);
        Sources::new(limits)
    }

    fn why<T>(asked: Result<T, Refusal>) -> Option<Refusal> {
        asked.err()
    }

    /// A hundred in a minute. What is refused does not count, so who goes on asking gets
    /// through again.
    #[tokio::test(start_paused = true)]
    async fn a_source_has_so_many_attempts_in_a_minute() {
        let sources = with(|_| {});
        for n in 0..100 {
            assert!(sources.attempt(from(1), tenant(1), &HEAD).is_ok(), "{n}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        for _ in 0..49 {
            let more = sources.attempt(from(1), tenant(1), &HEAD);
            assert_eq!(why(more), Some(Refusal::RateLimit));
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        // Another tenant on the same host, and the same one on another.
        assert!(sources.attempt(from(1), tenant(2), &HEAD).is_ok());
        assert!(sources.attempt(from(2), tenant(1), &HEAD).is_ok());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(sources.attempt(from(1), tenant(1), &HEAD).is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn who_fails_again_and_again_is_parked() {
        let sources = with(|limits| limits.failures = 3);
        let attempt = || sources.attempt(from(1), tenant(1), &HEAD);
        for fails in [true, true, false, true, true] {
            let attempt = attempt().unwrap();
            if fails {
                attempt.failed();
            } else {
                attempt.succeeded();
            }
        }
        let open = attempt().unwrap();
        attempt().unwrap().failed();
        assert_eq!(why(attempt()), Some(Refusal::SourceCooldown));
        // One that had begun before.
        assert_eq!(why(open.turn(&HEAD).await), Some(Refusal::SourceCooldown));
        assert!(sources.attempt(from(1), tenant(2), &HEAD).is_ok());
        tokio::time::sleep(Duration::from_secs(60)).await;
        attempt().unwrap().failed();
        assert!(attempt().is_ok(), "it is counted anew");
    }

    #[tokio::test]
    async fn what_is_too_long_is_not_read() {
        let sources = with(|_| {});
        let attempt = |head| why(sources.attempt(from(1), tenant(1), &head));
        for (head, wanted) in [
            (
                Head {
                    chain: 8192,
                    ..HEAD
                },
                None,
            ),
            (
                Head {
                    chain: 8193,
                    ..HEAD
                },
                Some(Refusal::Oversize),
            ),
            (
                Head {
                    signature: 128,
                    ..HEAD
                },
                None,
            ),
            (
                Head {
                    signature: 129,
                    ..HEAD
                },
                Some(Refusal::Oversize),
            ),
            (Head { name: 2000, ..HEAD }, Some(Refusal::Oversize)),
        ] {
            assert_eq!(attempt(head), wanted, "{head:?}");
        }
    }

    /// So many are checked at once, so many wait, and the next one hears it at once. Who waited
    /// has their turn then.
    #[tokio::test]
    async fn only_so_many_checks_wait() {
        let sources = with(|limits| (limits.workers, limits.queue) = (1, 2));
        let attempts: Vec<_> = (0..4)
            .map(|n| sources.attempt(from(n), tenant(1), &HEAD).unwrap())
            .collect();
        let first = attempts[0].turn(&HEAD).await.unwrap();
        assert_eq!(sources.waiting(), 0);
        let mut second = Box::pin(attempts[1].turn(&HEAD));
        let mut third = Box::pin(attempts[2].turn(&HEAD));
        assert!(futures::poll!(&mut second).is_pending());
        assert!(futures::poll!(&mut third).is_pending());
        assert_eq!(sources.waiting(), 2);
        assert_eq!(why(attempts[3].turn(&HEAD).await), Some(Refusal::QueueFull));
        let new = sources.attempt(from(9), tenant(1), &HEAD);
        assert_eq!(why(new), Some(Refusal::QueueFull));
        drop(third);
        assert_eq!(sources.waiting(), 1, "who gave up waits no more");
        drop(first);
        assert!(second.await.is_ok());
        assert_eq!(sources.waiting(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_source_has_so_many_links_and_others_do_not_use_them_up() {
        let sources = with(|limits| (limits.links, limits.rate) = (2, 4));
        let attempt = |n| sources.attempt(from(n), tenant(1), &HEAD);
        let links = (attempt(1).unwrap(), attempt(1).unwrap());
        assert_eq!(why(attempt(1)), Some(Refusal::TooManyLinks));
        assert!(attempt(2).is_ok());
        drop(links.0);
        // The rate at its second question is that of its first.
        let third = attempt(1).unwrap();
        drop(links.1);
        let _fourth = attempt(1).unwrap();
        assert_eq!(why(attempt(1)), Some(Refusal::RateLimit));
        assert!(third.turn(&HEAD).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn the_table_forgets_the_oldest_and_nobody_who_is_parked() {
        let limits = Limits {
            failures: 1,
            cooldown: Duration::from_secs(300),
            ..Limits::default()
        };
        let mut sources = Sources::new(limits);
        Arc::get_mut(&mut sources).unwrap().most = 3;
        let attempt = |n| sources.attempt(from(n), tenant(1), &HEAD);
        attempt(1).unwrap().failed();
        let open = attempt(2).unwrap();
        for n in 3..6 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(attempt(n).is_ok(), "{n}");
        }
        assert_eq!(why(attempt(1)), Some(Refusal::SourceCooldown));
        let last = attempt(5).unwrap();
        assert_eq!(why(attempt(6)), Some(Refusal::TooManyLinks));
        drop((open, last));
        // Longer than the minute, and not as long as it is parked.
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert!(attempt(7).is_ok() && attempt(8).is_ok());
        assert_eq!(why(attempt(1)), Some(Refusal::SourceCooldown));
    }

    #[test]
    fn a_host_is_counted_once() {
        let host = |text: &str| super::host(text.parse().unwrap());
        assert_eq!(host("2001:db8:1:2:3::4"), host("2001:db8:1:2:ffff::1"));
        assert_ne!(host("2001:db8:1:2::1"), host("2001:db8:1:3::1"));
        assert_eq!(host("::ffff:10.0.0.1"), host("10.0.0.1"));
        assert_ne!(host("10.0.0.1"), host("10.0.0.2"));
    }
}
