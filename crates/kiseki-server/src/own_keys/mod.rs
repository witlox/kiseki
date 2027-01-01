//! Keys of a tenant that has a key of its own (ADR-028, "As built"): the key group gives one half
//! of each, and the tenant's provider opens the share that is the other.

#[cfg(test)]
mod fake_vault;
mod filling;
pub mod known;
mod vault;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kiseki_common::ids::OrgId;
use kiseki_common::locks::LockOrDie as _;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_crypto::keys::LockedSecret32;
use kiseki_crypto::own_key;
use kiseki_gateway::tenant_key_cache::TenantKeyMaterial;
use kiseki_keymanager::own_key::{Config, Share};
use kiseki_keymanager::provider::CircuitBreaker;
use kiseki_keymanager::tenant_keys::TenantKeys;
use tokio::time::Instant;
use uuid::Uuid;

pub use filling::Filling;
pub use vault::Vault;

/// A login with what follows it.
const IN_ALL: Duration = Duration::from_secs(5);
/// So long a share serves who asks next.
const SHARE_SERVES: Duration = Duration::from_secs(2);
/// And so long a failure.
const FAILURE_SERVES: Duration = Duration::from_secs(1);
/// So many requests wait for one tenant's provider.
const MAY_WAIT: usize = 256;
/// After so many failures in a row the provider is left alone (`I-K16`).
const FAILURES: u32 = 5;
/// For so many seconds.
const LEFT_ALONE_S: u64 = 30;
/// Who has not asked for so long does without the key.
const STILL_NEEDED: Duration = Duration::from_secs(300);
/// A tenant whose keys cannot be used: the key group is asked for it so often.
const ASK_AGAIN: Duration = Duration::from_secs(1);
/// Before a node serves anybody, all providers together get so much time.
pub const AT_START: Duration = Duration::from_secs(30);

/// Why a provider did not open or wrap a share. It names neither an address nor a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Failure {
    /// Not among `KISEKI_KMS_HOSTS`.
    #[error("the operator of the cluster does not permit the host")]
    NotPermitted,
    /// It logs in with one.
    #[error("this node has no certificate to log in with")]
    NoCertificate,
    /// What the tenant gave to check the provider's certificate with.
    #[error("the authority is no certificate")]
    Authority,
    /// None, or none over a trusted connection.
    #[error("no answer: {0}")]
    NoAnswer(&'static str),
    /// A standby node may send one.
    #[error("the provider sent a redirect, which is not followed")]
    Redirect,
    /// Another answer than 200.
    #[error("the answer was {0}")]
    Status(u16),
    /// More than is read.
    #[error("the answer is longer than 64 KiB")]
    TooLong,
    /// Not what the Transit engine answers.
    #[error("the answer cannot be read")]
    Unreadable,
    /// The share is another one, or none at all.
    #[error("what the provider opened is not the tenant's share")]
    NotTheShare,
    /// It opens a share also with other associated data.
    #[error(
        "the key does not heed associated data: it needs a type that does, such as aes256-gcm96"
    )]
    NotBound,
    /// The breaker is open.
    #[error("the provider failed {FAILURES} times in a row and is left alone for a while")]
    LeftAlone,
    /// See [`MAY_WAIT`].
    #[error("too many requests wait for the provider")]
    TooMany,
    /// See [`AT_START`].
    #[error("the node is starting, and leaves providers alone that failed or took its time")]
    Starting,
    /// It has nothing to do with the provider.
    #[error("a key could not be derived")]
    Derivation,
}

/// What the key group keeps to tell `share` from any other.
fn check_of(tenant: OrgId, share: &[u8; 32]) -> Result<[u8; 32], Failure> {
    own_key::check(share, tenant.0.as_bytes()).map_err(|_| Failure::Derivation)
}

/// Opens a share.
#[async_trait::async_trait]
pub trait Opens: Send + Sync {
    /// The share of `tenant`, which is the one that `share.check` tells.
    async fn open(
        &self,
        tenant: OrgId,
        config: &Config,
        share: &Share,
    ) -> Result<LockedSecret32, Failure>;

    /// Drop what is kept to ask for `tenant`.
    fn forget(&self, _tenant: OrgId) {}

    /// Drop what is too old to ask with.
    fn tidy(&self) {}
}

#[async_trait::async_trait]
impl Opens for Vault {
    async fn open(
        &self,
        tenant: OrgId,
        config: &Config,
        share: &Share,
    ) -> Result<LockedSecret32, Failure> {
        Self::open(self, tenant, config, share).await
    }

    fn forget(&self, tenant: OrgId) {
        Self::forget(self, tenant);
    }

    fn tidy(&self) {
        Self::tidy(self);
    }
}

/// What the operator of the cluster permits: nothing if `hosts` names none.
///
/// # Errors
/// What in `hosts` is no host.
pub fn permitted(hosts: &str) -> Result<Option<crate::idp_fetch::Hosts>, String> {
    let hosts = crate::idp_fetch::Hosts::parse(hosts);
    let hosts =
        hosts.map_err(|part| format!("KISEKI_KMS_HOSTS: {part:?} is not host or host:port"))?;
    Ok((!hosts.is_none()).then_some(hosts))
}

/// How the last question to a tenant's provider ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ended {
    /// Of the proposal whose configuration was in force.
    pub config: Uuid,
    /// When, by this node's clock.
    pub at_ms: u64,
    /// How.
    pub how: Result<(), Failure>,
}

struct Last {
    asked: Instant,
    answered: Instant,
    answer: Result<Arc<LockedSecret32>, Failure>,
}

/// One configuration of a tenant. A new one begins anew.
struct Asked {
    config: Uuid,
    breaker: CircuitBreaker,
    last: Option<Last>,
}

#[derive(Default)]
struct Waiting(AtomicUsize);

struct Place<'a>(&'a Waiting);

impl Waiting {
    fn enter(&self) -> Result<Place<'_>, Failure> {
        let place = Place(self);
        // Itself too, which is why the place is taken first.
        let before = self.0.fetch_add(1, Ordering::Relaxed);
        (before < MAY_WAIT).then_some(place).ok_or(Failure::TooMany)
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0 .0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A tenant whose provider fails.
#[derive(Clone, Copy)]
struct Without {
    since: Instant,
    /// When somebody last needed a key.
    asked: Instant,
}

#[derive(Default)]
struct OfTenant {
    waiting: Waiting,
    /// Held while the provider is asked: one question at a time.
    asked: Arc<tokio::sync::Mutex<Option<Asked>>>,
    ended: Mutex<Option<Ended>>,
    without: Mutex<Option<Without>>,
    /// Its keys could not be used: when the key group may be asked for them again.
    ask_again: Mutex<Option<Instant>>,
}

/// Opens the shares of all tenants that have a key of their own, each apart from the others.
pub struct OwnKeys {
    opens: Arc<dyn Opens>,
    tenants: Mutex<HashMap<OrgId, Arc<OfTenant>>>,
    /// The breakers count seconds from here, by a clock that only goes forward.
    began: Instant,
    gauges: Gauges,
    /// Until when providers are asked while the node starts.
    starting: Mutex<Option<Instant>>,
}

pub(crate) fn now_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl OwnKeys {
    /// Ask `opens`.
    #[must_use]
    pub fn new(opens: Arc<dyn Opens>, gauges: Gauges) -> Self {
        Self {
            opens,
            tenants: Mutex::default(),
            began: Instant::now(),
            gauges,
            starting: Mutex::default(),
        }
    }

    /// From here to [`Self::has_started`] all providers together get [`AT_START`].
    pub fn starts(&self) {
        let until = Instant::now() + AT_START;
        *self.starting.lock().lock_or_die("own_keys.starting") = Some(until);
    }

    fn is_starting(&self) -> bool {
        let starting = self.starting.lock().lock_or_die("own_keys.starting");
        starting.is_some()
    }

    /// The node serves now.
    pub fn has_started(&self) {
        *self.starting.lock().lock_or_die("own_keys.starting") = None;
    }

    /// Whether the key group is asked for `tenant` now. While its keys cannot be used, one of those
    /// who need them asks it each second, so that a shred is still heard; what all others do would
    /// be work for the keyservers, which all tenants share.
    #[must_use]
    pub fn asks(&self, tenant: OrgId) -> bool {
        let all = self.tenants.lock().lock_or_die("own_keys.tenants");
        let Some(of) = all.get(&tenant) else {
            return true;
        };
        let mut again = of.ask_again.lock().lock_or_die("own_keys.ask_again");
        let now = Instant::now();
        match *again {
            Some(at) if now < at => false,
            Some(_) => {
                *again = Some(now + ASK_AGAIN);
                true
            }
            None => true,
        }
    }

    /// Whether the keys of `tenant` can be used, for [`Self::asks`].
    pub fn can_use(&self, tenant: OrgId, can: bool) {
        let again = (!can).then(|| Instant::now() + ASK_AGAIN);
        // Most tenants have no key of their own, and nothing is kept of them.
        let mut all = self.tenants.lock().lock_or_die("own_keys.tenants");
        let of = match again {
            Some(_) => Some(Arc::clone(all.entry(tenant).or_default())),
            None => all.get(&tenant).cloned(),
        };
        drop(all);
        if let Some(of) = of {
            *of.ask_again.lock().lock_or_die("own_keys.ask_again") = again;
        }
    }

    /// How long a question may take now.
    fn within(&self) -> Result<Duration, Failure> {
        let Some(until) = *self.starting.lock().lock_or_die("own_keys.starting") else {
            return Ok(IN_ALL);
        };
        let left = until.saturating_duration_since(Instant::now());
        (left > Duration::ZERO)
            .then_some(left.min(IN_ALL))
            .ok_or(Failure::Starting)
    }

    fn of(&self, tenant: OrgId) -> Arc<OfTenant> {
        let mut all = self.tenants.lock().lock_or_die("own_keys.tenants");
        Arc::clone(all.entry(tenant).or_default())
    }

    /// The keys that `halves` are halves of.
    ///
    /// # Errors
    /// `KeyUnavailable`, whatever the reason: a key that is destroyed, a withdrawn right and a
    /// dead network look alike.
    pub async fn whole(&self, halves: &TenantKeys) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let unavailable = DeltaCodecError::KeyUnavailable;
        let tenant = halves.tenant();
        let began = Instant::now();
        let (share, asked) = self.share(halves).await.map_err(|why| {
            tracing::debug!(tenant = %tenant.0, %why, "the tenant's own key is not there");
            unavailable
        })?;
        let id = tenant.0.as_bytes();
        let half = halves.unwrap_root().map_err(|e| {
            tracing::error!(tenant = %tenant.0, error = %e, "the half of a tenant's root does not open");
            unavailable
        })?;
        let root = own_key::root(&half, share.as_bytes(), id).map_err(|_| unavailable)?;
        let keks = halves.keks().map(|(epoch, half)| {
            let kek = own_key::kek(half, share.as_bytes(), id, epoch);
            kek.map(|kek| (epoch, kek))
        });
        let keks = keks.collect::<Result<Vec<_>, _>>();
        let keks = keks.map_err(|_| unavailable)?;
        let whole = TenantKeyMaterial::from_parts(keks.iter().map(|(e, k)| (*e, &**k)), &root)?;
        Ok(whole.of_own_key(began.saturating_duration_since(asked)))
    }

    /// The share, and when the provider was asked for it.
    async fn share(&self, halves: &TenantKeys) -> Result<(Arc<LockedSecret32>, Instant), Failure> {
        let (tenant, own) = (halves.tenant(), halves.own().ok_or(Failure::Derivation)?);
        let came = Instant::now();
        let of = self.of(tenant);
        let _place = of.waiting.enter()?;
        let mut now = Arc::clone(&of.asked).lock_owned().await;
        if now.as_ref().is_none_or(|now| now.config != own.id) {
            *now = Some(Asked {
                config: own.id,
                breaker: CircuitBreaker::new(FAILURES, LEFT_ALONE_S),
                last: None,
            });
        }
        let Some(here) = now.as_mut() else {
            return Err(Failure::Derivation);
        };
        if let Some(last) = &here.last {
            let serves = match &last.answer {
                Ok(_) => last.asked.elapsed() < SHARE_SERVES,
                Err(_) => last.answered.elapsed() < FAILURE_SERVES,
            };
            // Who came while it was asked shares the answer, however long that took.
            if serves || last.answered >= came {
                return last.answer.clone().map(|share| (share, last.asked));
            }
        }
        // While the node starts, one that failed gets no more of the time that is for all.
        if self.is_starting() && of.failed_with(own.id) {
            return Err(Failure::Starting);
        }
        if !here.breaker.allow_request(self.began.elapsed().as_secs()) {
            of.still_without();
            return Err(Failure::LeftAlone);
        }
        let within = self.within()?;
        let (opens, began) = (Arc::clone(&self.opens), self.began);
        let (config, share) = (own.config.clone(), own.share.clone());
        let (id, told, counts) = (own.id, Arc::clone(&of), self.gauges.asked.clone());
        // In a task of its own: a question that has begun is finished, also if who asked goes.
        let question = tokio::spawn(async move {
            let asked = Instant::now();
            let answer = tokio::time::timeout(within, opens.open(tenant, &config, &share)).await;
            let answer = answer.unwrap_or(Err(Failure::NoAnswer("it took too long")));
            let answer = answer.map(Arc::new);
            let answered = Instant::now();
            let how = answer.as_ref().map(drop).map_err(|why| *why);
            told.note(tenant, id, how);
            counts.with_label_values(&[outcome(how)]).inc();
            if let Some(here) = now.as_mut() {
                if how.is_ok() {
                    here.breaker.record_success();
                } else {
                    // Rounded up, so that it is never less than the whole time.
                    let at = began.elapsed().as_secs() + 1;
                    here.breaker.record_failure(at);
                }
                here.last = Some(Last {
                    asked,
                    answered,
                    answer: answer.clone(),
                });
            }
            drop(now);
            if answer.is_ok() {
                forget_soon(&told.asked, answered);
            }
            answer.map(|share| (share, asked))
        });
        // It ends otherwise only with the program.
        question
            .await
            .unwrap_or(Err(Failure::NoAnswer("it broke off")))
    }

    /// How the last question for `tenant` ended.
    #[must_use]
    pub fn last(&self, tenant: OrgId) -> Option<Ended> {
        let all = self.tenants.lock().lock_or_die("own_keys.tenants");
        let of = all.get(&tenant)?;
        let ended = *of.ended.lock().lock_or_die("own_keys.ended");
        ended
    }

    /// Its keys are destroyed, so its provider is not asked any more.
    pub fn forget(&self, tenant: OrgId) {
        let mut all = self.tenants.lock().lock_or_die("own_keys.tenants");
        all.remove(&tenant);
        drop(all);
        self.opens.forget(tenant);
    }

    /// For how long the provider has failed that has failed longest, of those that are needed.
    #[must_use]
    pub fn longest_without(&self) -> Duration {
        let all = self.tenants.lock().lock_or_die("own_keys.tenants");
        let without = all.values();
        let without = without.filter_map(|of| *of.without.lock().lock_or_die("own_keys.without"));
        let needed = without.filter(|without| without.asked.elapsed() < STILL_NEEDED);
        let since = needed.map(|without| without.since).min();
        since.map_or(Duration::ZERO, |since| since.elapsed())
    }

    /// Say [`Self::longest_without`] until the program ends.
    pub async fn watch(self: Arc<Self>) {
        let mut every = tokio::time::interval(Duration::from_secs(5));
        loop {
            every.tick().await;
            self.opens.tidy();
            let secs = self.longest_without().as_secs();
            self.gauges
                .failing
                .set(i64::try_from(secs).unwrap_or(i64::MAX));
        }
    }
}

/// They name no tenant: which one has a key of its own is not for a dashboard. The log names it.
#[derive(Clone)]
pub struct Gauges {
    failing: prometheus::IntGauge,
    asked: prometheus::IntCounterVec,
}

impl Gauges {
    /// # Errors
    /// A name is taken.
    pub fn register(registry: &prometheus::Registry) -> Result<Self, prometheus::Error> {
        let failing = prometheus::IntGauge::new(
            "kiseki_own_key_failing_seconds",
            "For how long this node has needed the key of a tenant's own provider and not got it, the longest if there are several",
        )?;
        let about = prometheus::Opts::new(
            "kiseki_own_key_questions_total",
            "Questions of this node to tenants' key providers, by how they ended",
        );
        let asked = prometheus::IntCounterVec::new(about, &["outcome"])?;
        registry.register(Box::new(failing.clone()))?;
        registry.register(Box::new(asked.clone()))?;
        Ok(Self { failing, asked })
    }
}

/// The share is needed only to derive the keys.
fn forget_soon(asked: &Arc<tokio::sync::Mutex<Option<Asked>>>, answered: Instant) {
    let asked = Arc::downgrade(asked);
    tokio::spawn(async move {
        tokio::time::sleep(SHARE_SERVES).await;
        let Some(asked) = asked.upgrade() else { return };
        let mut now = asked.lock().await;
        if let Some(here) = now.as_mut() {
            let is_it = |last: &Last| last.answered == answered;
            if here.last.as_ref().is_some_and(is_it) {
                here.last = None;
            }
        }
    });
}

/// For the count.
fn outcome(how: Result<(), Failure>) -> &'static str {
    match how {
        Ok(()) => "opened",
        Err(Failure::NoAnswer(_) | Failure::Status(500..)) => "no_answer",
        Err(Failure::Status(_)) => "refused",
        Err(_) => "wrong",
    }
}

impl OfTenant {
    /// The last question ended with a failure, and was about `config`.
    fn failed_with(&self, config: Uuid) -> bool {
        let ended = self.ended.lock().lock_or_die("own_keys.ended");
        ended.is_some_and(|ended| ended.config == config && ended.how.is_err())
    }

    /// Somebody needs the key, and the provider is left alone.
    fn still_without(&self) {
        let mut without = self.without.lock().lock_or_die("own_keys.without");
        if let Some(without) = without.as_mut() {
            without.asked = Instant::now();
        }
    }

    fn note(&self, tenant: OrgId, config: Uuid, how: Result<(), Failure>) {
        let at_ms = now_ms();
        *self.ended.lock().lock_or_die("own_keys.ended") = Some(Ended { config, at_ms, how });
        let mut without = self.without.lock().lock_or_die("own_keys.without");
        match (how, without.is_some()) {
            (Ok(()), true) => {
                *without = None;
                tracing::info!(tenant = %tenant.0, "the tenant's own key is there again");
            }
            (Ok(()), false) => {}
            (Err(why), had) => {
                let now = Instant::now();
                let since = without.map_or(now, |without| without.since);
                *without = Some(Without { since, asked: now });
                if !had {
                    tracing::warn!(tenant = %tenant.0, %why, "the tenant's own key cannot be used: its data is not available once the keys that are here are over");
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
