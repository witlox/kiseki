//! Which records a tenant's admin wants of its data operations (`I-NG7`).

use std::collections::BTreeSet;
use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::operation_records::{RecordsChange, RecordsRegistry, RecordsSettings};
use serde::{Deserialize, Serialize};
use tonic::Status;
use uuid::Uuid;

use super::commands::ControlCommand;
use super::current::CATCH_UP_WAIT;
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// The switches that are on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Switches {
    /// The tenants in backpressure mode.
    first: BTreeSet<Uuid>,
    /// Those whose reads are recorded.
    reads: BTreeSet<Uuid>,
    /// The namespaces whose are.
    reads_in: BTreeSet<Uuid>,
}

impl Switches {
    /// The caller has looked whose namespace it is.
    pub(super) fn turn(&mut self, tenant: OrgId, change: RecordsChange) {
        let (all, id, on) = match change {
            RecordsChange::First(on) => (&mut self.first, tenant.0, on),
            RecordsChange::Reads(on) => (&mut self.reads, tenant.0, on),
            RecordsChange::ReadsIn(namespace, on) => (&mut self.reads_in, namespace.0, on),
        };
        if on {
            all.insert(id);
        } else {
            all.remove(&id);
        }
    }

    pub(super) fn first(&self, tenant: OrgId) -> bool {
        self.first.contains(&tenant.0)
    }

    pub(super) fn reads(&self, tenant: OrgId) -> bool {
        self.reads.contains(&tenant.0)
    }

    pub(super) fn reads_in(&self, namespace: NamespaceId) -> bool {
        self.reads_in.contains(&namespace.0)
    }

    pub(super) fn namespaces(&self) -> impl Iterator<Item = NamespaceId> + '_ {
        self.reads_in.iter().copied().map(NamespaceId)
    }
}

/// [`RecordsRegistry`] over this node's control-plane Raft.
pub(crate) struct RecordsAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl RecordsRegistry for RecordsAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn settings(&self, tenant: OrgId) -> Result<RecordsSettings, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        Ok(self.store.state().records_settings(tenant).await)
    }

    async fn change(&self, tenant: OrgId, change: RecordsChange) -> Result<(), Status> {
        let cmd = ControlCommand::SetOperationRecords {
            tenant_id: tenant,
            change,
        };
        self.registry.at_leader("SetOperationRecords", cmd).await
    }
}

#[cfg(test)]
mod tests;
