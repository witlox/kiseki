//! Restart-safe `origin_seq` for forwarded audit records (D29a step 2c).
//!
//! The audit state machine applies one `(origin_node, origin_seq)` once
//! (`AuditCommand::AppendEventFrom`). A counter that restarted at zero
//! would therefore collide with records the node wrote before it
//! restarted, and its new records would be dropped as duplicates. Each
//! open of an [`OriginSequence`] takes a fresh **boot epoch**, persisted
//! before any number is handed out, in the high 24 bits; a counter fills
//! the low 40. Every value from a later boot is greater than every value
//! from an earlier one, so the state machine's window, which evicts its
//! smallest entries first, also forgets earlier boots first.
//!
//! Epochs order the boots of **one** data directory only. A node re-imaged
//! under the same FQDN starts a new directory at epoch 1 and would reissue
//! its old install's numbers, which the leader would answer `Duplicate`
//! and the forwarder take as committed (S3c review F3). So each directory
//! also has a random, non-zero **incarnation**, created once and kept. The
//! leader keeps one window per `(origin FQDN, incarnation)`, and never
//! compares one install's numbers with another's. No clock is involved: a
//! clock-floored epoch was tried and rejected, because a far-future, a
//! pre-2026 or a crash-looping boot reintroduced the collision.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// File in the node's data directory holding the last boot epoch.
pub const EPOCH_FILE: &str = "audit-origin-epoch";
/// File in the node's data directory holding its incarnation.
pub const INCARNATION_FILE: &str = "audit-origin-incarnation";

const COUNTER_BITS: u32 = 40;
const MAX_EPOCH: u64 = (1 << 24) - 1;
const MAX_COUNTER: u64 = (1 << COUNTER_BITS) - 1;

/// Hands out `origin_seq` values unique across this node's restarts.
pub struct OriginSequence {
    incarnation: u64,
    epoch: u64,
    counter: AtomicU64,
}

impl OriginSequence {
    /// Take the next boot epoch from `data_dir`, persisting it (written,
    /// synced, renamed into place, directory synced) before returning.
    ///
    /// A missing file is a fresh node and starts at epoch 1. A file that
    /// cannot be read or parsed is an error, never a reset: restarting
    /// from epoch 0 would reissue numbers already applied.
    ///
    /// # Errors
    /// An unreadable or corrupt epoch file, an exhausted epoch space, or
    /// a failure to persist the new epoch.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let path = data_dir.join(EPOCH_FILE);
        let previous = match std::fs::read_to_string(&path) {
            Ok(text) => text.trim().parse::<u64>().map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("{}: not an epoch: {e}", path.display()),
                )
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e),
        };
        let epoch = previous + 1;
        if epoch > MAX_EPOCH {
            return Err(io::Error::other(format!(
                "{}: audit origin epochs exhausted",
                path.display()
            )));
        }
        // The incarnation first: a directory must never hand out a number
        // under an identity it could lose.
        let incarnation = load_or_create_incarnation(data_dir)?;
        persist(data_dir, &path, EPOCH_FILE, epoch)?;
        Ok(Self {
            incarnation,
            epoch,
            counter: AtomicU64::new(0),
        })
    }

    /// The boot epoch an `origin_seq` value was issued in.
    #[must_use]
    pub const fn epoch_of(origin_seq: u64) -> u64 {
        origin_seq >> COUNTER_BITS
    }

    /// This data directory's incarnation: random, non-zero, and kept
    /// across restarts. Part of the leader's idempotency key.
    #[must_use]
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    /// The boot epoch this sequence was opened with.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The next `origin_seq`, or `None` once this boot's 2^40 numbers are
    /// spent (the node must reopen to take a new epoch).
    pub fn next(&self) -> Option<u64> {
        let n = self.counter.fetch_add(1, Ordering::Relaxed);
        (n <= MAX_COUNTER).then_some((self.epoch << COUNTER_BITS) | n)
    }
}

/// Read this directory's incarnation, or create and persist a new one.
/// A file that is unreadable, unparseable or 0 is an error, never replaced:
/// a silent new identity would hide the fault.
fn load_or_create_incarnation(dir: &Path) -> io::Result<u64> {
    let path = dir.join(INCARNATION_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(n) if n != 0 => Ok(n),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not an incarnation", path.display()),
            )),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let n = loop {
                let (hi, _) = uuid::Uuid::new_v4().as_u64_pair();
                if hi != 0 {
                    break hi;
                }
            };
            persist(dir, &path, INCARNATION_FILE, n)?;
            Ok(n)
        }
        Err(e) => Err(e),
    }
}

fn persist(dir: &Path, path: &Path, name: &str, value: u64) -> io::Result<()> {
    use std::io::Write;
    let tmp: PathBuf = dir.join(format!("{name}.tmp"));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(value.to_string().as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> tempfile::TempDir {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        tempfile::tempdir_in(base).unwrap()
    }

    /// Every number from a later boot exceeds every number from an earlier
    /// one, so a restarted node's records are never taken as duplicates.
    #[test]
    fn a_restarted_node_never_reissues_an_origin_seq() {
        let d = dir();
        let before: Vec<u64> = {
            let first = OriginSequence::open(d.path()).unwrap();
            (0..100).map(|_| first.next().unwrap()).collect()
        };
        let second = OriginSequence::open(d.path()).unwrap();
        assert_eq!(second.epoch(), 2);
        let after = second.next().unwrap();
        assert!(
            before.iter().all(|&b| b < after),
            "a restart reissued a number"
        );
    }

    /// S3c review F3: each data directory has its own random, non-zero
    /// incarnation, kept across restarts. A node re-imaged under the same
    /// FQDN gets a new one, so the leader keeps a separate window for it
    /// and never compares its numbers with the old install's.
    #[test]
    fn each_data_directory_has_its_own_lasting_incarnation() {
        let a = dir();
        let first = OriginSequence::open(a.path()).unwrap();
        assert_ne!(first.incarnation(), 0);
        let again = OriginSequence::open(a.path()).unwrap();
        assert_eq!(
            again.incarnation(),
            first.incarnation(),
            "kept across a restart"
        );
        assert_eq!(again.epoch(), first.epoch() + 1);
        let reimaged = dir();
        let fresh = OriginSequence::open(reimaged.path()).unwrap();
        assert_ne!(
            fresh.incarnation(),
            first.incarnation(),
            "a re-image is a new incarnation"
        );
    }

    /// A data directory that has an epoch but no incarnation (written
    /// before it existed) gets one and keeps its epoch; a corrupt one
    /// refuses to open rather than take a new identity silently.
    #[test]
    fn a_missing_incarnation_is_created_and_a_corrupt_one_refused() {
        let d = dir();
        std::fs::write(d.path().join(EPOCH_FILE), "7").unwrap();
        let s = OriginSequence::open(d.path()).unwrap();
        assert_eq!(s.epoch(), 8);
        assert_ne!(s.incarnation(), 0);
        let c = dir();
        std::fs::write(c.path().join(INCARNATION_FILE), "zz").unwrap();
        assert!(OriginSequence::open(c.path()).is_err());
        let z = dir();
        std::fs::write(z.path().join(INCARNATION_FILE), "0").unwrap();
        assert!(
            OriginSequence::open(z.path()).is_err(),
            "0 is the unset value"
        );
    }

    /// A corrupt epoch file refuses to open; it is not read as a fresh
    /// node, which would restart at epoch 1 and reissue numbers.
    #[test]
    fn a_corrupt_epoch_file_is_refused_not_reset() {
        let d = dir();
        std::fs::write(d.path().join(EPOCH_FILE), "not a number").unwrap();
        assert!(OriginSequence::open(d.path()).is_err());
    }

    /// Exhaustion is reported, never wrapped into the next epoch's range.
    #[test]
    fn an_exhausted_boot_hands_out_nothing() {
        let s = OriginSequence {
            incarnation: 1,
            epoch: 3,
            counter: AtomicU64::new(MAX_COUNTER),
        };
        assert_eq!(s.next(), Some((3 << COUNTER_BITS) | MAX_COUNTER));
        assert_eq!(s.next(), None);
    }
}
