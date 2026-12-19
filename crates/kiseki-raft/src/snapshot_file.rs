//! Durable snapshot files for openraft state machines (#372).
//!
//! openraft purges the log behind a snapshot once the builder returns it,
//! so the snapshot image must be on disk first. Otherwise a restart after a
//! purge loses the purged prefix. One implementation serves every group
//! that persists snapshots (the log shards since #372, the audit group
//! since D29a-i). A private copy per crate is how the audit decoder drifted.
//!
//! Layout: magic, meta length (u32 LE), meta as JSON, image.

use std::io;
use std::path::Path;

use openraft::alias::SnapshotMetaOf;
use openraft::RaftTypeConfig;

/// Magic at the head of a persisted snapshot file.
const SNAPSHOT_FILE_MAGIC: &[u8; 8] = b"KSKSNAP1";

/// Write `(meta, data)` to `path` durably: a temporary file, `fsync`, rename
/// over `path`, `fsync` of the directory.
///
/// # Errors
/// Any I/O or meta-encoding failure. Callers must fail the snapshot build or
/// install on error, so openraft does not purge behind an image that is not
/// on disk.
pub fn persist_snapshot<C>(path: &Path, meta: &SnapshotMetaOf<C>, data: &[u8]) -> io::Result<()>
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
