//! Durable snapshot files for openraft state machines (#372).
//!
//! openraft purges the log behind a snapshot once the builder returns it,
//! so the snapshot image must be on disk first. Otherwise a restart after a
//! purge loses the purged prefix. One implementation serves every group
//! that persists snapshots (the log shards since #372, the audit group
//! since D29a-i). A private copy per crate is how the audit decoder drifted.
//!
//! Layout: magic, meta length (u32 LE), meta as JSON, image.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use kiseki_common::locks::LockOrWarn as _;
use openraft::alias::SnapshotMetaOf;
use openraft::{LogIdOptionExt as _, RaftTypeConfig};

/// Magic at the head of a persisted snapshot file.
const SNAPSHOT_FILE_MAGIC: &[u8; 8] = b"KSKSNAP1";

/// One writer at a time per snapshot path, across every state machine in
/// the process.
fn path_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    // The map and each path lock guard no data (`()`, and a map of
    // handles), so recovering from poison loses nothing; it is logged.
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .lock_or_warn("snapshot_file.locks");
    Arc::clone(locks.entry(path.to_path_buf()).or_default())
}

/// Write `(meta, data)` to `path` durably: a temporary file, `fsync`, rename
/// over `path`, `fsync` of the directory.
///
/// **Never older** (2026-12-21 escalation): openraft may install a newer
/// snapshot while a build of an older one runs, and purges its log up to
/// the newer. Writes to one path are therefore serialized, and a write
/// whose `last_log_id` index is below the file's is skipped: the file
/// already covers it, and replacing it would lose the entries between.
/// The check and the write happen under one lock acquisition.
///
/// An existing file that is not a snapshot (`InvalidData`) is replaced.
/// Any other error reading it fails the write: a transient error on a newer
/// file must not let an older image replace it.
///
/// # Errors
/// Any I/O or meta-encoding failure. Callers must fail the snapshot build or
/// install on error, so openraft does not purge behind an image that is not
/// on disk.
pub fn persist_snapshot<C>(path: &Path, meta: &SnapshotMetaOf<C>, data: &[u8]) -> io::Result<()>
where
    C: RaftTypeConfig,
    SnapshotMetaOf<C>: serde::Serialize + serde::de::DeserializeOwned,
{
    let lock = path_lock(path);
    let _guard = lock.lock().lock_or_warn("snapshot_file.path");
    match load_meta::<C>(path) {
        Ok(Some(on_disk)) if on_disk.last_log_id.index() > meta.last_log_id.index() => {
            tracing::info!(
                path = %path.display(),
                on_disk = ?on_disk.last_log_id,
                incoming = ?meta.last_log_id,
                "snapshot: a newer image is already on disk; the older write is skipped",
            );
            return Ok(());
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            tracing::warn!(path = %path.display(), error = %e, "snapshot: replacing an unreadable file");
        }
        Err(e) => return Err(e),
    }
    write_image::<C>(path, meta, data)
}

/// The write itself, with no check: a temporary file, `fsync`, rename,
/// directory `fsync`. Callers hold the path lock.
fn write_image<C>(path: &Path, meta: &SnapshotMetaOf<C>, data: &[u8]) -> io::Result<()>
where
    C: RaftTypeConfig,
    SnapshotMetaOf<C>: serde::Serialize,
{
    use std::io::Write as _;
    let meta_json = serde_json::to_vec(meta).map_err(io::Error::other)?;
    let meta_len = u32::try_from(meta_json.len()).map_err(io::Error::other)?;
    let tmp = path.with_extension("snapshot.tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(SNAPSHOT_FILE_MAGIC)?;
        f.write_all(&meta_len.to_le_bytes())?;
        f.write_all(&meta_json)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Whether the snapshot at `path` covers `meta`: then installing `meta` is a
/// restart that restores this node's own state, and not one that catches up.
pub fn on_disk_covers<C>(path: &Path, meta: &SnapshotMetaOf<C>) -> bool
where
    C: RaftTypeConfig,
    SnapshotMetaOf<C>: serde::Serialize + serde::de::DeserializeOwned,
{
    matches!(load_meta::<C>(path), Ok(Some(m)) if m.last_log_id.index() >= meta.last_log_id.index())
}

/// Read only the meta of a snapshot file: the header and meta, never the
/// image, which can be large. `Ok(None)` when there is no file.
///
/// # Errors
/// The file cannot be read, or is no snapshot.
pub fn load_meta<C>(path: &Path) -> io::Result<Option<SnapshotMetaOf<C>>>
where
    C: RaftTypeConfig,
    SnapshotMetaOf<C>: serde::de::DeserializeOwned,
{
    use std::io::Read as _;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let bad = |m: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {m}", path.display()),
        )
    };
    let mut header = [0u8; 12];
    match f.read_exact(&mut header) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(bad("short header")),
        Err(e) => return Err(e),
    }
    if &header[..8] != SNAPSHOT_FILE_MAGIC {
        return Err(bad("not a snapshot file"));
    }
    let meta_len = usize::try_from(u32::from_le_bytes(
        header[8..12].try_into().map_err(|_| bad("short header"))?,
    ))
    .map_err(|_| bad("meta length"))?;
    let mut meta = vec![0u8; meta_len];
    match f.read_exact(&mut meta) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Err(bad("truncated meta")),
        Err(e) => return Err(e),
    }
    serde_json::from_slice(&meta)
        .map(Some)
        .map_err(|e| bad(&e.to_string()))
}

/// Read a snapshot written by [`persist_snapshot`]. `Ok(None)` when none.
///
/// # Errors
/// I/O failure other than not-found, or a file that is not a snapshot.
pub fn load_snapshot<C>(path: &Path) -> io::Result<Option<(SnapshotMetaOf<C>, Vec<u8>)>>
where
    C: RaftTypeConfig,
    SnapshotMetaOf<C>: serde::de::DeserializeOwned,
{
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let bad = |m: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {m}", path.display()),
        )
    };
    if bytes.len() < 12 || &bytes[..8] != SNAPSHOT_FILE_MAGIC {
        return Err(bad("not a snapshot file"));
    }
    let meta_len = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| bad("short header"))?);
    let meta_end = 12usize
        .checked_add(usize::try_from(meta_len).map_err(|_| bad("meta length"))?)
        .filter(|e| *e <= bytes.len())
        .ok_or_else(|| bad("truncated meta"))?;
    let meta = serde_json::from_slice(&bytes[12..meta_end]).map_err(|e| bad(&e.to_string()))?;
    Ok(Some((meta, bytes[meta_end..].to_vec())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openraft::alias::CommittedLeaderIdOf;
    use openraft::vote::RaftLeaderId;
    use openraft::{LogId, StoredMembership};

    openraft::declare_raft_types!(
        TestConfig:
            D = String,
            R = String,
            NodeId = u64,
            Node = crate::node::KisekiNode,
            SnapshotData = std::io::Cursor<Vec<u8>>,
    );

    fn meta(index: u64) -> SnapshotMetaOf<TestConfig> {
        SnapshotMetaOf::<TestConfig> {
            last_log_id: Some(LogId::new(
                CommittedLeaderIdOf::<TestConfig>::new(1, 1),
                index,
            )),
            last_membership: StoredMembership::default(),
            snapshot_id: format!("snap-{index}"),
        }
    }

    fn dir() -> tempfile::TempDir {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        tempfile::tempdir_in(base).unwrap()
    }

    fn on_disk(path: &Path) -> (u64, Vec<u8>) {
        let (m, data) = load_snapshot::<TestConfig>(path).unwrap().unwrap();
        let m: SnapshotMetaOf<TestConfig> = m;
        (m.last_log_id.index().unwrap(), data)
    }

    /// A build of N that finishes after an install of M > N leaves M on
    /// disk: the log is purged up to M, so N would lose N+1..M.
    #[test]
    fn an_older_snapshot_never_replaces_a_newer_one() {
        let d = dir();
        let path = d.path().join("g.snapshot");
        persist_snapshot::<TestConfig>(&path, &meta(20), b"twenty").unwrap();
        persist_snapshot::<TestConfig>(&path, &meta(10), b"ten").unwrap();
        assert_eq!(on_disk(&path), (20, b"twenty".to_vec()));
        persist_snapshot::<TestConfig>(&path, &meta(30), b"thirty").unwrap();
        assert_eq!(on_disk(&path), (30, b"thirty".to_vec()));
    }

    /// The age check and the write are one critical section. A writer of
    /// 50 that waits on the lock while 200 lands must then see 200 and skip;
    /// a check taken before the lock would have seen nothing and written
    /// over it (snapshot review item 6).
    #[test]
    fn the_age_check_and_the_write_are_atomic() {
        let d = dir();
        let path = d.path().join("g.snapshot");
        let lock = path_lock(&path);
        let held = lock.lock().unwrap();
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || {
                persist_snapshot::<TestConfig>(&path, &meta(50), b"fifty").unwrap();
            })
        };
        // Let the writer reach the lock, then land a newer image directly.
        std::thread::sleep(std::time::Duration::from_millis(100));
        write_image::<TestConfig>(&path, &meta(200), b"two hundred").unwrap();
        drop(held);
        writer.join().unwrap();
        assert_eq!(on_disk(&path), (200, b"two hundred".to_vec()));
    }

    /// Only the meta is read for the check: a short or foreign file is
    /// `InvalidData`, and an I/O error other than that fails the write
    /// rather than replacing a possibly newer file.
    #[test]
    fn only_a_corrupt_file_is_replaced() {
        let d = dir();
        let path = d.path().join("g.snapshot");
        std::fs::write(&path, b"KSKSNAP1\xff\xff").unwrap();
        persist_snapshot::<TestConfig>(&path, &meta(5), b"five").unwrap();
        assert_eq!(on_disk(&path), (5, b"five".to_vec()));
        // A newer file this process cannot read (permission denied, which is
        // not InvalidData): the older write is refused and the file kept,
        // though a rename over it would succeed.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let locked = d.path().join("locked.snapshot");
            write_image::<TestConfig>(&locked, &meta(90), b"ninety").unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // Root reads it regardless; the case cannot arise there.
            if std::fs::File::open(&locked).is_err() {
                assert!(persist_snapshot::<TestConfig>(&locked, &meta(9), b"nine").is_err());
                std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(on_disk(&locked), (90, b"ninety".to_vec()));
            }
        }
    }

    /// A corrupt file is replaced rather than blocking every later write.
    #[test]
    fn an_unreadable_file_is_replaced() {
        let d = dir();
        let path = d.path().join("g.snapshot");
        std::fs::write(&path, b"garbage").unwrap();
        persist_snapshot::<TestConfig>(&path, &meta(5), b"five").unwrap();
        assert_eq!(on_disk(&path), (5, b"five".to_vec()));
    }

    /// Concurrent writers to one path never tear the file through the shared
    /// temporary, and the newest image wins whatever the order.
    #[test]
    fn concurrent_writers_leave_the_newest_whole_image() {
        let d = dir();
        let path = Arc::new(d.path().join("g.snapshot"));
        let threads: Vec<_> = (0..8u64)
            .map(|t| {
                let path = Arc::clone(&path);
                std::thread::spawn(move || {
                    for i in 0..25u64 {
                        let index = i * 8 + t + 1;
                        let image = vec![u8::try_from(index % 251).unwrap(); 64 * 1024];
                        persist_snapshot::<TestConfig>(&path, &meta(index), &image).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let (index, data) = on_disk(&path);
        assert_eq!(index, 200, "the newest image is on disk");
        assert_eq!(data, vec![200u8; 64 * 1024], "whole");
    }
}
