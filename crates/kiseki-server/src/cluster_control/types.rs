//! openraft type configuration for the control-plane Raft group.

use std::io::Cursor;

use kiseki_common::ids::ShardId;
use kiseki_raft::KisekiNode;
use serde::{Deserialize, Serialize};

use super::commands::ControlCommand;

/// Response from applying a `ControlCommand` through Raft.
///
/// Most commands are book-keeping mutations of the namespace shard
/// map and return `Applied`. `NamespaceCreated` carries the post-
/// apply count so admin RPCs can echo the topology size back to the
/// caller without a follow-up read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlResponse {
    /// Command applied. Used by the commands that say nothing
    /// beyond success.
    Applied,
    /// Namespace created with the given shard count. Returned by
    /// `CreateNamespace` so the admin RPC can echo "created N
    /// shards" back to the caller in a single round trip.
    NamespaceCreated {
        /// Final shard count after apply.
        shard_count: u32,
    },
    /// `CreateNamespace` changed nothing: somebody created it before.
    NamespaceExists {
        /// Which one.
        namespace_id: String,
    },
    /// `RecordSplit` was applied; the namespace map now contains the
    /// new shard. The id is echoed back so the admin RPC can return
    /// it to the caller (the same id that was supplied in the
    /// `ControlCommand` — but echoing it here saves the caller a
    /// re-read of the command they sent).
    SplitRecorded {
        /// The new shard's id.
        new_shard_id: ShardId,
    },
    /// ADR-049 I-DI9: `SetPlacementPolicy` / `SetWorkloadParams`
    /// apply was REJECTED by the apply-time gate (per-node budget
    /// would violate I-DI8 or cluster-aggregate Absolute exceeds
    /// `F_total − headroom`). The catalog state is unchanged.
    /// `reason` carries the structured `PlacementError` Display so
    /// admin RPC surfaces it verbatim to the operator.
    PolicyRejected {
        /// Why the apply was rejected.
        reason: String,
    },
    /// `RecordSplit` was refused deterministically on every replica
    /// (D41 architect verdict, 2026-12-21). State is unchanged and no apply
    /// hook fires.
    SplitRejected {
        /// Why the split was refused.
        reason: String,
    },
    /// `SetRetentionHold` changed nothing: another hold has the id.
    HoldExists {
        /// The id.
        hold_id: String,
    },
    /// `RecordAccessRequest` or `AnswerAccessRequest` changed nothing: too
    /// many waiting, no such request, or it was answered otherwise. Or
    /// `RecordAccessKey` or `RevokeAccessKey` did not: too many keys, or no
    /// such key.
    AccessRejected {
        /// Why.
        reason: String,
    },
    /// `PrepareSplit` reserved the split.
    SplitPrepared {
        /// Its number: the control-plane log index of the command.
        number: u64,
    },
    /// `PrepareMerge` reserved the merge.
    MergePrepared {
        /// Its number, as for a split.
        number: u64,
    },
    /// `PrepareMerge` or `RecordMerge` changed nothing.
    MergeRejected {
        /// Why.
        reason: String,
    },
    /// `ProposeForcedRemoval` was taken.
    ForcedRemovalProposed {
        /// Its number.
        number: u64,
    },
    /// `ProposeForcedRemoval` or `AnswerForcedRemoval` changed nothing.
    ForcedRemovalRejected {
        /// Why.
        reason: String,
    },
    /// `CreateOrganization` changed nothing: another one has the name.
    OrganizationExists,
}

impl std::fmt::Display for ControlResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Applied => write!(f, "Applied"),
            Self::NamespaceCreated { shard_count } => {
                write!(f, "NamespaceCreated(shards={shard_count})")
            }
            Self::NamespaceExists { namespace_id } => {
                write!(f, "NamespaceExists({namespace_id})")
            }
            Self::HoldExists { hold_id } => write!(f, "HoldExists({hold_id})"),
            Self::SplitRecorded { new_shard_id } => {
                write!(f, "SplitRecorded(new={:?})", new_shard_id.0)
            }
            Self::SplitPrepared { number } => write!(f, "SplitPrepared({number})"),
            Self::MergePrepared { number } => write!(f, "MergePrepared({number})"),
            Self::ForcedRemovalProposed { number } => write!(f, "ForcedRemovalProposed({number})"),
            Self::ForcedRemovalRejected { reason } => {
                write!(f, "ForcedRemovalRejected({reason})")
            }
            Self::MergeRejected { reason } => write!(f, "MergeRejected({reason})"),
            Self::PolicyRejected { reason } => write!(f, "PolicyRejected({reason})"),
            Self::SplitRejected { reason } => write!(f, "SplitRejected({reason})"),
            Self::AccessRejected { reason } => {
                write!(f, "AccessRejected({reason})")
            }
            Self::OrganizationExists => f.write_str("OrganizationExists"),
        }
    }
}

openraft::declare_raft_types!(
    /// Raft type configuration for the control-plane group.
    pub ControlTypeConfig:
        D = ControlCommand,
        R = ControlResponse,
        NodeId = u64,
        Node = KisekiNode,
        SnapshotData = Cursor<Vec<u8>>,
);

/// Constant `ShardId` for the control-plane Raft group. The group is
/// cluster-wide (one per cluster, not per data shard) but the
/// multiplexed Raft transport (ADR-041) requires every Raft group to
/// register under a `ShardId`. Pick a deterministic UUID derived from
/// the literal "kiseki-cluster-ctrl" so leader and followers agree
/// without configuration.
///
/// Distinct from `KEYMANAGER_RAFT_GROUP_ID` /
/// `AUDIT_RAFT_GROUP_ID` / `Uuid::from_u128(1)` (the bootstrap data
/// shard) so the multiplexed listener routes inbound RPCs to the
/// right state machine.
pub const CONTROL_RAFT_GROUP_ID: ShardId = ShardId(uuid::Uuid::from_u128(
    0x636c_7573_7465_725f_4374_726c_4772_7000_u128, // "cluster_CtrlGrp\0"
));
