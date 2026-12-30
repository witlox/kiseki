//! Whether what a tenant writes is compressed before it is encrypted (`I-K14`, ADR-044): the
//! tenant's admin turns it on, and the server implements this over the control-plane Raft.

use kiseki_common::ids::OrgId;
use tonic::Status;

/// Where it is kept.
#[tonic::async_trait]
pub trait Compression: Send + Sync {
    /// Whether this node can change it now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// What is set for `tenant`, and whether HIPAA applies to all that it has.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn of(&self, tenant: OrgId) -> Result<(bool, bool), Status>;

    /// Turn it on or off for what is written from now on.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: HIPAA applies to `tenant`. `UNAVAILABLE`: it is not known whether it
    /// took effect.
    async fn turn(&self, tenant: OrgId, on: bool) -> Result<(), Status>;
}
