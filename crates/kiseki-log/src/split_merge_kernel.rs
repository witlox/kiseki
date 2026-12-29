//! Pure, zero-dependency shard split trigger, cross-shard `EXDEV` and
//! adjacent shard merge admission kernel (`I-L6`, `I-L8`, `I-L11`, `I-L13`,
//! `I-SF6`, `ADR-033`, `ADR-034`) used by [`crate::auto_split`] and
//! [`crate::split`].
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
//   - `fn_params_excessive_bools`: kernel predicates take every policy input
//     explicitly as flat scalars; grouping them into a struct introduces
//     aggregate locals and field projections that Profile v1 models less
//     directly than scalars.
//
// Module-level rather than per-function: every item here is proof-shaped, so
// there is no ordinary code for a blanket allow to mask.
#![allow(clippy::if_same_then_else, clippy::fn_params_excessive_bools)]

/// Multi-dimensional mandatory shard split trigger (`I-L6`):
/// fires if `delta_count >= max_deltas`, `byte_size >= max_bytes`, or
/// write throughput breaches a configured positive `max_write_bps` ceiling.
#[must_use]
pub const fn should_split_3d(
    delta_count: u64,
    max_deltas: u64,
    byte_size: u64,
    max_bytes: u64,
    write_bps: u64,
    max_write_bps: u64,
) -> bool {
    if delta_count >= max_deltas {
        true
    } else if byte_size >= max_bytes {
        true
    } else if max_write_bps > 0 {
        write_bps >= max_write_bps
    } else {
        false
    }
}

/// Full-replay split/merge safety gate against pruned delta logs (`I-SF6`):
/// allowed iff `gc_boundary_seq <= 1` (no committed deltas pruned yet).
#[must_use]
pub const fn can_replay_unpruned_delta_log(gc_boundary_seq: u64) -> bool {
    gc_boundary_seq <= 1
}

/// Whether a rename between `(src_hi, src_lo)` and `(dst_hi, dst_lo)` crosses
/// independent shard consensus domains and must fail with `EXDEV` (`I-L8`).
#[must_use]
pub const fn is_cross_shard_exdev(src_hi: u64, src_lo: u64, dst_hi: u64, dst_lo: u64) -> bool {
    src_hi != dst_hi || src_lo != dst_lo
}

/// Exact overflow-free check whether two shards' combined utilization `a + b`
/// is strictly below 25% of `ceiling` (`4 * (a + b) < ceiling`, `I-L13`).
///
/// Uses the exact unsigned identity for `ceiling > 0`:
/// `4 * (a + b) < ceiling  <=>  a + b <= ((ceiling - 1) >> 2)`.
#[must_use]
pub const fn combined_under_quarter_ceiling(a: u64, b: u64, ceiling: u64) -> bool {
    if ceiling == 0 {
        false
    } else {
        let max_combined = (ceiling - 1) >> 2;
        if a > max_combined {
            false
        } else {
            b <= max_combined - a
        }
    }
}

/// Exact floating-point-free check whether merging two shards (reducing
/// `shard_count` by `1`) preserves the `I-L11` ratio floor
/// `ratio_floor_milli / 1000` (`I-L11`, `I-L13`).
#[must_use]
pub const fn can_merge_post_ratio_milli(
    shard_count: u32,
    node_count: u32,
    ratio_floor_milli: u32,
) -> bool {
    if node_count == 0 {
        false
    } else {
        let after_merge = if shard_count > 0 { shard_count - 1 } else { 0 };
        (after_merge as u64) * 1000 >= (node_count as u64) * (ratio_floor_milli as u64)
    }
}

/// Full `I-L13` adjacent-shard merge eligibility conjunction:
/// requires adjacent key ranges, neither shard busy (`F-O6`), combined
/// utilization `< 25%` across all active dimensions, and post-merge `I-L11`
/// ratio floor preserved.
#[must_use]
pub const fn can_merge_adjacent_shards(
    ranges_adjacent: bool,
    neither_busy: bool,
    count_under_25pct: bool,
    bytes_under_25pct: bool,
    bps_under_25pct: bool,
    post_merge_ratio_ok: bool,
) -> bool {
    ranges_adjacent
        && neither_busy
        && count_under_25pct
        && bytes_under_25pct
        && bps_under_25pct
        && post_merge_ratio_ok
}
