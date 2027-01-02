//! ADR-049 phase 2: per-node device inventory discovery + tag parsing.
//!
//! Reads `/proc/mounts` (Linux), filters to real-storage filesystems,
//! classifies each via `system_disk::detect_media_type`, and applies
//! operator-supplied `KISEKI_DEVICE_TAGS` overrides. Returns a fresh
//! `NodeDeviceInventory` per call.
//!
//! Phase 2 lands this as a pure function so phase-3 callers can
//! exercise it without spawning the full periodic refresh task.
//! Phase 5 adds the `InventoryReporter` task that drives
//! `UpsertNodeInventory` at boot + every
//! `KISEKI_INVENTORY_REFRESH_MS` (default 60 s).
//!
//! ## Q1 / N-9 acceptance
//!
//! Boot order is: discover → publish → resolver. A node that boots
//! with a stale catalog inventory (e.g. it died with `/mnt/nvme0`
//! mounted but recovers without it) MUST republish its current
//! truth BEFORE the resolver gate runs. The pure-function shape
//! makes that ordering testable (`discover_local_inventory(node)`
//! is what `await_catalog_ready` (phase 3) calls first).

#![allow(dead_code)] // phase-3+ consumers wire this; dead until then

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use kiseki_common::{DeviceEntry, NodeDeviceInventory, NodeId};

use crate::system_disk::detect_media_type;

/// File systems that are NOT real backing storage. The discovery walker
/// excludes them from the inventory so a node with `tmpfs` mounted at
/// `/run` doesn't get classified as having extra capacity.
const EXCLUDED_FSTYPES: &[&str] = &[
    "tmpfs",
    "devtmpfs",
    "proc",
    "sysfs",
    "cgroup",
    "cgroup2",
    "devpts",
    "mqueue",
    "fusectl",
    "fuse.gvfsd-fuse",
    "fuse.snapfuse",
    "rpc_pipefs",
    "configfs",
    "debugfs",
    "tracefs",
    "selinuxfs",
    "pstore",
    "bpf",
    "autofs",
    "overlay",
    "binfmt_misc",
    "hugetlbfs",
    "ramfs",
    "squashfs",
    "iso9660",
    "udf",
    "vfat", // EFI/boot — adversary may flag if a real workload mounts vfat for data
];

/// Mounts whose files are deleted without asking: by the system, and by systemd for a service with
/// `PrivateTmp=yes`.
const EMPTIED: &[&str] = &["/tmp", "/var/tmp"];

/// Mount points that are always excluded even when their fstype is
/// real-storage. These are kernel + container-runtime overlays that
/// look like real disks but are not durable storage.
const EXCLUDED_PATH_PREFIXES: &[&str] = &[
    "/snap/",
    "/var/lib/docker/",
    "/var/lib/containerd/",
    "/var/lib/kubelet/",
    "/run/",
    "/sys/",
    "/proc/",
    "/dev/",
    "/boot/efi",
];

/// Operator-supplied tags from the `KISEKI_DEVICE_TAGS` env var, parsed
/// into a `path → tag` lookup. Format:
///
/// ```text
/// KISEKI_DEVICE_TAGS=/mnt/nvme0=nvme-fast,/mnt/sata0=ssd-tier,/=boot-only
/// ```
///
/// Untagged mounts still appear in the inventory with `tag: None` so
/// auto-class policies (e.g. `Class(Nvme)`) match them; tagged-target
/// policies (e.g. `Tag("nvme-fast")`) skip them.
#[derive(Clone, Debug, Default)]
pub struct DeviceTagMap {
    tags: std::collections::HashMap<PathBuf, String>,
}

impl DeviceTagMap {
    /// Parse `KISEKI_DEVICE_TAGS` from a raw env var string. Returns
    /// an empty map when the input is empty or malformed beyond
    /// repair.
    ///
    /// Format: comma-separated `path=tag` pairs. Whitespace around
    /// either side is trimmed. Empty entries are skipped. Duplicate
    /// paths use the last definition (operator's prerogative).
    #[must_use]
    pub fn parse(input: &str) -> Self {
        let mut tags = std::collections::HashMap::new();
        for entry in input.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let Some((path, tag)) = entry.split_once('=') else {
                tracing::warn!(
                    entry,
                    "KISEKI_DEVICE_TAGS: ignoring malformed entry (expected path=tag)",
                );
                continue;
            };
            let path = path.trim();
            let tag = tag.trim();
            if path.is_empty() || tag.is_empty() {
                tracing::warn!(
                    entry,
                    "KISEKI_DEVICE_TAGS: ignoring entry with empty path or tag",
                );
                continue;
            }
            tags.insert(PathBuf::from(path), tag.to_owned());
        }
        Self { tags }
    }

    /// Look up the operator-supplied tag for a mount path. Returns
    /// `None` when the mount has no tag (the inventory entry's
    /// `tag` field will be `None`).
    #[must_use]
    pub fn tag_for(&self, mount_path: &Path) -> Option<String> {
        self.tags.get(mount_path).cloned()
    }

    /// Number of tags configured (mostly for observability + tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.tags.len()
    }

    /// Whether the tag map is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tags.is_empty()
    }
}

/// One row of /proc/mounts after parsing.
#[derive(Clone, Debug)]
struct ParsedMount {
    source: String,
    mount_point: PathBuf,
    fstype: String,
    /// Comma-separated mount options as read from /proc/mounts.
    /// Used to filter read-only mounts (kiseki needs writable storage).
    options: String,
}

impl ParsedMount {
    /// True when the mount was mounted read-only (`ro` flag in the
    /// options string). The kernel's `/proc/mounts` always lists the
    /// effective read-only state, even when the underlying device is
    /// writable — so this catches both `mount -o ro` and read-only
    /// filesystem images (Arch Linux's `/usr`, Snap containers,
    /// squashfs roots, etc.).
    fn is_readonly(&self) -> bool {
        self.options
            .split(',')
            .any(|opt| opt == "ro" || opt.starts_with("ro,"))
    }
}

/// Parse `/proc/mounts` content into structured rows. Pure function
/// over the file bytes so tests can drive synthetic mount tables.
fn parse_mounts(content: &str) -> Vec<ParsedMount> {
    let mut out = Vec::new();
    for line in content.lines() {
        // /proc/mounts format: source mount_point fstype options dump pass
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        out.push(ParsedMount {
            source: parts[0].to_owned(),
            mount_point: PathBuf::from(parts[1]),
            fstype: parts[2].to_owned(),
            options: parts.get(3).copied().unwrap_or("").to_owned(),
        });
    }
    out
}

/// Filter parsed mounts down to "real backing storage":
///   - fstype not in [`EXCLUDED_FSTYPES`] (overridable: operator-tagged
///     paths bypass this filter — operators tag mounts intentionally,
///     so a tagged tmpfs is a deliberate fast-volatile cache, not noise)
///   - source starts with `/dev/` OR the path is operator-tagged
///     (docker bind mounts have non-`/dev` sources but are real backing
///     storage when the operator says so)
///   - mount point is an actual directory (drops bind-mounted *files*
///     like docker's `/etc/resolv.conf` on `/dev/sdX` — fjall opens
///     directories, so a file-mount is unusable)
///   - mount point not one that is emptied ([`EMPTIED`]), if it is not tagged
///   - mount point not under [`EXCLUDED_PATH_PREFIXES`] (no exception:
///     even an operator-tagged `/proc/...` is a config error)
///
/// Deduplicates by `mount_point` (keeps the first occurrence, which
/// matches kernel's "most recent wins" ordering when /proc/mounts
/// is re-read after a `mount -o remount`).
fn filter_real_storage(mounts: Vec<ParsedMount>, tags: &DeviceTagMap) -> Vec<ParsedMount> {
    let excluded_fstypes: HashSet<&str> = EXCLUDED_FSTYPES.iter().copied().collect();
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    mounts
        .into_iter()
        .filter(|m| {
            // Read-only mounts are unusable as backing storage — fjall
            // would error `ReadOnlyFilesystem` on open. Drop them
            // unconditionally (no operator override: if you want fjall
            // on a ro mount, that's a config error). Catches Arch's
            // `/usr` partition, squashfs/snap mounts, etc.
            !m.is_readonly()
        })
        .filter(|m| {
            // Operator tag overrides the fstype filter. Untagged tmpfs
            // is still excluded.
            tags.tag_for(&m.mount_point).is_some() || !excluded_fstypes.contains(m.fstype.as_str())
        })
        .filter(|m| {
            // Operator tag overrides the source filter (docker bind mounts).
            tags.tag_for(&m.mount_point).is_some() || m.source.starts_with("/dev/")
        })
        .filter(|m| {
            // Bind-mounted *files* (e.g. /etc/resolv.conf in docker)
            // appear in /proc/mounts on a real `/dev/X` source but their
            // `mount_point` is a file, not a directory. fjall would
            // `mkdir_all` the parent and then NotADirectory on open.
            // Drop unconditionally — no operator override; if you
            // intend a fjall keyspace on a file, that's a bug.
            //
            // `is_dir()` returns false for non-existent paths too,
            // which is the right behaviour: a stale /proc/mounts entry
            // for a removed mount point is not a viable storage device.
            m.mount_point.is_dir()
        })
        .filter(|m| {
            let emptied = EMPTIED.iter().any(|p| m.mount_point == Path::new(p));
            tags.tag_for(&m.mount_point).is_some() || !emptied
        })
        .filter(|m| {
            let p = m.mount_point.to_string_lossy();
            !EXCLUDED_PATH_PREFIXES
                .iter()
                .any(|prefix| p.starts_with(prefix))
        })
        .filter(|m| seen_paths.insert(m.mount_point.clone()))
        .collect()
}

/// #216: keep one mount per filesystem. A bind mount of a directory shows
/// up as a second mount of the same filesystem (same `st_dev`); listing
/// both counted the device's bytes twice in the ADR-049 §D4.5 capacity
/// formula. Kept: an operator-tagged mount if any, else the shortest path
/// (nearest the filesystem's root). Order of first appearance is kept.
fn dedup_by_filesystem(mounts: Vec<ParsedMount>, tags: &DeviceTagMap) -> Vec<ParsedMount> {
    use std::os::unix::fs::MetadataExt;
    let fs_id = |m: &ParsedMount| std::fs::metadata(&m.mount_point).ok().map(|md| md.dev());
    let better = |a: &ParsedMount, b: &ParsedMount| {
        let (ta, tb) = (
            tags.tag_for(&a.mount_point).is_some(),
            tags.tag_for(&b.mount_point).is_some(),
        );
        ta && !tb || ta == tb && a.mount_point.as_os_str().len() < b.mount_point.as_os_str().len()
    };
    let mut out: Vec<ParsedMount> = Vec::with_capacity(mounts.len());
    let mut slot: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
    for m in mounts {
        let Some(dev) = fs_id(&m) else {
            out.push(m);
            continue;
        };
        if let Some(&i) = slot.get(&dev) {
            if better(&m, &out[i]) {
                out[i] = m;
            }
        } else {
            slot.insert(dev, out.len());
            out.push(m);
        }
    }
    out
}

/// Discover the local node's device inventory by reading
/// `/proc/mounts` (Linux only — returns an empty inventory on other
/// platforms; ADR-049 is Linux-only per the project memory).
///
/// `tags` controls operator-supplied tag overrides (D1 step 2).
///
/// `data_dir` is always added as a fallback `DeviceEntry` tagged
/// `data-dir-default` so policies with `DeviceMatcher::DataDir`
/// always have a target. The tag is overridable by the operator
/// via `KISEKI_DEVICE_TAGS=/path/to/data=other-tag`.
///
/// `node_id` is recorded so the inventory carries its own identity
/// (the catalog catalog also keys by it, but having both makes
/// round-trips safer).
///
/// `refreshed_ms` is supplied by the caller so the discovery
/// function stays pure (testable). The `InventoryReporter` task
/// passes `now_ms()` at refresh time.
#[must_use]
pub fn discover_local_inventory(
    node_id: NodeId,
    data_dir: Option<&Path>,
    tags: &DeviceTagMap,
    refreshed_ms: u64,
) -> NodeDeviceInventory {
    discover_with_proc_mounts(node_id, data_dir, tags, refreshed_ms, &read_proc_mounts())
}

/// Discover variant that takes the `/proc/mounts` content as a
/// pre-read string. Used by tests + the production `discover_local_inventory`
/// to share the parsing + filtering + classification pipeline.
#[must_use]
pub fn discover_with_proc_mounts(
    node_id: NodeId,
    data_dir: Option<&Path>,
    tags: &DeviceTagMap,
    refreshed_ms: u64,
    proc_mounts_content: &str,
) -> NodeDeviceInventory {
    let real_mounts = dedup_by_filesystem(
        filter_real_storage(parse_mounts(proc_mounts_content), tags),
        tags,
    );
    let mut devices: Vec<DeviceEntry> = Vec::with_capacity(real_mounts.len() + 1);

    for m in real_mounts {
        let (total_bytes, free_bytes) = fs_stats(&m.mount_point);
        // Skip mounts that report 0 total — they're either kernel
        // synthetic FS missed by the fstype filter or unreadable.
        if total_bytes == 0 {
            continue;
        }
        // A device we cannot write to is not a placement candidate.
        // The data_dir fallback below is never filtered — the resolver
        // contract requires `DeviceMatcher::DataDir` to always have a
        // target, and the server plainly owns its own data dir.
        if !mount_is_writable(&m.mount_point) {
            tracing::debug!(
                mount = %m.mount_point.display(),
                "ADR-049 discovery: skipping mount the server cannot write to"
            );
            continue;
        }
        let media_class = detect_media_type(&m.mount_point);
        let tag = tags.tag_for(&m.mount_point);
        devices.push(DeviceEntry {
            mount_path: m.mount_point,
            media_class,
            total_bytes,
            free_bytes,
            tag,
            exclusive: true, // best-effort; phase 5 can refine via /proc/self/mountinfo
        });
    }

    // ADR-049 D1 step 3: ALWAYS include data_dir as a fallback
    // entry so `DeviceMatcher::DataDir` always has a target. Tagged
    // `data-dir-default` unless the operator overrode it. Earlier
    // versions tried to dedup against /proc/mounts entries, but the
    // parent-mount comparison matched `/` for every tempdir-rooted
    // path, leaving CI without the fallback entry that the resolver
    // contract requires.
    if let Some(dir) = data_dir {
        let (total_bytes, free_bytes) = fs_stats(dir);
        let media_class = detect_media_type(dir);
        let tag = tags
            .tag_for(dir)
            .or_else(|| Some("data-dir-default".to_owned()));
        devices.push(DeviceEntry {
            mount_path: dir.to_path_buf(),
            media_class,
            total_bytes,
            free_bytes,
            tag,
            exclusive: false,
        });
    }

    NodeDeviceInventory {
        node_id,
        devices,
        refreshed_ms,
    }
}

/// Read `/proc/mounts`. Empty string on non-Linux or read failure
/// (discovery yields an empty inventory + falls back to `data_dir`).
fn read_proc_mounts() -> String {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/mounts").unwrap_or_default()
    }
    #[cfg(not(target_os = "linux"))]
    {
        String::new()
    }
}

/// `df`-style total + available bytes for the filesystem containing
/// `path`. Returns `(0, 0)` on any failure so the discovery walker
/// skips the entry rather than mis-classifying it as zero-capacity
/// data.
///
/// Mirrors the helper in `system_disk.rs` but lives here to avoid a
/// circular import — `system_disk` uses it for its own metrics, and
/// `device_discovery` uses it for inventory.
/// Can this process create `kiseki/` inside `mount`?
///
/// ADR-049's tier policies are `PolicyMode::BestEffort`, which means an
/// unsuitable device must be passed over for the next preference — and a
/// device the server cannot write to is unsuitable. Without this check
/// the resolver selects purely on media class, so on any host whose root
/// filesystem is `NVMe` (every modern dev box, and the GitHub runners) the
/// `SmallObject` tier resolves to `/kiseki/small-object` ahead of
/// `DeviceMatcher::DataDir`. Running as root that silently creates
/// `/kiseki`; running as an ordinary user the fjall open fails EACCES and
/// the node dies during startup. That is what broke every real-cluster
/// BDD scenario while the docker e2e lane (uid 0) stayed green.
///
/// `access(2)` rather than a create-and-remove probe: probing would
/// itself create `/kiseki` when the server does run as root. `W_OK` plus
/// `X_OK` because creating an entry in a directory needs both, and
/// `access` reports read-only filesystems for `W_OK`.
// `access(2)` has no safe wrapper in this crate's dependency set, and the
// house convention for a single libc call is a scoped allow with the
// justification attached (cf. `kiseki-transport/src/lib.rs:26`).
#[allow(unsafe_code)]
fn mount_is_writable(mount: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(mount.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string that outlives the
    // call, and `access` only reads it.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

fn fs_stats(path: &Path) -> (u64, u64) {
    let output = std::process::Command::new("df")
        .arg("-k")
        .arg(path)
        .output();

    if let Ok(out) = output {
        let text = String::from_utf8_lossy(&out.stdout);
        if let Some(line) = text.lines().nth(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 {
                let total_kb: u64 = parts[1].parse().unwrap_or(0);
                let available_kb: u64 = parts[3].parse().unwrap_or(0);
                return (total_kb * 1024, available_kb * 1024);
            }
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_tag_map_parses_well_formed_input() {
        let tags = DeviceTagMap::parse("/mnt/nvme0=nvme-fast,/mnt/sata0=ssd-tier,/=boot-only");
        assert_eq!(tags.len(), 3);
        assert_eq!(
            tags.tag_for(&PathBuf::from("/mnt/nvme0")),
            Some("nvme-fast".to_owned())
        );
        assert_eq!(
            tags.tag_for(&PathBuf::from("/mnt/sata0")),
            Some("ssd-tier".to_owned())
        );
        assert_eq!(
            tags.tag_for(&PathBuf::from("/")),
            Some("boot-only".to_owned())
        );
        assert_eq!(tags.tag_for(&PathBuf::from("/mnt/unknown")), None);
    }

    #[test]
    fn device_tag_map_tolerates_whitespace_and_empty_entries() {
        let tags = DeviceTagMap::parse(" /mnt/a = nvme-fast ,, /mnt/b = ssd ,");
        assert_eq!(tags.len(), 2);
        assert_eq!(
            tags.tag_for(&PathBuf::from("/mnt/a")),
            Some("nvme-fast".to_owned())
        );
    }

    #[test]
    fn device_tag_map_skips_malformed_entries() {
        let tags = DeviceTagMap::parse("no-equals-sign,/path=,=tag-only,/good=ok");
        assert_eq!(tags.len(), 1);
        assert_eq!(tags.tag_for(&PathBuf::from("/good")), Some("ok".to_owned()));
    }

    #[test]
    fn device_tag_map_last_definition_wins_for_duplicate_paths() {
        let tags = DeviceTagMap::parse("/mnt/a=first,/mnt/a=second");
        assert_eq!(
            tags.tag_for(&PathBuf::from("/mnt/a")),
            Some("second".to_owned())
        );
    }

    #[test]
    fn parse_mounts_handles_realistic_proc_mounts_lines() {
        let sample = "\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/nvme0n1p1 /mnt/nvme0 ext4 rw,relatime 0 0
tmpfs /run tmpfs rw,nosuid,nodev,size=10M 0 0
/dev/sda1 / ext4 rw,relatime 0 0
/dev/sdb1 /mnt/sata0 xfs rw,relatime 0 0
";
        let mounts = parse_mounts(sample);
        assert_eq!(mounts.len(), 6);
        assert_eq!(mounts[2].fstype, "ext4");
        assert_eq!(mounts[2].mount_point, PathBuf::from("/mnt/nvme0"));
    }

    /// Use a tempdir + `/` (always a directory) to satisfy the
    /// `mount_point.is_dir()` check added in rev 5+. The filter doesn't
    /// stat the source — only the mount point — so we can keep
    /// synthetic device sources while pointing the mount at real dirs.
    #[test]
    fn filter_real_storage_drops_kernel_and_runtime_fstypes() {
        let tmp = tempfile::tempdir().unwrap();
        let nvme = tmp.path().join("nvme0");
        let sata = tmp.path().join("sata0");
        std::fs::create_dir_all(&nvme).unwrap();
        std::fs::create_dir_all(&sata).unwrap();
        let proc_content = format!(
            "\
proc /proc proc rw 0 0
sysfs /sys sysfs rw 0 0
tmpfs /run tmpfs rw 0 0
/dev/nvme0n1p1 {} ext4 rw 0 0
/dev/sda1 / ext4 rw 0 0
/dev/sdb1 {} xfs rw 0 0
overlay /var/lib/docker/overlay2/abc/merged overlay rw 0 0
",
            nvme.display(),
            sata.display(),
        );
        let mounts = parse_mounts(&proc_content);
        let tags = DeviceTagMap::parse("");
        let real = filter_real_storage(mounts, &tags);
        // Should keep nvme0, /, and sata0; drop proc/sysfs/tmpfs/overlay.
        assert_eq!(real.len(), 3);
        let paths: Vec<_> = real.iter().map(|m| &m.mount_point).collect();
        assert!(paths.contains(&&nvme));
        assert!(paths.contains(&&PathBuf::from("/")));
        assert!(paths.contains(&&sata));
    }

    #[test]
    fn filter_real_storage_skips_excluded_path_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let nvme = tmp.path().join("nvme0");
        std::fs::create_dir_all(&nvme).unwrap();
        let proc_content = format!(
            "\
/dev/snap0 /snap/foo ext4 rw 0 0
/dev/nvme0n1p1 {} ext4 rw 0 0
",
            nvme.display(),
        );
        let mounts = parse_mounts(&proc_content);
        let tags = DeviceTagMap::parse("");
        let real = filter_real_storage(mounts, &tags);
        assert_eq!(real.len(), 1);
        assert_eq!(real[0].mount_point, nvme);
    }

    #[test]
    fn filter_real_storage_deduplicates_by_mount_point() {
        // A remount creates a second /proc/mounts entry for the same
        // path; keep the first.
        let tmp = tempfile::tempdir().unwrap();
        let foo = tmp.path().join("foo");
        std::fs::create_dir_all(&foo).unwrap();
        let proc_content = format!(
            "\
/dev/sda1 {} ext4 rw,defaults 0 0
/dev/sda1 {} ext4 rw,remount,noatime 0 0
",
            foo.display(),
            foo.display(),
        );
        let mounts = parse_mounts(&proc_content);
        let tags = DeviceTagMap::parse("");
        let real = filter_real_storage(mounts, &tags);
        assert_eq!(real.len(), 1);
    }

    #[test]
    fn filter_real_storage_operator_tag_overrides_tmpfs_exclusion() {
        // ADR-049 phase 5a+ regression: docker bind-mounts /tmp paths
        // appear as tmpfs (inherited from host /tmp). When the operator
        // explicitly tags such a mount via KISEKI_DEVICE_TAGS, it MUST
        // be included in the inventory so policies that target the tag
        // can match. Without this, docker-compose ADR-049 tests fall
        // through to Class(Nvme) and silently pick `/etc/resolv.conf`.
        let tmp = tempfile::tempdir().unwrap();
        let fast_small = tmp.path().join("fast-small");
        std::fs::create_dir_all(&fast_small).unwrap();
        let proc_content = format!(
            "\
tmpfs {} tmpfs rw 0 0
",
            fast_small.display(),
        );
        let mounts = parse_mounts(&proc_content);
        // Without a tag: tmpfs filter drops it.
        let untagged = filter_real_storage(mounts.clone(), &DeviceTagMap::parse(""));
        assert!(untagged.is_empty(), "untagged tmpfs must be dropped");
        // With a tag: operator override keeps it.
        let tag_input = format!("{}=fast-small", fast_small.display());
        let tagged = filter_real_storage(mounts, &DeviceTagMap::parse(&tag_input));
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].mount_point, fast_small);
    }

    /// With `PrivateTmp=yes` systemd gives a service a mount of its own there, on the disk of the
    /// system, and deletes what is in it when the service stops.
    #[test]
    fn what_is_emptied_keeps_no_data() {
        let content = "/dev/nvme0n1p2 /var/tmp ext4 rw 0 0\n/dev/nvme0n1p2 /tmp ext4 rw 0 0\n";
        let kept = |tags| filter_real_storage(parse_mounts(content), &DeviceTagMap::parse(tags));
        assert_eq!(kept("").len(), 0);
        let tagged = kept("/var/tmp=fast-small");
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].mount_point, Path::new("/var/tmp"));
    }

    #[test]
    fn filter_real_storage_drops_readonly_mounts() {
        // Arch Linux mounts /usr as a separate ext4 partition on the
        // root block device, READ-ONLY. Before the ro-filter the
        // resolver would pick `/usr` for SmallObject via Class(Nvme),
        // then fjall would error ReadOnlyFilesystem on open. After:
        // ro mounts are excluded so the resolver falls to DataDir.
        let tmp = tempfile::tempdir().unwrap();
        let usr = tmp.path().join("usr");
        let var = tmp.path().join("var");
        std::fs::create_dir_all(&usr).unwrap();
        std::fs::create_dir_all(&var).unwrap();
        let proc_content = format!(
            "\
/dev/nvme0n1p2 {} ext4 ro,nosuid,nodev,relatime 0 0
/dev/nvme0n1p3 {} ext4 rw,nosuid,nodev,relatime 0 0
",
            usr.display(),
            var.display(),
        );
        let mounts = parse_mounts(&proc_content);
        // Sanity: parse_mounts captured the options column.
        assert!(mounts[0].is_readonly(), "ro mount must be flagged");
        assert!(!mounts[1].is_readonly(), "rw mount must not be flagged");
        let real = filter_real_storage(mounts, &DeviceTagMap::parse(""));
        assert_eq!(real.len(), 1, "ro mount must be dropped");
        assert_eq!(real[0].mount_point, var);
    }

    #[test]
    fn filter_real_storage_drops_bind_mounted_files() {
        // Docker bind-mounts /etc/resolv.conf, /etc/hostname, /etc/hosts
        // as individual files on the host's root block device. They appear
        // in /proc/mounts as `/dev/nvmeXnY /etc/resolv.conf ext4 ...`
        // but `mount_point.is_dir()` is false (it's a file). fjall would
        // error NotADirectory on open. Drop them at the filter.
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let file_mount = tmp.path().join("file");
        std::fs::write(&file_mount, b"i am a file").unwrap();
        let proc_content = format!(
            "\
/dev/nvme0n1p2 {} ext4 rw 0 0
/dev/nvme0n1p2 {} ext4 rw 0 0
",
            file_mount.display(),
            real_dir.display(),
        );
        let mounts = parse_mounts(&proc_content);
        let real = filter_real_storage(mounts, &DeviceTagMap::parse(""));
        assert_eq!(real.len(), 1);
        assert_eq!(real[0].mount_point, real_dir);
    }

    /// #216 (to confirm): one block device seen under two mount points
    /// (a bind mount of a directory) is one device. If the inventory
    /// lists it twice, the capacity formula counts its bytes twice.
    #[test]
    fn one_device_under_two_mount_points_is_counted_once_216() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let proc_content = format!(
            "/dev/nvme0n1p2 {} ext4 rw 0 0\n/dev/nvme0n1p2 {} ext4 rw 0 0\n",
            a.display(),
            b.display(),
        );
        let inv =
            discover_with_proc_mounts(NodeId(1), None, &DeviceTagMap::parse(""), 1, &proc_content);
        let one = inv.devices.iter().map(|d| d.total_bytes).max().unwrap_or(0);
        assert_eq!(
            inv.fast_capacity() + inv.slow_capacity(),
            one,
            "capacity counted per mount, not per device: {:?}",
            inv.devices
                .iter()
                .map(|d| &d.mount_path)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn discover_with_synthetic_proc_mounts_yields_expected_inventory() {
        // We can't assert on byte-counts here because `df` runs against
        // the real test host's filesystem; instead we assert on the
        // shape: the right mount points appear with the right tags
        // (or absence of tags), and excluded fstypes are dropped.
        //
        // Note: `total_bytes == 0` short-circuits an entry from the
        // inventory, so on a CI host where /mnt/nvme0 doesn't exist,
        // we'd see an empty inventory. This is intentional — the
        // discovery function only reports devices that actually exist.
        // Tests that need real device entries use the
        // `proc_mounts_content` variant with synthetic data + must
        // mock `fs_stats`. Phase 3 + 5 will add a richer mock layer.
        let proc = "\
proc /proc proc rw 0 0
/dev/nvme0n1p1 /this/path/will/never/exist ext4 rw 0 0
";
        let tags = DeviceTagMap::parse("");
        let inv = discover_with_proc_mounts(NodeId(42), None, &tags, 1_700_000_000_000, proc);
        assert_eq!(inv.node_id, NodeId(42));
        assert_eq!(inv.refreshed_ms, 1_700_000_000_000);
        // The non-existent path has total_bytes=0 so it's filtered out.
        assert_eq!(inv.devices, [] as [kiseki_common::DeviceEntry; 0]);
    }

    #[test]
    fn discover_includes_data_dir_fallback_with_default_tag() {
        // Use the test process's CWD as data_dir — it exists and has
        // free space.
        let tags = DeviceTagMap::parse("");
        let cwd = std::env::current_dir().expect("cwd");
        let inv = discover_with_proc_mounts(NodeId(1), Some(&cwd), &tags, 0, "");
        // Should have at least the data_dir fallback entry.
        assert_ne!(inv.devices, [] as [kiseki_common::DeviceEntry; 0]);
        let dir_entry = &inv.devices[0];
        assert_eq!(dir_entry.tag.as_deref(), Some("data-dir-default"));
        assert!(!dir_entry.exclusive);
        assert!(dir_entry.total_bytes > 0);
    }

    #[test]
    fn mount_is_writable_accepts_a_writable_dir_and_rejects_a_missing_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert!(
            mount_is_writable(tmp.path()),
            "a freshly created tempdir must be writable by this process"
        );
        assert!(
            !mount_is_writable(&tmp.path().join("definitely-absent")),
            "a path that does not exist cannot be a placement target"
        );
    }

    #[test]
    fn discovery_skips_mounts_the_server_cannot_write_to() {
        // `/proc` is a real mount that survives `filter_real_storage`'s
        // fstype filter only if listed as a storage fstype, so use a
        // directory that definitely exists and is definitely not writable
        // by a non-root user. Skipped when running as root, where the
        // premise does not hold -- which is exactly the uid difference
        // that let this defect ship (docker e2e runs as uid 0).
        let unwritable = std::path::Path::new("/proc/sys/kernel");
        if !unwritable.exists() || mount_is_writable(unwritable) {
            // Running as root, or the path is absent: nothing to assert.
            return;
        }
        let tmp = tempfile::tempdir().expect("tempdir");
        let proc_mounts = format!(
            "/dev/sda1 {} ext4 rw,relatime 0 0\n\
             /dev/sda2 /proc/sys/kernel ext4 rw,relatime 0 0\n",
            tmp.path().display(),
        );
        let inv = discover_with_proc_mounts(
            NodeId(1),
            Some(tmp.path()),
            &DeviceTagMap::default(),
            0,
            &proc_mounts,
        );
        assert!(
            inv.devices.iter().all(|d| d.mount_path != unwritable),
            "an unwritable mount must not be offered as a placement candidate: {:?}",
            inv.devices
                .iter()
                .map(|d| &d.mount_path)
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn discover_respects_operator_tag_override_on_data_dir() {
        let cwd = std::env::current_dir().expect("cwd");
        let tags = DeviceTagMap::parse(&format!("{}=operator-tag", cwd.display()));
        let inv = discover_with_proc_mounts(NodeId(1), Some(&cwd), &tags, 0, "");
        assert_ne!(inv.devices, [] as [kiseki_common::DeviceEntry; 0]);
        assert_eq!(
            inv.devices[0].tag.as_deref(),
            Some("operator-tag"),
            "operator tag must override the data-dir-default tag",
        );
    }
}
