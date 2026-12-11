//! Extent — a contiguous range on a block device.

use serde::{Deserialize, Serialize};

use crate::extent_kernel::{
    extent_can_merge, extent_end_fits, extent_end_saturating, extent_is_adjacent_before,
    extent_merged_offset,
};

/// A contiguous range of blocks on a device.
///
/// All offsets and lengths are in bytes, aligned to the device's
/// physical block size.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct Extent {
    /// Byte offset from the start of the data region.
    pub offset: u64,
    /// Length in bytes (block-aligned).
    pub length: u64,
}

impl Extent {
    /// Create a new extent.
    #[must_use]
    pub fn new(offset: u64, length: u64) -> Self {
        Self { offset, length }
    }

    /// End offset (exclusive), saturating at `u64::MAX` rather than panicking
    /// or wrapping on pathological `(offset, length)` pairs.
    #[must_use]
    pub const fn end(&self) -> u64 {
        extent_end_saturating(self.offset, self.length)
    }

    /// Checked exclusive end offset (`None` if `offset + length > u64::MAX`).
    #[must_use]
    pub const fn checked_end(&self) -> Option<u64> {
        if extent_end_fits(self.offset, self.length) {
            Some(self.offset + self.length)
        } else {
            None
        }
    }

    /// Check if this extent is adjacent to (and directly before) another
    /// in exact mathematical arithmetic (`self.offset + self.length == other.offset`).
    #[must_use]
    pub const fn is_adjacent_before(&self, other: &Self) -> bool {
        extent_is_adjacent_before(self.offset, self.length, other.offset)
    }

    /// Merge with an adjacent extent. Returns `None` if not adjacent or if
    /// the combined length would overflow `u64`.
    #[must_use]
    pub const fn merge(&self, other: &Self) -> Option<Self> {
        if extent_can_merge(self.offset, self.length, other.offset, other.length) {
            let start = extent_merged_offset(self.offset, self.length, other.offset);
            Some(Self {
                offset: start,
                length: self.length + other.length,
            })
        } else {
            None
        }
    }
}

impl std::fmt::Display for Extent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{:#x}..{:#x} ({} bytes)]",
            self.offset,
            self.end(),
            self.length
        )
    }
}

impl Ord for Extent {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.offset.cmp(&other.offset)
    }
}

impl PartialOrd for Extent {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_adjacent() {
        let a = Extent::new(0, 4096);
        let b = Extent::new(4096, 4096);
        let merged = a.merge(&b).unwrap();
        assert_eq!(merged, Extent::new(0, 8192));
    }

    #[test]
    fn merge_non_adjacent_returns_none() {
        let a = Extent::new(0, 4096);
        let b = Extent::new(8192, 4096);
        assert!(a.merge(&b).is_none());
    }

    #[test]
    fn merge_reversed() {
        let a = Extent::new(4096, 4096);
        let b = Extent::new(0, 4096);
        let merged = a.merge(&b).unwrap();
        assert_eq!(merged, Extent::new(0, 8192));
    }

    #[test]
    fn overflow_boundary_does_not_panic_or_false_merge() {
        let top = Extent::new(u64::MAX, 1);
        let zero = Extent::new(0, 4096);
        assert_eq!(top.end(), u64::MAX);
        assert_eq!(top.checked_end(), None);
        assert!(!top.is_adjacent_before(&zero));
        assert!(top.merge(&zero).is_none());
    }
}
