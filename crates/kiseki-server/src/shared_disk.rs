//! Whether metadata or small files share a disk with the system.
//!
//! They belong on a disk of their own (ADR-049). A node whose metadata does not have one
//! starts all the same, but says so for as long as it lasts: at every start, in
//! `kiseki-admin status`, on the admin page and in the gauge `kiseki_node_shared_disk`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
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

    /// Whether one of the disks behind `path` rotates. `None`: the kernel does not say of each.
    fn rotates(&self, path: &Path) -> Option<bool> {
        let of = |disk: &String| {
            let at = self.sys.join("class/block").join(disk);
            match fs::read_to_string(at.join("queue/rotational")).ok()?.trim() {
                "0" => Some(false),
                "1" => Some(true),
                _ => None,
            }
        };
        let disks: Option<Vec<bool>> = self.disks_behind(path).iter().map(of).collect();
        let disks = disks.filter(|disks| !disks.is_empty())?;
        Some(disks.contains(&true))
    }

    /// The disks below what a data device is given as: a block device, or a file.
    fn disks_below(&self, path: &Path) -> BTreeSet<String> {
        let mut disks = BTreeSet::new();
        match fs::metadata(path) {
            Ok(there) if there.file_type().is_block_device() => {
                let at = self.block(&numbers(there.rdev()));
                disks_of(&at, &mut disks);
            }
            _ => disks = self.disks_behind(path),
        }
        disks
    }

    /// What the maker or the machine calls the disk.
    fn serial(&self, disk: &str) -> Option<String> {
        let at = self.sys.join("class/block").join(disk);
        let told = ["device/serial", "serial", "wwid", "device/wwid"];
        let mut told = told.iter().map(|name| fs::read_to_string(at.join(name)));
        told.find_map(|serial| {
            let serial = serial.ok()?.trim().to_owned();
            (!serial.is_empty()).then_some(serial)
        })
    }

    /// Other disks with the serial number of one of `disks`: an `NVMe` drive can show itself as
    /// several.
    fn others_of_the_same_drive(&self, disks: &BTreeSet<String>) -> BTreeSet<String> {
        let serials: BTreeSet<_> = disks.iter().filter_map(|disk| self.serial(disk)).collect();
        let all = fs::read_dir(self.sys.join("class/block"));
        let all = all.into_iter().flatten().flatten();
        // Another path to a disk, which nobody can open, is hidden.
        let hidden = |at: &Path| {
            let says = fs::read_to_string(at.join("hidden"));
            says.is_ok_and(|says| says.trim() == "1")
        };
        let whole = all.filter(|at| !at.path().join("partition").exists() && !hidden(&at.path()));
        let names = whole.map(|at| at.file_name().to_string_lossy().into_owned());
        let others = names.filter(|name| !disks.contains(name));
        let same = |name: &String| self.serial(name).is_some_and(|s| serials.contains(&s));
        others.filter(same).collect()
    }

    /// The directories that have a filesystem on one of `disks`.
    fn mounted_on(&self, disks: &BTreeSet<String>) -> Vec<String> {
        let mounts = fs::read_to_string(&self.mounts).unwrap_or_default();
        // "<id> <parent> <major:minor> <root> <mount point> …"
        let places = mounts.lines().filter_map(|line| {
            let mut fields = line.split(' ');
            Some((fields.nth(2)?, fields.nth(1)?))
        });
        let mut known = BTreeMap::<&str, bool>::new();
        let mut here = |number| {
            *known.entry(number).or_insert_with(|| {
                let mut below = BTreeSet::new();
                disks_of(&self.block(number), &mut below);
                if below.is_empty() {
                    if let Some(source) = self.source_of(number) {
                        disks_of(&self.block(&source), &mut below);
                    }
                }
                !below.is_disjoint(disks)
            })
        };
        let places: BTreeSet<_> = places.filter(|(number, _)| here(number)).collect();
        places.iter().map(|(_, at)| (*at).to_owned()).collect()
    }

    fn hardware(&self, path: &Path, others: &[(String, PathBuf)]) -> Hardware {
        let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let disks = self.disks_below(&resolved);
        let is_file = fs::metadata(&resolved).is_ok_and(|there| there.is_file());
        let others = others.iter();
        let others = others.map(|(what, path)| (what.clone(), self.disks_below(path)));
        let beside = self.beside(&resolved, is_file, &disks, others.collect());
        let serials = disks.iter().filter_map(|disk| self.serial(disk));
        Hardware {
            serial: serials.collect::<Vec<_>>().join(", "),
            disks: disks.into_iter().collect(),
            resolved,
            beside,
        }
    }

    /// What else is on `disks`, which are those below the device at `resolved`.
    fn beside(
        &self,
        resolved: &Path,
        is_file: bool,
        disks: &BTreeSet<String>,
        others: Vec<(String, BTreeSet<String>)>,
    ) -> Vec<String> {
        let name = resolved.file_name().map(|name| name.to_string_lossy());
        let mut beside = Vec::new();
        if is_file {
            beside.push("the filesystem that the device is a file of".to_owned());
        } else if !disks.iter().map(String::as_str).eq(name.as_deref()) {
            beside.push("other parts of the disk, or of the volume".to_owned());
        }
        let no_disk = |disk: &&String| {
            let at = self.sys.join("class/block").join(disk).join("device");
            !at.exists()
        };
        for disk in disks.iter().filter(no_disk) {
            beside.push(format!("{disk} is no disk of the machine"));
        }
        for at in self.mounted_on(disks) {
            beside.push(format!("the filesystem at {at}"));
        }
        for other in self.others_of_the_same_drive(disks) {
            beside.push(format!("{other}, which is on the same drive"));
        }
        let others = others.into_iter();
        let others = others.filter(|(_, below)| !below.is_disjoint(disks));
        beside.extend(others.map(|(what, _)| what));
        beside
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

/// What a data device is, for who stands before the machine.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Hardware {
    /// What its path leads to.
    pub resolved: PathBuf,
    /// As the kernel names them.
    pub disks: Vec<String>,
    /// Of the disks, if the kernel knows it.
    pub serial: String,
    /// What else is on them. Only if this is empty, and there is a disk, may it be pulled.
    #[serde(skip)]
    pub beside: Vec<String>,
}

impl Hardware {
    /// The device is a whole disk, and nothing else that is known is on it.
    #[must_use]
    pub fn can_be_pulled(&self) -> bool {
        self.disks.len() == 1 && self.beside.is_empty()
    }

    /// What is told now of a device that was `self` when the node opened it, or in an earlier
    /// run of the node. `now` is what is at its path, if the node has it open.
    #[must_use]
    pub fn as_of(&self, now: Option<Self>) -> Self {
        let was = |why: &str| Self {
            beside: vec![why.to_owned()],
            ..self.clone()
        };
        let same = |now: &Self| {
            (&now.resolved, &now.disks, &now.serial) == (&self.resolved, &self.disks, &self.serial)
        };
        match now {
            None => was("it was not there when the node started: this is what it was before"),
            Some(now) if !same(&now) => {
                was("another disk is at its path than when the node opened it")
            }
            Some(now) => now,
        }
    }
}

/// Whether what lies at `path` is on a disk that rotates, if only in part. `None`: not known.
#[must_use]
pub fn rotates(path: &Path) -> Option<bool> {
    Kernel::here().rotates(path)
}

/// What is known of the data device at `path`. `others` are what else is used, and where.
#[must_use]
pub fn hardware(path: &Path, others: &[(String, PathBuf)]) -> Hardware {
    Kernel::here().hardware(path, others)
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

    /// ADR-030, "votes leave slow disks": a volume is as slow as the slowest disk below it.
    #[test]
    fn what_lies_on_a_rotating_disk_rotates() {
        let mut made = Made::new();
        let dir = tempfile::tempdir().unwrap();
        let here = numbers(fs::metadata(dir.path()).unwrap().dev());
        let says = |made: &Made, disk: &str, rotates: &str| {
            let queue = made.kernel.sys.join("class/block").join(disk).join("queue");
            fs::create_dir_all(&queue).unwrap();
            fs::write(queue.join("rotational"), rotates).unwrap();
        };
        assert_eq!(made.kernel.rotates(dir.path()), None, "on no disk");
        made.device("8:0", "sda", false, &[]);
        made.device("259:0", "nvme0n1", false, &[]);
        made.device(&here, "dm-0", false, &["nvme0n1", "sda"]);
        assert_eq!(
            made.kernel.rotates(dir.path()),
            None,
            "the kernel does not say"
        );
        says(&made, "nvme0n1", "0\n");
        assert_eq!(made.kernel.rotates(dir.path()), None, "not of each");
        for (sda, rotates) in [("1\n", Some(true)), ("0\n", Some(false)), ("?", None)] {
            says(&made, "sda", sda);
            assert_eq!(made.kernel.rotates(dir.path()), rotates, "{sda}");
        }
        made.kernel.sys = dir.path().join("none");
        assert_eq!(made.kernel.rotates(dir.path()), None);
    }

    /// What an operator is told before a disk is pulled (ADR-050 D8).
    #[test]
    fn a_disk_is_to_be_pulled_only_if_nothing_else_is_on_it() {
        let made = Made::new();
        made.device("259:0", "nvme0n1", false, &[]);
        made.device("259:1", "nvme0n1/nvme0n1p1", true, &[]);
        made.device("259:3", "nvme1n1", false, &[]);
        made.device("259:4", "nvme2n1", false, &[]);
        let known = |disk: &str| {
            made.kernel
                .sys
                .join("class/block")
                .join(disk)
                .join("device")
        };
        for disk in ["nvme0n1", "nvme1n1", "nvme2n1"] {
            fs::create_dir_all(known(disk)).unwrap();
        }
        let serial = known("nvme1n1");
        fs::write(serial.join("serial"), "S5G  \n").unwrap();
        let mount = "30 1 259:1 / /boot rw - ext4 /dev/nvme0n1p1 rw\n";
        fs::write(&made.kernel.mounts, mount).unwrap();
        let on = |disks: &[&str]| -> BTreeSet<String> {
            disks.iter().map(|d| (*d).to_owned()).collect()
        };

        assert_eq!(made.kernel.serial("nvme1n1").as_deref(), Some("S5G"));
        assert_eq!(made.kernel.serial("nvme0n1"), None);

        let journal = || vec![("the journal".to_owned(), on(&["nvme2n1"]))];
        let beside = |path: &str, disks: &[&str]| {
            let path = Path::new(path);
            made.kernel.beside(path, false, &on(disks), journal())
        };
        assert_eq!(beside("/dev/nvme1n1", &["nvme1n1"]), [""; 0]);
        let mounted = beside("/dev/nvme0n1", &["nvme0n1"]);
        assert_eq!(mounted, ["the filesystem at /boot"]);
        let used = beside("/dev/nvme2n1", &["nvme2n1"]);
        assert_eq!(used, ["the journal"]);
        let file = beside("/dev/loop0", &["loop0"]);
        assert_eq!(file, ["loop0 is no disk of the machine"]);
        for (part, disk) in [("nvme1n1p1", "nvme1n1"), ("dm-0", "nvme1n1")] {
            let others = beside(&format!("/dev/{part}"), &[disk]);
            assert_eq!(others, ["other parts of the disk, or of the volume"]);
        }

        // One drive that shows itself as two disks, and once more as a second way to one.
        for (disk, hidden) in [("nvme1n2", "0"), ("nvme1c0n1", "1")] {
            fs::create_dir_all(known(disk)).unwrap();
            fs::write(known(disk).join("serial"), "S5G").unwrap();
            fs::write(known(disk).with_file_name("hidden"), hidden).unwrap();
        }
        let namespaces = beside("/dev/nvme1n1", &["nvme1n1"]);
        assert_eq!(namespaces, ["nvme1n2, which is on the same drive"]);

        // What is a file, or not there, is no disk to pull.
        let file = made.dir.path().join("data.dev");
        fs::write(&file, "").unwrap();
        let of_file = made.kernel.hardware(&file, &[]);
        assert!(!of_file.beside.is_empty() && !of_file.can_be_pulled());
        let nowhere = made.dir.path().join("nvme9n1");
        assert!(!made.kernel.hardware(&nowhere, &[]).can_be_pulled());
        let whole = Hardware {
            resolved: "/dev/nvme1n1".into(),
            disks: vec!["nvme1n1".to_owned()],
            serial: String::new(),
            beside: Vec::new(),
        };
        assert!(whole.can_be_pulled());
    }

    /// ADR-050 D8: a path can lead to another disk by now, or to none.
    #[test]
    fn what_is_told_of_a_disk_is_of_the_one_that_the_node_opened() {
        let disk = |serial: &str| Hardware {
            resolved: "/dev/nvme1n1".into(),
            disks: vec!["nvme1n1".to_owned()],
            serial: serial.to_owned(),
            beside: Vec::new(),
        };
        let was = disk("S5G");
        assert!(was.as_of(Some(disk("S5G"))).can_be_pulled());
        for now in [None, Some(disk("S6H"))] {
            let told = was.as_of(now);
            assert_eq!(told.serial, "S5G");
            assert!(!told.can_be_pulled(), "{told:?}");
        }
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
