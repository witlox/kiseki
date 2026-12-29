//! Raw block-device backend — opens an existing block device (or a
//! pre-sized regular file) and drives it through the same superblock /
//! bitmap / extent / CRC machinery as [`FileBackedDevice`], honoring
//! the per-medium [`IoStrategy`] probed from sysfs (ADR-024, ADR-029).
//!
//! Differences from [`FileBackedDevice`]:
//!   - Never `set_len`s the target — a block device has a fixed size
//!     reported by `seek(End)`. The file path is for *opening*, not
//!     creating.
//!   - Honors the probed strategy: `O_DIRECT` (page-cache bypass) for
//!     `NVMe` / `SATA` SSD, buffered for HDD (readahead helps), plain
//!     for virtio / file.
//!   - All I/O is block-aligned: the bitmap allocator returns
//!     whole-block extents and the superblock places the data region on
//!     a block boundary, so every read/write covers whole blocks at an
//!     aligned offset — the hard requirement under `O_DIRECT`. No
//!     `unsafe`: aligned buffers come from over-allocate-and-slice.
//!
//! [`FileBackedDevice`]: crate::file::FileBackedDevice

use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::allocator::{BitmapAllocator, Corrected};
use crate::backend::{crc32c, DeviceBackend};
use crate::error::{AllocError, BlockError};
use crate::extent::Extent;
use crate::probe::{DeviceCharacteristics, IoStrategy};
use crate::superblock::{Superblock, MAGIC, SUPERBLOCK_SIZE};
use kiseki_common::locks::LockOrDie;

/// Header: 4-byte little-endian payload length prefix.
const HEADER_SIZE: usize = 4;
/// Trailer: 4-byte CRC32C.
const CRC_SIZE: usize = 4;
/// Per-extent framing overhead (must match [`crate::file`]).
const OVERHEAD: usize = HEADER_SIZE + CRC_SIZE;

/// So much from its start is looked at before a device is made ours.
const HEAD_BYTES: u64 = 132 * 1024;

/// What others write near the start of a disk or partition, and where.
const OF_OTHERS: &[(usize, &[u8], &str)] = &[
    (0, b"XFSB", "an XFS filesystem"),
    (1080, &[0x53, 0xEF], "an ext filesystem"),
    (0x1_0040, b"_BHRfS_M", "a Btrfs filesystem"),
    (0x400, &[0x10, 0x20, 0xF5, 0xF2], "an F2FS filesystem"),
    // The first uberblock of the first label, as either kind of machine writes it.
    (0x2_0000, &[0x0c, 0xb1, 0xba, 0, 0, 0, 0, 0], "a ZFS pool"),
    (0x2_0000, &[0, 0, 0, 0, 0, 0xba, 0xb1, 0x0c], "a ZFS pool"),
    (0, b"LUKS\xba\xbe", "an encrypted volume"),
    (0, b"bluestore block device", "a Ceph BlueStore device"),
    (0, &[0xfc, 0x4e, 0x2b, 0xa9], "a member of a RAID"),
    (4096, &[0xfc, 0x4e, 0x2b, 0xa9], "a member of a RAID"),
    (0, b"LABELONE", "an LVM volume"),
    (512, b"LABELONE", "an LVM volume"),
    (1024, b"LABELONE", "an LVM volume"),
    (1536, b"LABELONE", "an LVM volume"),
    (4086, b"SWAPSPACE2", "swap space"),
    // How the numbers of both begin.
    (
        4096 + 24,
        &[0xc6, 0x85, 0x73, 0xf6],
        "a bcache or bcachefs device",
    ),
    (512, b"EFI PART", "a partition table"),
    (4096, b"EFI PART", "a partition table"),
    // Also in the first sector of FAT, exFAT and NTFS.
    (510, &[0x55, 0xAA], "a partition table or a filesystem"),
];

/// How long a disk that somebody else has open is asked for again.
const BUSY_FOR: Duration = Duration::from_secs(5);

/// What the older formats of Linux' software RAID begin with. It is near the end of the disk.
const OF_A_RAID: [u8; 4] = [0xfc, 0x4e, 0x2b, 0xa9];

/// Where these are on a disk of so many bytes.
fn ends_of_a_raid(size_bytes: u64) -> [Option<u64>; 2] {
    let old = (size_bytes & !0xFFFF).checked_sub(0x1_0000);
    let newer = (size_bytes / 512).checked_sub(16).map(|at| (at & !7) * 512);
    [old, newer]
}

/// Whether it is a member of one. Both places are whole 4 KiB from the start, and the later one
/// can be 8 KiB before the end: a whole block of a disk with larger ones is not there.
fn is_of_a_raid(file: &File, size_bytes: u64, align: usize) -> Result<bool, BlockError> {
    let mut block = AlignedBuf::new(4096, align);
    for at in ends_of_a_raid(size_bytes).into_iter().flatten() {
        file.read_exact_at(block.as_mut_slice(), at)?;
        if block.as_slice().starts_with(&OF_A_RAID) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whose the device is, if its first bytes are those of something that is known.
fn whose(head: &[u8]) -> Option<&'static str> {
    let there = |(at, mark, _): &&(usize, &[u8], &str)| {
        head.get(*at..at + mark.len()).is_some_and(|b| b == *mark)
    };
    OF_OTHERS.iter().find(there).map(|(_, _, what)| *what)
}

/// A page-aligned, zero-filled scratch buffer.
///
/// `O_DIRECT` requires the user buffer, the file offset, and the I/O
/// length to be aligned to the device's logical block size. Offsets and
/// lengths are already block-aligned by construction (the allocator
/// hands out whole-block extents and the superblock data region starts
/// on a block boundary); this gives us an aligned *buffer* without
/// `unsafe` by over-allocating and slicing to the first aligned start.
struct AlignedBuf {
    buf: Vec<u8>,
    off: usize,
    len: usize,
}

impl AlignedBuf {
    fn new(len: usize, align: usize) -> Self {
        debug_assert!(align.is_power_of_two() && align > 0);
        // Over-allocate by `align` so an aligned start always exists
        // inside the allocation. The Vec's backing pointer is stable for
        // the buffer's lifetime (we never grow it), so the computed
        // offset stays valid.
        let buf = vec![0u8; len + align];
        let addr = buf.as_ptr() as usize;
        let off = (align - (addr % align)) % align;
        Self { buf, off, len }
    }

    fn as_slice(&self) -> &[u8] {
        &self.buf[self.off..self.off + self.len]
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buf[self.off..self.off + self.len]
    }
}

/// Open flags for a given I/O strategy. `O_DIRECT` bypasses the page
/// cache (ADR-029's anti-goal: don't double-cache what our own layer
/// caches); durability is provided by the runtime's periodic
/// `device.sync()` group-commit task plus cross-node replication
/// (I-L5), matching the file-backed path — so we do **not** add
/// `O_DSYNC` here (that would force a per-write barrier and serialize
/// concurrent fabric writers).
fn open_flags(strategy: IoStrategy) -> i32 {
    match strategy {
        #[cfg(target_os = "linux")]
        IoStrategy::DirectAligned => libc::O_DIRECT,
        // Non-Linux unix has no O_DIRECT flag (kiseki targets Linux);
        // fall back to buffered + periodic sync.
        #[cfg(not(target_os = "linux"))]
        IoStrategy::DirectAligned => 0,
        // HDD benefits from kernel readahead — buffered I/O, synced by
        // the group-commit task.
        IoStrategy::BufferedSequential | IoStrategy::FileBacked => 0,
    }
}

/// Raw block-device implementation of [`DeviceBackend`].
///
/// **2026-06-01 — `file` is not behind a `Mutex`.** The previous
/// `Mutex<File>` serialized every `write_all_at` / `read_exact_at`
/// through one critical section, even though those calls are
/// `pwrite(2)` / `pread(2)` — both POSIX-thread-safe with concurrent
/// `(offset, buffer)` pairs. On the 2026-06-01 GCP n=6 / 18-shard /
/// 32-conc PUT-heavy bench this serialized ~120 concurrent writes
/// per device behind one lock, inflating
/// `chunk_persistent_write{phase=extent_io}` to 6.3 ms (vs. a
/// 30–100 µs single-queue floor for a 64 KiB write to local `NVMe`).
/// See `specs/performance/2026-06-01-gcp-cap-fix-validation.md`
/// § "`extent_io` = 6.3 ms is real".
///
/// The allocator stays behind a Mutex — its `BitmapAllocator` is not
/// thread-safe. Sync is also fine without the file mutex
/// (`File::sync_all` takes `&self` and is thread-safe on Linux).
pub struct RawBlockDevice {
    _path: PathBuf,
    file: File,
    superblock: Superblock,
    allocator: Mutex<BitmapAllocator>,
    characteristics: DeviceCharacteristics,
}

impl RawBlockDevice {
    /// Open `path` as a chunk-data device, writing the on-disk format
    /// (superblock + empty bitmaps) on first use and rebuilding the
    /// allocator from the persisted bitmap on subsequent opens.
    ///
    /// `path` may be a block device (size via `seek(End)`) or a
    /// pre-sized regular file. Symlinks (e.g. `/dev/disk/by-id/...`) are
    /// resolved before probing so the sysfs classification sees the real
    /// `/dev/<name>`.
    ///
    /// # Errors
    /// Returns [`BlockError`] if the device can't be opened, is too
    /// small to hold a superblock + bitmaps, or carries a superblock
    /// this binary can't parse, or is in use by something else: the name
    /// of a disk can be that of another one after a restart (ADR-050 rev 3, D9).
    pub fn open_or_init(path: &Path) -> Result<Self, BlockError> {
        // Resolve by-id / by-path symlinks so the sysfs probe sees the
        // real device node (GCP exposes local SSDs as
        // /dev/disk/by-id/google-local-nvme-ssd-N -> ../../nvmeXn1).
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let chars = DeviceCharacteristics::probe(&canonical);
        let block_size = chars.physical_block_size;
        let align = block_size as usize;

        let file = open_with_strategy(path, chars.io_strategy)?;

        // A block device reports its capacity via seek-to-end; a
        // regular file reports its current length the same way.
        let mut probe = &file;
        let size_bytes = probe.seek(SeekFrom::End(0))?;
        if size_bytes < SUPERBLOCK_SIZE.saturating_mul(4) {
            return Err(BlockError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "device {} too small for chunk store: {size_bytes} bytes",
                    path.display()
                ),
            )));
        }

        // Read the first block; presence of MAGIC distinguishes
        // open-existing from first-init.
        let sb_size = usize::try_from(SUPERBLOCK_SIZE).expect("SUPERBLOCK_SIZE (4096) fits usize");
        let mut sb_buf = AlignedBuf::new(sb_size, align);
        file.read_exact_at(sb_buf.as_mut_slice(), 0)?;

        let (superblock, allocator) = if sb_buf.as_slice()[..8] == MAGIC {
            let sb = Superblock::from_bytes(sb_buf.as_slice())?;
            let bitmap = read_bitmap(&file, &sb, align)?;
            let alloc = BitmapAllocator::from_bitmap(bitmap, sb.total_blocks, sb.block_size);
            tracing::info!(
                device = %path.display(),
                medium = ?chars.medium,
                strategy = ?chars.io_strategy,
                total_gb = sb.total_blocks * u64::from(sb.block_size) / (1024 * 1024 * 1024),
                "raw block device opened (existing superblock)",
            );
            (sb, alloc)
        } else {
            let head = usize::try_from(size_bytes.min(HEAD_BYTES)).unwrap_or(0);
            let mut first = AlignedBuf::new(head / align * align, align);
            file.read_exact_at(first.as_mut_slice(), 0)?;
            if let Some(what) = whose(first.as_slice()) {
                return Err(BlockError::InUse { what });
            }
            if is_of_a_raid(&file, size_bytes, align)? {
                let what = "a member of a RAID";
                return Err(BlockError::InUse { what });
            }
            let sb = Superblock::new(size_bytes, block_size);
            write_superblock(&file, &sb, align)?;
            write_empty_bitmaps(&file, &sb, align)?;
            file.sync_all()?;
            let alloc = BitmapAllocator::new(sb.total_blocks, sb.block_size);
            tracing::info!(
                device = %path.display(),
                medium = ?chars.medium,
                strategy = ?chars.io_strategy,
                total_gb = sb.total_blocks * u64::from(sb.block_size) / (1024 * 1024 * 1024),
                "raw block device initialized (new superblock)",
            );
            (sb, alloc)
        };

        Ok(Self {
            _path: path.to_owned(),
            file,
            superblock,
            allocator: Mutex::new(allocator),
            characteristics: chars,
        })
    }

    /// Flush the in-memory bitmap to both on-disk copies (primary +
    /// mirror). Called from `sync()`.
    fn flush_bitmap(&self) -> Result<(), BlockError> {
        let bitmap = {
            let alloc = self.allocator.lock().lock_or_die("raw.allocator");
            alloc.bitmap_bytes().to_vec()
        };
        let align = self.superblock.block_size as usize;
        let region = bitmap_region_bytes(&self.superblock);
        let mut buf = AlignedBuf::new(region, align);
        buf.as_mut_slice()[..bitmap.len()].copy_from_slice(&bitmap);
        // pwrite is thread-safe; the file is shared without a mutex.
        self.file
            .write_all_at(buf.as_slice(), self.superblock.bitmap_offset)?;
        self.file
            .write_all_at(buf.as_slice(), self.superblock.bitmap_mirror_offset)?;
        Ok(())
    }
}

impl DeviceBackend for RawBlockDevice {
    fn alloc(&self, size: u64) -> Result<Extent, AllocError> {
        let total = size + OVERHEAD as u64;
        let mut alloc = self.allocator.lock().lock_or_die("raw.allocator");
        alloc.alloc(total)
    }

    #[tracing::instrument(skip(self, data), fields(offset = extent.offset, length = extent.length, bytes = data.len()))]
    fn write(&self, extent: &Extent, data: &[u8]) -> Result<(), BlockError> {
        let payload_capacity = extent.length.saturating_sub(OVERHEAD as u64);
        if data.len() as u64 > payload_capacity {
            tracing::warn!(
                bytes = data.len(),
                extent_length = extent.length,
                payload_capacity,
                "raw write: data exceeds extent payload capacity",
            );
            return Err(BlockError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "data ({} bytes) exceeds extent payload capacity ({payload_capacity} bytes)",
                    data.len(),
                ),
            )));
        }
        #[allow(clippy::cast_possible_truncation)] // guarded by payload_capacity check
        let data_len = data.len() as u32;
        let crc = crc32c(data);

        // The extent is block-aligned in both offset and length (the
        // allocator rounds `size + OVERHEAD` up to whole blocks), so we
        // write the whole extent as one aligned, whole-block I/O —
        // exactly what O_DIRECT demands. Layout: [len][data][crc][pad].
        let align = self.superblock.block_size as usize;
        #[allow(clippy::cast_possible_truncation)] // `place_of` bounds it
        let mut buf = AlignedBuf::new(extent.length as usize, align);
        {
            let s = buf.as_mut_slice();
            s[0..HEADER_SIZE].copy_from_slice(&data_len.to_le_bytes());
            s[HEADER_SIZE..HEADER_SIZE + data.len()].copy_from_slice(data);
            let crc_at = HEADER_SIZE + data.len();
            s[crc_at..crc_at + CRC_SIZE].copy_from_slice(&crc.to_le_bytes());
        }
        let abs_offset = self.superblock.place_of(extent)?;
        // pwrite is thread-safe — concurrent writes to disjoint offsets
        // run in parallel without external locking.
        self.file
            .write_all_at(buf.as_slice(), abs_offset)
            .inspect_err(|e| {
                tracing::warn!(error = %e, abs_offset, "raw write: write_all_at failed");
            })?;
        Ok(())
    }

    #[tracing::instrument(skip(self), fields(offset = extent.offset, length = extent.length))]
    fn read(&self, extent: &Extent) -> Result<Vec<u8>, BlockError> {
        let abs_offset = self.superblock.place_of(extent)?;
        let align = self.superblock.block_size as usize;
        #[allow(clippy::cast_possible_truncation)] // `place_of` bounds it
        let mut buf = AlignedBuf::new(extent.length as usize, align);
        // pread is thread-safe — concurrent reads at disjoint offsets
        // run in parallel without external locking.
        self.file
            .read_exact_at(buf.as_mut_slice(), abs_offset)
            .inspect_err(|e| {
                tracing::warn!(error = %e, abs_offset, "raw read: read_exact_at failed");
            })?;
        let s = buf.as_slice();
        let mut len_buf = [0u8; HEADER_SIZE];
        len_buf.copy_from_slice(&s[0..HEADER_SIZE]);
        let data_len = u32::from_le_bytes(len_buf) as usize;

        let payload_capacity = extent.length.saturating_sub(OVERHEAD as u64);
        if data_len as u64 > payload_capacity {
            tracing::warn!(
                offset = extent.offset,
                extent_length = extent.length,
                claimed_len = data_len,
                payload_capacity,
                "raw read: header claims length beyond extent — corruption",
            );
            return Err(BlockError::Corruption {
                offset: extent.offset,
                expected: 0,
                actual: 0,
            });
        }

        let data = s[HEADER_SIZE..HEADER_SIZE + data_len].to_vec();
        let mut crc_buf = [0u8; CRC_SIZE];
        crc_buf.copy_from_slice(&s[HEADER_SIZE + data_len..HEADER_SIZE + data_len + CRC_SIZE]);
        let stored_crc = u32::from_le_bytes(crc_buf);
        let computed_crc = crc32c(&data);
        if stored_crc != computed_crc {
            tracing::warn!(
                offset = extent.offset,
                expected = stored_crc,
                actual = computed_crc,
                "raw read: CRC mismatch — corruption",
            );
            return Err(BlockError::Corruption {
                offset: extent.offset,
                expected: stored_crc,
                actual: computed_crc,
            });
        }
        Ok(data)
    }

    fn free(&self, extent: &Extent) -> Result<(), AllocError> {
        let mut alloc = self.allocator.lock().lock_or_die("raw.allocator");
        alloc.free(extent)
    }

    fn keep_only(&self, extents: &[Extent]) -> Corrected {
        let mut alloc = self.allocator.lock().lock_or_die("raw.allocator");
        alloc.keep_only(extents)
    }

    fn sync(&self) -> Result<(), BlockError> {
        self.flush_bitmap()?;
        // File::sync_all is thread-safe; no mutex needed.
        self.file.sync_all()?;
        Ok(())
    }

    fn capacity(&self) -> (u64, u64) {
        let alloc = self.allocator.lock().lock_or_die("raw.allocator");
        (alloc.used_bytes(), alloc.total_bytes())
    }

    fn characteristics(&self) -> &DeviceCharacteristics {
        &self.characteristics
    }

    fn device_id(&self) -> [u8; 16] {
        self.superblock.device_id
    }

    fn bitmap_bytes(&self) -> Vec<u8> {
        let alloc = self.allocator.lock().lock_or_die("raw.allocator");
        alloc.bitmap_bytes().to_vec()
    }
}

/// On-disk size (block-aligned) of one bitmap copy.
fn bitmap_region_bytes(sb: &Superblock) -> usize {
    #[allow(clippy::cast_possible_truncation)] // bitmap region fits usize on supported device sizes
    let region = (sb.bitmap_blocks * u64::from(sb.block_size)) as usize;
    region
}

/// Open `path` with the strategy's flags, retrying without `O_DIRECT`
/// if the filesystem rejects it (e.g. tmpfs) so a misconfigured mount
/// degrades to buffered rather than failing to start.
///
/// A block device is opened for this process alone: the kernel refuses that while it is
/// mounted, or part of a volume or RAID that runs.
///
/// A tool that looks at disks while the machine starts can have it for a moment.
fn open_with_strategy(path: &Path, strategy: IoStrategy) -> Result<File, BlockError> {
    let until = Instant::now() + BUSY_FOR;
    loop {
        match open_alone(path, strategy) {
            Err(BlockError::Busy) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(200));
            }
            opened => return opened,
        }
    }
}

fn open_alone(path: &Path, strategy: IoStrategy) -> Result<File, BlockError> {
    use std::os::unix::fs::FileTypeExt as _;
    let is_block = std::fs::metadata(path).is_ok_and(|m| m.file_type().is_block_device());
    let alone = if is_block { libc::O_EXCL } else { 0 };
    let open = |flags: i32| {
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).custom_flags(flags | alone);
        opts.open(path)
    };
    let flags = open_flags(strategy);
    match open(flags) {
        Ok(f) => Ok(f),
        Err(e) if is_open_elsewhere(&e) => Err(BlockError::Busy),
        Err(e) if flags != 0 => {
            tracing::warn!(
                device = %path.display(),
                error = %e,
                "raw device open with O_DIRECT failed — retrying buffered",
            );
            Ok(open(0)?)
        }
        Err(e) => Err(BlockError::Io(e)),
    }
}

fn is_open_elsewhere(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EBUSY)
}

/// Write the superblock into the first block via an aligned buffer.
fn write_superblock(file: &File, sb: &Superblock, align: usize) -> Result<(), BlockError> {
    let bytes = sb.to_bytes();
    let sb_size = usize::try_from(SUPERBLOCK_SIZE).expect("SUPERBLOCK_SIZE (4096) fits usize");
    let mut buf = AlignedBuf::new(sb_size, align);
    buf.as_mut_slice()[..bytes.len()].copy_from_slice(&bytes);
    file.write_all_at(buf.as_slice(), 0)?;
    Ok(())
}

/// Zero both bitmap copies (all blocks free) via aligned, whole-block
/// writes.
fn write_empty_bitmaps(file: &File, sb: &Superblock, align: usize) -> Result<(), BlockError> {
    let region = bitmap_region_bytes(sb);
    let buf = AlignedBuf::new(region, align); // already zeroed
    file.write_all_at(buf.as_slice(), sb.bitmap_offset)?;
    file.write_all_at(buf.as_slice(), sb.bitmap_mirror_offset)?;
    Ok(())
}

/// Read the primary bitmap (logical length, trimmed from the aligned
/// on-disk region) and warn on a primary/mirror mismatch.
fn read_bitmap(file: &File, sb: &Superblock, align: usize) -> Result<Vec<u8>, BlockError> {
    let region = bitmap_region_bytes(sb);
    #[allow(clippy::cast_possible_truncation)]
    // bitmap logical size fits usize on supported devices
    let logical = sb.total_blocks.div_ceil(8) as usize;

    let mut primary = AlignedBuf::new(region, align);
    file.read_exact_at(primary.as_mut_slice(), sb.bitmap_offset)?;
    let mut mirror = AlignedBuf::new(region, align);
    file.read_exact_at(mirror.as_mut_slice(), sb.bitmap_mirror_offset)?;
    if primary.as_slice()[..logical] != mirror.as_slice()[..logical] {
        tracing::warn!(
            device = %uuid::Uuid::from_bytes(sb.device_id),
            "raw bitmap primary/mirror mismatch — using primary",
        );
    }
    Ok(primary.as_slice()[..logical].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const MB: u64 = 1024 * 1024;

    /// Create a pre-sized regular file and open it as a raw device. On
    /// a regular file the probe returns `FileBacked` (no `O_DIRECT`), so
    /// these tests exercise the format/alloc/CRC machinery without
    /// needing a real block device or O_DIRECT-capable filesystem.
    fn dev(path: &Path, size: u64) -> RawBlockDevice {
        // Pre-size the backing file (a block device would already have
        // a fixed size; we simulate that here).
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .unwrap();
        f.set_len(size).unwrap();
        drop(f);
        RawBlockDevice::open_or_init(path).unwrap()
    }

    #[test]
    fn init_and_reopen_preserves_capacity() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let (used, total) = d.capacity();
        assert_eq!(used, 0);
        assert!(total > 0);
        d.sync().unwrap();
        drop(d);

        let d2 = RawBlockDevice::open_or_init(&path).unwrap();
        let (used2, total2) = d2.capacity();
        assert_eq!(used2, 0);
        assert_eq!(total2, total);
    }

    #[test]
    fn write_read_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let data = b"hello from the raw block device backend";
        let ext = d.alloc(data.len() as u64).unwrap();
        d.write(&ext, data).unwrap();
        assert_eq!(d.read(&ext).unwrap(), data);
    }

    #[test]
    fn data_survives_reopen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let data = b"persistent raw data";
        let ext;
        {
            let d = dev(&path, 64 * MB);
            ext = d.alloc(data.len() as u64).unwrap();
            d.write(&ext, data).unwrap();
            d.sync().unwrap();
        }
        let d = RawBlockDevice::open_or_init(&path).unwrap();
        assert_eq!(d.read(&ext).unwrap(), data);
    }

    #[test]
    fn crc_detects_corruption() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let data = b"important";
        let ext = d.alloc(data.len() as u64).unwrap();
        d.write(&ext, data).unwrap();
        // Flip a payload byte directly on the backing file.
        {
            let f = OpenOptions::new().write(true).open(&path).unwrap();
            let at = d.superblock.data_offset + ext.offset + HEADER_SIZE as u64;
            f.write_all_at(&[0xFF], at).unwrap();
        }
        // Reopen so we don't read a cached buffer.
        let d2 = RawBlockDevice::open_or_init(&path).unwrap();
        assert!(matches!(d2.read(&ext), Err(BlockError::Corruption { .. })));
    }

    #[test]
    fn alloc_free_roundtrip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let e1 = d.alloc(4096).unwrap();
        let e2 = d.alloc(4096).unwrap();
        assert!(d.capacity().0 > 0);
        d.free(&e1).unwrap();
        d.free(&e2).unwrap();
        assert_eq!(d.capacity().0, 0);
    }

    #[test]
    fn many_distinct_writes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let mut kept = Vec::new();
        for i in 0..200u32 {
            let payload = format!("raw block payload number {i} with some filler");
            let ext = d.alloc(payload.len() as u64).unwrap();
            d.write(&ext, payload.as_bytes()).unwrap();
            kept.push((ext, payload));
        }
        for (ext, expected) in &kept {
            assert_eq!(d.read(ext).unwrap(), expected.as_bytes());
        }
    }

    #[test]
    fn write_refuses_oversized_payload() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("raw.img");
        let d = dev(&path, 64 * MB);
        let ext = d.alloc(4096).unwrap();
        let oversize = vec![0xABu8; usize::try_from(ext.length).unwrap() + 1];
        assert!(d.write(&ext, &oversize).is_err());
    }

    /// ADR-050 rev 3, D9.
    #[test]
    fn a_disk_of_somebody_else_is_not_formatted() {
        let dir = tempfile::tempdir().unwrap();
        for (n, (at, mark, what)) in OF_OTHERS.iter().enumerate() {
            let path = dir.path().join(n.to_string());
            let mut there = vec![0u8; 1 << 20];
            there[*at..at + mark.len()].copy_from_slice(mark);
            std::fs::write(&path, &there).unwrap();
            let refused = RawBlockDevice::open_or_init(&path).err();
            assert!(
                matches!(refused, Some(BlockError::InUse { what: is }) if is == *what),
                "{what}"
            );
            assert!(std::fs::read(&path).unwrap() == there, "{what}");
            // What is ours is ours, whatever is behind the first block.
            std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
            let id = RawBlockDevice::open_or_init(&path).unwrap().device_id();
            assert_eq!(RawBlockDevice::open_or_init(&path).unwrap().device_id(), id);
        }
    }

    /// The older formats of Linux' RAID leave the start of the disk alone.
    #[test]
    fn a_disk_of_a_raid_is_known_by_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let size = (3 << 20) + 5 * 512;
        // By hand from the kernel's `md` for this size: 64 KiB of the last whole 64 KiB, and
        // 8 KiB from the end, down to 4 KiB.
        for (name, at) in [("0.90", 3_080_192), ("1.0", 3_137_536)] {
            let path = dir.path().join(name);
            let mut there = vec![0u8; size];
            there[at..at + 4].copy_from_slice(&[0xfc, 0x4e, 0x2b, 0xa9]);
            std::fs::write(&path, &there).unwrap();
            let refused = RawBlockDevice::open_or_init(&path).err();
            assert!(matches!(refused, Some(BlockError::InUse { .. })), "{name}");
            assert!(std::fs::read(&path).unwrap() == there, "{name}");
            // Also if the disk's blocks are larger than what is left behind that place.
            let disk = File::open(&path).unwrap();
            assert!(is_of_a_raid(&disk, size as u64, 16_384).unwrap(), "{name}");
        }
        let blank = dir.path().join("blank");
        std::fs::write(&blank, vec![0; size]).unwrap();
        let blank = File::open(&blank).unwrap();
        assert!(!is_of_a_raid(&blank, size as u64, 16_384).unwrap());
    }

    #[test]
    fn rejects_too_small_device() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("tiny.img");
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(SUPERBLOCK_SIZE).unwrap(); // too small for sb + 2 bitmaps + data
        drop(f);
        assert!(RawBlockDevice::open_or_init(&path).is_err());
    }
}
