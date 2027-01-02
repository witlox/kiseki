//! Retention hold management.
//!
//! Retention holds prevent physical GC of chunks even when refcount
//! drops to zero. Used for litigation holds, compliance, etc.
//!
//! Spec: `ubiquitous-language.md#RetentionHold`, I-R1.

use std::collections::HashMap;
use std::sync::RwLock;

use crate::error::ControlError;
use kiseki_common::locks::LockOrDie;

/// What a durable retention hold covers (D28e).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DurableHoldScope {
    /// Every namespace of a tenant.
    Org(kiseki_common::ids::OrgId),
    /// One namespace.
    Namespace(String),
}

impl DurableHoldScope {
    /// Whether it names the cluster's own tenant, or its namespace.
    #[must_use]
    pub fn is_the_clusters_own(&self) -> bool {
        use kiseki_common::ids::{NamespaceId, OrgId};
        match self {
            Self::Org(org) => *org == OrgId::CLUSTER,
            Self::Namespace(name) => uuid::Uuid::parse_str(name)
                .is_ok_and(|id| NamespaceId(id) == NamespaceId::AUDIT_SEGMENTS),
        }
    }
}

/// A retention hold to record durably (D28e).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DurableHold {
    /// Caller-chosen hold id.
    pub hold_id: String,
    /// What the hold covers.
    pub scope: DurableHoldScope,
    /// Requested lifetime; 0 means until released.
    pub ttl_seconds: u64,
    /// Operator-supplied reason.
    pub reason: String,
}

/// A hold as a cluster admin sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KnownHold {
    /// Its id, and when it was set, in milliseconds since 1970. `None`: no admin set it. The
    /// HIPAA tag of what it covers makes it, for each object until six years after the tenant
    /// ended it (ADR-010 T1).
    pub set: Option<(String, u64)>,
    /// What it covers.
    pub scope: DurableHoldScope,
}

/// D28e: where `ControlService` records retention holds so the whole
/// cluster honours them. The server implements it over the control-plane
/// Raft; a hold is acknowledged only once every node has it. With no
/// registry wired (a node without a control-plane Raft) `SetRetentionHold`
/// refuses, because nothing could honour the hold.
#[tonic::async_trait]
pub trait RetentionHoldRegistry: Send + Sync {
    /// Record `hold`.
    ///
    /// # Errors
    /// A `Status` the RPC returns as is (for example `Unavailable` off
    /// the control-plane leader).
    async fn set_hold(&self, hold: DurableHold) -> Result<(), tonic::Status>;

    /// Release `hold_id`. Idempotent.
    ///
    /// # Errors
    /// As [`Self::set_hold`].
    async fn release_hold(&self, hold_id: &str) -> Result<(), tonic::Status>;

    /// All that were there when this was asked: those that were set, by id, then those that a tag
    /// makes.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn holds(&self) -> Result<Vec<KnownHold>, tonic::Status>;

    /// The scope of the active hold `hold_id`, if this node knows it. The
    /// audit record of a release uses it so a tenant's hold is released in
    /// the same trail it was set in (I-A7). A follower may lag.
    async fn hold_scope(&self, _hold_id: &str) -> Option<DurableHoldScope> {
        None
    }

    /// The tenant whose data `scope` is, in whose trail the hold is recorded
    /// (`theorem.md` §4 (A), export). `None` for a namespace this node does
    /// not know: a scope is free text, and any hold stops all reclaim.
    async fn hold_tenant(&self, scope: &DurableHoldScope) -> Option<kiseki_common::ids::OrgId> {
        match scope {
            DurableHoldScope::Org(org) => Some(*org),
            DurableHoldScope::Namespace(_) => None,
        }
    }
}

/// A retention hold on a namespace.
#[derive(Clone, Debug)]
pub struct Hold {
    /// Hold name.
    pub name: String,
    /// Target namespace.
    pub namespace_id: String,
    /// Whether the hold is active.
    pub active: bool,
}

/// In-memory retention hold store.
pub struct RetentionStore {
    holds: RwLock<HashMap<String, Hold>>,
}

impl RetentionStore {
    /// Create an empty retention store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            holds: RwLock::new(HashMap::new()),
        }
    }

    /// Create or activate a retention hold.
    pub fn set_hold(&self, name: &str, namespace_id: &str) -> Result<(), ControlError> {
        if name.is_empty() {
            return Err(ControlError::Rejected("hold name required".into()));
        }
        let mut holds = self.holds.write().lock_or_die("retention.unknown");
        holds.insert(
            name.to_owned(),
            Hold {
                name: name.to_owned(),
                namespace_id: namespace_id.to_owned(),
                active: true,
            },
        );
        Ok(())
    }

    /// Deactivate a retention hold.
    pub fn release_hold(&self, name: &str) -> Result<(), ControlError> {
        let mut holds = self.holds.write().lock_or_die("retention.unknown");
        let hold = holds
            .get_mut(name)
            .ok_or_else(|| ControlError::NotFound(format!("hold {name}")))?;
        hold.active = false;
        Ok(())
    }

    /// Check if any active hold exists for the given namespace.
    #[must_use]
    pub fn is_held(&self, namespace_id: &str) -> bool {
        let holds = self.holds.read().lock_or_die("retention.unknown");
        holds
            .values()
            .any(|h| h.namespace_id == namespace_id && h.active)
    }
}

impl Default for RetentionStore {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_retention_hold_blocks_gc() {
        // Scenario: Set retention hold before crypto-shred
        let store = RetentionStore::new();
        store.set_hold("hipaa-litigation-2026", "trials").unwrap();

        // Hold is active — physical GC must be blocked
        assert!(
            store.is_held("trials"),
            "namespace under hold must report held"
        );

        // Verify the hold exists with correct metadata
        let holds = store.holds.read().lock_or_die("retention.unknown");
        let hold = holds.get("hipaa-litigation-2026").unwrap();
        assert!(hold.active);
        assert_eq!(hold.namespace_id, "trials");
        assert_eq!(hold.name, "hipaa-litigation-2026");
    }

    #[test]
    fn release_retention_hold_enables_gc() {
        // Scenario: Release retention hold
        let store = RetentionStore::new();
        store.set_hold("hipaa-litigation-2026", "trials").unwrap();
        assert!(store.is_held("trials"));

        // Release the hold
        store.release_hold("hipaa-litigation-2026").unwrap();

        // After release, chunks with refcount 0 become eligible for GC
        assert!(
            !store.is_held("trials"),
            "released hold should not block GC"
        );

        // Verify hold is inactive
        let holds = store.holds.read().lock_or_die("retention.unknown");
        let hold = holds.get("hipaa-litigation-2026").unwrap();
        assert!(!hold.active);
    }

    #[test]
    fn release_nonexistent_hold_fails() {
        let store = RetentionStore::new();
        assert!(store.release_hold("nonexistent").is_err());
    }
}
