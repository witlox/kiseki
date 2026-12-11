//! Pure, zero-dependency shard topology, integer ratio-floor, min-leader
//! tie-break, key-range membership, and placement exponential-backoff kernel
//! (`I-L10`, `I-L11`, `I-L12`, `I-L15`, `I-SF4`, `ADR-030`, `ADR-033`) used by
//! [`crate::shard_topology`].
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
//   - `cast_possible_truncation`: the cast is guarded by a preceding
//     comparison that bounds the value below the target width, and that guard
//     is precisely what the proof establishes. Clippy cannot see it.
//
// Module-level rather than per-function: every item here is proof-shaped, so
// there is no ordinary code for a blanket allow to mask.
#![allow(clippy::if_same_then_else, clippy::cast_possible_truncation)]

/// Compute initial shard count `max(min(multiplier * active_nodes, shard_cap), shard_floor)`
/// without `u32` overflow (`I-L10`, `ADR-033 §1`).
#[must_use]
pub const fn compute_initial_shards_u32(
    multiplier: u32,
    active_nodes: u32,
    shard_cap: u32,
    shard_floor: u32,
) -> u32 {
    let raw = (multiplier as u64) * (active_nodes as u64);
    let cap = shard_cap as u64;
    let capped = if raw > cap { shard_cap } else { raw as u32 };
    if capped < shard_floor {
        shard_floor
    } else {
        capped
    }
}

/// Validate and clamp a tenant-requested initial shard count against
/// admin-configured `[min_shards, max_shards]` (`I-L10`):
/// returns `0` when `requested > max_shards` (signaling rejection above tenant
/// ceiling), otherwise `max(requested, min_shards)`.
#[must_use]
pub const fn resolve_tenant_requested_shards(
    requested: u32,
    min_shards: u32,
    max_shards: u32,
) -> u32 {
    if requested > max_shards {
        0
    } else if requested < min_shards {
        min_shards
    } else {
        requested
    }
}

/// Exact floating-point-free check whether `current_shards / active_nodes`
/// satisfies `ratio_floor_milli / 1000` (`I-L11`, default `1500` = `1.5`).
///
/// Returns `true` when `active_nodes == 0` or
/// `1000 * current_shards >= active_nodes * ratio_floor_milli`.
#[must_use]
pub const fn ratio_floor_satisfied_milli(
    current_shards: u32,
    active_nodes: u32,
    ratio_floor_milli: u32,
) -> bool {
    if active_nodes == 0 {
        true
    } else {
        (current_shards as u64) * 1000 >= (active_nodes as u64) * (ratio_floor_milli as u64)
    }
}

/// Strict total-order comparator for `I-L12` best-effort min-leader placement:
/// returns `true` iff `(cand_leaders, cand_node_id)` is strictly preferred over
/// `(curr_leaders, curr_node_id)` (fewest leaders first, deterministic tie-break
/// on lowest `NodeId`).
#[must_use]
pub const fn prefer_leader_candidate(
    curr_node_id: u64,
    curr_leaders: u32,
    cand_node_id: u64,
    cand_leaders: u32,
) -> bool {
    if cand_leaders < curr_leaders {
        true
    } else if cand_leaders == curr_leaders {
        cand_node_id < curr_node_id
    } else {
        false
    }
}

/// Check whether `key_prefix` falls inside a shard's key range
/// `[range_start, range_end)` (or inclusive `[range_start, range_end]` on the
/// final shard absorbing the key-space tail) (`I-L10`, `I-L15`).
#[must_use]
pub const fn key_in_shard_range_u64(
    key_prefix: u64,
    range_start: u64,
    range_end: u64,
    is_last_shard: bool,
) -> bool {
    if key_prefix < range_start {
        false
    } else if is_last_shard {
        key_prefix <= range_end
    } else {
        key_prefix < range_end
    }
}

/// Advance per-shard placement backoff exponentially (`2 * current_secs`)
/// clamped to `[floor_secs, cap_secs]`, with `floor_secs` taking precedence if
/// `cap_secs < floor_secs` (`I-SF4`: default `[7200s (2h), 86400s (24h)]`).
///
/// Also enforces the `I-SF4` reset floor: passing `current_secs = 0` (or any
/// reset value `< floor_secs / 2`) never produces a backoff below `floor_secs`.
#[must_use]
pub const fn next_placement_backoff_secs(current_secs: u64, floor_secs: u64, cap_secs: u64) -> u64 {
    if cap_secs < floor_secs {
        floor_secs
    } else if current_secs >= cap_secs {
        cap_secs
    } else if current_secs > cap_secs - current_secs {
        cap_secs
    } else {
        let doubled = current_secs + current_secs;
        if doubled < floor_secs {
            floor_secs
        } else {
            doubled
        }
    }
}
