//! Replace a small file so that it survives a power loss.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Replace the file at `path` with `bytes`, durably. After a crash it holds
/// the old bytes or the new ones. The new ones are written to `<path>.new`
/// first.
///
/// # Errors
/// The new file cannot be written, synced or put in place.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    let mut file = std::fs::File::create(&new)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&new, path)?;
    match path.parent() {
        Some(dir) => std::fs::File::open(dir)?.sync_all(),
        None => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// `a.x` and `a.y` can be replaced at the same time.
    #[test]
    fn files_of_one_stem_do_not_share_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("a.new");
        std::fs::write(&other, b"other").unwrap();
        let path = dir.path().join("a.x");
        replace(&path, b"1").unwrap();
        replace(&path, b"2").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"2");
        assert_eq!(std::fs::read(&other).unwrap(), b"other");
    }
}
