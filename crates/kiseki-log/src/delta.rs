//! Delta types — structurally separated header and payload (I-L7).
//!
//! The header is system-visible (cleartext metadata for routing,
//! ordering, and compaction). The payload is tenant-encrypted and
//! opaque to the Log — compaction carries it without decryption.

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId};
use kiseki_common::time::DeltaTimestamp;

/// Operation type for a delta.
///
/// Spec: `data-models/log.rs`, `ubiquitous-language.md#Delta`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum OperationType {
    /// Create a new composition or entry.
    Create,
    /// Update an existing composition.
    Update,
    /// Delete a composition or entry (tombstone).
    Delete,
    /// Rename (within the same shard — cross-shard is `EXDEV`, I-L8).
    Rename,
    /// Set attributes (xattrs, permissions, etc.).
    SetAttribute,
    /// Finalize a multipart upload — gates reader visibility (I-L5).
    Finalize,
    /// Register a new namespace in the per-shard `CompositionStore`.
    /// ADR-040 Phase 18: closes the namespace-replication hop —
    /// previously namespace registration mutated the leader's
    /// `CompositionStore` locally, so followers' hydrators saw create
    /// deltas for unknown namespaces and skipped them in transient
    /// retry forever. The new variant encodes the namespace metadata
    /// in the delta payload so followers register the namespace
    /// before applying any composition deltas that reference it.
    /// Tenant + shard + composition-store flags travel in the
    /// payload (see `kiseki-composition::namespace_create_payload`).
    NamespaceCreate,
    /// ADR-048 §"Read path"/§"Hot-tier eviction" — flip a
    /// composition's per-chunk `ChunkRefLocation` entries from `Hot`
    /// to `Cold` atomically via Raft consensus. Emitted by the
    /// slab-EC compactor task after a slab is durable on `min_acks`
    /// placement nodes. Payload encodes `(comp_id, Vec<(chunk_idx,
    /// ChunkRefLocation::Cold {…})>)` (`kiseki-composition::
    /// migrate_locations_payload`). Hydrator-side application
    /// mutates `Composition.chunk_locations` and decrements the
    /// local chunk-store refcount on the migrated chunks (I-SE1,
    /// I-SE4).
    MigrateChunkLocations,
    /// The upper half of the shard is another shard's from here on
    /// (ADR-033 §3a). The payload is a [`crate::splitting::CutNote`].
    ShardCut,
    /// The first entry of a shard that a split made (ADR-033 §3a).
    ShardBirth,
    /// From here on the shard also has the range of the one below it
    /// (ADR-034 §2a). The payload is a [`crate::splitting::JoinNote`].
    ShardJoin,
    /// All that the shard has is the one's above it from here on (ADR-034
    /// §2a). The payload is a [`crate::splitting::CutNote`].
    ShardLeave,
    /// Nothing. It is there so that the entry before it is not the last one (ADR-003 Rev 3,
    /// "Retiring an epoch", step 5).
    Nothing,
}

impl OperationType {
    /// Whether an entry of this kind belongs in the shard whose range has its
    /// key. One about a namespace goes to the namespace's own shard
    /// (ADR-033 §3a).
    #[must_use]
    pub const fn goes_by_key(self) -> bool {
        !matches!(
            self,
            Self::NamespaceCreate
                | Self::ShardCut
                | Self::ShardBirth
                | Self::ShardJoin
                | Self::ShardLeave
                | Self::Nothing
        )
    }

    /// The kind's code in the Raft log, in snapshots and on disk. A code is
    /// never given to another kind.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Create => 0,
            Self::Update => 1,
            Self::Delete => 2,
            Self::Rename => 3,
            Self::SetAttribute => 4,
            Self::Finalize => 5,
            Self::NamespaceCreate => 6,
            Self::MigrateChunkLocations => 7,
            Self::ShardCut => 8,
            Self::ShardBirth => 9,
            Self::ShardJoin => 10,
            Self::ShardLeave => 11,
            Self::Nothing => 12,
        }
    }

    /// The kind with this [`Self::code`].
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Create,
            1 => Self::Update,
            2 => Self::Delete,
            3 => Self::Rename,
            4 => Self::SetAttribute,
            5 => Self::Finalize,
            6 => Self::NamespaceCreate,
            8 => Self::ShardCut,
            9 => Self::ShardBirth,
            10 => Self::ShardJoin,
            11 => Self::ShardLeave,
            12 => Self::Nothing,
            _ => Self::MigrateChunkLocations,
        }
    }
}

/// System-visible delta header — cleartext metadata.
///
/// Compaction operates on headers only; the payload is carried
/// opaquely (I-L7). The `hashed_key` field determines the key range
/// for shard splitting and `SSTable` merge ordering.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeltaHeader {
    /// Raft-assigned sequence number — monotonic, gap-free within
    /// the shard (I-L1).
    pub sequence: SequenceNumber,
    /// Shard this delta belongs to.
    pub shard_id: ShardId,
    /// Tenant that owns this delta.
    pub tenant_id: OrgId,
    /// Operation type.
    pub operation: OperationType,
    /// Dual-clock timestamp.
    pub timestamp: DeltaTimestamp,
    /// `sha256(parent_dir_id || name)` — determines key range for
    /// shard split and merge ordering during compaction.
    pub hashed_key: [u8; 32],
    /// Whether this delta is a tombstone (delete marker).
    pub tombstone: bool,
    /// Chunk references (for non-inline data).
    pub chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
    /// Size of the encrypted payload in bytes.
    pub payload_size: u32,
    /// Whether the payload includes inline data (below threshold).
    pub has_inline_data: bool,
}

/// Tenant-encrypted delta payload — opaque to the Log.
///
/// The Log stores, replicates, and carries this blob without ever
/// decrypting it. Only the Composition context (with tenant KEK)
/// can interpret the contents. Carries full AEAD metadata so the
/// payload is self-describing for decryption.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeltaPayload {
    /// Encrypted payload bytes.
    pub ciphertext: Vec<u8>,
    /// AEAD authentication tag (16 bytes).
    pub auth_tag: Vec<u8>,
    /// AEAD nonce (12 bytes).
    pub nonce: Vec<u8>,
    /// System key epoch used for encryption.
    pub system_epoch: Option<u64>,
    /// Tenant key epoch used for wrapping.
    pub tenant_epoch: Option<u64>,
    /// Tenant KEK-wrapped derivation material.
    pub tenant_wrapped_material: Vec<u8>,
}

/// Complete delta = header + payload (I-L3: immutable once committed).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Delta {
    /// System-visible header.
    pub header: DeltaHeader,
    /// Tenant-encrypted payload (opaque to the Log).
    pub payload: DeltaPayload,
}
