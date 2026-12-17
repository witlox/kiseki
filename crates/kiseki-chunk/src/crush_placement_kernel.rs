//! Pure, zero-dependency CRUSH distinctness (`I-D4`), affinity pool size-band
//! routing & durability immutability (`I-C3`, `I-C4`, `I-C6`), and 6-state
//! device lifecycle / removal admission (`I-D2`, `I-D5`) kernel used by
//! [`crate::placement`], [`crate::pool`], [`crate::device`], [`crate::store`],
//! and [`crate::persistent_store`].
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
//
// Module-level rather than per-function: every item here is proof-shaped, so
// there is no ordinary code for a blanket allow to mask.
#![allow(clippy::if_same_then_else)]

/// Whether `n_fragments` can be placed across `online_devices` distinct physical
/// devices (`I-D4`).
#[must_use]
pub const fn can_place_fragments(n_fragments: u64, online_devices: u64) -> bool {
    n_fragments > 0 && online_devices >= n_fragments
}

/// Map a slot index `next_slot` drawn from the `N - 1` remaining online devices
/// (after removing `removed_slot`) back into the original `N`-device index space
/// (`I-D4` sampling-without-replacement distinctness kernel).
///
/// Guarantees `lifted != removed_slot` and strict order-preserving injectivity
/// for all `next_slot < u64::MAX`.
#[must_use]
pub const fn lift_removed_device_slot(removed_slot: u64, next_slot: u64) -> u64 {
    if next_slot < removed_slot {
        next_slot
    } else if next_slot < u64::MAX {
        next_slot + 1
    } else {
        u64::MAX
    }
}

/// Classify an encrypted write of `data_size` bytes into the ADR-024 3-tier
/// durability size band (`I-C3`):
/// `0 = Inline`, `1 = Replicated`, `2 = Erasure`.
#[must_use]
pub const fn classify_write_band_code(
    data_size: u64,
    inline_threshold: u64,
    replication_ceiling: u64,
) -> u8 {
    if data_size <= inline_threshold {
        0
    } else if data_size <= replication_ceiling {
        1
    } else {
        2
    }
}

/// Clamp a pool's configured `inline_threshold_bytes` into `[floor, ceiling]`
/// with `floor` taking precedence as defense-in-depth (`ADR-030`, `I-C3`).
#[must_use]
pub const fn effective_pool_inline_threshold(configured: u64, floor: u64, ceiling: u64) -> u64 {
    let capped = if configured > ceiling {
        ceiling
    } else {
        configured
    };
    if capped < floor {
        floor
    } else {
        capped
    }
}

/// Whether `SetPoolDurability` may mutate a pool's durability strategy in place
/// without an explicit `ReencodePool` migration (`I-C4`, `I-C6`).
#[must_use]
pub const fn can_change_pool_durability(used_bytes: u64) -> bool {
    used_bytes == 0
}

/// Validate a 6-state `DeviceState` lifecycle transition (`I-D2`, `I-D5`).
///
/// State codes: `0 = Healthy`, `1 = Warning`, `2 = Degraded`, `3 = Evacuating`,
/// `4 = Removed`, `5 = Failed`.
///
/// Laws enforced:
/// - Self-transitions and out-of-range codes (`> 5`) are rejected.
/// - `Removed (4)` is strictly terminal/absorbing (`from_code == 4 -> false`).
/// - `Removed (4)` is reachable **only** from `Evacuating (3)` (no state may
///   bypass evacuation straight to `Removed`).
#[must_use]
pub const fn device_transition_valid(from_code: u8, to_code: u8) -> bool {
    if from_code > 5 || to_code > 5 || from_code == to_code {
        false
    } else if from_code == 4 {
        false
    } else if to_code == 4 {
        from_code == 3
    } else if from_code == 3 {
        // Evacuating -> Healthy (CancelEvacuation) or Failed (device died mid-drain).
        to_code == 0 || to_code == 5
    } else if from_code == 5 {
        // Failed -> Evacuating (repair/drain) or Healthy (transient recovery).
        to_code == 3 || to_code == 0
    } else {
        // Healthy (0), Warning (1), Degraded (2) may transition among {0, 1, 2, 3, 5}.
        true
    }
}

/// Whether `RemoveDevice` is permitted for a device (`I-D5`):
/// requires `state == Removed (4)` (post-evacuation) and zero remaining chunks.
#[must_use]
pub const fn can_remove_device_state(state_code: u8, chunk_count: u64) -> bool {
    state_code == 4 && chunk_count == 0
}

/// `I-L5`: Whether a chunk write is durable: its acks reach both the
/// configured `min_acks` and `min_fragments` (the EC read minimum, so the
/// chunk is reconstructible; `0` for replication). The ack-before-ref
/// ordering in the gateway turns this into "a referenced chunk is durable".
#[must_use]
pub const fn chunk_write_durable(acks: u64, min_acks: u64, min_fragments: u64) -> bool {
    if acks < min_acks {
        false
    } else {
        acks >= min_fragments
    }
}
