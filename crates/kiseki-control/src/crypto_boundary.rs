//! Whether a client may open a bucket's content itself (`I-NG6c`, ADR-042 §10.1): the tenant's
//! admin gives up that a shred reaches every key, and then a cluster admin turns it on. The
//! server implements this over the control-plane Raft.

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::native_gateway_kernel::trusted_compute_config_admissible;
use serde::{Deserialize, Serialize};
use tonic::Status;

/// What is set for a bucket. Nothing is, at first.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Boundary {
    /// `crypto_shred_policy = best_effort`, by the tenant's admin.
    pub best_effort: bool,
    /// `crypto_boundary = TrustedCompute`, by a cluster admin.
    pub trusted: bool,
}

/// One of the two is changed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Change {
    /// See [`Boundary::best_effort`].
    BestEffort(bool),
    /// See [`Boundary::trusted`].
    Trusted(bool),
}

impl Change {
    /// It gives a client more than it had, or prepares that.
    #[must_use]
    pub const fn is_on(self) -> bool {
        matches!(self, Self::BestEffort(true) | Self::Trusted(true))
    }
}

/// `TrustedCompute` is asked for and the shred policy is not `best_effort`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PolicyRequired;

impl Boundary {
    /// What is set after `change`. Without `best_effort` nothing is trusted.
    ///
    /// # Errors
    /// The tenant's admin has not given the shred up.
    pub const fn after(self, change: Change) -> Result<Self, PolicyRequired> {
        match change {
            Change::BestEffort(best_effort) => Ok(Self {
                best_effort,
                trusted: self.trusted && best_effort,
            }),
            Change::Trusted(trusted) => {
                if trusted_compute_config_admissible(trusted, self.best_effort) {
                    Ok(Self { trusted, ..self })
                } else {
                    Err(PolicyRequired)
                }
            }
        }
    }
}

/// Why it does not hold for a tenant, whatever is set.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Against {
    /// HIPAA applies to the tenant or to one of its buckets.
    Hipaa,
    /// The tenant has a key of its own (ADR-028).
    OwnKey,
}

impl Against {
    /// As an admin reads it.
    #[must_use]
    pub const fn why(self) -> &'static str {
        match self {
            Self::Hipaa => "HIPAA applies to the tenant or to one of its buckets",
            Self::OwnKey => "the tenant has a key of its own",
        }
    }
}

/// A bucket's setting, as an admin sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shown {
    /// Whose bucket it is.
    pub tenant: OrgId,
    /// What is set.
    pub set: Boundary,
    /// What stands against it.
    pub against: Option<Against>,
}

/// Where it is kept.
#[tonic::async_trait]
pub trait CryptoBoundaries: Send + Sync {
    /// Whether this node can change it now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// What is set for `namespace`.
    ///
    /// # Errors
    /// `NOT_FOUND`: there is none. `UNAVAILABLE`: this node cannot tell now.
    async fn of(&self, namespace: NamespaceId) -> Result<Shown, Status>;

    /// Change it for `namespace`, which is `tenant`'s.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: something stands against it. `UNAVAILABLE`: it is not known whether
    /// it took effect.
    async fn change(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        change: Change,
    ) -> Result<(), Status>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `I-NG6c`: no cluster admin turns it on alone, and it ends with the tenant's consent.
    #[test]
    fn the_tenant_has_to_agree_first() {
        let none = Boundary::default();
        assert_eq!(none.after(Change::Trusted(true)), Err(PolicyRequired));
        let agreed = none.after(Change::BestEffort(true)).unwrap();
        assert!(!agreed.trusted);
        let on = agreed.after(Change::Trusted(true)).unwrap();
        assert!(on.trusted && on.best_effort);
        assert_eq!(on.after(Change::Trusted(false)), Ok(agreed));
        let back = on.after(Change::BestEffort(false)).unwrap();
        assert_eq!(back, none);
        // It does not come back with the consent.
        assert_eq!(back.after(Change::BestEffort(true)), Ok(agreed));
        assert_eq!(none.after(Change::Trusted(false)), Ok(none));
    }
}
