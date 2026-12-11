//! Pure, zero-dependency block allocator and superblock validation kernel
//! (`ADR-029`, `I-C7`, `I-C8`) used by [`crate::allocator`] and [`crate::superblock`].
//!
//! Verified whole-crate in place under Anneal Profile v1 (`lean-miri`-bridged
//! `CrateTheorem`).

/// Whether `n` is a positive power of two (`n > 0 && (n & (n - 1)) == 0`).
#[must_use]
pub const fn is_power_of_two_u32(n: u32) -> bool {
    if n == 0 {
        false
    } else {
        (n & (n - 1)) == 0
    }
}

/// Physical block alignment check for power-of-two `block_size` (`I-C7`).
#[must_use]
pub const fn extent_is_pow2_block_aligned(
    byte_offset: u64,
    byte_length: u64,
    block_size: u32,
) -> bool {
    if !is_power_of_two_u32(block_size) {
        false
    } else {
        let mask = (block_size as u64) - 1;
        (byte_offset & mask) == 0 && (byte_length & mask) == 0
    }
}

/// Overflow-immune bounds check verifying `[block_offset, block_offset + block_count)`
/// lies within `[0, total_blocks)` (`I-C8`).
#[must_use]
pub const fn free_range_in_bounds(block_offset: u64, block_count: u64, total_blocks: u64) -> bool {
    if block_offset > total_blocks {
        false
    } else {
        block_count <= total_blocks - block_offset
    }
}

/// Remainder block length after splitting `blocks_needed` from `free_len` (`I-C8`).
///
/// Satisfies exact conservation `blocks_needed + remainder == free_len` whenever
/// `blocks_needed <= free_len`.
#[must_use]
pub const fn alloc_split_remainder_len(free_len: u64, blocks_needed: u64) -> u64 {
    if free_len > blocks_needed {
        free_len - blocks_needed
    } else {
        0
    }
}

/// Used block count derived from `(total_blocks, free_blocks)` without underflow (`I-C8`).
///
/// Satisfies exact conservation `used_blocks + free_blocks == total_blocks` whenever
/// `free_blocks <= total_blocks`.
#[must_use]
pub const fn used_blocks_from_free(total_blocks: u64, free_blocks: u64) -> u64 {
    if free_blocks <= total_blocks {
        total_blocks - free_blocks
    } else {
        0
    }
}

/// Validate parsed on-disk superblock header fields (`ADR-029`, `I-C8`):
/// exact format version, positive power-of-two `block_size`, strictly ordered
/// non-overlapping `[superblock, primary_bitmap, mirror_bitmap, data_region)`
/// offsets, and positive `total_blocks`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub const fn superblock_headers_valid(
    version: u32,
    format_version: u32,
    block_size: u32,
    total_blocks: u64,
    superblock_size: u64,
    bitmap_offset: u64,
    bitmap_mirror_offset: u64,
    data_offset: u64,
) -> bool {
    if version != format_version {
        false
    } else if !is_power_of_two_u32(block_size) {
        false
    } else if bitmap_offset < superblock_size {
        false
    } else if bitmap_mirror_offset <= bitmap_offset {
        false
    } else if data_offset <= bitmap_mirror_offset {
        false
    } else {
        total_blocks > 0
    }
}
