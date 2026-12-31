//! With how many shards a bucket begins that a tenant's admin makes (`I-L10`, ADR-033 §1a). The
//! server implements [`FirstShards`] over the control-plane Raft.

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::control_audit::ControlAuditRecorder;
use crate::shard_topology_kernel::resolve_tenant_requested_shards;

/// No bucket begins with more (ADR-033 §1).
pub const HIGHEST: u32 = 64;

/// What a cluster admin allows the admin of a tenant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bounds {
    /// So many a bucket has at least.
    pub min: u32,
    /// More are refused.
    pub max: u32,
}

impl Bounds {
    /// Whether they are any.
    #[must_use]
    pub fn are_valid(self) -> bool {
        1 <= self.min && self.min <= self.max && self.max <= HIGHEST
    }

    /// With how many a bucket begins for which `asked` are asked for. `None`: they are too many.
    #[must_use]
    pub fn begins_with(self, asked: u32) -> Option<u32> {
        let shards = resolve_tenant_requested_shards(asked, self.min, self.max);
        (shards != 0).then_some(shards)
    }
}

/// A bucket that a tenant's admin wants.
#[derive(Clone)]
pub struct Asked {
    /// The admin's own.
    pub tenant: OrgId,
    /// What clients call it.
    pub name: String,
    /// So many shards, within the bounds.
    pub shards: u32,
    /// Who asks.
    pub actor: String,
    /// Where it is recorded before it is made (`I-A7`).
    pub recorder: Arc<dyn ControlAuditRecorder>,
}

/// One that was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Made {
    /// Its id.
    pub namespace: NamespaceId,
    /// With so many shards.
    pub shards: u32,
    /// Those that had no leader yet when the wait was over: they take no write.
    pub without_leader: Vec<ShardId>,
    /// The cluster can merge its shards after so many quiet hours. `None`: it merges none.
    pub merged_after_hours: Option<u16>,
}

/// Where the bounds are kept, and who makes the bucket.
#[tonic::async_trait]
pub trait FirstShards: Send + Sync {
    /// Whether this node can do it now.
    ///
    /// # Errors
    /// `FAILED_PRECONDITION`: another node leads the control plane.
    async fn ready(&self) -> Result<(), Status>;

    /// The bounds of `tenant`. `None`: its admin makes no buckets.
    ///
    /// # Errors
    /// `UNAVAILABLE`: this node cannot tell now.
    async fn bounds(&self, tenant: OrgId) -> Result<Option<Bounds>, Status>;

    /// Set them, or take them away.
    ///
    /// # Errors
    /// `UNAVAILABLE`: it is not known whether it took effect.
    async fn set(&self, tenant: OrgId, bounds: Option<Bounds>) -> Result<(), Status>;

    /// Record and make a bucket.
    ///
    /// # Errors
    /// `INVALID_ARGUMENT`: no bucket can have that name. `ALREADY_EXISTS`: the name is taken.
    /// `FAILED_PRECONDITION`: so many shards are not allowed, or there is no room for them.
    /// `UNAVAILABLE`: not now, or it is not known whether it was made.
    async fn make(&self, asked: Asked) -> Result<Made, Status>;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `I-L10`.
    #[test]
    fn a_bucket_begins_with_what_is_asked_for_within_the_bounds() {
        let bounds = Bounds { min: 3, max: 8 };
        let of = |asked| bounds.begins_with(asked);
        assert_eq!(
            [of(1), of(3), of(8), of(9)],
            [Some(3), Some(3), Some(8), None]
        );
        for (min, max, are_valid) in [
            (1, 1, true),
            (1, 64, true),
            (0, 1, false),
            (2, 1, false),
            (1, 65, false),
        ] {
            assert_eq!(Bounds { min, max }.are_valid(), are_valid, "{min} {max}");
        }
    }
}
