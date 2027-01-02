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

pub mod cluster_nodes;
pub mod durable_file;
pub mod error;
pub mod ids;
pub mod inline_budget_kernel;
pub mod rights;
pub mod rights_kernel;
pub mod shard_range_kernel;
pub mod spiffe_san_kernel;
pub mod tenancy;
pub mod time;
pub mod time_kernel;
pub mod versioning;
pub mod view_pin_kernel;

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

// D28k: relocated chunk placements, written by the log state machine and
// read by the chunk store (see module docs).
pub mod placement_overrides;

// The deployment profile, `KISEKI_PROFILE` (D26c-i, D26a-iv).
pub mod profile;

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

pub use clock_skew::{ClockSkewDetector, SkewSeverity};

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

/// Root directory for ephemeral scratch state (in-memory-mode
/// keyspaces, node identity, test fixtures).
///
/// Honours `KISEKI_TMP_DIR` first, then falls back to
/// [`std::env::temp_dir`] (which itself honours `TMPDIR` on Unix).
///
/// The override exists because `/tmp` is not always usable: it is a
/// quota'd tmpfs on some hosts, where writes fail with `EDQUOT`
/// while `df` still reports free space, and it is memory-backed on
/// most, which makes `fsync(2)` free and silently invalidates any
/// durability measurement taken there.
///
/// A relative or empty value is ignored rather than resolved against
/// the process CWD, which a server inherits from whoever launched it.
#[must_use]
pub fn tmp_root() -> std::path::PathBuf {
    match std::env::var_os("KISEKI_TMP_DIR") {
        Some(v) if !v.is_empty() && std::path::Path::new(&v).is_absolute() => {
            std::path::PathBuf::from(v)
        }
        _ => std::env::temp_dir(),
    }
}

#[cfg(test)]
mod tmp_root_tests {
    use std::sync::Mutex;

    /// These mutate a process-global env var.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn with_var<T>(val: Option<&str>, f: impl FnOnce() -> T) -> T {
        let _g = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os("KISEKI_TMP_DIR");
        match val {
            Some(v) => std::env::set_var("KISEKI_TMP_DIR", v),
            None => std::env::remove_var("KISEKI_TMP_DIR"),
        }
        let out = f();
        match prev {
            Some(p) => std::env::set_var("KISEKI_TMP_DIR", p),
            None => std::env::remove_var("KISEKI_TMP_DIR"),
        }
        out
    }

    #[test]
    fn an_absolute_override_is_honoured() {
        with_var(Some("/var/tmp/kiseki-probe"), || {
            assert_eq!(
                super::tmp_root(),
                std::path::PathBuf::from("/var/tmp/kiseki-probe")
            );
        });
    }

    #[test]
    fn a_relative_override_is_ignored_not_resolved_against_cwd() {
        with_var(Some("relative/path"), || {
            assert_eq!(super::tmp_root(), std::env::temp_dir());
        });
    }

    #[test]
    fn an_empty_override_falls_back() {
        with_var(Some(""), || {
            assert_eq!(super::tmp_root(), std::env::temp_dir());
        });
    }

    #[test]
    fn no_override_falls_back_to_temp_dir() {
        with_var(None, || {
            assert_eq!(super::tmp_root(), std::env::temp_dir());
        });
    }
}
