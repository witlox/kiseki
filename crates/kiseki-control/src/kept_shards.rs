//! Which shards of a namespace are not merged by themselves (`I-L13`, ADR-034 §4a): the tenant's
//! admin says so, and the server implements this over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, OrgId};
use tonic::Status;

/// Where it is kept.
#[tonic::async_trait]
pub trait KeptShards: Send + Sync {
    /// Whether this node can change it now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// Two shards of `namespace` are merged only if both together are below so many per cent of each
    /// split ceiling. `None`: what the cluster has set counts alone.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: `tenant` has no such namespace. `UNAVAILABLE`: this node cannot tell
    /// now.
    async fn of(&self, tenant: OrgId, namespace: NamespaceId) -> Result<Option<u8>, Status>;

    /// Set it.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: `tenant` has no such namespace. `UNAVAILABLE`: it is not known whether
    /// it took effect.
    async fn keep(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        below_pct: Option<u8>,
    ) -> Result<(), Status>;
}
