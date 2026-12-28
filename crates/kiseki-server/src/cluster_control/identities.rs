//! ADR-059 D3: who shows a token, by the providers in this node's copy of the control
//! plane (`I-Acc1`).

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aws_lc_rs::digest;
use kiseki_common::ids::OrgId;
use kiseki_common::rights::Identity;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_control::idp::providers::{Providers, Under};
use kiseki_control::idp::{Refused, Vouched};
use kiseki_gateway::mem_gateway::rights::NoIdentity;
use parking_lot::Mutex;
use tokio::time::Instant;
use uuid::Uuid;

use super::current::MAX_AGE;
use super::rights::{unavailable, KeptRights};
use super::tickets::ServiceKeys;

/// A signing key that this node does not know is asked about at most this often for each
/// tenant: anybody of the tenant can make up its id.
const ASK_EVERY: Duration = Duration::from_secs(5);

/// What the checks that are remembered for one tenant may take in memory, in bytes: some
/// 7,000 identities with a few groups. A tenant fills its own share and nobody else's.
const MAX_REMEMBERED: usize = 4 * 1024 * 1024;

/// A token that held, and under what.
pub(super) struct Held {
    pub(super) who: Vouched,
    pub(super) under: Under,
}

impl Held {
    /// About what it takes, with what the allocator adds to each text.
    fn weight(&self) -> usize {
        let text = |text: &String| size_of::<String>() + 16 + text.capacity().max(16);
        let Identity {
            issuer,
            subject,
            groups,
        } = &self.who.identity;
        let texts = [issuer, subject, &self.who.key, &self.under.issuer];
        let texts = texts
            .into_iter()
            .chain(groups.said().into_iter().flatten())
            .map(text)
            .sum::<usize>();
        size_of::<Self>() + 64 + texts
    }
}

/// The tokens that held for one tenant, by their SHA-256.
#[derive(Default)]
struct Tokens {
    held: HashMap<[u8; 32], Arc<Held>>,
    weight: usize,
}

impl Tokens {
    fn remove(&mut self, shown: &[u8; 32]) -> Option<Arc<Held>> {
        let gone = self.held.remove(shown)?;
        self.weight -= gone.weight();
        Some(gone)
    }
}

/// A question about signing keys: when it was put, and whether there was an answer.
type Asked = Arc<tokio::sync::Mutex<Option<(Instant, bool)>>>;

/// The last question of each tenant.
type Questions = Mutex<HashMap<OrgId, Asked>>;

/// Puts `question` for a tenant if the last one was a while ago. Whether it was answered,
/// and put after `came`: else something may be missing that was there before that.
async fn ask(
    questions: &Questions,
    tenant: OrgId,
    came: Instant,
    question: impl Future<Output = bool>,
) -> bool {
    let asked = {
        let mut questions = questions.lock();
        Arc::clone(questions.entry(tenant).or_default())
    };
    // Whoever comes while somebody asks waits for the answer.
    let mut asked = asked.lock().await;
    // One that was put while this one waited is its answer, however long that took.
    if asked.is_none_or(|(at, _)| at < came && at.elapsed() >= ASK_EVERY) {
        // Before the answer: a client that goes away does not make the next one ask again.
        let at = Instant::now();
        *asked = Some((at, false));
        *asked = Some((at, question.await));
    }
    asked.is_some_and(|(at, answered)| answered && at >= came)
}

/// What this node remembers so that it need not check a signature for each request.
/// Nothing in it counts longer than what it was derived from. Every request with a token
/// takes these locks, so nothing is copied or freed while one is held.
#[derive(Default)]
pub(super) struct Remembered {
    /// The providers as the change with this id made them.
    providers: Mutex<HashMap<OrgId, (Uuid, Arc<Providers>)>>,
    /// What Kerberos tickets are opened with, as that change left it or a later one.
    services: Mutex<HashMap<OrgId, (Uuid, Arc<ServiceKeys>)>>,
    /// Those that did not hold are not remembered.
    tokens: Mutex<HashMap<OrgId, Tokens>>,
    /// Whether this node's copy of the control plane is the present one.
    asked: Questions,
    /// Whether the control plane has the keys that the providers publish now.
    published: Questions,
}

impl Remembered {
    fn who(
        &self,
        tenant: OrgId,
        shown: &[u8; 32],
        providers: &Providers,
        now: u64,
    ) -> Option<Arc<Held>> {
        let mut tokens = self.tokens.lock();
        let of = tokens.get_mut(&tenant)?;
        let held = Arc::clone(of.held.get(shown)?);
        let holds = now < held.who.expires && providers.still_counts(&held.under);
        if !holds {
            of.remove(shown);
        }
        drop(tokens);
        holds.then_some(held)
    }

    fn keep(&self, tenant: OrgId, shown: [u8; 32], held: Arc<Held>) {
        let weight = held.weight();
        let mut tokens = self.tokens.lock();
        let of = tokens.entry(tenant).or_default();
        let same = of.remove(&shown);
        let full = of.weight + weight > MAX_REMEMBERED;
        let old = full.then(|| std::mem::take(of));
        of.weight += weight;
        of.held.insert(shown, held);
        drop(tokens);
        drop((same, old));
    }

    /// Of how many tenants a question is remembered.
    #[cfg(test)]
    pub(super) fn asked_about(&self) -> usize {
        self.asked.lock().len() + self.published.lock().len()
    }

    /// Of how many tenants something is remembered that was read with their key.
    #[cfg(test)]
    pub(super) fn opened(&self) -> usize {
        self.providers.lock().len() + self.services.lock().len() + self.tokens.lock().len()
    }

    fn forget(&self, tenant: OrgId) {
        let providers = self.providers.lock().remove(&tenant);
        let services = self.services.lock().remove(&tenant);
        let tokens = self.tokens.lock().remove(&tenant);
        drop((providers, services, tokens));
    }
}

fn hash(token: &str) -> [u8; 32] {
    let made = digest::digest(&digest::SHA256, token.as_bytes());
    let mut hash = [0; 32];
    hash.copy_from_slice(made.as_ref());
    hash
}

impl KeptRights {
    /// Nothing that was read with the key of `tenant` stays when that is destroyed.
    pub(super) fn forget(&self, tenant: OrgId) {
        self.remembered.forget(tenant);
    }

    /// The providers of `tenant` as this node's copy has them. `None`: it never had one.
    pub(super) async fn providers_now(
        &self,
        tenant: OrgId,
    ) -> Result<Option<Arc<Providers>>, NoIdentity> {
        let opened = self.providers_and_change(tenant).await?;
        Ok(opened.map(|(_, providers)| providers))
    }

    /// The same, and what opens Kerberos tickets.
    pub(super) async fn with_service_keys(
        &self,
        tenant: OrgId,
    ) -> Result<Option<(Arc<Providers>, Arc<ServiceKeys>)>, NoIdentity> {
        // First: each change of the keys comes with one of the providers, so that these keys are
        // not older than the providers.
        let Some((change, providers)) = self.providers_and_change(tenant).await? else {
            return Ok(None);
        };
        if let Some((of, services)) = self.remembered.services.lock().get(&tenant) {
            if *of == change {
                return Ok(Some((providers, Arc::clone(services))));
            }
        }
        let state = self.copy.recent(MAX_AGE).await;
        let state = state.map_err(|_| NoIdentity::Unavailable)?;
        let services = self.services(&state, tenant).await.map_err(|e| {
            unavailable(tenant, None, e);
            NoIdentity::Unavailable
        })?;
        let services = Arc::new(ServiceKeys::of(&services));
        let mut opened = self.remembered.services.lock();
        opened.insert(tenant, (change, Arc::clone(&services)));
        Ok(Some((providers, services)))
    }

    async fn providers_and_change(
        &self,
        tenant: OrgId,
    ) -> Result<Option<(Uuid, Arc<Providers>)>, NoIdentity> {
        let state = self.copy.recent(MAX_AGE).await;
        let state = state.map_err(|_| NoIdentity::Unavailable)?;
        let Some(sealed) = state.tenant_providers(tenant).await else {
            return Ok(None);
        };
        // Asked each time: a tenant whose keys were destroyed has no identities.
        let unread = |e| {
            unavailable(tenant, None, e);
            NoIdentity::Unavailable
        };
        let key = self.keys.name_key(tenant).await;
        if matches!(key, Err(DeltaCodecError::TenantShredded)) {
            self.forget(tenant);
        }
        let key = key.map_err(|e| unread(e.into()))?;
        let change = sealed.set_by();
        if let Some((of, providers)) = self.remembered.providers.lock().get(&tenant) {
            if *of == change {
                return Ok(Some((change, Arc::clone(providers))));
            }
        }
        let providers = sealed.open_providers::<Providers>(tenant, key.as_ref());
        let providers = Arc::new(providers.map_err(unread)?);
        let mut opened = self.remembered.providers.lock();
        opened.insert(tenant, (change, Arc::clone(&providers)));
        Ok(Some((change, providers)))
    }

    /// What this node's copy says of `token`, whose hash is `shown`.
    async fn look(
        &self,
        tenant: OrgId,
        token: &str,
        shown: &[u8; 32],
        now: impl Fn() -> u64,
    ) -> Result<Result<Arc<Held>, Refused>, NoIdentity> {
        let Some(providers) = self.providers_now(tenant).await? else {
            return Ok(Err(Refused::UnknownIssuer));
        };
        // After the last wait: the token can run out during one.
        let now = now();
        if let Some(who) = self.remembered.who(tenant, shown, &providers, now) {
            return Ok(Ok(who));
        }
        Ok(providers.vouched(token, now).map(|(who, under)| {
            let held = Arc::new(Held { who, under });
            self.remembered.keep(tenant, *shown, Arc::clone(&held));
            held
        }))
    }

    /// Who shows `token` to `tenant`. `now` tells the time in seconds of Unix time.
    pub(super) async fn who_shows(
        &self,
        tenant: OrgId,
        token: &str,
        now: impl Fn() -> u64,
    ) -> Result<Identity, NoIdentity> {
        let held = self.vouched_for(tenant, token, false, now).await?;
        Ok(held.who.identity.clone())
    }

    /// The same, with what that rests on. `heard`: this node's copy was confirmed since the
    /// request came, so what is not in it is not there.
    pub(super) async fn vouched_for(
        &self,
        tenant: OrgId,
        token: &str,
        heard: bool,
        now: impl Fn() -> u64,
    ) -> Result<Arc<Held>, NoIdentity> {
        let came = Instant::now();
        let shown = hash(token);
        let new = |found: &Result<Arc<Held>, Refused>| {
            matches!(found, Err(Refused::UnknownIssuer | Refused::UnknownKey))
        };
        let mut found = self.look(tenant, token, &shown, &now).await?;
        let mut sure = true;
        if !heard && new(&found) {
            let current = async { self.copy.confirm_now().await.is_ok() };
            sure = ask(&self.remembered.asked, tenant, came, current).await;
            found = self.look(tenant, token, &shown, &now).await?;
        }
        if let (Err(Refused::UnknownKey), Some(leader)) = (&found, self.fetching()) {
            let published = async {
                let fetched = leader.refresh(tenant).await;
                self.copy.confirm_now().await.is_ok() && fetched
            };
            sure = ask(&self.remembered.published, tenant, came, published).await;
            found = self.look(tenant, token, &shown, &now).await?;
        }
        if new(&found) && !sure {
            // It may be a good one that this node has not heard of.
            return Err(NoIdentity::Unavailable);
        }
        found.map_err(|why| NoIdentity::Refused(why.to_string()))
    }
}

#[cfg(test)]
pub(super) mod tests;
