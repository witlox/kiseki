//! Identifier newtypes.
//!
//! Types match `specs/architecture/data-models/common.rs` exactly and are
//! referenced from `specs/ubiquitous-language.md`. Each identifier is a
//! newtype rather than a raw primitive so the type system prevents
//! cross-identifier mixing at call sites.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Opaque node identifier within the cluster. Raw `u64` so HLC can use
/// it as a final tiebreaker (see `time::HybridLogicalClock`).
///
/// `Default` yields `NodeId(0)` for "uninitialized" — used as the
/// pre-bootstrap value for the ADR-049 catalog's `NodeDeviceInventory`
/// default and for HLC tiebreaker baselines.
#[derive(
    Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize,
)]
pub struct NodeId(pub u64);

/// Tenant organization identifier — the isolation domain for keys,
/// quotas, and data (I-T1, I-T3).
///
/// Spec: `ubiquitous-language.md#Organization`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct OrgId(pub uuid::Uuid);

impl OrgId {
    /// The cluster itself, for what it stores as objects: segments of the audit log
    /// (`I-NG7`). No credential names it, and its key is never destroyed.
    pub const CLUSTER: Self = Self(uuid::Uuid::max());
    /// The tenant that every cluster has from its first start.
    pub const BOOTSTRAP: Self = Self(uuid::Uuid::from_u128(1));
}

/// Optional project within an organization.
///
/// Spec: `ubiquitous-language.md#Project`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ProjectId(pub uuid::Uuid);

/// Runtime unit within a tenant.
///
/// Spec: `ubiquitous-language.md#Workload`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct WorkloadId(pub uuid::Uuid);

/// Smallest unit of totally-ordered deltas, backed by one Raft group.
///
/// Spec: `ubiquitous-language.md#Shard`, I-L1.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ShardId(pub uuid::Uuid);

/// Content-addressed chunk identifier. 32 raw bytes — `sha256(plaintext)`
/// for cross-tenant dedup tenants, `HMAC(plaintext, tenant_key)` for
/// tenant-isolated dedup (I-K10, I-X2).
///
/// `Debug` prints a short hex prefix; `Display` prints the full hex
/// form. Never embed a `ChunkId` in an error message together with its
/// plaintext — the plaintext would leak the dedup-resistant property of
/// the HMAC variant (I-K8).
#[derive(Clone, Copy, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ChunkId(pub [u8; 32]);

impl fmt::Debug for ChunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Short form — enough to distinguish in logs, never enough to
        // reconstruct plaintext or defeat the dedup policy.
        let prefix = &self.0[..4];
        write!(f, "ChunkId(")?;
        for byte in prefix {
            write!(f, "{byte:02x}")?;
        }
        write!(f, "…)")
    }
}

/// A reference to a chunk from one tenant's delta or composition
/// (ADR-003 Rev 2): the chunk id plus that tenant's wrapping of the
/// chunk's object secret, `wrap(tenant_KEK, secret)` with the chunk id as
/// AAD.
///
/// Everything below the tenant boundary (log, Raft, hydrator,
/// composition store, views, chunk cluster) copies `wrapped_secret`
/// opaque and never interprets it. Refcounting, GC, placement and
/// routing key on `chunk_id` alone: two tenants' references to one
/// deduplicated chunk differ only in the blob.
#[derive(Clone, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ChunkRef {
    /// The chunk.
    pub chunk_id: ChunkId,
    /// This reference's tenant-wrapped object secret. Opaque.
    #[serde(with = "serde_bytes")]
    pub wrapped_secret: Vec<u8>,
}

impl ChunkRef {
    /// A reference with its wrapped secret.
    #[must_use]
    pub fn new(chunk_id: ChunkId, wrapped_secret: Vec<u8>) -> Self {
        Self {
            chunk_id,
            wrapped_secret,
        }
    }

    /// A reference with no wrapped secret, for tests that exercise only
    /// ids. No production writer creates one (GH #332), and the gateway
    /// refuses to read through one: there is no way into a Rev 2 chunk
    /// without its secret.
    #[must_use]
    pub fn without_secret(chunk_id: ChunkId) -> Self {
        Self::new(chunk_id, Vec::new())
    }
}

impl fmt::Debug for ChunkRef {
    // The blob is key material under a wrap; print only its length.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ChunkRef({:?}, wrapped {} B)",
            self.chunk_id,
            self.wrapped_secret.len()
        )
    }
}

impl fmt::Display for ChunkId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// Composition identifier.
///
/// Spec: `ubiquitous-language.md#Composition`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct CompositionId(pub uuid::Uuid);

/// Namespace identifier (always tenant-scoped — the "tenant namespace"
/// synonym is retired in favour of this, per ubiquitous-language).
///
/// Spec: `ubiquitous-language.md#Namespace`, I-X1.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct NamespaceId(pub uuid::Uuid);

impl NamespaceId {
    /// Where [`OrgId::CLUSTER`] keeps the segments of the audit log: the only namespace
    /// that it has. Nobody else gets it by asking for a namespace of this id.
    pub const AUDIT_SEGMENTS: Self = Self(uuid::Uuid::max());
}

impl NamespaceId {
    /// The id that `named` is, or that S3 derives from it as a bucket's name.
    #[must_use]
    pub fn named(named: &str) -> Self {
        let id = uuid::Uuid::parse_str(named);
        Self(
            id.unwrap_or_else(|_| uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_DNS, named.as_bytes())),
        )
    }
}

/// View identifier.
///
/// Spec: `ubiquitous-language.md#View`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ViewId(pub uuid::Uuid);

/// Raft-assigned sequence number within a shard. Monotonic, gap-free,
/// total order within the shard (I-L1).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct SequenceNumber(pub u64);

impl SequenceNumber {
    /// Sentinel returned by `LogOps::append_delta` when a write was
    /// accepted into a split-cutover buffer (ADR-034) and will receive
    /// its real sequence number once the buffer is drained against the
    /// new shard. **Never advance a consumer watermark with this value.**
    /// Implementations of `LogOps::advance_watermark` MUST reject it.
    pub const BUFFERED: Self = Self(u64::MAX);

    /// Return the next sequence number, or `None` if `u64::MAX` is reached.
    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(n) => Some(Self(n)),
            None => None,
        }
    }

    /// Whether this is the buffered-write sentinel ([`Self::BUFFERED`]).
    #[must_use]
    pub const fn is_buffered_sentinel(self) -> bool {
        self.0 == u64::MAX
    }
}
