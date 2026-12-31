//! How much each tenant may take (`I-T2`; ADR-025, amendment of 2026-12-30).

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_composition::composition::CompositionStore;
use kiseki_control::quotas::{Change, Limits, Quotas, Usage, Used, Whose};
use kiseki_gateway::mem_gateway::{CapacityTerms, PartsElsewhere};
use serde::{Deserialize, Serialize};
use tonic::Status;
use uuid::Uuid;

use super::commands::ControlCommand;
use super::current::{Current, CATCH_UP_WAIT};
use super::hold_registry::ControlRaftRegistry;
use super::read_pins::NOT_THERE;
use super::store::OpenRaftControlStore;

/// How long the other nodes have to say what they have of uploads.
const ASKED_FOR: std::time::Duration = std::time::Duration::from_secs(1);

/// What is set. One without limits has no entry.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaRecords {
    ceilings: BTreeMap<Uuid, Limits>,
    tenants: BTreeMap<Uuid, Limits>,
    namespaces: BTreeMap<Uuid, OfNamespace>,
}

/// The limit of a namespace, and whose namespace it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OfNamespace {
    tenant: Uuid,
    limits: Limits,
}

impl QuotaRecords {
    pub(super) fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What is set of `whose`.
    pub(super) fn of(&self, whose: Whose) -> Limits {
        let set = match whose {
            Whose::Ceiling(tenant) => self.ceilings.get(&tenant.0).copied(),
            Whose::Tenant(tenant) => self.tenants.get(&tenant.0).copied(),
            Whose::Namespace(_, ns) => self.namespaces.get(&ns.0).map(|of| of.limits),
        };
        set.unwrap_or_default()
    }

    /// What holds for `tenant`.
    pub(super) fn holds(&self, tenant: OrgId) -> Limits {
        let ceiling = self.of(Whose::Ceiling(tenant));
        ceiling.and(self.of(Whose::Tenant(tenant)))
    }

    /// Whether there is any limit on how much `tenant` has, or one of its namespaces.
    pub(super) fn bounds_capacity_of(&self, tenant: OrgId) -> bool {
        let mut namespaces = self.namespaces.values();
        self.holds(tenant).capacity != 0
            || namespaces.any(|of| of.tenant == tenant.0 && of.limits.capacity != 0)
    }

    pub(super) fn ceilings(&self) -> Vec<(OrgId, Limits)> {
        let set = self.ceilings.iter();
        set.map(|(tenant, limits)| (OrgId(*tenant), *limits))
            .collect()
    }

    /// Change what is set of `whose`.
    ///
    /// # Errors
    /// Why not.
    pub(super) fn set(&mut self, whose: Whose, change: Change) -> Result<(), String> {
        let tenant = whose.tenant();
        // Its own tenant has none, or it could not store what the tenants are owed.
        if tenant == OrgId::CLUSTER {
            return Err("there is no such tenant".into());
        }
        let limits = change.of(self.of(whose));
        let above = match whose {
            // A ceiling that is lowered later holds all the same.
            Whose::Ceiling(_) => Limits::default(),
            Whose::Tenant(tenant) => self.of(Whose::Ceiling(tenant)),
            Whose::Namespace(..) => self.holds(tenant),
        };
        if !limits.is_within(above) {
            return Err("more than what holds for the tenant".into());
        }
        let (kept, id) = match whose {
            Whose::Ceiling(_) => (&mut self.ceilings, tenant.0),
            Whose::Tenant(_) => (&mut self.tenants, tenant.0),
            Whose::Namespace(_, ns) => {
                let tenant = tenant.0;
                if limits.is_none() {
                    self.namespaces.remove(&ns.0);
                } else {
                    let of = OfNamespace { tenant, limits };
                    self.namespaces.insert(ns.0, of);
                }
                return Ok(());
            }
        };
        if limits.is_none() {
            kept.remove(&id);
        } else {
            kept.insert(id, limits);
        }
        Ok(())
    }
}

/// What bounds how much `tenant` has, by this node's copy of the control plane, however old
/// that is: a quota is no matter of access.
///
/// # Errors
/// The copy was never confirmed since the node started, so it can lack what was set long ago.
pub(crate) async fn capacity_of(
    copy: &Current,
    tenant: OrgId,
) -> Result<Option<Arc<CapacityTerms>>, String> {
    if !copy.was_confirmed() {
        return Err("this node does not know yet how much the tenant may take".into());
    }
    Ok(copy.store().state().capacity_of(tenant).await)
}

/// [`Quotas`] over this node's control-plane Raft.
pub(crate) struct QuotaAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
    pub(crate) compositions: Arc<CompositionStore>,
    /// Parts of uploads that other nodes have.
    pub(crate) elsewhere: Option<Arc<dyn PartsElsewhere>>,
}

impl QuotaAdmin {
    async fn catch_up(&self) -> Result<(), Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))
    }
}

#[tonic::async_trait]
impl Quotas for QuotaAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn limits(&self, whose: Whose) -> Result<Limits, Status> {
        self.catch_up().await?;
        let set = self.store.state().quota_of(whose).await;
        set.ok_or_else(|| Status::failed_precondition(NOT_THERE))
    }

    async fn set(&self, whose: Whose, change: Change) -> Result<(), Status> {
        let cmd = ControlCommand::SetQuota { whose, change };
        self.registry.at_leader("SetQuota", cmd).await
    }

    async fn usage(&self, tenant: OrgId) -> Result<Usage, Status> {
        self.catch_up().await?;
        let (ceiling, own, namespaces) = self.store.state().quotas_of(tenant).await;
        let mut uploads = std::collections::HashMap::new();
        if let Some(elsewhere) = &self.elsewhere {
            // Nobody asks them while there is no quota. Who does not answer has none.
            let _ = tokio::time::timeout(ASKED_FOR, elsewhere.ask()).await;
            uploads = elsewhere.parts();
        }
        for (namespace, bytes) in self.compositions.rooms().parts() {
            let sum = uploads.entry(namespace).or_insert(0u64);
            *sum = sum.saturating_add(bytes);
        }
        let used = namespaces.into_iter().map(|of| {
            let counts = self.compositions.counts(of.namespace);
            let counts = counts.map_err(|e| Status::unavailable(e.to_string()))?;
            Ok(Used {
                namespace: of.namespace,
                limit: of.limit,
                there: counts.there(),
                replaced: counts.replaced(),
                uploads: uploads.get(&of.namespace).copied().unwrap_or(0),
                held: of.held,
            })
        });
        Ok(Usage {
            ceiling,
            own,
            namespaces: used.collect::<Result<_, Status>>()?,
        })
    }

    async fn ceilings(&self) -> Result<Vec<(OrgId, Limits)>, Status> {
        self.catch_up().await?;
        Ok(self.store.state().quota_ceilings().await)
    }
}

#[cfg(test)]
mod tests;
