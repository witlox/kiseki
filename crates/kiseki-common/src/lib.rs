//! Shared domain types for Kiseki.
//!
//! This crate is the leaf of the workspace dependency graph: it depends on
//! `std`, `uuid`, `zeroize`, and `thiserror` only — nothing else in the
//! Kiseki workspace may depend on anything this crate doesn't already.
//!
//! All identifiers and structural types here come from
//! `specs/ubiquitous-language.md` and `specs/architecture/data-models/*.rs`.
//! Type names MUST match the ubiquitous language exactly (no `Seq` for
//! `SequenceNumber`, no `Tenant` for `OrgId`, etc.).
//!
//! Invariant mapping:
//!   - I-T5, I-T7 — HLC is authoritative for ordering and causality.
//!   - I-T6       — `ClockQuality` reported per node.
//!   - I-WA3, I-WA10, I-WA11 — advisory surface types in this crate carry
//!     opaque capability references; cluster-internal identifiers are NEVER
//!     exposed at the advisory layer.

#![deny(unsafe_code)]
#![forbid(unsafe_op_in_unsafe_fn)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod error;
pub mod ids;
pub mod inline_budget_kernel;
pub mod spiffe_san_kernel;
pub mod tenancy;
pub mod time;
pub mod time_kernel;
pub mod versioning;

// Clock skew detection for cluster health monitoring (I-T6).
pub mod clock_skew;

// Chaos testing framework — fault injection primitives.
pub mod chaos;

// Inline store trait (ADR-030) — shared between kiseki-log and kiseki-chunk.
pub mod inline_store;

// Raft membership adapter trait (ADR-035) — bridges control-plane drain
// orchestration to the consensus crates without a dependency cycle.
pub mod raft_adapter;

// Advisory surface lives here per ADR-021 §2 to preserve the no-cycle rule.
pub mod advisory;
pub mod advisory_policy_kernel;

// Lock-poison helpers — see module docs for the storage-system rationale
// (data-path locks fail-stop, telemetry locks recover; both emit
// structured tracing so the upstream panic is observable).
pub mod locks;

// ADR-048 storage-location tag (Hot / Cold). Lives here so the
// composition crate can persist it without taking a dep on
// kiseki-chunk.
pub mod storage_location;

/// Replica-local shard key-range membership (`I-L10`, `I-L15`). Shared by the
/// control plane's router and the log layer's append pre-check so the two
/// cannot drift.
pub mod shard_range;

// ADR-049 device inventory + placement policy + capacity formula
// inputs + the PER_FILE_METADATA_FOOTPRINT_BYTES constant (moved
// here from kiseki-server::system_disk so every fjall consumer +
// the control-plane state machine + admin RPC can import without
// crate cycles).
pub mod metadata;

// Re-export the flat public surface for convenience. Match
// ubiquitous-language.md names exactly.
pub use error::{KisekiError, PermanentError, RetriableError, SecurityError};
pub use ids::{
    ChunkId, CompositionId, NamespaceId, NodeId, OrgId, ProjectId, SequenceNumber, ShardId, ViewId,
    WorkloadId,
};
pub use tenancy::{ComplianceTag, DedupPolicy, KeyEpoch, Quota, TenantScope};
pub use time::{ClockQuality, DeltaTimestamp, HlcExhausted, HybridLogicalClock, WallTime};

pub use clock_skew::{ClockSkewDetector, SkewObservation, SkewSeverity};

pub use advisory::{
    AccessPattern, AffinityPreference, ClientId, DedupIntent, OperationAdvisory, PhaseId,
    PoolDescriptor, PoolHandle, Priority, RetentionIntent, WorkflowRef, WorkloadProfile,
};

pub use storage_location::{ChunkRefLocation, SlabId};

// ADR-049: device inventory + placement-policy types + the
// PER_FILE_METADATA_FOOTPRINT_BYTES constant.
pub use metadata::{
    ClusterDeviceCatalog, DeviceEntry, DeviceMatcher, FjallStoreTier, MediaType,
    NodeDeviceInventory, PlacementPolicy, PolicyMode, TierCapacity, TierPolicy, WorkloadParams,
    PER_FILE_METADATA_FOOTPRINT_BYTES,
};
