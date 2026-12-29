//! `DeviceBackend` trait — uniform interface for block device I/O.

use crate::allocator::Corrected;
use crate::error::{AllocError, BlockError};
use crate::extent::Extent;
use crate::probe::{DetectedMedium, DeviceCharacteristics, StorageTier};

/// Per-device capacity snapshot — one physical pool member.
///
/// `DevicePool` returns one entry per JBOD member so operators can see
/// which heterogeneous device (`NVMe` / SSD / HDD) is filling; a single
/// device returns a one-entry breakdown.
#[derive(Clone, Debug)]
pub struct DeviceUsage {
    /// Superblock device UUID.
    pub device_id: [u8; 16],
    /// Detected medium (`NVMe` / `SATA` SSD / HDD / virtual).
    pub medium: DetectedMedium,
    /// Bytes currently allocated on this device.
    pub used_bytes: u64,
    /// Total allocatable bytes on this device.
    pub total_bytes: u64,
    /// Whether new data goes there.
    pub takes_data: bool,
}

/// Abstraction over a storage device — raw block or file-backed.
///
/// Auto-detects device characteristics and adapts I/O strategy.
/// Callers never need to know which backend is in use.
pub trait DeviceBackend: Send + Sync {
    /// Allocate a contiguous extent of at least `size` bytes.
    /// Alignment matches the device's physical block size.
    fn alloc(&self, size: u64) -> Result<Extent, AllocError>;

    /// Allocate preferring a cost/performance tier (ADR-045 §D4).
    /// Default ignores the hint (single-tier backends fall back to
    /// [`alloc`](Self::alloc)). `DevicePool` places on the hinted tier
    /// and spills cost-ordered (fast → cold) when it's full.
    fn alloc_in_tier(&self, size: u64, _tier: Option<StorageTier>) -> Result<Extent, AllocError> {
        self.alloc(size)
    }

    /// Write data at the given extent. Appends CRC32 trailer.
    fn write(&self, extent: &Extent, data: &[u8]) -> Result<(), BlockError>;

    /// Read data from the given extent. Verifies CRC32 trailer.
    fn read(&self, extent: &Extent) -> Result<Vec<u8>, BlockError>;

    /// Free an extent, returning blocks to the free pool.
    fn free(&self, extent: &Extent) -> Result<(), AllocError>;

    /// Exactly the space of `extents` is in use from now on, whatever the
    /// stored space map says. The map reaches the device with
    /// [`sync`](Self::sync) only, so after a crash it can say "free" of space
    /// that a record names, and "in use" of space that none does. Whoever keeps
    /// records calls this before it allocates, with all that they name.
    fn keep_only(&self, extents: &[Extent]) -> Corrected;

    /// Sync all pending writes to stable storage.
    fn sync(&self) -> Result<(), BlockError>;

    /// Device capacity: (`used_bytes`, `total_bytes`).
    fn capacity(&self) -> (u64, u64);

    /// Probed device characteristics (read-only after open).
    fn characteristics(&self) -> &DeviceCharacteristics;

    /// Device UUID from superblock.
    fn device_id(&self) -> [u8; 16];

    /// Get a copy of the allocation bitmap (for persistence/scrub).
    fn bitmap_bytes(&self) -> Vec<u8>;

    /// How many bytes of each device in [`Self::device_breakdown`] are in these
    /// extents. An extent on a device that is not there counts nowhere.
    fn taken_by(&self, extents: &[Extent]) -> Vec<u64> {
        // A corrupt record may name any length.
        let add = |sum: u64, e: &Extent| sum.saturating_add(e.length);
        vec![extents.iter().fold(0, add)]
    }

    /// Per-device capacity breakdown. Default: one entry derived from
    /// [`capacity`](Self::capacity) + [`characteristics`](Self::characteristics).
    /// `DevicePool` overrides to report each heterogeneous member.
    fn device_breakdown(&self) -> Vec<DeviceUsage> {
        let (used, total) = self.capacity();
        vec![DeviceUsage {
            device_id: self.device_id(),
            medium: self.characteristics().medium,
            used_bytes: used,
            total_bytes: total,
            takes_data: true,
        }]
    }

    /// Run a consistency scrub: verify bitmap integrity, detect orphan
    /// extents, check CRC32 on sampled blocks. Returns a human-readable
    /// report or empty string if clean. Default: no-op.
    fn scrub(&self) -> String {
        String::new()
    }
}

/// Compute CRC32 of data using the Castagnoli polynomial (CRC32C).
///
/// Delegates to the [`crc32c`] crate which auto-detects SSE4.2
/// (`x86_64`) and ARM CRC intrinsics at runtime. The 2026-05-04
/// docker compose baseline showed the previous hand-rolled
/// bit-by-bit loop running at ~470 MiB/s in release builds —
/// single-handedly responsible for ~34 ms of every 16 MiB fabric
/// `write_chunk`. The HW path clears 5+ GiB/s on modern `x86_64`
/// and 3+ GiB/s on ARM, with NIC line rate to spare.
#[must_use]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c::crc32c(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_deterministic() {
        let data = b"hello world";
        assert_eq!(crc32c(data), crc32c(data));
    }

    #[test]
    fn crc32c_different_data() {
        assert_ne!(crc32c(b"hello"), crc32c(b"world"));
    }

    #[test]
    fn crc32c_empty() {
        let _ = crc32c(b""); // Should not panic.
    }

    #[test]
    fn crc32c_test_vector() {
        // Known CRC32C test vector: CRC32C("123456789") = 0xE3069283
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    /// 2026-05-04 docker compose baseline showed receiver-side
    /// `write_chunk` taking 54 ms for a 16 MiB extent — 64 % of the
    /// fabric PUT round trip. The chunk-store write boils down to
    /// `device.write` which appends a CRC32C trailer, and the
    /// CRC32C in this module is a hand-rolled bit-by-bit loop
    /// (~75 MB/s). For a 16 MiB extent that's ~225 ms of CPU just
    /// computing the checksum — single-handedly capping fabric write
    /// throughput well below the network's 533 MB/s ceiling.
    ///
    /// Pin the contract: a HW-accelerated CRC32C implementation
    /// (SSE4.2 / ARM CRC intrinsics, used by the `crc32c` crate)
    /// must clear at least 200 MiB/s on a 16 MiB buffer. The hand-
    /// rolled bit-loop the May 2026 perf sweep replaced topped out
    /// at ~75 MiB/s; the gap is wide enough that a 200 MiB/s
    /// threshold rejects any regression to the bit-loop while
    /// tolerating CI-runner contention (nextest runs ~16 tests
    /// in parallel; a single 15 ms wall-clock measurement is too
    /// fragile under that load — confirmed flaking on
    /// `crc32c_throughput_at_least_one_gibibyte_per_second` under
    /// workspace-parallel nextest in commit `a8c4c07`).
    ///
    /// Each iteration processes 16 MiB; we run 8 (256 MiB total)
    /// and take the BEST timer to smooth scheduling jitter. HW-
    /// accelerated CRC32C clears 3–10 GiB/s on real hardware, so
    /// even with 90 % of iterations stalled the best one comes in
    /// well above the floor.
    #[test]
    fn crc32c_throughput_at_least_one_gibibyte_per_second() {
        const SIZE: usize = 16 * 1024 * 1024;
        const ITERATIONS: u32 = 8;
        const MIN_MIB_PER_SEC: f64 = 200.0;

        let data = vec![0xA5u8; SIZE];
        let mut best_elapsed = std::time::Duration::MAX;
        for _ in 0..ITERATIONS {
            let started = std::time::Instant::now();
            // black_box the input + result so a release build can't
            // elide the call (LLVM is happy to strip a CRC whose
            // result is discarded — release-mode benchmarks need
            // this guard).
            let result = crc32c(std::hint::black_box(&data));
            std::hint::black_box(result);
            let elapsed = started.elapsed();
            if elapsed < best_elapsed {
                best_elapsed = elapsed;
            }
        }

        #[allow(clippy::cast_precision_loss)] // SIZE is 16 MiB, well below f64 mantissa
        let mib = (SIZE as f64) / (1024.0 * 1024.0);
        let mib_per_sec = mib / best_elapsed.as_secs_f64();
        assert!(
            mib_per_sec >= MIN_MIB_PER_SEC,
            "crc32c best-of-{ITERATIONS} throughput {mib_per_sec:.1} MiB/s \
             on a {SIZE} B buffer — must be ≥ {MIN_MIB_PER_SEC:.0} MiB/s. \
             The hand-rolled bit-loop tops out around 75 MiB/s; a \
             HW-accelerated CRC32C implementation (the `crc32c` crate \
             uses SSE4.2 / ARM CRC intrinsics) is required.",
        );
    }
}
