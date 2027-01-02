//! What a node's chunks are named with stays as it was when it first started.
//!
//! The name of a chunk is a hash of its content, and so is the secret that its key comes from
//! (ADR-044). With another hash the same content gets another name and is stored again, and nothing
//! would tell. The setting can change by a line that gets lost, and by the FIPS build, whose default
//! is another one.

use std::io;
use std::path::Path;

use kiseki_crypto::chunk_id::{chunk_hash_algorithm, ChunkHash};

const RECORD: &str = "chunk-names";

/// Compares what this start would name chunks with to the record under `dir`, and makes the record
/// if there is none.
///
/// # Errors
/// They differ, or the record cannot be read or stored. The node must not start then.
pub fn stay_the_same(dir: &Path) -> Result<(), String> {
    let said = std::env::var("KISEKI_CHUNK_HASH").is_ok_and(|hash| !hash.trim().is_empty());
    let fips = kiseki_crypto::approved::FIPS;
    fit(dir, chunk_hash_algorithm(), said || !fips)
}

/// `known`: without a record, `hash` is what this node has had all along. Every build before the
/// record had one default, and a FIPS build has the other.
fn fit(dir: &Path, hash: ChunkHash, known: bool) -> Result<(), String> {
    let path = dir.join(RECORD);
    let at = path.display();
    let hash = hash.name();
    match std::fs::read_to_string(&path) {
        Ok(recorded) if recorded.trim() == hash => return Ok(()),
        Ok(recorded) => {
            return Err(format!(
                "this node names chunks with {:?} ({at}), and this start would do it with \
                 {hash:?}: what is there already would be stored again. Set KISEKI_CHUNK_HASH to \
                 what it was. A FIPS build takes sha256 only, so a cluster that has data with \
                 blake3 stays with the normal build",
                recorded.trim()
            ))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{at}: {e}")),
    }
    if !known && dir.join("keys").exists() {
        return Err(format!(
            "this is a FIPS build, which names chunks with sha256, and this node has data without \
             a record of what its chunks are named with. The normal build takes blake3 if nothing \
             is set, and then this cluster stays with that build. If KISEKI_CHUNK_HASH was sha256 \
             from the start, set it here too ({at})"
        ));
    }
    let store = || {
        std::fs::create_dir_all(dir)?;
        kiseki_common::durable_file::replace(&path, format!("{hash}\n").as_bytes())
    };
    store().map_err(|e| format!("{at}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChunkHash::{Blake3, Sha256};

    #[test]
    fn a_node_keeps_to_what_it_began_with() {
        let dir = tempfile::tempdir().unwrap();
        for (first, other) in [(Blake3, Sha256), (Sha256, Blake3)] {
            let data = dir.path().join(first.name());
            for _ in 0..2 {
                fit(&data, first, true).unwrap();
            }
            let why = fit(&data, other, true).unwrap_err();
            assert!(why.contains("would be stored again"), "{why}");
            fit(&data, first, true).unwrap();
        }
    }

    /// The disks of a normal build, from before there was a record, under a FIPS build.
    #[test]
    fn data_without_a_record_is_not_taken_for_sha256() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("keys")).unwrap();
        let why = fit(dir.path(), Sha256, false).unwrap_err();
        assert!(why.contains("has data without a record"), "{why}");
        // The operator says so, and it is on record from then on.
        fit(dir.path(), Sha256, true).unwrap();
        fit(dir.path(), Sha256, false).unwrap();
    }

    #[test]
    fn a_new_node_needs_nobody_to_say_it() {
        let dir = tempfile::tempdir().unwrap();
        fit(&dir.path().join("new"), Sha256, false).unwrap();
    }

    #[test]
    fn a_record_that_cannot_be_read_stops_the_start() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(RECORD)).unwrap();
        assert!(fit(dir.path(), Blake3, true).is_err());
    }
}
