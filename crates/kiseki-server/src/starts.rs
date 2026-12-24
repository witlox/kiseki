//! How often this node has started (ADR-047 R3-0).
//!
//! The gateway's perspective sequences carry it, so that a node which starts
//! again, with its clock set back, mints none a second time.

use std::io::{self, Write};
use std::path::Path;

/// Count this start durably under `dir`; the count includes it.
///
/// A node without a count begins at a random one: its disk may have been
/// replaced, while the other nodes still hold sequences from before.
///
/// # Errors
/// The count cannot be read, is not a number, or cannot be stored. The node
/// must not serve then: it could mint a sequence again.
pub fn count_start(dir: &Path) -> io::Result<u32> {
    let path = dir.join("starts");
    let starts = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let before: u32 = text.trim().parse().map_err(|e| {
                let why = format!(
                    "{} is not a count ({e}); remove it, and the node draws a new one",
                    path.display()
                );
                io::Error::new(io::ErrorKind::InvalidData, why)
            })?;
            before.wrapping_add(1)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => random_start(),
        Err(e) => return Err(e),
    };
    std::fs::create_dir_all(dir)?;
    let new = dir.join("starts.new");
    let mut file = std::fs::File::create(&new)?;
    writeln!(file, "{starts}")?;
    file.sync_all()?;
    std::fs::rename(&new, &path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(starts)
}

/// The count of a node that keeps none.
pub fn random_start() -> u32 {
    let [a, b, c, d, ..] = *uuid::Uuid::new_v4().as_bytes();
    u32::from_be_bytes([a, b, c, d])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_start_has_a_count_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let first = count_start(&data).unwrap();
        for n in 1..4 {
            assert_eq!(count_start(&data).unwrap(), first.wrapping_add(n));
        }
        let max = u32::MAX.to_string();
        std::fs::write(data.join("starts"), max).unwrap();
        assert_eq!(count_start(&data).unwrap(), 0);
    }

    /// A count that cannot be read is not taken for a node without one.
    #[test]
    fn a_damaged_count_stops_the_start() {
        let dir = tempfile::tempdir().unwrap();
        for text in ["", "many"] {
            std::fs::write(dir.path().join("starts"), text).unwrap();
            assert!(count_start(dir.path()).is_err(), "{text:?}");
        }
    }
}
