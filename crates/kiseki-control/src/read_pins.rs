//! How long a read pin may last (`I-V4`, ADR-060 D2): a tenant's admin sets it for a
//! namespace, and the server implements this over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, OrgId};
use tonic::Status;

/// Where the longest times are kept.
#[tonic::async_trait]
pub trait PinLimits: Send + Sync {
    /// Whether this node can change them now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// What is set for `namespace`, in milliseconds: none if nothing is.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: `tenant` has no such namespace. `UNAVAILABLE`: this node
    /// cannot tell now.
    async fn longest(&self, tenant: OrgId, namespace: NamespaceId) -> Result<Option<u64>, Status>;

    /// Set it. `None` returns to the default, 0 lets nobody make a pin.
    ///
    /// # Errors
    /// As [`Self::longest`]. `UNAVAILABLE` also if it is not known whether it took effect.
    async fn set_longest(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        longest_ms: Option<u64>,
    ) -> Result<(), Status>;
}
