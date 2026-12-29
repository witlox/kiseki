//! Pure, `core`-only workflow advisory telemetry wire-size
//! padding, batched audit sampling, payload bounds, and rate-budget decision
//! kernel (`I-WA7`, `I-WA8`, `I-WA15`, `I-WA16`, `I-WA17`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_advisory_telemetry_budget_kernel/`.

/// Policy-configurable hard ceiling on prefetch tuples per hint (`I-WA16`).
pub const MAX_PREFETCH_TUPLES_CEILING: u32 = 16_384;

/// Default prefetch tuples per hint (`I-WA16`).
pub const DEFAULT_PREFETCH_TUPLES_CAP: u32 = 4_096;

/// Maximum serialized byte size for non-prefetch hints (`I-WA16`: 4 KiB).
pub const MAX_NON_PREFETCH_HINT_BYTES: u32 = 4_096;

/// `I-WA5`, `I-WA15`: Fixed power-of-two padded telemetry wire-size bucket
/// selector (`{128, 256, 512, 1024}` bytes) preventing size covert channels.
#[must_use]
pub const fn select_telemetry_size_bucket(estimated_bytes: u64) -> u64 {
    if estimated_bytes <= 128 {
        128
    } else if estimated_bytes <= 256 {
        256
    } else if estimated_bytes <= 512 {
        512
    } else {
        1024
    }
}

/// `I-WA8`: Batched audit window emission predicate.
/// Guarantees at least one audit record per window whenever any accepted or
/// throttled hint occurred.
#[must_use]
pub const fn batched_audit_should_emit(accepted_count: u64, throttled_count: u64) -> bool {
    accepted_count > 0 || throttled_count > 0
}

/// `I-WA16`: Per-hint payload size and prefetch-tuple hard admission gate.
///
/// - Prefetch hints: `max_tuples_policy <= 16384 && tuple_count <= max_tuples_policy`
///   (excess tuples are rejected outright — never silently truncated).
/// - All other hints: `serialized_bytes <= 4096` (4 KiB).
#[must_use]
pub const fn hint_payload_admissible(
    is_prefetch: bool,
    tuple_count: u32,
    max_tuples_policy: u32,
    serialized_bytes: u32,
) -> bool {
    if is_prefetch {
        max_tuples_policy <= MAX_PREFETCH_TUPLES_CEILING && tuple_count <= max_tuples_policy
    } else {
        serialized_bytes <= MAX_NON_PREFETCH_HINT_BYTES
    }
}

/// `I-WA7`: Per-workload per-second hint token-bucket admission gate.
#[must_use]
pub const fn hint_token_admitted(hints_this_window: u32, hints_per_sec: u32) -> bool {
    hints_this_window < hints_per_sec
}

/// `I-WA17`: Per-workload `DeclareWorkflow` admission gate enforcing both the
/// per-second declaration rate cap and the concurrent active workflow cap
/// independently.
#[must_use]
pub const fn workflow_declare_admitted(
    declares_this_sec: u32,
    max_declares_per_sec: u32,
    active_workflows: u32,
    max_concurrent_workflows: u32,
) -> bool {
    declares_this_sec < max_declares_per_sec && active_workflows < max_concurrent_workflows
}
