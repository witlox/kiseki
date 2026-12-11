//! Pure, `core`-only audit log sequence monotonicity, per-tenant export
//! isolation, cluster-admin zero-trust redaction, GC consumer barrier, and
//! safety-valve vs write-backpressure decision kernel (`I-A1..I-A5`, `ADR-009`,
//! `ADR-015`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_audit_policy_kernel/`.

/// `I-A1`: Strictly monotonic per-shard audit sequence assignment (`tip + 1`,
/// saturating only at `u64::MAX`).
#[must_use]
pub const fn next_audit_sequence(current_tip: u64) -> u64 {
    if current_tip < u64::MAX {
        current_tip + 1
    } else {
        u64::MAX
    }
}

/// `I-A2`: Tenant-scoped audit export filter over 128-bit `OrgId` halves.
/// An event is included in `req_tenant`'s export iff it carries a tenant scope
/// matching `(req_hi, req_lo)` — zero cross-tenant leakage.
#[must_use]
pub const fn include_in_tenant_export(
    has_event_tenant: bool,
    event_hi: u64,
    event_lo: u64,
    req_hi: u64,
    req_lo: u64,
) -> bool {
    has_event_tenant && event_hi == req_hi && event_lo == req_lo
}

/// `I-A3`: Zero-trust cluster-admin audit visibility predicate.
/// Cluster admin sees system-level events ONLY (`!has_event_tenant`); tenant-scoped
/// events are excluded from unapproved cluster-admin views.
#[must_use]
pub const fn visible_in_cluster_admin_view(has_event_tenant: bool) -> bool {
    !has_event_tenant
}

/// `I-A4`: Audit log GC consumer barrier.
/// Delta at `delta_seq` can be garbage-collected past the audit consumer iff
/// `audit_captured_seq >= delta_seq` (unless bypassed by the `I-A5` safety valve).
#[must_use]
pub const fn audit_consumer_allows_delta_gc(
    delta_seq: u64,
    audit_captured_seq: u64,
    safety_valve_proceed: bool,
) -> bool {
    audit_captured_seq >= delta_seq || safety_valve_proceed
}

/// `I-A5`: Audit GC safety-valve trigger (`ProceedWithGap` iff `stall_hours > threshold_hours`).
#[must_use]
pub const fn safety_valve_proceeds_with_gap(stall_hours: u64, threshold_hours: u64) -> bool {
    stall_hours > threshold_hours
}

/// `I-A5`: Tenant-scoped write-backpressure throttle predicate.
/// Throttles writes iff the tenant opted into backpressure mode AND audit export
/// is falling behind — never affects other tenants (`!backpressure_enabled -> false`).
#[must_use]
pub const fn backpressure_should_throttle(
    backpressure_enabled: bool,
    export_falling_behind: bool,
) -> bool {
    backpressure_enabled && export_falling_behind
}
