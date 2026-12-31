//! Maintenance of the whole cluster (`I-O6`; ADR-025). The cluster keeps the setting; this crate only
//! decides who may change it, and has that recorded.

use tonic::Status;

/// Where the setting is kept.
#[tonic::async_trait]
pub trait ClusterMaintenance: Send + Sync {
    /// Whether this node can change it.
    ///
    /// # Errors
    /// It does not lead the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// Turn it on or off.
    ///
    /// # Errors
    /// The control plane did not take it, or did not confirm it.
    async fn turn(&self, on: bool) -> Result<(), Status>;
}
