//! Pure, zero-dependency arithmetic kernel for block [`Extent`](crate::Extent)
//! range adjacency and saturating/checked bounds (`ADR-029`, `I-C7`).
//!
//! Uses only guarded primitive `u64` operations (`core`-only, no external crates)
//! so `cargo-anneal` verifies every body in this module in place under
//! Profile v1 (`lean-miri`-bridged `CrateTheorem`).

/// Whether `offset + length` fits in `u64` without overflow (`offset + length <= u64::MAX`).
#[must_use]
pub const fn extent_end_fits(offset: u64, length: u64) -> bool {
    offset <= u64::MAX - length
}

/// Saturating exclusive end offset `min(offset + length, u64::MAX)`.
///
/// Never traps or wraps on `(u64::MAX, >0)` under `overflow-checks = true`.
#[must_use]
pub const fn extent_end_saturating(offset: u64, length: u64) -> u64 {
    if offset <= u64::MAX - length {
        offset + length
    } else {
        u64::MAX
    }
}

/// Exact mathematical adjacency predicate `[off_a, off_a + len_a)` immediately
/// precedes `off_b` (`off_a + len_a == off_b` in unbounded `Nat`), immune to
/// `u64` addition overflow across the entire `u64^3` domain.
#[must_use]
pub const fn extent_is_adjacent_before(off_a: u64, len_a: u64, off_b: u64) -> bool {
    if off_b < off_a {
        false
    } else {
        (off_b - off_a) == len_a
    }
}

/// Check whether two extents `(off_a, len_a)` and `(off_b, len_b)` are adjacent
/// in either order and their combined length `len_a + len_b` fits in `u64`.
#[must_use]
pub const fn extent_can_merge(off_a: u64, len_a: u64, off_b: u64, len_b: u64) -> bool {
    let adj = if extent_is_adjacent_before(off_a, len_a, off_b) {
        true
    } else {
        extent_is_adjacent_before(off_b, len_b, off_a)
    };
    if !adj {
        false
    } else {
        len_a <= u64::MAX - len_b
    }
}

/// Merged start offset when `extent_can_merge(off_a, len_a, off_b, len_b)` holds.
#[must_use]
pub const fn extent_merged_offset(off_a: u64, len_a: u64, off_b: u64) -> u64 {
    if extent_is_adjacent_before(off_a, len_a, off_b) {
        off_a
    } else {
        off_b
    }
}
