//! Pure, zero-dependency system-disk metadata pressure (`I-SF2`) and per-shard
//! Raft inline throughput rate-guard (`I-SF7`) decision kernel (`ADR-030`).
//!
//! Placed in `kiseki-common` (per `ADV-3` dependency firewall) so
//! `kiseki-control`, `kiseki-log`, and `kiseki-server` share the exact verified
//! decision predicates without cross-layer cycles.
//!
//! Verified whole-crate in place under Anneal Profile v1 (`lean-miri`-bridged
//! `CrateTheorem`).

/// Whether node metadata usage has breached the hard limit (`I-SF2`).
#[must_use]
pub const fn is_system_disk_hard_breached(used_bytes: u64, hard_limit_bytes: u64) -> bool {
    used_bytes > hard_limit_bytes
}

/// Whether node metadata usage has reached or exceeded the soft limit (`I-SF2`).
#[must_use]
pub const fn is_system_disk_soft_reached(used_bytes: u64, soft_limit_bytes: u64) -> bool {
    used_bytes >= soft_limit_bytes
}

/// Select the effective shard inline threshold under system-disk capacity
/// pressure (`I-SF2`): breaching the hard limit forces `floor` immediately.
#[must_use]
pub const fn select_threshold_under_disk_pressure(
    hard_breached: bool,
    computed_threshold: u64,
    floor: u64,
) -> u64 {
    if hard_breached {
        floor
    } else {
        computed_threshold
    }
}

/// Classify the threshold reason code (`I-SF2`):
/// `0 = Normal`, `1 = SoftLimitApproaching`, `3 = EmergencyFloor`.
#[must_use]
pub const fn classify_threshold_reason_code(
    hard_breached: bool,
    soft_reached: bool,
    threshold_bytes: u64,
    floor: u64,
) -> u8 {
    if hard_breached {
        3
    } else if soft_reached {
        1
    } else if threshold_bytes == floor {
        3
    } else {
        0
    }
}

/// Effective inline threshold under the per-shard Raft inline throughput guard
/// (`I-SF7` / `ADR-030 §3 SF-ADV-1`): drops to `floor` whenever `current_mbps`
/// exceeds `mbps_limit` (`KISEKI_RAFT_INLINE_MBPS`).
#[must_use]
pub const fn effective_inline_threshold_under_mbps(
    current_mbps: u64,
    mbps_limit: u64,
    configured: u64,
    floor: u64,
) -> u64 {
    if current_mbps > mbps_limit {
        floor
    } else {
        configured
    }
}
