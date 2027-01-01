//! What a client asks is recorded here, once for each request, at the edge of each protocol
//! (`I-NG7`). A protocol wraps what it does for a request in [`Edge::run`]. What the request
//! turned out to be about, the gateway below says with [`saw`] and [`moved`], from wherever
//! it finds out.
//!
//! In backpressure mode the audit log has the record before anything else happens, the
//! judging of rights included, so a request that cannot be recorded gets one answer whatever
//! its rights are.

use std::cell::Cell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_audit::operations::recorder::{Ended, Need, Place, Recorder, Refused, Request};
use kiseki_audit::operations::{Operation, Outcome, Surface, Who};
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_common::rights::{Requester, Whose};

use crate::rates::{Counts, Rates};
use crate::tenant_key_cache::{TenantKeyCache, TenantKeyMaterial};

/// So long a request waits for the audit log in backpressure mode.
const WITHIN: Duration = Duration::from_secs(10);
/// In place of an identity that could not be sealed: the tenant's key is away or destroyed.
pub const NO_KEY: &str = "no-key";
/// So many identities are remembered in their sealed form.
const IDENTITIES_MAX: usize = if cfg!(test) { 2 } else { 65_536 };

/// What a tenant's records have to be like.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Demand {
    /// It is in backpressure mode: nothing is done before the audit log has a record of it.
    pub first: bool,
    /// Every read, listing and lookup is recorded. A strict tenant has that.
    pub reads: bool,
}

/// Knows it.
#[async_trait::async_trait]
pub trait Demands: Send + Sync + 'static {
    /// Of `tenant`, now.
    async fn of(&self, tenant: OrgId) -> Demand;

    /// Whether the reads, listings and lookups in `namespace` of `tenant` are recorded.
    async fn reads_in(&self, tenant: OrgId, namespace: NamespaceId) -> bool;
}

/// Who asks for what.
#[derive(Clone, Debug)]
pub struct Asked<'a> {
    /// What is asked.
    pub operation: Operation,
    /// Who asks.
    pub who: &'a Requester,
    /// What they showed: the name in a certificate, or the id of a key.
    pub principal: Arc<str>,
    /// The workflow that they say it belongs to.
    pub workflow: Option<uuid::Uuid>,
    /// The token of the lease that it is made under.
    pub token: Option<u64>,
    /// How it counts for what the tenant may ask for in a second.
    pub counts: Counts,
}

/// Why nothing was done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stopped {
    /// The tenant is in backpressure mode, and there is no record.
    NoRecord,
    /// The tenant has asked for as much as it may in this second (`I-T2`).
    TooMany,
}

impl From<Refused> for Stopped {
    fn from(_: Refused) -> Self {
        Self::NoRecord
    }
}

#[derive(Clone, Copy, Default)]
#[allow(clippy::struct_excessive_bools)] // Each can be seen beside the others
struct Seen {
    namespace: Option<NamespaceId>,
    object: Option<CompositionId>,
    bytes: u64,
    refused: bool,
    not_there: bool,
    over_quota: bool,
    took_effect: bool,
}

tokio::task_local! {
    static SEEN: Cell<Seen>;
}

/// Outside of a request it does nothing.
fn see(change: impl FnOnce(&mut Seen)) {
    let _ = SEEN.try_with(|cell| {
        let mut seen = cell.get();
        change(&mut seen);
        cell.set(seen);
    });
}

/// The request is about this namespace, and about this object if it names one that is there.
pub fn saw(namespace: NamespaceId, object: Option<CompositionId>) {
    see(|seen| {
        seen.namespace = Some(namespace);
        seen.object = object.or(seen.object);
    });
}

/// So much content went in or out.
pub fn moved(bytes: u64) {
    see(|seen| seen.bytes = seen.bytes.saturating_add(bytes));
}

/// A right is wanting. The client may be told that the thing is not there, or that the
/// request makes no sense: the record says how it was.
pub fn refused() {
    see(|seen| seen.refused = true);
}

/// What was asked for is not there, though the client is told that all is well: to remove
/// what is not there is done, over S3.
pub fn not_there() {
    see(|seen| seen.not_there = true);
}

/// The tenant's quota does not allow it (`I-T2`), and nothing was done.
pub fn over_quota() {
    see(|seen| seen.over_quota = true);
}

/// Something was changed. If the request fails after that, its record says so.
pub fn took_effect() {
    see(|seen| seen.took_effect = true);
}

/// Who asks if they show only the certificate of `tenant`.
#[must_use]
pub fn certificate_of(tenant: OrgId) -> Arc<str> {
    Arc::from(format!("tenant:{}", tenant.0))
}

/// One protocol's edge.
pub struct Edge {
    surface: Surface,
    recorder: Arc<Recorder>,
    demands: Arc<dyn Demands>,
    keys: Arc<TenantKeyCache>,
    rates: Option<Arc<Rates>>,
    /// The same one is sealed once: segments get much smaller by that.
    sealed: Mutex<HashMap<Whose, Arc<str>>>,
}

impl std::fmt::Debug for Edge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Edge({:?})", self.surface)
    }
}

/// The issuer and the subject of whoever is in a record's `identity`. `None`: `keys` do not
/// open it.
#[must_use]
pub fn opened(keys: &TenantKeyMaterial, identity: &str) -> Option<(String, String)> {
    serde_json::from_slice(&keys.open_identity(identity)?).ok()
}

impl Edge {
    /// Of `surface`.
    #[must_use]
    pub fn new(
        surface: Surface,
        recorder: Arc<Recorder>,
        demands: Arc<dyn Demands>,
        keys: Arc<TenantKeyCache>,
    ) -> Self {
        Self {
            surface,
            recorder,
            demands,
            keys,
            rates: None,
            sealed: Mutex::default(),
        }
    }

    /// The same, and lets in what `rates` do.
    #[must_use]
    pub fn with_rates(self, rates: Option<Arc<Rates>>) -> Self {
        Self { rates, ..self }
    }

    /// Carry `act` out and record it. `outcome` says how it ended.
    ///
    /// # Errors
    /// See [`Stopped`]. Nothing was done, and what the rights are was not asked.
    pub async fn run<T>(
        &self,
        asked: Asked<'_>,
        act: impl Future<Output = T>,
        outcome: impl FnOnce(&T) -> Outcome,
    ) -> Result<T, Stopped> {
        if asked.who.is_cluster() {
            return Ok(act.await);
        }
        if let Some(rates) = &self.rates {
            let let_in = rates.let_in(asked.who.tenant(), asked.operation, asked.counts);
            if !let_in.await {
                self.too_many(&asked).await?;
                return Err(Stopped::TooMany);
            }
        }
        let demand = self.demands.of(asked.who.tenant()).await;
        let always = demand.first || demand.reads || asked.operation.is_always_recorded();
        let need = if demand.first {
            Need::First
        } else {
            Need::Deferred
        };
        let place = if always {
            Some(self.place(&asked, need).await?)
        } else {
            None
        };
        let (done, seen) = SEEN
            .scope(Cell::default(), async {
                let done = act.await;
                (done, SEEN.with(Cell::get))
            })
            .await;
        let mut outcome = outcome(&done);
        if seen.not_there {
            outcome = Outcome::NotThere;
        }
        if seen.refused && outcome != Outcome::Done {
            outcome = Outcome::NotPermitted;
        }
        if seen.over_quota && outcome != Outcome::Done {
            outcome = Outcome::OverQuota;
        }
        // What a look stores is what was written before, and those writes have their records.
        if seen.took_effect && outcome != Outcome::Done && !asked.operation.is_read() {
            outcome = Outcome::InPart;
        }
        let place = match (place, seen.namespace) {
            (Some(place), _) => Some(place),
            // A read of which nothing has been shown yet: only now it is known where it was.
            (None, _) if outcome.is_refusal() => Some(self.place(&asked, need).await?),
            (None, Some(ns)) if self.demands.reads_in(asked.who.tenant(), ns).await => {
                Some(self.place(&asked, need).await?)
            }
            (None, _) => None,
        };
        if let Some(place) = place {
            if outcome == Outcome::OverQuota {
                place.over_quota(seen.namespace);
                return Ok(done);
            }
            place.fill(Ended {
                outcome,
                namespace: seen.namespace,
                object: seen.object,
                bytes: seen.bytes,
            });
        }
        Ok(done)
    }

    /// Whether `tenant` may ask for one more now of what has records of its own.
    pub async fn lets_in(&self, tenant: OrgId, operation: Operation) -> bool {
        match &self.rates {
            Some(rates) => rates.let_in(tenant, operation, Counts::Yes).await,
            None => true,
        }
    }

    /// Put on record that there were too many.
    async fn too_many(&self, asked: &Asked<'_>) -> Result<(), Refused> {
        let need = if self.demands.of(asked.who.tenant()).await.first {
            Need::First
        } else {
            Need::Deferred
        };
        // Where it would have been is not known yet.
        self.place(asked, need).await?.over_quota(None);
        Ok(())
    }

    async fn place(&self, asked: &Asked<'_>, need: Need) -> Result<Place, Refused> {
        let request = Request {
            surface: self.surface,
            operation: asked.operation,
            tenant: asked.who.tenant(),
            who: Who {
                principal: Arc::clone(&asked.principal),
                identity: self.identity(asked.who).await,
            },
            workflow: asked.workflow,
            token: asked.token,
        };
        self.recorder.place(request, need, WITHIN).await
    }

    /// Who asks, sealed under the tenant's key.
    async fn identity(&self, who: &Requester) -> Option<Arc<str>> {
        let identity = who.identity()?;
        let whose = who.whose();
        let known = |edge: &Self| {
            let sealed = edge.sealed.lock().lock_or_die("recording.sealed");
            sealed.get(&whose).cloned()
        };
        if let Some(sealed) = known(self) {
            return Some(sealed);
        }
        let text = text_of(identity);
        let sealed = match self.keys.tenant(who.tenant()).await {
            Ok(keys) => keys.seal_identity(who.tenant(), text.as_bytes()),
            Err(error) => Err(error),
        };
        let Ok(sealed) = sealed else {
            return Some(Arc::from(NO_KEY));
        };
        let sealed: Arc<str> = Arc::from(sealed);
        let mut all = self.sealed.lock().lock_or_die("recording.sealed");
        if all.len() >= IDENTITIES_MAX {
            all.clear();
        }
        Some(Arc::clone(all.entry(whose).or_insert(sealed)))
    }
}

/// What is sealed: a pair, so that no two identities give the same.
fn text_of(identity: &kiseki_common::rights::Identity) -> String {
    serde_json::json!([identity.issuer, identity.subject]).to_string()
}

#[cfg(test)]
pub(crate) mod tests;
