//! ADR-059 D2: the leader of the control plane's group fetches the signing keys that the
//! tenants' providers publish, from hosts that the operator permits (`F-Acc1`).

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use futures::StreamExt as _;
use kiseki_common::ids::OrgId;
use kiseki_control::control_audit::{
    audited, ControlAuditAction, ControlAuditRecorder, ProviderChange,
};
use kiseki_control::idp::providers::Change;
use kiseki_control::idp::SigningKey;
use kiseki_control::rights::RightsRegistry as _;
use parking_lot::Mutex;
use prometheus::{IntCounter, IntGaugeVec};
use tokio::time::Instant;
use tonic::{Code, Status};
use uuid::Uuid;

use super::rights::RightsAdmin;
use crate::idp_fetch::Fetcher;

/// How old a set of keys gets before it is fetched again.
const EVERY: Duration = Duration::from_secs(3600);
/// The same after a fetch that failed.
const AGAIN: Duration = Duration::from_secs(300);
/// Nothing is fetched for one tenant more often: anybody in it can make up the id of a key.
const PAUSE: Duration = Duration::from_secs(60);
/// How often to see whose turn it is.
const LOOK: Duration = Duration::from_secs(60);
/// For how many tenants at once this node looks by itself.
const AT_ONCE: usize = 32;

/// The last fetch for a tenant.
#[derive(Default)]
struct Last {
    /// When it began, and whether all that was asked for came.
    fetch: Option<(Instant, bool)>,
    /// When the last good one began or, before the first one, when this node had its
    /// first look.
    good: Option<Instant>,
    /// The change to the tenant's providers that this node saw last when it looked by
    /// itself, and whether there was something to fetch then.
    looked: Option<(Uuid, bool)>,
}

impl Last {
    fn is_due(&self) -> bool {
        self.fetch
            .is_none_or(|(began, good)| began.elapsed() >= if good { EVERY } else { AGAIN })
    }

    /// Whether there is nothing to do for the tenant as `change` left it. Most tenants, most
    /// of the time: nobody is asked for this.
    fn may_rest(&self, change: Uuid) -> bool {
        self.looked
            .is_some_and(|(at, something)| at == change && !(something && self.is_due()))
    }
}

/// Fetches while this node leads the control plane.
pub(crate) struct ProviderKeys {
    fetcher: Fetcher,
    admin: Arc<RightsAdmin>,
    audit: Arc<dyn ControlAuditRecorder>,
    /// This node, for the audit log.
    actor: String,
    last: Mutex<HashMap<OrgId, Arc<tokio::sync::Mutex<Last>>>>,
    /// The audit log takes one action of this node at a time.
    turn: tokio::sync::Mutex<()>,
    /// In seconds, by tenant.
    age: IntGaugeVec,
    failures: IntCounter,
}

impl ProviderKeys {
    pub(crate) fn new(
        fetcher: Fetcher,
        admin: Arc<RightsAdmin>,
        audit: Arc<dyn ControlAuditRecorder>,
        node: u64,
        (age, failures): (IntGaugeVec, IntCounter),
    ) -> Arc<Self> {
        Arc::new(Self {
            fetcher,
            admin,
            audit,
            actor: format!("node {node}"),
            last: Mutex::default(),
            turn: tokio::sync::Mutex::default(),
            age,
            failures,
        })
    }

    /// Has this node ask the leader, or this one if it leads, for keys that it does not know.
    pub(crate) fn serve_this_node(self: &Arc<Self>) {
        let leader = AskLeader {
            keys: Arc::downgrade(self),
            told: std::sync::Once::new(),
        };
        self.admin.kept.ask_for_keys(Arc::new(leader));
    }

    /// Keeps the keys current for as long as the process runs.
    pub(crate) async fn run(self: Arc<Self>) {
        loop {
            if self.admin.registry.leads().await.is_ok() {
                self.round().await;
            } else {
                self.last.lock().clear();
                self.age.reset();
            }
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Fetches for every tenant whose turn it is.
    async fn round(self: &Arc<Self>) {
        let tenants = self.admin.store.state().tenants_with_providers().await;
        let looks = futures::stream::iter(tenants);
        let looks = looks.map(|(tenant, change)| self.look(tenant, change));
        looks.buffer_unordered(AT_ONCE).collect::<()>().await;
    }

    /// `change` is the last one to the providers of `tenant`.
    async fn look(self: &Arc<Self>, tenant: OrgId, change: Uuid) {
        let of = self.of(tenant);
        // Somebody is at it.
        let Ok(mut last) = of.try_lock() else { return };
        if !last.may_rest(change) {
            let Ok((issuers, _)) = self.to_fetch(tenant).await else {
                return;
            };
            last.looked = Some((change, !issuers.is_empty()));
            if issuers.is_empty() {
                (last.fetch, last.good) = (None, None);
                let _ = self.age.remove_label_values(&[&tenant.0.to_string()]);
            } else if last.is_due() {
                drop(last);
                // What went wrong is in the log.
                let _ = self.refresh(tenant).await;
                last = of.lock().await;
            }
        }
        self.tell_age(tenant, &last);
    }

    fn of(&self, tenant: OrgId) -> Arc<tokio::sync::Mutex<Last>> {
        Arc::clone(self.last.lock().entry(tenant).or_default())
    }

    fn tell_age(&self, tenant: OrgId, last: &Last) {
        let Some(good) = last.good else { return };
        let age = i64::try_from(good.elapsed().as_secs()).unwrap_or(i64::MAX);
        let tenant = tenant.0.to_string();
        self.age.with_label_values(&[tenant.as_str()]).set(age);
    }

    /// Takes what the providers of `tenant` publish now. `Ok`: what they published after
    /// this was called is in the control plane, or there is nothing that this cluster may
    /// fetch.
    ///
    /// # Errors
    /// `UNAVAILABLE`: a provider did not answer, or not with keys, or it was asked less than a
    /// minute ago. `FAILED_PRECONDITION`: another node leads.
    pub(crate) async fn refresh(self: &Arc<Self>, tenant: OrgId) -> Result<(), Status> {
        let came = Instant::now();
        self.admin.registry.leads().await?;
        if self.to_fetch(tenant).await?.0.is_empty() {
            return Ok(());
        }
        let of = Arc::clone(self);
        // Goes on if whoever asked hangs up: the next one may only ask in a minute.
        let fetched = tokio::spawn(async move {
            let last = of.of(tenant);
            let mut last = last.lock().await;
            let too_soon = "the tenant's providers were asked less than a minute ago";
            match last.fetch {
                Some((began, true)) if began >= came => return Ok(()),
                Some((began, _)) if began.elapsed() < PAUSE => {
                    return Err(Status::unavailable(too_soon));
                }
                _ => {}
            }
            let began = Instant::now();
            last.fetch = Some((began, false));
            last.good.get_or_insert(began);
            let fetched = of.fetch(tenant).await;
            if fetched.is_ok() {
                last.fetch = Some((began, true));
                last.good = Some(began);
            } else {
                of.failures.inc();
            }
            fetched
        });
        fetched
            .await
            .unwrap_or_else(|e| Err(Status::internal(format!("the fetch ended: {e}"))))
    }

    /// The issuers whose keys this cluster may fetch, and the change that they are from.
    async fn to_fetch(&self, tenant: OrgId) -> Result<(Vec<String>, Option<Uuid>), Status> {
        let Some(set) = self.admin.providers_of_the_living(tenant).await? else {
            return Ok((Vec::new(), None));
        };
        // What the admin took away could come back.
        if set.what.is_full() {
            return Ok((Vec::new(), None));
        }
        let issuers = set.what.all().iter().map(|kept| &kept.provider.issuer);
        let issuers = issuers.filter(|issuer| self.fetcher.permits(issuer));
        Ok((issuers.cloned().collect(), Some(set.change)))
    }

    async fn fetch(&self, tenant: OrgId) -> Result<(), Status> {
        let (issuers, mut seen) = self.to_fetch(tenant).await?;
        let published = issuers.into_iter().map(|issuer| async {
            let keys = self.fetcher.keys(&issuer).await;
            (issuer, keys)
        });
        let mut done = Ok(());
        for (issuer, keys) in futures::future::join_all(published).await {
            let put = match keys {
                Ok(keys) => self.put(tenant, issuer, keys, &mut seen).await,
                Err(e) => Err(Status::unavailable(e.to_string())),
            };
            if let Err(e) = put {
                // Without the provider: what a tenant's are is its own affair (I-Acc8).
                tracing::warn!(tenant = %tenant.0, why = e.message(),
                    "the signing keys of an identity provider were not fetched: \
                     the last good set counts");
                done = Err(Status::unavailable(
                    "a provider's signing keys were not fetched",
                ));
            }
        }
        done
    }

    /// Makes `keys` those of the provider, if they are not. `seen` is the change that they were
    /// asked for under: if an admin has made another one since, theirs stays.
    async fn put(
        &self,
        tenant: OrgId,
        issuer: String,
        keys: Vec<SigningKey>,
        seen: &mut Option<Uuid>,
    ) -> Result<(), Status> {
        let now = self.admin.providers(tenant).await?;
        let mut now = now.ok_or_else(|| Status::unavailable("the providers are gone"))?;
        let same = now.what.fetched(&issuer, keys.clone());
        if !same.map_err(|e| Status::failed_precondition(e.to_string()))? {
            return Ok(());
        }
        let what = ProviderChange::Keys;
        let action = ControlAuditAction::ChangeProviders { tenant, what };
        let (admin, saw) = (Arc::clone(&self.admin), *seen);
        let recorder = Arc::clone(&self.audit);
        let _turn = self.turn.lock().await;
        let change = audited(recorder, self.actor.clone(), action, move || async move {
            let change = Change::Fetched { issuer, keys };
            admin.change_providers(tenant, change, saw).await
        });
        *seen = Some(change.await?);
        Ok(())
    }
}

/// Where a node asks for a key that its copy of the control plane does not have.
#[tonic::async_trait]
pub(super) trait AsksForKeys: Send + Sync {
    /// Whether the control plane now has what the providers of `tenant` published after
    /// this was called, as far as anybody here may fetch it.
    async fn refresh(&self, tenant: OrgId) -> bool;
}

/// Asks the leader.
struct AskLeader {
    keys: Weak<ProviderKeys>,
    told: std::sync::Once,
}

#[tonic::async_trait]
impl AsksForKeys for AskLeader {
    async fn refresh(&self, tenant: OrgId) -> bool {
        let Some(keys) = self.keys.upgrade() else {
            return false;
        };
        let done = match keys.admin.registry.leads().await {
            Ok(()) => keys.refresh(tenant).await,
            Err(_) => keys.admin.registry.refresh_provider_keys(tenant).await,
        };
        if done
            .as_ref()
            .is_err_and(|e| e.code() == Code::Unimplemented)
        {
            // So there is nothing to wait for: the keys are the admins' to enter.
            self.told.call_once(|| {
                tracing::warn!(
                    "the control-plane leader may not fetch signing keys and this node may: \
                     KISEKI_IDP_FETCH_HOSTS has to be the same on every node"
                );
            });
            return true;
        }
        if let Err(e) = &done {
            tracing::debug!(tenant = %tenant.0, error = %e, "no new signing keys");
        }
        done.is_ok()
    }
}

#[cfg(test)]
mod tests;
