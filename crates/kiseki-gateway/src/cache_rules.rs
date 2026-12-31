//! What a client may keep on its disk (ADR-031 §12 K4, K5).

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_control::cache_policy::InForce;

/// The control plane cannot be asked now, and what this node knows of it may be old.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CannotTell;

/// What holds for the clients of a tenant.
#[async_trait::async_trait]
pub trait CacheRules: Send + Sync {
    /// What the cluster's admin and the tenant's allow together.
    ///
    /// # Errors
    /// [`CannotTell`]
    async fn policy(&self, tenant: OrgId) -> Result<InForce, CannotTell>;

    /// Whether what is read in `namespace` may be kept: if the policy keeps anything, and never
    /// where HIPAA applies or reads are recorded, since one from a cache would leave no record
    /// (`I-NG7`), nor in a namespace that is not known.
    ///
    /// # Errors
    /// [`CannotTell`]
    async fn may_keep(&self, tenant: OrgId, namespace: NamespaceId) -> Result<bool, CannotTell>;
}

/// Nobody can tell, so nothing is kept.
pub struct NoRules;

#[async_trait::async_trait]
impl CacheRules for NoRules {
    async fn policy(&self, _: OrgId) -> Result<InForce, CannotTell> {
        Err(CannotTell)
    }

    async fn may_keep(&self, _: OrgId, _: NamespaceId) -> Result<bool, CannotTell> {
        Err(CannotTell)
    }
}
