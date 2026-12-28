//! Pure, `core`-only decisions on when a record leaves the audit log (`I-A8`, `ADR-009` §3–§5):
//! whether a horizon may move, whether a limit has passed, and whether a record may leave.
//!
//! Formally verified via Anneal in `verification/inplace_audit_retention_kernel/`.

/// The horizon of a tenant, class and node may be at `to_ms` next: it only advances, does not
/// pass what the node has handed over, and nothing before it was owed less than a window ago.
/// What a node owes, it owes from when it was last `away_ms` from the log.
#[must_use]
pub const fn horizon_moves(
    from_ms: u64,
    to_ms: u64,
    handed_over_to_ms: u64,
    away_ms: u64,
    now_ms: u64,
    window_ms: u64,
) -> bool {
    from_ms < to_ms
        && to_ms <= handed_over_to_ms
        && window_ms <= now_ms
        && away_ms <= now_ms - window_ms
        && to_ms <= now_ms - window_ms
}

/// All that is before `to_ms` has been kept for `kept_ms`.
#[must_use]
pub const fn retention_has_ended(to_ms: u64, now_ms: u64, kept_ms: u64) -> bool {
    kept_ms <= now_ms && to_ms <= now_ms - kept_ms
}

/// A record may leave: nobody holds it, the receiver has it if there is one, and its time is
/// over, or it is of a deferred class and there are more than there may be.
#[allow(clippy::fn_params_excessive_bools)] // MIR profile: scalars only
#[must_use]
pub const fn record_may_leave(
    held: bool,
    has_receiver: bool,
    confirmed: bool,
    retention_ended: bool,
    deferred_class: bool,
    over_share: bool,
) -> bool {
    !held && (!has_receiver || confirmed) && (retention_ended || (deferred_class && over_share))
}
