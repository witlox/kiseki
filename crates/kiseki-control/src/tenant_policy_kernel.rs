//! Pure, `core`-only multi-tenant isolation, IAM, quota, compliance, and
//! retention-hold decision kernel (`I-T1`, `I-T2`, `I-T4`, `I-K5`, `I-K9`,
//! `I-K14`, `I-K15`, `I-C2`, `I-C2b`, `I-CS2`, `I-Auth4`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_tenant_policy_kernel/`.

/// HIPAA minimum bounded-staleness floor in milliseconds (`I-K9`: 2 seconds).
pub const HIPAA_STALENESS_FLOOR_MS: u64 = 2000;

/// Minimum crypto-shred key-cache TTL in seconds (`I-K15` hard engineering limit).
pub const MIN_CACHE_TTL_SECS: u64 = 5;

/// Maximum crypto-shred key-cache TTL in seconds (`I-K15`).
pub const MAX_CACHE_TTL_SECS: u64 = 300;

/// Default crypto-shred key-cache TTL in seconds (`I-K15`).
pub const DEFAULT_CACHE_TTL_SECS: u64 = 60;

/// `RequestStatus::Pending` code (`I-T4`).
pub const REQ_PENDING: u8 = 0;
/// `RequestStatus::Approved` code (`I-T4`).
pub const REQ_APPROVED: u8 = 1;
/// `RequestStatus::Denied` code (`I-T4`).
pub const REQ_DENIED: u8 = 2;
/// `RequestStatus::Expired` code (`I-T4`).
pub const REQ_EXPIRED: u8 = 3;

/// `I-T1`: Full tenant isolation over 128-bit `OrgId` halves.
/// Cross-tenant access is unconditionally denied (`acting == target`).
#[must_use]
pub const fn is_same_tenant_u128(
    acting_hi: u64,
    acting_lo: u64,
    target_hi: u64,
    target_lo: u64,
) -> bool {
    acting_hi == target_hi && acting_lo == target_lo
}

/// `I-T4`, `I-Auth4`: Zero-trust cluster-admin `AccessRequest` lifecycle transition
/// validator (`0 = Pending`, `1 = Approved`, `2 = Denied`, `3 = Expired`).
///
/// - `Pending -> Approved | Denied`
/// - `Approved -> Expired`
/// - `Denied` and `Expired` are strictly terminal/absorbing.
#[must_use]
pub const fn access_request_transition_valid(from_code: u8, to_code: u8) -> bool {
    if from_code == 0 {
        to_code == 1 || to_code == 2
    } else if from_code == 1 {
        to_code == 3
    } else {
        false
    }
}

/// `I-T4`: Cluster-admin access grant validity check.
///
/// Access is granted iff:
/// 1. `status_code == REQ_APPROVED (1)`,
/// 2. `same_tenant` holds (`request.tenant_id == target_tenant_id`), and
/// 3. `elapsed_secs < duration_hours * 3600` (strictly within the approved window).
#[must_use]
pub const fn access_grant_is_active(
    status_code: u8,
    same_tenant: bool,
    duration_hours: u32,
    elapsed_secs: u64,
) -> bool {
    if status_code != 1 || !same_tenant {
        return false;
    }
    let window_secs = (duration_hours as u64) * 3600;
    elapsed_secs < window_secs
}

/// `I-T2`: Monotonic quota hierarchy check (`Org >= Project >= Workload`).
/// Returns `true` iff every dimension of `child` is bounded by `parent`.
#[must_use]
pub const fn quota_child_within_parent(
    parent_cap: u64,
    parent_iops: u64,
    parent_meta: u64,
    child_cap: u64,
    child_iops: u64,
    child_meta: u64,
) -> bool {
    child_cap <= parent_cap && child_iops <= parent_iops && child_meta <= parent_meta
}

/// `I-T2`: Overflow-immune resource quota consumption admission.
/// Exact integer equivalent of `used + delta <= ceiling` over unbounded `Nat`.
#[must_use]
pub const fn quota_op_admitted(used: u64, delta: u64, ceiling: u64) -> bool {
    if used > ceiling {
        return false;
    }
    delta <= ceiling - used
}

/// `I-K9`, `I-CS2`: Effective bounded-staleness ceiling in milliseconds.
/// Compliance tags establish a non-overridable floor (`2000ms` for HIPAA):
/// `effective = max(view_preference_ms, compliance_floor_ms)`.
#[must_use]
pub const fn effective_staleness_ms(view_preference_ms: u64, has_hipaa: bool) -> u64 {
    let floor = if has_hipaa { 2000 } else { 0 };
    if view_preference_ms >= floor {
        view_preference_ms
    } else {
        floor
    }
}

/// `I-K14`: Compression opt-in eligibility (`!has_hipaa`).
#[must_use]
pub const fn compression_allowed(has_hipaa: bool) -> bool {
    !has_hipaa
}

/// `I-K15`: Crypto-shred key-cache TTL bounds validator (`[5, 300]` seconds).
#[must_use]
pub const fn cache_ttl_valid_secs(secs: u64) -> bool {
    secs >= 5 && secs <= 300
}

/// `I-C2`, `I-C2b`, `I-K5`: Chunk physical GC eligibility predicate.
///
/// Physical GC is permitted iff `refcount == 0` AND no retention hold is active.
/// An active retention hold unconditionally blocks physical GC even after crypto-shred.
#[must_use]
pub const fn can_gc_chunk_with_hold(refcount: u64, is_held: bool) -> bool {
    refcount == 0 && !is_held
}
