//! Pure, `core`-only key-epoch lifecycle, crypto-shred compliance, dedup
//! mode isolation, AAD binding, and KMS circuit-breaker decision kernel
//! (`I-K5`, `I-K6`, `I-K10`, `I-K15`, `I-K16`, `I-K17`, `I-K20`, `I-X2`,
//! `I-C2b`, `ADR-011`, `ADR-028`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_key_epoch_dedup_kernel/`.

/// `DedupPolicy::CrossTenant` code (`I-K10`, `I-X2`).
pub const DEDUP_CROSS_TENANT: u8 = 0;
/// `DedupPolicy::TenantIsolated` code (`I-K10`, `I-X2`).
pub const DEDUP_TENANT_ISOLATED: u8 = 1;

/// `CircuitState::Closed` code (`ADR-028`).
pub const CIRCUIT_CLOSED: u8 = 0;
/// `CircuitState::Open` code (`ADR-028`).
pub const CIRCUIT_OPEN: u8 = 1;
/// `CircuitState::HalfOpen` code (`ADR-028`).
pub const CIRCUIT_HALF_OPEN: u8 = 2;

/// `I-K5`, `I-K6`: Key-epoch admissibility check within the active rotation window
/// and above any crypto-shred fence.
///
/// An epoch is admissible iff:
/// - `epoch > 0` (epoch 0 is uninitialized/sentinel),
/// - `min_retained_epoch <= epoch <= current_epoch` (coexisting rotation window), and
/// - `shredded_before_epoch <= epoch` (not fenced out by prior crypto-shred / cutover).
#[must_use]
pub const fn epoch_admissible_in_window(
    epoch: u64,
    current_epoch: u64,
    min_retained_epoch: u64,
    shredded_before_epoch: u64,
) -> bool {
    epoch > 0
        && epoch <= current_epoch
        && epoch >= min_retained_epoch
        && epoch >= shredded_before_epoch
}

/// `I-K6`: Overflow-safe strictly monotonic epoch increment on key rotation.
#[must_use]
pub const fn next_rotated_epoch(current_max_epoch: u64) -> u64 {
    if current_max_epoch < u64::MAX {
        current_max_epoch + 1
    } else {
        u64::MAX
    }
}

/// `I-K6`, `I-K20`: Atomic provider/epoch cutover gate.
/// Switch / retirement is permitted iff the background re-wrap worker was not
/// cancelled, experienced zero failures, and re-wrapped 100% of envelopes (`completed >= total`).
#[must_use]
pub const fn rewrap_ready_for_atomic_switch(
    completed: u64,
    failed: u64,
    total: u64,
    cancelled: bool,
) -> bool {
    !cancelled && failed == 0 && completed >= total
}

/// `I-K6`: Overflow-immune worker termination check (`cancelled || completed + failed >= total`).
#[must_use]
pub const fn rewrap_progress_is_done(
    completed: u64,
    failed: u64,
    total: u64,
    cancelled: bool,
) -> bool {
    if cancelled || completed >= total {
        return true;
    }
    failed >= total - completed
}

/// `I-K5`, `I-C2b`, ADR-010 §3–4: crypto-shred is admitted when no
/// compliance tag implies retention, or a retention hold is active (GC
/// stays blocked by the hold), or the audited override is given.
#[must_use]
pub const fn can_shred_with_compliance(
    retention_implied: bool,
    hold_active: bool,
    force_override: bool,
) -> bool {
    !retention_implied || hold_active || force_override
}

/// `I-K10`, `I-X2`: Dedup mode admissibility (`0 = CrossTenant`, `1 = TenantIsolated`).
/// `TenantIsolated` strictly requires a tenant-scoped HMAC key (`has_tenant_key == true`).
#[must_use]
pub const fn dedup_mode_admissible(policy_code: u8, has_tenant_key: bool) -> bool {
    if policy_code == 0 {
        true
    } else if policy_code == 1 {
        has_tenant_key
    } else {
        false
    }
}

/// `ADR-028`, `I-K16`: Overflow-immune KMS circuit-breaker request admission.
/// - `Closed (0)` -> allowed (`true`)
/// - `Open (1)` -> allowed iff `now_secs >= last_failure_secs && now_secs - last_failure_secs >= probe_interval_secs`
/// - `HalfOpen (2)` or invalid -> rejected (`false`, single probe already in flight)
#[must_use]
pub const fn circuit_breaker_allows_request(
    state_code: u8,
    now_secs: u64,
    last_failure_secs: u64,
    probe_interval_secs: u64,
) -> bool {
    if state_code == 0 {
        true
    } else if state_code == 1 {
        now_secs >= last_failure_secs && now_secs - last_failure_secs >= probe_interval_secs
    } else {
        false
    }
}

/// `I-K10`: Chunk ID form. `true` = keyed by the tenant key, `false` =
/// global content hash. Keyed exactly for `TenantIsolated (1)`; the
/// caller refuses an inadmissible mode first ([`dedup_mode_admissible`]).
#[must_use]
pub const fn chunk_id_keyed(policy_code: u8) -> bool {
    policy_code == 1
}

/// `I-K6`: Master-key epoch retention on a node. An epoch is kept iff it
/// is the current (sealing) epoch or the keyserver still retains it, so a
/// rotation never drops an epoch that data sealed under it still needs.
#[must_use]
pub const fn master_epoch_kept(epoch: u64, current: u64, retained_by_keyserver: bool) -> bool {
    epoch == current || retained_by_keyserver
}
