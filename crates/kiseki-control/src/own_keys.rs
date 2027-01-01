//! What a storage node does for a tenant's admin about a key of the tenant's own (ADR-028, "As
//! built", P3 and P10). The key group keeps what is decided; only a node asks the provider.

use std::time::Duration;

use kiseki_common::ids::OrgId;
use tonic::Status;
use uuid::Uuid;

/// A configuration that is in force, or was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeenConfig {
    /// That of its proposal.
    pub id: Uuid,
    /// Since when, ms since the epoch.
    pub since_ms: u64,
    /// The provider.
    pub address: String,
    /// The name of the key there.
    pub key: String,
}

/// What one node sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnKeySeen {
    /// Its name.
    pub node: String,
    /// The tenant takes a key of its own.
    pub marked: bool,
    /// The key group has made keys for it.
    pub has_keys: bool,
    /// The last one is in force.
    pub adopted: Vec<SeenConfig>,
    /// How this node's last question ended, if it has asked: under which configuration, and when.
    pub last: Option<(Uuid, u64, Result<(), String>)>,
}

/// What a node has wrapped or opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opened {
    /// Its name.
    pub node: String,
    /// What tells the share from any other.
    pub check: [u8; 32],
}

/// This node, as it asks tenants' providers.
#[tonic::async_trait]
pub trait OwnKeyAtNode: Send + Sync {
    /// Have the provider of the proposal `id` wrap the tenant's share, see that it opens again, and
    /// give it to the key group.
    async fn fill(
        &self,
        tenant: OrgId,
        id: Uuid,
        digest: [u8; 32],
        secret: [u8; 32],
    ) -> Result<Opened, Status>;

    /// Open what another node has put into the proposal `id`.
    async fn check(&self, tenant: OrgId, id: Uuid, digest: [u8; 32]) -> Result<Opened, Status>;

    /// Whether [`Self::record`] is for this node to do: not if another one leads the control plane.
    async fn records(&self) -> Result<(), Status>;

    /// Have all nodes take the tenant's keys with the share in the proposal `id`, which is the one
    /// that `check` tells, or with one that was recorded before, and with no other. For how long
    /// they may still use what they got before.
    async fn record(
        &self,
        tenant: OrgId,
        id: Uuid,
        digest: [u8; 32],
        check: [u8; 32],
    ) -> Result<Duration, Status>;

    /// What there is, and how this node fares with it.
    async fn seen(&self, tenant: OrgId) -> Result<OwnKeySeen, Status>;
}
