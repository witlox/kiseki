//! Which disk a member of a Raft group keeps its log and vote on.
//!
//! A voter that comes back with an empty disk has forgotten what it
//! acknowledged and whom it voted for. It must not act for the member that it
//! was (I-L2;
//! `specs/escalations/2026-12-24-a-voter-that-lost-its-disk-still-votes.md`).
//! The group's membership names the disk of each member, and so does every
//! request that the members send each other.

use std::io::{self, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Made once for a data directory, and never for another one.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct DiskId(uuid::Uuid);

const FILE: &str = "disk-id";

impl DiskId {
    /// The id of the data directory `dir`, which gets one if it has none. It is
    /// on the disk when this returns.
    ///
    /// # Errors
    /// It cannot be read or written, or is none. That is no reason to make a
    /// new one: this disk would then count as lost.
    pub fn of(dir: &Path) -> io::Result<Self> {
        let path = dir.join(FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let id = uuid::Uuid::parse_str(text.trim());
                return id.map(Self).map_err(|e| {
                    let what = format!("{}: {e}", path.display());
                    io::Error::new(io::ErrorKind::InvalidData, what)
                });
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        std::fs::create_dir_all(dir)?;
        let id = Self(uuid::Uuid::new_v4());
        let new = dir.join(format!("{FILE}.new"));
        let mut file = std::fs::File::create(&new)?;
        writeln!(file, "{}", id.0)?;
        file.sync_all()?;
        std::fs::rename(&new, &path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(id)
    }
}

impl std::fmt::Display for DiskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_keeps_its_id() {
        let [a, b] = [(); 2].map(|()| tempfile::tempdir().unwrap());
        let id = DiskId::of(a.path()).unwrap();
        assert_eq!(DiskId::of(a.path()).unwrap(), id);
        assert_ne!(DiskId::of(b.path()).unwrap(), id);
    }

    /// Half an id is a fault to look at, not an empty disk.
    #[test]
    fn a_damaged_id_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        DiskId::of(dir.path()).unwrap();
        std::fs::write(dir.path().join(FILE), "3f2a").unwrap();
        for _ in 0..2 {
            let refused = DiskId::of(dir.path()).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        }
    }
}
