//! Whether metadata or small files share a disk with the system.
//!
//! They belong on a disk of their own (ADR-049). A node whose metadata does not have one
//! starts all the same, but says so for as long as it lasts: at every start, in
//! `kiseki-admin status`, on the admin page and in the gauge `kiseki_node_shared_disk`.

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use kiseki_common::FjallStoreTier;

use crate::cluster_control::boot_paths::BootTierPaths;

/// The gauge: 1 for what shares a disk with the system, else 0.
pub const METRIC: &str = "kiseki_node_shared_disk";

/// What should have a disk of its own.
pub const APART: [FjallStoreTier; 4] = [
    FjallStoreTier::SmallObject,
    FjallStoreTier::IntentStore,
    FjallStoreTier::CompositionMeta,
    FjallStoreTier::ChunkMeta,
];

/// Where the kernel tells about its disks.
struct Kernel {
    sys: PathBuf,
    mounts: PathBuf,
}

impl Kernel {
    fn here() -> Self {
        Self {
            sys: "/sys".into(),
            mounts: "/proc/self/mountinfo".into(),
        }
    }

    /// The disks that a file at `path` is stored on. Two partitions or volumes of one disk
    /// are the same disk. What has no disk that the kernel names is one by its number.
    fn disks_behind(&self, path: &Path) -> BTreeSet<String> {
        // What is made later comes to lie where the directory above it does.
        let there = path.ancestors().find_map(|p| fs::metadata(p).ok());
        let Some(there) = there else {
            return BTreeSet::new();
        };
        let number = numbers(there.dev());
        let mut disks = BTreeSet::new();
        disks_of(&self.block(&number), &mut disks);
        if disks.is_empty() {
            // Btrfs and others give each filesystem a number that belongs to no disk.
            if let Some(source) = self.source_of(&number) {
                disks_of(&self.block(&source), &mut disks);
            }
        }
        if disks.is_empty() {
            disks.insert(format!("filesystem {number}"));
        }
        disks
    }

    fn block(&self, number: &str) -> PathBuf {
        self.sys.join("dev/block").join(number)
    }

    /// The number of the device that the filesystem `number` was mounted from.
    fn source_of(&self, number: &str) -> Option<String> {
        let mounts = fs::read_to_string(&self.mounts).ok()?;
        let mut mounts = mounts.lines().filter(|line| {
            let mut fields = line.split(' ');
            fields.nth(2) == Some(number)
        });
        // "… - <type> <source> <options>"
        let source = mounts.find_map(|line| line.split_once(" - ")?.1.split(' ').nth(1))?;
        let source = fs::metadata(source).ok().filter(|m| m.rdev() != 0)?;
        Some(numbers(source.rdev()))
    }

    /// Which of `stores` has a disk in common with one of `system`.
    fn shared(
        &self,
        system: &[&Path],
        stores: &[(FjallStoreTier, PathBuf)],
    ) -> Vec<FjallStoreTier> {
        let system: BTreeSet<String> = system.iter().flat_map(|p| self.disks_behind(p)).collect();
        let on_it = |path: &Path| !self.disks_behind(path).is_disjoint(&system);
        let stores = stores.iter().filter(|(_, path)| on_it(path));
        stores.map(|(store, _)| *store).collect()
    }
}

/// The disks below the block device that the kernel shows at `at`.
fn disks_of(at: &Path, disks: &mut BTreeSet<String>) {
    let Ok(at) = fs::canonicalize(at) else {
        return;
    };
    // A volume, an encrypted device or a RAID lies on others.
    let below = fs::read_dir(at.join("slaves")).into_iter().flatten();
    let mut on_others = false;
    for other in below.flatten() {
        on_others = true;
        disks_of(&other.path(), disks);
    }
    if on_others {
        return;
    }
    let whole = if at.join("partition").exists() {
        at.parent()
    } else {
        Some(at.as_path())
    };
    let name = whole.and_then(Path::file_name);
    disks.extend(name.map(|name| name.to_string_lossy().into_owned()));
}

/// `major:minor`, as the kernel writes a device number.
fn numbers(dev: u64) -> String {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    format!("{major}:{minor}")
}

/// Whether the data is in files on the filesystem of `data_dir`, as it is without data devices.
/// A partition of its own on the same disk has a tenth of its own.
#[must_use]
pub fn data_inside(data_dir: &Path, raw_devices: &[String]) -> bool {
    let of = |path: &Path| fs::metadata(path).ok();
    let here = of(data_dir).map(|there| there.dev());
    let inside = |path: &String| {
        of(Path::new(path)).is_some_and(|there| there.is_file() && Some(there.dev()) == here)
    };
    raw_devices.iter().all(inside)
}

/// What of this node shares a disk with the system: with the root directory, or with
/// `KISEKI_DATA_DIR`, where the logs are.
#[must_use]
pub fn shared_here(data_dir: &Path, paths: &BootTierPaths) -> Vec<FjallStoreTier> {
    let stores = APART.map(|store| {
        let path = match store {
            FjallStoreTier::SmallObject => paths.small_object(data_dir),
            FjallStoreTier::IntentStore => paths.intent_store_base(data_dir),
            FjallStoreTier::CompositionMeta => paths.composition_meta(data_dir),
            FjallStoreTier::ChunkMeta => paths.chunk_meta(data_dir),
            FjallStoreTier::RaftLog => data_dir.to_path_buf(),
        };
        (store, path)
    });
    Kernel::here().shared(&[Path::new("/"), data_dir], &stores)
}

/// What a store is to an operator.
#[must_use]
pub fn plain_name(store: FjallStoreTier) -> &'static str {
    match store {
        FjallStoreTier::SmallObject => "small files",
        FjallStoreTier::IntentStore => "write intents",
        FjallStoreTier::CompositionMeta => "file metadata",
        FjallStoreTier::ChunkMeta => "chunk metadata",
        FjallStoreTier::RaftLog => "Raft log",
    }
}

/// The plain names of `stores`, in one line.
#[must_use]
pub fn named(stores: &[FjallStoreTier]) -> String {
    let names: Vec<_> = stores.iter().copied().map(plain_name).collect();
    names.join(", ")
}

/// Say it in the log, and in the gauge from now on.
pub fn report(shared: &[FjallStoreTier], metrics: &crate::metrics::KisekiMetrics) {
    for store in APART {
        let gauge = &metrics.node_shared_disk;
        let gauge = gauge.with_label_values(&[store.as_label()]);
        gauge.set(i64::from(shared.contains(&store)));
    }
    if !shared.is_empty() {
        tracing::warn!(
            stores = named(shared),
            "!!! SHARED DISK !!! Metadata or small files are on the same disk as the system. \
             If that disk fills up or fails, all of them stop together, and they slow each other \
             down. Give them a disk of their own: KISEKI_DEVICE_TAGS and the placement policy \
             (ADR-049). The node starts all the same."
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::os::unix::fs::symlink;

    use super::*;

    /// A kernel with the disks that a test gives it.
    struct Made {
        dir: tempfile::TempDir,
        kernel: Kernel,
    }

    impl Made {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let kernel = Kernel {
                sys: dir.path().join("sys"),
                mounts: dir.path().join("mountinfo"),
            };
            fs::create_dir_all(kernel.sys.join("dev/block")).unwrap();
            Self { dir, kernel }
        }

        /// The block device `number` at `path`, on top of `others`.
        fn device(&self, number: &str, path: &str, partition: bool, others: &[&str]) {
            let at = self.kernel.sys.join("devices").join(path);
            fs::create_dir_all(at.join("slaves")).unwrap();
            if partition {
                fs::write(at.join("partition"), "1").unwrap();
            }
            for other in others {
                let to = self.kernel.sys.join("devices").join(other);
                symlink(to, at.join("slaves").join(other.replace('/', "-"))).unwrap();
            }
            symlink(&at, self.kernel.block(number)).unwrap();
        }

        fn disks(&self, number: &str) -> Vec<String> {
            let mut disks = BTreeSet::new();
            let at = self.kernel.block(number);
            disks_of(&at, &mut disks);
            disks.into_iter().collect()
        }
    }

    /// Two mounts are two filesystems, and can still be one disk.
    #[test]
    fn partitions_and_volumes_are_the_disks_below_them() {
        let made = Made::new();
        made.device("259:0", "nvme0n1", false, &[]);
        made.device("259:1", "nvme0n1/nvme0n1p1", true, &[]);
        made.device("259:2", "nvme0n1/nvme0n1p2", true, &[]);
        made.device("8:0", "sda", false, &[]);
        made.device("253:0", "dm-0", false, &["nvme0n1/nvme0n1p2", "sda"]);
        made.device("253:1", "dm-1", false, &["dm-0"]);
        for number in ["259:0", "259:1", "259:2"] {
            assert_eq!(made.disks(number), ["nvme0n1"], "{number}");
        }
        assert_eq!(made.disks("8:0"), ["sda"]);
        assert_eq!(made.disks("253:1"), ["nvme0n1", "sda"]);
        assert_eq!(made.disks("0:40"), [""; 0]);
    }

    /// A partition on the disk of the system has another filesystem's worth of room.
    #[test]
    fn only_files_beside_the_spool_take_its_room() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data.dev");
        fs::write(&file, "").unwrap();
        let file = file.to_str().unwrap().to_owned();
        let device = "/dev/null".to_owned();
        assert!(data_inside(dir.path(), &[]));
        assert!(data_inside(dir.path(), std::slice::from_ref(&file)));
        assert!(!data_inside(dir.path(), std::slice::from_ref(&device)));
        // What they take together is not known apart, and a node must not stop for the others.
        assert!(!data_inside(dir.path(), &[file, device]));
        assert!(!data_inside(dir.path(), &["/no/such/device".to_owned()]));
    }

    /// The directory of the test is on some filesystem, which is made to lie on a disk.
    #[test]
    fn a_store_on_the_disk_of_the_system_is_found_wherever_it_is_mounted() {
        let made = Made::new();
        let here = made.dir.path();
        let number = numbers(fs::metadata(here).unwrap().dev());
        made.device("8:0", "sda", false, &[]);
        made.device(&number, "sda/sda3", true, &[]);
        let stores = [
            (FjallStoreTier::SmallObject, here.join("not/made/yet")),
            (FjallStoreTier::ChunkMeta, PathBuf::from("/proc/self")),
        ];
        let shared = made.kernel.shared(&[here], &stores);
        assert_eq!(shared, [FjallStoreTier::SmallObject]);
        assert_eq!(made.kernel.shared(&[Path::new("/proc")], &stores[..1]), []);
        // Nobody knows a disk behind this one, so it is told by its number.
        let shared = made.kernel.shared(&[Path::new("/proc")], &stores[1..]);
        assert_eq!(shared, [FjallStoreTier::ChunkMeta]);
    }

    #[test]
    fn a_filesystem_without_a_disk_of_its_number_is_looked_up_by_its_mount() {
        let made = Made::new();
        let line = "30 1 0:25 /@home /home rw,relatime shared:2 - btrfs /dev/null rw,ssd\n";
        fs::write(&made.kernel.mounts, line).unwrap();
        assert_eq!(made.kernel.source_of("0:25"), Some("1:3".to_owned()));
        assert_eq!(made.kernel.source_of("0:26"), None);
    }

    #[test]
    fn numbers_are_written_as_the_kernel_does() {
        assert_eq!(numbers(0x0000_0000_0001_0302), "259:2");
        assert_eq!(numbers(0x0000_0000_0000_0801), "8:1");
        assert_eq!(numbers(0x0000_0000_0010_0801), "8:257");
    }

    /// In a directory alone everything is on one disk, and the gauge says so of each.
    #[test]
    fn a_node_with_one_directory_shares_everything_and_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let shared = shared_here(dir.path(), &BootTierPaths::default());
        assert_eq!(shared, APART);
        let metrics = crate::metrics::KisekiMetrics::new();
        let gauge = |store: FjallStoreTier| {
            let label = [store.as_label()];
            metrics.node_shared_disk.with_label_values(&label).get()
        };
        report(&shared[..1], &metrics);
        assert_eq!(APART.map(gauge), [1, 0, 0, 0]);
    }
}
