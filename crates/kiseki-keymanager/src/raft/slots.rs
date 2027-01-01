//! What makes the keys in the key groups' logs erasable (ADR-003, "Destroying the key").
//!
//! The logs are kept for ever, in files that are written once. So the secrets in an entry are
//! sealed under 32 random bytes of their owner, which have a file of their own, and that is
//! written over when the owner's keys are destroyed.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aws_lc_rs::{digest, hkdf, hmac};
use kiseki_common::locks::LockOrDie as _;
use zeroize::{Zeroize as _, Zeroizing};

/// Whose secrets go together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Owner {
    /// An epoch of the system key.
    Epoch(u64),
    /// A tenant.
    Tenant(uuid::Uuid),
}

impl Owner {
    /// Different for different owners.
    fn to_bytes(self) -> Vec<u8> {
        match self {
            Self::Epoch(epoch) => [b"epoch/".as_slice(), &epoch.to_be_bytes()].concat(),
            Self::Tenant(tenant) => [b"tenant/".as_slice(), tenant.as_bytes()].concat(),
        }
    }
}

/// What a slot says.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    /// The key that the owner's secrets are sealed under.
    Live(Zeroizing<[u8; 32]>),
    /// The owner's secrets are gone.
    Erased,
    /// It is not there, or not whole.
    Damaged,
}

/// A slot's file is one block of most file systems and disks.
const BLOCK: usize = 4096;
const MAGIC: &[u8; 8] = b"KSKslot1";
const LIVE: u8 = 1;
const ERASED: u8 = 2;
/// Magic, mark, bytes. Behind them is the checksum. A disk writes its first 512 bytes whole.
const SAID: usize = 8 + 1 + 32;
const SUM: usize = 32;

fn block(mark: u8, bytes: &[u8; 32]) -> Zeroizing<Vec<u8>> {
    let mut block = Zeroizing::new(vec![0; BLOCK]);
    block[..8].copy_from_slice(MAGIC);
    block[8] = mark;
    block[9..SAID].copy_from_slice(bytes);
    let sum = digest::digest(&digest::SHA256, &block[..SAID]);
    block[SAID..SAID + SUM].copy_from_slice(sum.as_ref());
    block
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// The slots of one member of a key group.
pub(crate) struct Slots {
    dir: PathBuf,
    /// The member's own at-rest key.
    key: Zeroizing<[u8; 32]>,
    /// Until the log has been read once at the start: the owners whose secrets could not be
    /// read. What comes later in the log can say that they were to go.
    damaged: Mutex<Option<BTreeSet<Owner>>>,
    /// The owners that have had a slot since the start. Locked while one is made or erased.
    seen: Mutex<BTreeSet<Owner>>,
}

impl Slots {
    /// The slots in `dir`, which is made if it is not there.
    ///
    /// # Errors
    /// The directory cannot be made.
    pub(crate) fn open(dir: &Path, key: Zeroizing<[u8; 32]>) -> io::Result<Self> {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            if let Some(above) = dir.parent() {
                std::fs::File::open(above)?.sync_all()?;
            }
        }
        Ok(Self {
            dir: dir.to_owned(),
            key,
            damaged: Mutex::new(Some(BTreeSet::new())),
            seen: Mutex::default(),
        })
    }

    /// A name that does not tell who the owner is.
    fn path(&self, owner: Owner) -> PathBuf {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &*self.key);
        let name = [
            b"kiseki-keyserver/slot-name/v1/".as_slice(),
            &owner.to_bytes(),
        ]
        .concat();
        let name = hmac::sign(&key, &name);
        let (name, _) = name.as_ref().split_at(16);
        self.dir.join(hex(name))
    }

    /// The key under which `bytes` of a slot have the secrets sealed. Needs the node's key as well.
    fn key_of(&self, owner: Owner, bytes: &[u8]) -> io::Result<Zeroizing<[u8; 32]>> {
        let info = [b"kiseki-keyserver/slot/v1/".as_slice(), &owner.to_bytes()].concat();
        let mut key = Zeroizing::new([0; 32]);
        hkdf::Salt::new(hkdf::HKDF_SHA256, &*self.key)
            .extract(bytes)
            .expand(&[&info], hkdf::HKDF_SHA256)
            .and_then(|okm| okm.fill(&mut *key))
            .map_err(|_| io::Error::other("the key of a slot cannot be derived"))?;
        Ok(key)
    }

    /// What the slot of `owner` says.
    ///
    /// # Errors
    /// The disk does not say whether there is one.
    fn read(&self, owner: Owner) -> io::Result<Slot> {
        let read = match std::fs::read(self.path(owner)) {
            Ok(read) => Zeroizing::new(read),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Slot::Damaged),
            Err(e) => return Err(e),
        };
        if read.len() < SAID + SUM || &read[..8] != MAGIC {
            return Ok(Slot::Damaged);
        }
        let sum = digest::digest(&digest::SHA256, &read[..SAID]);
        if sum.as_ref() != &read[SAID..SAID + SUM] {
            return Ok(Slot::Damaged);
        }
        match read[8] {
            LIVE => Ok(Slot::Live(self.key_of(owner, &read[9..SAID])?)),
            ERASED => Ok(Slot::Erased),
            _ => Ok(Slot::Damaged),
        }
    }

    /// Put a new file in place, whole and durable.
    fn make(&self, owner: Owner, block: &[u8]) -> io::Result<()> {
        kiseki_common::durable_file::replace(&self.path(owner), block)
    }

    /// The key to seal new secrets of `owner` with. `None`: they are not to be kept at all.
    ///
    /// # Errors
    /// The slot cannot be read or made, or is not whole.
    pub(crate) fn to_seal(&self, owner: Owner) -> io::Result<Option<Zeroizing<[u8; 32]>>> {
        let mut seen = self.seen.lock().lock_or_die("key slots.seen");
        if !self.path(owner).try_exists()? {
            if seen.contains(&owner) {
                // Its earlier secrets in the log would be lost, and nobody would hear of it.
                return Err(broken(owner));
            }
            let mut bytes = Zeroizing::new([0; 32]);
            aws_lc_rs::rand::fill(&mut *bytes)
                .map_err(|_| io::Error::other("no random bytes for a slot"))?;
            self.make(owner, &block(LIVE, &bytes))?;
        }
        seen.insert(owner);
        match self.read(owner)? {
            Slot::Live(key) => Ok(Some(key)),
            Slot::Erased => Ok(None),
            Slot::Damaged => Err(broken(owner)),
        }
    }

    /// The key that secrets of `owner` in the log are sealed under. `None`: they are gone. Of a
    /// slot that is not whole that is said only until [`Self::has_read`].
    ///
    /// # Errors
    /// The slot cannot be read, or is not whole.
    pub(crate) fn to_open(&self, owner: Owner) -> io::Result<Option<Zeroizing<[u8; 32]>>> {
        self.seen.lock().lock_or_die("key slots.seen").insert(owner);
        match self.read(owner)? {
            Slot::Live(key) => Ok(Some(key)),
            Slot::Erased => Ok(None),
            Slot::Damaged => self.is_damaged(owner).map(|()| None),
        }
    }

    /// The secrets of `owner` cannot be read, although nobody has erased them.
    ///
    /// # Errors
    /// The log has been read once already.
    pub(crate) fn is_damaged(&self, owner: Owner) -> io::Result<()> {
        let mut damaged = self.damaged.lock().lock_or_die("key slots.damaged");
        let damaged = damaged.as_mut().ok_or_else(|| broken(owner))?;
        damaged.insert(owner);
        Ok(())
    }

    /// The log has been read once, and says that the secrets of `destroyed` were to go: a power cut
    /// may have come before they did.
    ///
    /// # Errors
    /// This disk has lost a secret that is still needed, or takes no writes.
    pub(crate) fn has_read(&self, destroyed: &[Owner]) -> io::Result<()> {
        for owner in destroyed {
            self.erase(*owner)?;
        }
        let damaged = self.damaged.lock().lock_or_die("key slots.damaged").take();
        let mut damaged = damaged.into_iter().flatten();
        match damaged.find(|owner| !destroyed.contains(owner)) {
            Some(owner) => Err(broken(owner)),
            None => Ok(()),
        }
    }

    /// Erase what the secrets of `owner` are sealed under, for ever. Again does no harm.
    ///
    /// # Errors
    /// The disk does not take it.
    pub(crate) fn erase(&self, owner: Owner) -> io::Result<()> {
        let _one = self.seen.lock().lock_or_die("key slots.seen");
        if self.read(owner)? == Slot::Erased {
            return Ok(());
        }
        let erased = block(ERASED, &[0; 32]);
        let path = self.path(owner);
        // In place: another file would leave this one's block on the disk.
        match std::fs::OpenOptions::new().write(true).open(&path) {
            Ok(file) => {
                file.write_all_at(&erased, 0)?;
                file.sync_all()?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.make(owner, &erased)?,
            Err(e) => return Err(e),
        }
        // One that was being made when the power went.
        let mut new = path.into_os_string();
        new.push(".new");
        match std::fs::OpenOptions::new().write(true).open(&new) {
            Ok(mut file) => {
                file.write_all(&erased)?;
                file.sync_all()?;
                drop(file);
                std::fs::remove_file(new)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn broken(owner: Owner) -> io::Error {
    let whose = match owner {
        Owner::Epoch(epoch) => format!("epoch {epoch} of the system key"),
        Owner::Tenant(tenant) => format!("tenant {tenant}"),
    };
    let what = format!(
        "this disk has lost what the keys of {whose} are sealed under, and nobody has destroyed them"
    );
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// File systems that do not write in place: what is erased stays on the disk until they use
/// the block again.
const COPIES: [&str; 6] = ["btrfs", "zfs", "overlay", "bcachefs", "f2fs", "nilfs2"];

/// The type of the file system under `dir`, if it is one on which an erased slot stays for a while.
#[must_use]
pub(crate) fn keeps_old_blocks(dir: &Path, mounts: &str) -> Option<String> {
    let dir = dir.canonicalize().ok()?;
    let mounts = mounts.lines().filter_map(|line| {
        let (mount, of) = line.split_once(" - ")?;
        let at = mount.split(' ').nth(4)?.replace("\\040", " ");
        dir.starts_with(&at).then(|| {
            (
                at.len(),
                of.split(' ').next().unwrap_or_default().to_owned(),
            )
        })
    });
    // The last of two at the same place hides the other.
    let (_, kind) = mounts.max_by_key(|(len, _)| *len)?;
    COPIES.contains(&kind.as_str()).then_some(kind)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn slots(dir: &Path) -> Slots {
        Slots::open(&dir.join("slots"), Zeroizing::new([5; 32])).unwrap()
    }

    fn tenant(n: u128) -> Owner {
        Owner::Tenant(uuid::Uuid::from_u128(n))
    }

    #[test]
    fn a_slot_keeps_its_key_until_it_is_erased() {
        let dir = tempfile::tempdir().unwrap();
        let slots = slots(dir.path());
        let first = slots.to_seal(tenant(1)).unwrap().unwrap();
        assert_eq!(slots.to_seal(tenant(1)).unwrap().unwrap(), first);
        assert_eq!(slots.to_open(tenant(1)).unwrap().unwrap(), first);
        let other = slots.to_seal(tenant(2)).unwrap().unwrap();
        assert_ne!(first, other);

        let path = slots.path(tenant(1));
        let id = |path: &Path| std::os::unix::fs::MetadataExt::ino(&path.metadata().unwrap());
        let (before, was) = (std::fs::read(&path).unwrap(), id(&path));
        for _ in 0..2 {
            slots.erase(tenant(1)).unwrap();
            assert_eq!(slots.to_open(tenant(1)).unwrap(), None);
            assert_eq!(slots.to_seal(tenant(1)).unwrap(), None, "it stays so");
        }
        // In place, and nothing of the bytes is left.
        assert_eq!(id(&path), was);
        let now = std::fs::read(&path).unwrap();
        assert_eq!(now.len(), BLOCK);
        assert!(!now.windows(8).any(|w| w == &before[9..17]));
        assert_eq!(slots.to_open(tenant(2)).unwrap().unwrap(), other);
    }

    /// An entry can come after the keys of its owner have gone.
    #[test]
    fn an_owner_without_a_slot_gets_an_erased_one() {
        let dir = tempfile::tempdir().unwrap();
        let slots = slots(dir.path());
        slots.erase(Owner::Epoch(3)).unwrap();
        assert_eq!(slots.to_seal(Owner::Epoch(3)).unwrap(), None);
        assert!(slots.to_seal(Owner::Epoch(4)).unwrap().is_some());
    }

    /// A key needs the slot and the node's own key, and a slot is good for its owner only.
    #[test]
    fn a_slot_is_worth_nothing_to_another() {
        let dir = tempfile::tempdir().unwrap();
        let mine = slots(dir.path());
        let key = mine.key_of(tenant(1), &[1; 32]).unwrap();
        assert_ne!(key, mine.key_of(tenant(2), &[1; 32]).unwrap());
        assert_ne!(key, mine.key_of(tenant(1), &[2; 32]).unwrap());
        let others = Slots::open(dir.path(), Zeroizing::new([6; 32])).unwrap();
        assert_ne!(key, others.key_of(tenant(1), &[1; 32]).unwrap());
        assert_ne!(
            mine.path(tenant(1)).file_name(),
            others.path(tenant(1)).file_name()
        );
        let name = mine.path(tenant(1)).file_name().unwrap().to_owned();
        assert!(!name.to_str().unwrap().contains("0001"), "{name:?}");
    }

    /// One byte that is wrong, a file that was cut off and one that is gone: none is an erased slot.
    #[test]
    fn a_broken_slot_is_no_erased_one() {
        for harm in 0..4 {
            let dir = tempfile::tempdir().unwrap();
            let slots = slots(dir.path());
            slots.to_seal(tenant(1)).unwrap();
            let path = slots.path(tenant(1));
            let mut bytes = std::fs::read(&path).unwrap();
            match harm {
                0 => bytes[20] ^= 1,
                1 => bytes.truncate(40),
                2 => bytes = vec![0; BLOCK],
                _ => std::fs::remove_file(&path).unwrap(),
            }
            if harm < 3 {
                std::fs::write(&path, bytes).unwrap();
            }
            // While the log is read it is noted, and judged then.
            assert_eq!(slots.to_open(tenant(1)).unwrap(), None);
            let lost = slots.has_read(&[tenant(2)]).unwrap_err();
            assert!(lost.to_string().contains("lost"), "{lost}");
            slots.to_open(tenant(1)).unwrap_err();
            slots.to_seal(tenant(1)).unwrap_err();
            slots.erase(tenant(1)).unwrap();
            assert_eq!(slots.to_open(tenant(1)).unwrap(), None);
        }
    }

    /// The power went while the slot was being erased: the log says so, and it is erased again.
    #[test]
    fn an_erasure_that_was_cut_off_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        slots(dir.path()).to_seal(tenant(1)).unwrap();
        let slots = slots(dir.path());
        std::fs::write(slots.path(tenant(1)), [0; 300]).unwrap();
        assert_eq!(slots.to_open(tenant(1)).unwrap(), None);
        slots.has_read(&[tenant(1)]).unwrap();
        assert_eq!(slots.read(tenant(1)).unwrap(), Slot::Erased);
    }

    #[test]
    fn file_systems_that_copy_are_known() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().canonicalize().unwrap();
        let mounts = |kind: &str| {
            format!(
                "1 0 0:1 / / rw - btrfs /dev/a rw\n2 1 0:2 / {} rw shared:1 - {kind} /dev/b rw\n",
                at.display()
            )
        };
        assert_eq!(keeps_old_blocks(&at, &mounts("ext4")), None);
        assert_eq!(keeps_old_blocks(&at, &mounts("zfs")), Some("zfs".into()));
        let above = at.parent().unwrap();
        assert_eq!(
            keeps_old_blocks(above, &mounts("ext4")),
            Some("btrfs".into())
        );
    }
}
