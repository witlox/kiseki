//! Pure, zero-dependency node lifecycle, drain admission, learner catch-up,
//! and migration concurrency kernel (`I-N1..I-N7`, `I-SF3`, `I-SF4`, `I-L12`,
//! `ADR-035`) used by [`crate::node_lifecycle`].
//!
//! Verified whole-crate in place under Anneal Profile v1 (`lean-miri`-bridged
//! `CrateTheorem`).

// Clippy allowances for this module. These `*_kernel.rs` modules exist solely
// to be captured as MIR and proven by Anneal (`verification/inplace_*`), so
// they are written for PROVABILITY, not concision. Each lint below asks for a
// rewrite that changes the captured MIR, which either breaks the existing
// `Proof.lean` or moves a proof obligation into a stdlib call the MIR model
// would have to assume rather than prove.
//
//   - `if_same_then_else`: the identical arms are distinct cases of the rule.
//     The chain lowers to a `switchInt` cascade with one basic block per case,
//     which is what the proof case-splits on; `a || b || c` would lower to
//     short-circuit operators instead.
//   - `needless_bool`: `can_drain_node`'s guard-then-`true` shape is
//     deliberate. The early `return false` is the refusal branch the I-N4
//     proof reasons about, and it lowers to a `switchInt` with a distinct
//     basic block; collapsing it to `!(a && b)` lowers to short-circuit
//     operators and a single block, changing the captured MIR.
//     `cargo clippy --fix` DID attempt this rewrite on 2026-12-11 and was
//     reverted — a silent MIR change here would leave
//     `verification/inplace_node_drain_kernel/Proof.lean` proving a shape the
//     crate no longer has, caught only by the receipt's source digest.
//
// Module-level rather than per-function: every item here is proof-shaped, so
// there is no ordinary code for a blanket allow to mask.
#![allow(clippy::if_same_then_else, clippy::needless_bool)]

/// Returns `true` iff draining a node holding `target_voter_shards` voter slots
/// can maintain `replication_factor` voters across `candidate_eligible_excluding_target`
/// surviving drain-eligible (`{Active, Degraded}`) nodes (`I-N4`).
#[must_use]
pub const fn can_drain_node(
    candidate_eligible_excluding_target: u32,
    target_voter_shards: u32,
    replication_factor: u32,
) -> bool {
    if target_voter_shards > 0 && candidate_eligible_excluding_target < replication_factor {
        return false;
    }
    true
}

/// Validate a 5-state `NodeState` lifecycle transition (`I-N1`, `I-N7`).
///
/// State codes:
/// - `0 = Active`
/// - `1 = Degraded`
/// - `2 = Failed`
/// - `3 = Draining`
/// - `4 = Evicted`
///
/// Laws enforced:
/// - Self-transitions and out-of-range codes (`> 4`) are rejected.
/// - `Evicted (4)` is strictly terminal/absorbing (`from_code == 4 -> false`).
/// - `Evicted (4)` is reachable **only** from `Draining (3)`.
/// - From `Draining (3)`, only `Evicted (4)` (drain complete) or `Active (0)`
///   (`CancelDrain`, `I-N7`) is permitted.
/// - From `Failed (2)`, only `Active (0)` (recovery) or `Draining (3)`
///   (`DrainNode`) is permitted.
#[must_use]
pub const fn node_state_transition_valid(from_code: u8, to_code: u8) -> bool {
    if from_code > 4 || to_code > 4 || from_code == to_code {
        false
    } else if from_code == 4 {
        false
    } else if to_code == 4 {
        from_code == 3
    } else if from_code == 3 {
        to_code == 0
    } else if from_code == 2 {
        to_code == 0 || to_code == 3
    } else {
        // Active (0) and Degraded (1) may transition to {0, 1, 2, 3} \ {from_code}.
        true
    }
}

/// Whether a node in `state_code` is eligible to host a replacement voter slot
/// (`I-N3`, `I-N4`, `I-L12`): `{Active (0), Degraded (1)}` only; excludes
/// `Failed (2)`, `Draining (3)`, and `Evicted (4)`.
#[must_use]
pub const fn node_is_voter_replacement_eligible(state_code: u8) -> bool {
    state_code <= 1
}

/// Whether a node in `state_code` may receive new shard/leader assignments
/// (`I-N1`, `I-N2`): `Active (0)` only (`Degraded` and `Draining` accept no new
/// shard/leader assignments).
#[must_use]
pub const fn node_accepts_new_leadership(state_code: u8) -> bool {
    state_code == 0
}

/// Whether a `Draining` node may complete eviction into `Evicted (4)`
/// (`I-N2`, `I-N5`): requires `state_code == Draining (3)`, all voter
/// replacements completed (`completed_shards >= total_shards`), and all active
/// shard leaderships transferred off (`remaining_leaderships == 0`).
#[must_use]
pub const fn can_evict_draining_node(
    state_code: u8,
    completed_shards: u32,
    total_shards: u32,
    remaining_leaderships: u32,
) -> bool {
    state_code == 3 && completed_shards >= total_shards && remaining_leaderships == 0
}

/// Whether a Raft learner has caught up to the leader's committed sequence and
/// may be promoted to a full voter (`I-SF3`, `I-N3`).
#[must_use]
pub const fn can_promote_caught_up_learner(
    learner_applied_seq: u64,
    leader_committed_seq: u64,
) -> bool {
    learner_applied_seq >= leader_committed_seq
}

/// Whether running `in_flight_after` concurrent shard migrations across a
/// cluster of `num_nodes` nodes respects the `I-SF4` / `I-N5` concurrency cap
/// `max(1, num_nodes / 10)`.
///
/// Exact division-free identity over all unsigned integers:
/// `in_flight_after <= max(1, num_nodes / 10)  <=>  (in_flight_after <= 1 || 10 * in_flight_after <= num_nodes)`.
#[must_use]
pub const fn migration_within_concurrency_cap(in_flight_after: u32, num_nodes: u32) -> bool {
    if in_flight_after <= 1 {
        true
    } else {
        (in_flight_after as u64) * 10 <= (num_nodes as u64)
    }
}

/// Whether a draining voter may be removed from a shard whose voters
/// other than the draining ones number `healthy_voters` (`I-N3`): only
/// while at least the replication factor `rf` of them remain, so the
/// shard never drops below RF voters at any step of a drain. The count is
/// by membership: a voter that is down but not draining counts.
#[must_use]
pub const fn voter_removal_keeps_floor(healthy_voters: u64, rf: u64) -> bool {
    healthy_voters >= rf
}

#[cfg(test)]
mod voter_removal_floor_tests {
    use super::voter_removal_keeps_floor;

    /// I-N3: removal only while RF healthy voters remain.
    #[test]
    fn removal_needs_rf_healthy_voters() {
        assert!(voter_removal_keeps_floor(3, 3));
        assert!(voter_removal_keeps_floor(4, 3));
        assert!(!voter_removal_keeps_floor(2, 3));
        assert!(!voter_removal_keeps_floor(0, 1));
        assert!(voter_removal_keeps_floor(u64::MAX, u64::MAX));
    }
}
