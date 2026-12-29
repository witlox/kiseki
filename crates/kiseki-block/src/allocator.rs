//! Bitmap-based extent allocator with in-memory free-list cache.
//!
//! Bitmap is the ground truth (on disk). Free-list is a derived
//! B-tree cache rebuilt from bitmap on startup. Per ADR-029.

use std::collections::BTreeMap;

use crate::block_alloc_kernel::{
    alloc_split_remainder_len, extent_is_pow2_block_aligned, free_range_in_bounds,
    is_power_of_two_u32, used_blocks_from_free,
};
use crate::error::AllocError;
use crate::extent::Extent;

/// What [`BitmapAllocator::keep_only`] changed, in blocks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Corrected {
    /// The map had them free, and something is there.
    pub taken: u64,
    /// The map had them in use, and nothing is there.
    pub freed: u64,
}

/// Bitmap-based block allocator.
///
/// Thread safety: callers must serialize access via Mutex per device
/// (allocation is microseconds; I/O is the bottleneck).
pub struct BitmapAllocator {
    /// Total blocks in the data region.
    total_blocks: u64,
    /// Block size in bytes.
    block_size: u32,
    /// Allocation bitmap: 1 = allocated, 0 = free.
    bitmap: Vec<u8>,
    /// Free-list cache: offset → length (in blocks), sorted by offset.
    free_list: BTreeMap<u64, u64>,
    /// Maximum extent size in blocks.
    max_extent_blocks: u64,
}

/// Maximum extent size: 16 MiB + 8 bytes of per-extent header/CRC
/// overhead — i.e. enough to hold a **16 MiB payload** plus the
/// `FileBackedDevice` framing (`HEADER_SIZE + CRC_SIZE = 8 B`).
///
/// GH #38 (2026-05-15): the prior 16 MiB-exactly cap rejected every
/// EC-4+2 fragment write on a 6-node `default` profile cluster. The
/// gateway's `MAX_PLAINTEXT_PER_CHUNK = 64 MiB` splits into four
/// 16 MiB data shards under EC-4+2; `write_fragment` then calls
/// `device.alloc(16 MiB)`, the file backend wraps it as
/// `16 MiB + 8 B = 16777224`, and the bitmap allocator returned
/// `RequestTooLarge`. Caller could not retry — `write_fragment`
/// stores a single extent per `(chunk_id, fragment_index)`. Bumping
/// the cap to include the 8 B of framing lets a 16 MiB payload fit
/// in one extent without changing the **payload semantic** (still
/// 16 MiB per fragment); the underlying extent rounds up to one
/// extra 4 KiB block per request, which is a negligible cost given
/// the bitmap allocator's block-level accounting.
///
/// Public so chunk-store callers can pre-chunk payloads larger than
/// one extent. A single `alloc()` call returns at most this many
/// bytes; for larger payloads, callers must loop. See
/// [`crate::file::FileBackedDevice::write`] for the per-extent
/// header + CRC trailer overhead the caller must subtract from this
/// to size each chunk (i.e. use `MAX_EXTENT_PAYLOAD_BYTES = 16 MiB`,
/// which subtracts the 8 B framing back out).
pub const MAX_EXTENT_BYTES: u64 = 16 * 1024 * 1024 + 8;

impl BitmapAllocator {
    /// Create a new allocator for a device.
    ///
    /// The bitmap is initialized to all-free (zeros).
    #[must_use]
    pub fn new(total_blocks: u64, block_size: u32) -> Self {
        assert!(block_size > 0, "block_size must be positive");
        #[allow(clippy::cast_possible_truncation)]
        // bitmap index always fits in usize for practical device sizes
        let bitmap_bytes = total_blocks.div_ceil(8) as usize;
        let bitmap = vec![0u8; bitmap_bytes];
        // GH #38: `div_ceil` so an extent capped at
        // `MAX_EXTENT_BYTES = 16 MiB + 8 B` rounds *up* to a whole
        // number of blocks (4097 × 4 KiB = 16 MiB + 4 KiB for the
        // default block size). Plain `/` would truncate to 4096 and
        // re-reject the 16 MiB + 8 B framed request — defeating the
        // whole point of the cap bump. Pin the block-aligned upper
        // bound at "smallest block count ≥ MAX_EXTENT_BYTES".
        let max_extent_blocks = MAX_EXTENT_BYTES.div_ceil(u64::from(block_size));

        let mut alloc = Self {
            total_blocks,
            block_size,
            bitmap,
            free_list: BTreeMap::new(),
            max_extent_blocks,
        };
        alloc.rebuild_free_list();
        alloc
    }

    /// Create an allocator from an existing bitmap (loaded from device).
    #[must_use]
    pub fn from_bitmap(bitmap: Vec<u8>, total_blocks: u64, block_size: u32) -> Self {
        assert!(block_size > 0, "block_size must be positive");
        // GH #38: see `new()` for the `div_ceil` rationale.
        let max_extent_blocks = MAX_EXTENT_BYTES.div_ceil(u64::from(block_size));
        let mut alloc = Self {
            total_blocks,
            block_size,
            bitmap,
            free_list: BTreeMap::new(),
            max_extent_blocks,
        };
        alloc.rebuild_free_list();
        alloc
    }

    /// Allocate an extent of at least `size_bytes`.
    ///
    /// Returns one contiguous extent. For payloads larger than
    /// [`MAX_EXTENT_BYTES`], returns
    /// [`AllocError::RequestTooLarge`] — callers must split into
    /// multiple extents themselves.
    pub fn alloc(&mut self, size_bytes: u64) -> Result<Extent, AllocError> {
        let blocks_needed = size_bytes.div_ceil(u64::from(self.block_size));

        if blocks_needed == 0 {
            tracing::warn!("block alloc: zero-size allocation requested");
            return Err(AllocError::Inconsistency("zero-size allocation".into()));
        }

        // Bug 5 (GCP 2026-05-04): silently truncating oversized
        // requests to the per-extent cap led the chunk store to write
        // payloads beyond the allocated extent, corrupting neighbors.
        // Surface a clear error so callers split into multiple extents
        // explicitly.
        if blocks_needed > self.max_extent_blocks {
            tracing::warn!(
                requested = size_bytes,
                max_per_extent = MAX_EXTENT_BYTES,
                "block alloc: request exceeds per-extent cap",
            );
            return Err(AllocError::RequestTooLarge {
                requested: size_bytes,
                max: MAX_EXTENT_BYTES,
            });
        }

        // Best-fit: find smallest free extent >= blocks_needed.
        let best = self
            .free_list
            .iter()
            .filter(|(_, &len)| len >= blocks_needed)
            .min_by_key(|(_, &len)| len)
            .map(|(&offset, &len)| (offset, len));

        let Some((offset, free_len)) = best else {
            let largest = self.free_list.values().max().copied().unwrap_or(0);
            tracing::warn!(
                requested = size_bytes,
                largest_free_blocks = largest,
                block_size = self.block_size,
                "block alloc: device full",
            );
            return Err(AllocError::DeviceFull {
                requested: size_bytes,
                available: largest * u64::from(self.block_size),
            });
        };

        // Remove the free extent from the list.
        self.free_list.remove(&offset);

        // If the free extent is larger, split and return the remainder.
        let remainder_len = alloc_split_remainder_len(free_len, blocks_needed);
        if remainder_len > 0 {
            let remainder_offset = offset + blocks_needed;
            self.free_list.insert(remainder_offset, remainder_len);
        }

        // Mark blocks as allocated in bitmap.
        for i in offset..offset + blocks_needed {
            self.set_bit(i, true);
        }

        let byte_offset = offset * u64::from(self.block_size);
        let byte_length = blocks_needed * u64::from(self.block_size);
        Ok(Extent::new(byte_offset, byte_length))
    }

    /// Free an extent, returning blocks to the free pool.
    pub fn free(&mut self, extent: &Extent) -> Result<(), AllocError> {
        let bs = u64::from(self.block_size);
        let aligned = if is_power_of_two_u32(self.block_size) {
            extent_is_pow2_block_aligned(extent.offset, extent.length, self.block_size)
        } else {
            self.block_size > 0 && extent.offset % bs == 0 && extent.length % bs == 0
        };
        if !aligned {
            return Err(AllocError::Inconsistency(format!(
                "unaligned free extent: offset={}, length={}, block_size={}",
                extent.offset, extent.length, self.block_size
            )));
        }
        let block_offset = extent.offset / bs;
        let block_count = extent.length / bs;

        if !free_range_in_bounds(block_offset, block_count, self.total_blocks) {
            tracing::warn!(
                block_offset,
                block_count,
                total_blocks = self.total_blocks,
                "block free: extent beyond device",
            );
            return Err(AllocError::Inconsistency(format!(
                "free beyond device: offset={}, count={}, total={}",
                block_offset, block_count, self.total_blocks
            )));
        }

        // Clear bitmap bits.
        for i in block_offset..block_offset + block_count {
            self.set_bit(i, false);
        }

        // Insert into free-list and coalesce with neighbors.
        self.free_list.insert(block_offset, block_count);
        self.coalesce(block_offset);

        Ok(())
    }

    /// Exactly the blocks of `extents` are in use from now on. The bitmap that
    /// was loaded is older than whatever names those. An extent that is not on
    /// this device is skipped, and logged.
    pub fn keep_only(&mut self, extents: &[Extent]) -> Corrected {
        let bs = u64::from(self.block_size);
        let empty = vec![0; self.bitmap.len()];
        let before = std::mem::replace(&mut self.bitmap, empty);
        for extent in extents {
            let (first, count) = (extent.offset / bs, extent.length.div_ceil(bs));
            if !free_range_in_bounds(first, count, self.total_blocks) {
                tracing::error!(
                    offset = extent.offset,
                    length = extent.length,
                    total_blocks = self.total_blocks,
                    "block map: extent beyond device",
                );
                continue;
            }
            for block in first..first + count {
                self.set_bit(block, true);
            }
        }
        let mut corrected = Corrected::default();
        for (was, is) in before.iter().zip(&self.bitmap) {
            corrected.taken += u64::from((is & !was).count_ones());
            corrected.freed += u64::from((was & !is).count_ones());
        }
        if corrected != Corrected::default() {
            self.rebuild_free_list();
        }
        corrected
    }

    /// Get the raw bitmap bytes (for writing to device).
    #[must_use]
    pub fn bitmap_bytes(&self) -> &[u8] {
        &self.bitmap
    }

    /// Total used bytes.
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        let free_blocks: u64 = self.free_list.values().sum();
        used_blocks_from_free(self.total_blocks, free_blocks) * u64::from(self.block_size)
    }

    /// Total capacity in bytes.
    #[must_use]
    pub fn total_bytes(&self) -> u64 {
        self.total_blocks * u64::from(self.block_size)
    }

    /// Number of free blocks.
    #[must_use]
    pub fn free_blocks(&self) -> u64 {
        self.free_list.values().sum()
    }

    // --- Internal ---

    fn set_bit(&mut self, block: u64, allocated: bool) {
        debug_assert!(
            block < self.total_blocks,
            "bitmap OOB: block={block}, total={}",
            self.total_blocks
        );
        let byte_idx = (block / 8) as usize;
        let bit_idx = (block % 8) as u8;
        if byte_idx < self.bitmap.len() {
            if allocated {
                self.bitmap[byte_idx] |= 1 << bit_idx;
            } else {
                self.bitmap[byte_idx] &= !(1 << bit_idx);
            }
        }
    }

    fn get_bit(&self, block: u64) -> bool {
        debug_assert!(
            block < self.total_blocks,
            "bitmap OOB: block={block}, total={}",
            self.total_blocks
        );
        let byte_idx = (block / 8) as usize;
        let bit_idx = (block % 8) as u8;
        if byte_idx < self.bitmap.len() {
            (self.bitmap[byte_idx] >> bit_idx) & 1 == 1
        } else {
            true // Out of range = "allocated" (safety)
        }
    }

    fn rebuild_free_list(&mut self) {
        self.free_list.clear();
        let mut run_start: Option<u64> = None;

        for block in 0..self.total_blocks {
            if self.get_bit(block) {
                // Allocated — end any free run.
                if let Some(start) = run_start.take() {
                    self.free_list.insert(start, block - start);
                }
            } else {
                // Free — start or continue a run.
                if run_start.is_none() {
                    run_start = Some(block);
                }
            }
        }

        // Close final run.
        if let Some(start) = run_start {
            self.free_list.insert(start, self.total_blocks - start);
        }
    }

    fn coalesce(&mut self, block_offset: u64) {
        let before = self.free_list.range(..block_offset).next_back();
        let before = before.map(|(&offset, _)| offset);
        let first = match before {
            Some(before) if self.join_next(before) => before,
            _ => block_offset,
        };
        self.join_next(first);
    }

    /// Makes one run of the free run at `first` and the next one, if they touch.
    fn join_next(&mut self, first: u64) -> bool {
        let mut runs = self.free_list.range(first..);
        let (Some(a), Some(b)) = (runs.next(), runs.next()) else {
            return false;
        };
        let (a, b) = (Extent::new(*a.0, *a.1), Extent::new(*b.0, *b.1));
        let Some(both) = a.merge(&b) else {
            return false;
        };
        self.free_list.remove(&b.offset);
        self.free_list.insert(both.offset, both.length);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_and_free() {
        let mut alloc = BitmapAllocator::new(1024, 4096); // 1024 blocks, 4K each = 4MB
        let ext = alloc.alloc(4096).unwrap(); // 1 block
        assert_eq!(ext.length, 4096);
        assert_eq!(alloc.free_blocks(), 1023);

        alloc.free(&ext).unwrap();
        assert_eq!(alloc.free_blocks(), 1024);
    }

    #[test]
    fn only_what_is_named_is_in_use() {
        let mut alloc = BitmapAllocator::new(10, 4096);
        let [first, unnamed] = [(); 2].map(|()| alloc.alloc(4096).unwrap());
        let taken = Extent::new(2 * 4096, 3 * 4096);
        let not_here = Extent::new(9 * 4096, 2 * 4096);
        let corrected = alloc.keep_only(&[first, taken, not_here]);
        assert_eq!((corrected.taken, corrected.freed), (3, 1));
        assert_eq!(alloc.keep_only(&[first, taken]), Corrected::default());
        assert_eq!(alloc.used_bytes(), 4 * 4096);
        let rest: Vec<u64> = std::iter::from_fn(|| alloc.alloc(4096).ok())
            .map(|e| e.offset / 4096)
            .collect();
        assert_eq!(rest.len(), 6);
        assert!(rest.contains(&(unnamed.offset / 4096)));
        assert!(rest.iter().all(|b| ![0, 2, 3, 4].contains(b)), "{rest:?}");
    }

    #[test]
    fn alloc_rounds_up() {
        let mut alloc = BitmapAllocator::new(100, 4096);
        let ext = alloc.alloc(513).unwrap(); // 513 bytes → 1 block (4096)
        assert_eq!(ext.length, 4096);
    }

    #[test]
    fn alloc_multiple_then_free_coalesces() {
        let mut alloc = BitmapAllocator::new(100, 4096);
        let a = alloc.alloc(4096).unwrap();
        let b = alloc.alloc(4096).unwrap();
        let c = alloc.alloc(4096).unwrap();
        assert_eq!(alloc.free_blocks(), 97);

        // Free middle first.
        alloc.free(&b).unwrap();
        assert_eq!(alloc.free_blocks(), 98);

        // Free first — should coalesce with middle.
        alloc.free(&a).unwrap();
        assert_eq!(alloc.free_blocks(), 99);

        // Free last — should coalesce all three into one run.
        alloc.free(&c).unwrap();
        assert_eq!(alloc.free_blocks(), 100);
        assert_eq!(alloc.free_list.len(), 1); // Single contiguous free extent.
    }

    /// What is still in use between two free runs keeps them apart.
    #[test]
    fn free_runs_that_do_not_touch_stay_apart() {
        let mut alloc = BitmapAllocator::new(3, 4096);
        let [a, b, c] = [(); 3].map(|()| alloc.alloc(4096).unwrap());
        alloc.free(&a).unwrap();
        alloc.free(&c).unwrap();
        assert_eq!(alloc.free_list, BTreeMap::from([(0, 1), (2, 1)]));
        assert!(alloc.alloc(2 * 4096).is_err(), "it would take {b:?} too");
        alloc.free(&b).unwrap();
        assert_eq!(alloc.free_list, BTreeMap::from([(0, 3)]));
    }

    #[test]
    fn alloc_fails_when_full() {
        let mut alloc = BitmapAllocator::new(2, 4096); // 2 blocks only
        alloc.alloc(4096).unwrap();
        alloc.alloc(4096).unwrap();
        assert!(alloc.alloc(4096).is_err());
    }

    #[test]
    fn bitmap_roundtrip() {
        let mut alloc = BitmapAllocator::new(64, 4096);
        alloc.alloc(4096 * 10).unwrap(); // 10 blocks

        let bitmap = alloc.bitmap_bytes().to_vec();
        let alloc2 = BitmapAllocator::from_bitmap(bitmap, 64, 4096);
        assert_eq!(alloc2.free_blocks(), 54);
    }

    #[test]
    fn best_fit_selection() {
        let mut alloc = BitmapAllocator::new(100, 4096);
        // Allocate blocks 0-4 (5 blocks).
        let a = alloc.alloc(4096 * 5).unwrap();
        // Allocate blocks 5-14 (10 blocks — gap separator).
        let _b = alloc.alloc(4096 * 10).unwrap();
        // Allocate blocks 15-24 (10 blocks).
        let c = alloc.alloc(4096 * 10).unwrap();
        // Allocate blocks 25-34 (10 blocks — gap separator).
        let _d = alloc.alloc(4096 * 10).unwrap();

        // Free a (5 blocks at 0) and c (10 blocks at 15).
        // Free list: {0: 5} and {15: 10}. No coalescing (b and d separate them).
        alloc.free(&a).unwrap();
        alloc.free(&c).unwrap();

        // Allocate 4 blocks — should pick the 5-block extent (best fit).
        let e = alloc.alloc(4096 * 4).unwrap();
        assert_eq!(e.offset, a.offset); // Reuses the smaller 5-block gap.
    }

    #[test]
    fn alloc_at_capacity_then_error() {
        // Allocate every block one by one, then verify next alloc fails.
        let total = 8;
        let mut alloc = BitmapAllocator::new(total, 4096);
        let mut extents = Vec::new();
        for _ in 0..total {
            extents.push(alloc.alloc(4096).unwrap());
        }
        assert_eq!(alloc.free_blocks(), 0);

        // Next allocation must fail with DeviceFull.
        let err = alloc.alloc(4096).unwrap_err();
        assert!(
            matches!(err, AllocError::DeviceFull { .. }),
            "expected DeviceFull, got: {err:?}"
        );

        // Free one block and re-allocate succeeds.
        alloc.free(&extents[0]).unwrap();
        assert_eq!(alloc.free_blocks(), 1);
        alloc.alloc(4096).unwrap();
        assert_eq!(alloc.free_blocks(), 0);
    }

    /// GH #38 — EC-4+2 fragment exceeds 16 MiB per-extent cap by 8 bytes.
    ///
    /// On a 6-node EC-4+2 cluster, a 64 MiB chunk splits into four 16 MiB
    /// data fragments. `PersistentChunkStore::write_fragment` calls
    /// `device.alloc(16 MiB)`. The `FileBackedDevice::alloc` impl adds
    /// `OVERHEAD = HEADER_SIZE + CRC_SIZE = 8` bytes of per-extent
    /// header/CRC, so the underlying `BitmapAllocator::alloc` request is
    /// `16 MiB + 8 = 16777224` — exactly `MAX_EXTENT_BYTES + 8`, which
    /// trips `AllocError::RequestTooLarge` and surfaces upstream as
    /// `quorum lost: only 1/4 replicas acked`.
    ///
    /// Contract: a single `alloc()` call MUST be able to back a 16 MiB
    /// payload plus the per-extent header/CRC overhead — that's what
    /// real callers (`write_fragment`, `write_chunk`-via-chunked) need.
    #[test]
    fn alloc_fits_16_mib_payload_plus_overhead() {
        // `FileBackedDevice` adds 4 B header + 4 B CRC = 8 B overhead
        // before delegating to the bitmap allocator. A 16 MiB EC
        // fragment becomes a 16 MiB + 8 B request here.
        const OVERHEAD: u64 = 8;

        // 64 MiB device — enough for one 16 MiB+overhead extent with
        // plenty of headroom.
        let mut alloc = BitmapAllocator::new(16 * 1024, 4096); // 64 MiB / 4K blocks

        let req = 16 * 1024 * 1024 + OVERHEAD;
        let ext = alloc
            .alloc(req)
            .expect("16 MiB payload + per-extent overhead must fit");
        // Extent must cover the full request — anything smaller would
        // silently truncate the write (the original Bug 5 mode).
        assert!(
            ext.length >= req,
            "extent length {} < requested {}",
            ext.length,
            req,
        );
    }
}
