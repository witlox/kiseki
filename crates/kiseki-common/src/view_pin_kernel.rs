//! Pure, `core`-only MVCC read-pin TTL, snapshot retention, watermark
//! monotonicity, and bounded-staleness decision kernel (`I-V1..I-V4`, `I-CS2`,
//! `I-K9`, `I-L4`, `ADR-040`).
//!
//! Formally verified via Anneal (`lean-miri` Profile v1 `CrateTheorem`) in
//! `verification/inplace_view_pin_kernel/`.

/// Default cluster-wide maximum MVCC read-pin TTL in milliseconds (`I-V4`: 5 minutes).
pub const DEFAULT_MAX_PIN_TTL_MS: u64 = 300_000;

/// `ViewState::Building` code (`I-V1`, `I-V2`).
pub const VIEW_BUILDING: u8 = 0;
/// `ViewState::Active` code (`I-V1`, `I-V2`).
pub const VIEW_ACTIVE: u8 = 1;
/// `ViewState::Discarded` code (`I-V1`).
pub const VIEW_DISCARDED: u8 = 2;

/// `I-V4`: Clamp a requested MVCC read-pin TTL to the cluster-wide maximum so
/// unbounded pins cannot block compaction or delta GC indefinitely.
#[must_use]
pub const fn clamp_pin_ttl_ms(requested_ttl_ms: u64, max_ttl_ms: u64) -> u64 {
    if requested_ttl_ms > max_ttl_ms {
        max_ttl_ms
    } else {
        requested_ttl_ms
    }
}

/// `I-V4`: Overflow-immune MVCC read-pin expiration check.
/// Exact integer equivalent of `saturating_sub(now_ms, acquired_at_ms) > ttl_ms`.
#[must_use]
pub const fn is_pin_expired(acquired_at_ms: u64, ttl_ms: u64, now_ms: u64) -> bool {
    if now_ms <= acquired_at_ms {
        return false;
    }
    now_ms - acquired_at_ms > ttl_ms
}

/// `I-V4`, `I-L4`: Snapshot protection predicate.
/// A read pin blocks GC/compaction of `candidate_seq` iff the pin has NOT expired
/// and `candidate_seq <= pin_position`. Expiration immediately revokes snapshot protection.
#[must_use]
pub const fn pin_protects_sequence(
    pin_position: u64,
    is_expired: bool,
    candidate_seq: u64,
) -> bool {
    !is_expired && candidate_seq <= pin_position
}

/// `I-V3`, `I-CS2`, `I-K9`: Overflow-immune bounded-staleness check.
/// Returns `true` iff `saturating_sub(now_ms, last_advanced_ms) <= max_staleness_ms`.
#[must_use]
pub const fn is_within_staleness_bound(
    last_advanced_ms: u64,
    now_ms: u64,
    max_staleness_ms: u64,
) -> bool {
    if now_ms <= last_advanced_ms {
        return true;
    }
    now_ms - last_advanced_ms <= max_staleness_ms
}

/// `I-V2`: Monotonic view watermark update (`max(current_watermark, position)`).
#[must_use]
pub const fn next_view_watermark(current_watermark: u64, position: u64) -> u64 {
    if position > current_watermark {
        position
    } else {
        current_watermark
    }
}

/// `I-V1`, `I-V2`: View state transition on watermark advance
/// (`0 = Building`, `1 = Active`, `2 = Discarded`).
/// - `Discarded (2)` stays `Discarded (2)`.
/// - `Building (0)` transitions to `Active (1)` once the effective watermark is `> 0`.
/// - `Active (1)` stays `Active (1)`.
#[must_use]
pub const fn next_view_state_on_advance(state_code: u8, new_watermark: u64) -> u8 {
    if state_code == 2 {
        2
    } else if state_code == 0 {
        if new_watermark > 0 {
            1
        } else {
            0
        }
    } else if state_code == 1 {
        1
    } else {
        2
    }
}

/// `I-V3`: the POSIX read floor, which `I-V5` also asks of an object read
/// that presents a perspective sequence. A POSIX read on any node is served only
/// once the store it reads from has applied the log up to `required`, the
/// shard leader's barrier position: the tip after every intent the leader
/// held when the read began has been incorporated, confirmed by a
/// `ReadIndex` round. Returns `true` iff `applied >= required`.
#[must_use]
pub const fn posix_read_floor_met(applied: u64, required: u64) -> bool {
    applied >= required
}

/// `I-V4`, clause (I): a pin that was made at `pinned_at` of a shard's Raft log keeps a chunk
/// that lost its last reference at `dropped_at`, until it has expired. What was dropped before
/// the pin was made is in none of the states that it keeps.
#[must_use]
pub const fn pin_keeps_dropped(pinned_at: u64, is_expired: bool, dropped_at: u64) -> bool {
    !is_expired && pinned_at < dropped_at
}
