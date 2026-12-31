//! How much a tenant and its namespaces may take (`I-T2`; ADR-025, amendment of 2026-12-30).
//! The server implements [`Quotas`] over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, OrgId};
use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::tenant_policy_kernel::quota_child_within_parent;

/// What is allowed. 0 is no limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Bytes, as clients see their objects.
    pub capacity: u64,
    /// Data operations a second.
    pub data_ops: u64,
    /// Metadata operations a second.
    pub metadata_ops: u64,
}

impl Limits {
    /// Whether nothing is limited.
    #[must_use]
    pub fn is_none(&self) -> bool {
        *self == Self::default()
    }

    /// What holds where both do: the lower of each.
    #[must_use]
    pub fn and(self, other: Self) -> Self {
        let lower = |a: u64, b: u64| match (a, b) {
            (0, set) | (set, 0) => set,
            (a, b) => a.min(b),
        };
        Self {
            capacity: lower(self.capacity, other.capacity),
            data_ops: lower(self.data_ops, other.data_ops),
            metadata_ops: lower(self.metadata_ops, other.metadata_ops),
        }
    }

    /// Whether each limit that is set here is one that `parent` allows. What is not set here
    /// is the parent's.
    #[must_use]
    pub fn is_within(self, parent: Self) -> bool {
        let most = |limit: u64| if limit == 0 { u64::MAX } else { limit };
        quota_child_within_parent(
            most(parent.capacity),
            most(parent.data_ops),
            most(parent.metadata_ops),
            self.capacity,
            self.data_ops,
            self.metadata_ops,
        )
    }
}

/// What is changed. `None` stays as it is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    /// See [`Limits::capacity`].
    pub capacity: Option<u64>,
    /// See [`Limits::data_ops`].
    pub data_ops: Option<u64>,
    /// See [`Limits::metadata_ops`].
    pub metadata_ops: Option<u64>,
}

impl Change {
    /// `before`, changed.
    #[must_use]
    pub fn of(self, before: Limits) -> Limits {
        Limits {
            capacity: self.capacity.unwrap_or(before.capacity),
            data_ops: self.data_ops.unwrap_or(before.data_ops),
            metadata_ops: self.metadata_ops.unwrap_or(before.metadata_ops),
        }
    }
}

/// Whose limits they are, and who sets them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Whose {
    /// A cluster admin's for a tenant.
    Ceiling(OrgId),
    /// A tenant's own.
    Tenant(OrgId),
    /// A tenant's for one of its namespaces. Only the capacity of one can be limited.
    Namespace(OrgId, NamespaceId),
}

impl Whose {
    /// The tenant that it is about.
    #[must_use]
    pub fn tenant(self) -> OrgId {
        match self {
            Self::Ceiling(tenant) | Self::Tenant(tenant) | Self::Namespace(tenant, _) => tenant,
        }
    }
}

/// What a namespace takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Used {
    /// Which.
    pub namespace: NamespaceId,
    /// Its own limit. 0: none.
    pub limit: u64,
    /// The bytes of what is there.
    pub there: u64,
    /// The bytes of what was replaced and waits to leave. They count while a retention hold
    /// keeps them.
    pub replaced: u64,
    /// Whether one does.
    pub held: bool,
    /// The bytes of the parts of uploads that are not complete.
    pub uploads: u64,
}

/// What a tenant may take, and what it takes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// What the cluster's admin allows.
    pub ceiling: Limits,
    /// What the tenant's admin allows.
    pub own: Limits,
    /// All of its namespaces.
    pub namespaces: Vec<Used>,
}

/// Where it is kept.
#[tonic::async_trait]
pub trait Quotas: Send + Sync {
    /// Whether this node can change it now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// What is set.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: the tenant has no such namespace. `UNAVAILABLE`: this node cannot
    /// tell now.
    async fn limits(&self, whose: Whose) -> Result<Limits, Status>;

    /// Change it.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: it is more than what holds above it, or the tenant has no such
    /// namespace. `UNAVAILABLE`: it is not known whether it took effect.
    async fn set(&self, whose: Whose, change: Change) -> Result<(), Status>;

    /// What `tenant` takes.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn usage(&self, tenant: OrgId) -> Result<Usage, Status>;

    /// The ceilings that are set.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn ceilings(&self) -> Result<Vec<(OrgId, Limits)>, Status>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(capacity: u64, data_ops: u64, metadata_ops: u64) -> Limits {
        Limits {
            capacity,
            data_ops,
            metadata_ops,
        }
    }

    #[test]
    fn the_lower_limit_holds_and_0_is_none() {
        assert_eq!(of(0, 5, 7).and(of(3, 0, 9)), of(3, 5, 7));
        assert_eq!(of(0, 0, 0).and(of(0, 0, 0)), Limits::default());
        assert!(of(0, 0, 0).is_none() && !of(0, 1, 0).is_none());
    }

    #[test]
    fn a_child_has_no_more_than_its_parent_allows() {
        let parent = of(10, 0, 5);
        for fits in [of(10, 999, 5), of(0, 0, 0), of(1, u64::MAX, 0)] {
            assert!(fits.is_within(parent), "{fits:?}");
        }
        for more in [of(11, 0, 0), of(0, 0, 6)] {
            assert!(!more.is_within(parent), "{more:?}");
        }
    }

    #[test]
    fn what_a_change_does_not_name_stays() {
        let change = Change {
            data_ops: Some(0),
            metadata_ops: Some(4),
            ..Change::default()
        };
        assert_eq!(change.of(of(1, 2, 3)), of(1, 0, 4));
    }
}
