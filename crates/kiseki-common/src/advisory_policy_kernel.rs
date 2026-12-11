//! Pure, `core`-only workflow advisory policy inheritance, opt-out lifecycle,
//! monotonic phase-ring CAS, capability containment, and anti-oracle scope
//! error-code decision kernel (`I-WA1`, `I-WA3`, `I-WA6`, `I-WA7`, `I-WA9`,
//! `I-WA10..I-WA15`, `I-WA18`, `I-WA19`).
//!
//! Shared across `kiseki-control` and `kiseki-advisory` (`ADV-3`-safe) and
//! formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_advisory_workflow_policy_kernel/`.

/// `AdvisoryState::Enabled` / `OptOutState::Enabled` code (`I-WA12`).
pub const ADV_STATE_ENABLED: u8 = 0;
/// `AdvisoryState::Draining` / `OptOutState::Draining` code (`I-WA12`).
pub const ADV_STATE_DRAINING: u8 = 1;
/// `AdvisoryState::Disabled` / `OptOutState::Disabled` code (`I-WA12`).
pub const ADV_STATE_DISABLED: u8 = 2;

/// Uniform proto error code for both missing and unauthorized targets (`I-WA6`, `I-WA15`, `I-WA19`).
pub const PROTO_CODE_SCOPE_NOT_FOUND: u8 = 14;

/// `I-WA7`: Monotonic 4D hint-budget narrowing across `Cluster >= Org >= Project >= Workload`.
#[must_use]
// clippy::too_many_arguments — 8 scalars = the 4 budget dimensions on each
// side of the parent/child comparison. Grouping them into structs would
// introduce aggregate locals and field projections into the captured MIR,
// which Profile v1 models less directly than flat scalars; the flat signature
// keeps the body a pure scalar predicate the Anneal proof can discharge
// arithmetically. Kernel predicates take every policy input explicitly by
// design — see `verification/inplace_advisory_workflow_policy_kernel/`.
#[allow(clippy::too_many_arguments)]
pub const fn budget_child_within_parent(
    parent_hints_per_sec: u32,
    parent_concurrent_flows: u32,
    parent_phases_per_workflow: u32,
    parent_prefetch_bytes: u64,
    child_hints_per_sec: u32,
    child_concurrent_flows: u32,
    child_phases_per_workflow: u32,
    child_prefetch_bytes: u64,
) -> bool {
    child_hints_per_sec <= parent_hints_per_sec
        && child_concurrent_flows <= parent_concurrent_flows
        && child_phases_per_workflow <= parent_phases_per_workflow
        && child_prefetch_bytes <= parent_prefetch_bytes
}

/// `I-WA12`: Opt-out state machine transition validator
/// (`0 = Enabled`, `1 = Draining`, `2 = Disabled`).
///
/// - Forward opt-out cycle (`!is_admin_reversal`):
///   `Enabled -> Draining`, `Draining -> Disabled`, and emergency
///   `Enabled -> Disabled` for `is_cluster_admin`.
/// - Administrative reversal (`is_admin_reversal`):
///   `Disabled -> Enabled` as a single transition (`Draining -> Enabled` forbidden).
#[must_use]
pub const fn advisory_opt_out_transition_valid(
    from_code: u8,
    to_code: u8,
    is_cluster_admin: bool,
    is_admin_reversal: bool,
) -> bool {
    if is_admin_reversal {
        from_code == ADV_STATE_DISABLED && to_code == ADV_STATE_ENABLED
    } else if from_code == ADV_STATE_ENABLED {
        if to_code == ADV_STATE_DRAINING {
            true
        } else if to_code == ADV_STATE_DISABLED {
            is_cluster_admin
        } else {
            false
        }
    } else if from_code == ADV_STATE_DRAINING {
        to_code == ADV_STATE_DISABLED
    } else {
        false
    }
}

/// `I-WA12`: Whether new `DeclareWorkflow` requests are accepted in `state_code`.
#[must_use]
pub const fn advisory_state_allows_declare(state_code: u8) -> bool {
    state_code == ADV_STATE_ENABLED
}

/// `I-WA12`: Whether in-flight workflows may continue processing hints in `state_code`.
#[must_use]
pub const fn advisory_state_allows_existing_hints(state_code: u8) -> bool {
    state_code == ADV_STATE_ENABLED || state_code == ADV_STATE_DRAINING
}

/// `I-WA13`: Strict monotonic phase advancement predicate (`requested > current`).
#[must_use]
pub const fn phase_advance_is_monotonic(current_phase: u64, requested_phase: u64) -> bool {
    requested_phase > current_phase
}

/// `I-WA13`: Bounded last-`K` phase ring eviction trigger (`len_after_push > max_history`).
#[must_use]
pub const fn phase_ring_should_evict(history_len_after_push: u64, max_history: u64) -> bool {
    history_len_after_push > max_history
}

/// `I-WA10`: Workflow capability handle TTL expiry predicate (`ttl > 0 && elapsed > ttl`).
#[must_use]
pub const fn workflow_ttl_is_expired(ttl_secs: u64, elapsed_secs: u64) -> bool {
    ttl_secs > 0 && elapsed_secs > ttl_secs
}

/// `I-WA1`, `I-WA14`, `I-WA18`: Capability containment check ensuring hints
/// never bypass active retention holds, never exceed workload priority caps,
/// and `PhaseAdvance` rejects prospectively revoked profiles.
#[must_use]
pub const fn hint_within_capability_bounds(
    has_retention_hold: bool,
    is_temp_intent: bool,
    req_priority_code: u8,
    max_priority_code: u8,
    profile_allowed_on_advance: bool,
) -> bool {
    (!has_retention_hold || !is_temp_intent)
        && req_priority_code <= max_priority_code
        && profile_allowed_on_advance
}

/// `I-WA6`, `I-WA15`, `I-WA19`: Anti-oracle uniform scope error code selector.
/// Returns `0` (`OK`) iff `target_exists && caller_owns_target`, and uniform
/// `14` (`SCOPE_NOT_FOUND`) for both non-existent and unauthorized targets.
#[must_use]
pub const fn uniform_scope_error_code(target_exists: bool, caller_owns_target: bool) -> u8 {
    if target_exists && caller_owns_target {
        0
    } else {
        PROTO_CODE_SCOPE_NOT_FOUND
    }
}
