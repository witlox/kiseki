//! Pure, zero-dependency Hybrid Logical Clock (`I-T5`) and clock-skew (`I-T6`)
//! decision kernel used by [`crate::time`] and [`crate::clock_skew`].
//!
//! Kept free of external crate dependencies (`serde`) and derived `fmt::Debug`
//! impls so `cargo-anneal` verifies every callable body in this module as a
//! whole crate under Profile v1 (`lean-miri`-bridged `CrateTheorem`).

/// Whether `HybridLogicalClock::tick` produces a valid strictly-greater HLC
/// (`false` iff `physical_ms == u64::MAX && logical == u32::MAX && now_physical_ms <= physical_ms`).
#[must_use]
pub const fn hlc_tick_valid(physical_ms: u64, logical: u32, now_physical_ms: u64) -> bool {
    if now_physical_ms > physical_ms {
        true
    } else if logical < u32::MAX {
        true
    } else {
        physical_ms < u64::MAX
    }
}

/// Next physical component produced by `HybridLogicalClock::tick` (`I-T5`).
#[must_use]
pub const fn hlc_tick_phys(physical_ms: u64, logical: u32, now_physical_ms: u64) -> u64 {
    if now_physical_ms > physical_ms {
        now_physical_ms
    } else if logical < u32::MAX {
        physical_ms
    } else if physical_ms < u64::MAX {
        physical_ms + 1
    } else {
        physical_ms
    }
}

/// Next logical counter produced by `HybridLogicalClock::tick` (`I-T5`).
#[must_use]
pub const fn hlc_tick_logical(physical_ms: u64, logical: u32, now_physical_ms: u64) -> u32 {
    if now_physical_ms > physical_ms {
        0
    } else if logical < u32::MAX {
        logical + 1
    } else if physical_ms < u64::MAX {
        0
    } else {
        logical
    }
}

/// Absolute clock skew `|local_hlc_ms - remote_hlc_ms|` in milliseconds (`I-T6`).
#[must_use]
pub const fn skew_abs_ms(local_hlc_ms: u64, remote_hlc_ms: u64) -> u64 {
    if local_hlc_ms >= remote_hlc_ms {
        local_hlc_ms - remote_hlc_ms
    } else {
        remote_hlc_ms - local_hlc_ms
    }
}

/// Classify maximum observed clock skew (ms) against soft and hard limits (`I-T6`).
///
/// Returns `0` (`Normal`), `1` (`Warning`), or `2` (`Critical`).
#[must_use]
pub const fn classify_skew_code(max_skew_ms: u64, soft_limit_ms: u64, hard_limit_ms: u64) -> u8 {
    if max_skew_ms > hard_limit_ms {
        2
    } else if max_skew_ms > soft_limit_ms {
        1
    } else {
        0
    }
}

/// Whether writes must be refused due to critical clock skew (`I-T6`).
#[must_use]
pub const fn should_refuse_skew_writes(
    max_skew_ms: u64,
    soft_limit_ms: u64,
    hard_limit_ms: u64,
) -> bool {
    classify_skew_code(max_skew_ms, soft_limit_ms, hard_limit_ms) == 2
}
