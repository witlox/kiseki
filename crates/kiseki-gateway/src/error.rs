//! Gateway errors.

use kiseki_common::error::{KisekiError, PermanentError, SecurityError};
use kiseki_common::ids::{NodeId, ShardId};
use kiseki_log::leases::TakenBefore;

/// Errors from gateway operations.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// Authentication failed (mTLS or protocol-level auth).
    #[error("gateway authentication failed: {0}")]
    AuthenticationFailed(String),

    /// Operation not supported by this protocol.
    #[error("operation not supported: {0}")]
    OperationNotSupported(String),

    /// Protocol-level error (malformed request).
    #[error("protocol error: {0}")]
    ProtocolError(String),

    /// Semantic invalid-argument — the request is well-formed but the
    /// referenced object is the wrong type for the operation. Distinct
    /// from [`Self::ProtocolError`] (wire malformed) and [`Self::NotFound`]
    /// (object missing). NFS dispatchers map this to `NFS3ERR_INVAL` /
    /// `NFS4ERR_INVAL` (RFC 1813 §3.3.5, RFC 7530 §16.11.6). Example:
    /// READLINK on a non-symlink file handle.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    /// Upstream error from the view or composition layer.
    #[error("upstream error: {0}")]
    Upstream(String),

    /// View is stale — watermark too far behind (I-K9).
    #[error("view stale: lag {lag_ms}ms exceeds bound")]
    StaleView {
        /// How far behind the view is (milliseconds).
        lag_ms: u64,
    },

    /// Write attempted on a read-only namespace. Maps to POSIX EROFS at
    /// the FUSE/POSIX boundary (kiseki-client::fuse_fs).
    #[error("namespace is read-only")]
    ReadOnlyNamespace,

    /// The backing storage is full — the chunk device pool (or, after
    /// small-tier spillover, the only remaining tier) could not allocate
    /// space (ADR-024 capacity thresholds → Full). Distinct from
    /// [`Self::Upstream`] so the chunk-pool-full case surfaces as a
    /// clean `507 Insufficient Storage` / POSIX `ENOSPC` instead of the
    /// opaque `device full → quorum lost → 500` chain that GH #115
    /// exposed.
    #[error("insufficient storage: {0}")]
    InsufficientStorage(String),

    /// The tenant, or the namespace, has all that its admin or the cluster's lets it have
    /// (`I-T2`): POSIX `EDQUOT`. Nothing was done.
    #[error("quota exceeded")]
    QuotaExceeded,

    /// This node is currently unable to resolve the request and the
    /// caller should retry (potentially against a different node).
    /// ADR-040 §D7 + I-2: emitted by the read path when a composition
    /// lookup misses **and** the local persistent hydrator has entered
    /// halt mode (compaction outran us). The S3 gateway maps this to
    /// HTTP 503 with a `Retry-After` header so load balancers route
    /// around the halted node.
    #[error("service unavailable: {0}")]
    ServiceUnavailable(String),

    /// The tenant was crypto-shredded: its keys are gone for good, so its
    /// data and names can never be opened again (I-K5, I-L7). Not "not
    /// found", which would be an answer about one object, and not worth a
    /// retry.
    #[error("tenant shredded: {0}")]
    TenantShredded(String),

    /// HTTP-style conditional request failed. Maps to S3 `412
    /// Precondition Failed` for `If-None-Match: *` against an existing
    /// key, `If-Match: <etag>` mismatch, or related conditional checks.
    /// The composition store is unchanged; the caller can retry with
    /// different conditions or unconditionally.
    #[error("precondition failed: {0}")]
    PreconditionFailed(String),

    /// Resource (object key, composition) wasn't found. Distinct from
    /// `Upstream` so HTTP layers can map it cleanly to 404.
    #[error("not found: {0}")]
    NotFound(String),

    /// The name is taken by something the request cannot replace.
    #[error("already exists: {0}")]
    AlreadyExists(String),

    /// It is a directory, and the request is for something else.
    #[error("a directory has this name")]
    IsADirectory,

    /// The new version of a file was made from one that is not the last any
    /// more. Nothing was stored: make it again from the file as it is.
    #[error("the file was changed meanwhile")]
    FileChanged,

    /// Whether the new version of a file was stored is not known, and no later try will know
    /// (ADR-040 §D12). If it was, others have replaced it: made again, it would undo theirs.
    #[error("whether the file was stored is not known")]
    MayBeStored,

    /// `I-NG12`: the change was made under a lease that is not that of its file. Nothing was
    /// stored now.
    #[error("the file has another lease, with token {current}")]
    LeaseFenced {
        /// The token of the lease it has, 0 if none.
        current: u64,
        /// Whether the log took the same change earlier, when the lease was good.
        taken_before: TakenBefore,
    },

    /// The file would be larger than this server takes (POSIX `EFBIG`).
    #[error("file too large")]
    FileTooLarge,

    /// A name was asked for in something that is no directory.
    #[error("not a directory")]
    NotADirectory,

    /// The directory still has names in it.
    #[error("directory not empty")]
    DirectoryNotEmpty,

    /// A component of a path is longer than [`crate::nfs_ops::MAX_NAME_BYTES`].
    #[error("name too long")]
    NameTooLong,

    /// What would be made inherits more entries than a rights list holds
    /// (ADR-059 D5). It is not made: an entry that is left out could deny.
    #[error("the rights list that this would inherit is too long")]
    RightsListFull,

    /// A rights list is to take the place of one that is not there any more
    /// (`I-Acc7`): somebody else changed it.
    #[error("somebody else changed the rights meanwhile")]
    RightsChanged,

    /// The requester does not have the right to it, and may know that it is there
    /// (`I-Acc5`). To anybody else the answer is what a missing name is answered.
    #[error("access denied")]
    AccessDenied,

    /// I-L8: a rename that more than one shard would have to agree on. The
    /// client copies and deletes instead, as POSIX callers do on `EXDEV`.
    #[error("cross-shard rename (EXDEV)")]
    CrossShardRename,

    /// The bucket / namespace named in the request hasn't been
    /// registered. Distinct from [`Self::NotFound`] (object missing
    /// inside a known namespace) so the HTTP layer maps cleanly to
    /// S3 `404 NoSuchBucket` rather than the operationally-opaque
    /// 500 `Upstream("namespace not found: ...")` the gateway
    /// returned previously. The 3rd GCP perf run (2026-05-04) hit
    /// the 500 path when the bench did `PUT /<unregistered-bucket>`
    /// without first calling `PUT /<bucket>`; the upgrade to a typed
    /// 404 makes the operator's mistake obvious.
    #[error("bucket / namespace not registered: {0}")]
    NamespaceNotFound(String),

    /// ADR-008 rev 2 / ADR-014 — the shard's Raft leader is
    /// unavailable on this node (election in progress, shard
    /// splitting, etc.) and we don't yet know who the new leader is.
    /// The S3 gateway maps this to `503 Service Unavailable` when
    /// `leader_hint` is `None`, or `307 Temporary Redirect` when a
    /// hint is available. Sourced from `NamespaceShardMap` (ADR-033
    /// §4) when the topology cache has a guess.
    #[error("leader unavailable for shard {shard_id:?} (hint: {leader_hint:?})")]
    LeaderUnavailable {
        /// The shard the request was routed to.
        shard_id: ShardId,
        /// Best-effort `NodeId` of the current leader (None during
        /// an active election).
        leader_hint: Option<u64>,
    },

    /// ADR-042 §4 / ADR-014 — the local node is a Raft follower for
    /// the target shard; the leader is on `leader_node_id`. Surfaced
    /// by the `*_with_forwarding`-suffix gateway entry points
    /// ([`crate::ops::GatewayOps::write_with_forwarding`]). The
    /// native server names the leader to its client; the S3 gateway's
    /// 307-redirect path takes the `Location:` header from it.
    #[error("forward to leader: shard={shard_id:?} leader_node_id={leader_node_id:?}")]
    ForwardToLeader {
        /// The shard whose leader is on a different node.
        shard_id: ShardId,
        /// The node id of the actual leader (sourced from
        /// `LogError::ForwardToLeader::leader_node_id`).
        leader_node_id: NodeId,
    },
}

impl From<GatewayError> for KisekiError {
    fn from(e: GatewayError) -> Self {
        match e {
            GatewayError::AuthenticationFailed(_) => {
                KisekiError::Security(SecurityError::AuthenticationFailed)
            }
            _ => KisekiError::Permanent(PermanentError::InvariantViolation(e.to_string())),
        }
    }
}
