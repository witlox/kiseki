//! What a mount keeps on a disk of its node (ADR-031 §12 K6 to K8, K11): parts of versions of
//! files, sealed under a key that is only in this process's memory. An index in memory says which
//! file holds what, so without the process nothing on the disk says anything.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::File;
use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_crypto::aead::{Aead, GCM_NONCE_LEN, GCM_TAG_LEN};
use kiseki_crypto::chunk_id::digest_of;
use kiseki_crypto::LockedSecret32;
use parking_lot::{Mutex, RwLock};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::client_cache_kernel::{
    can_serve_chunk_from_cache, l1_needs_eviction, l2_entry_fits_capacity, CACHE_MODE_ORGANIC,
    CACHE_MODE_PINNED,
};

mod dirs;
mod handover;
mod workers;

pub use dirs::{check_dir, remove_abandoned, DiskSpace};
pub use handover::{answer, ask, pools, question, take_over, Asks, Dataset, Says, Taken};
pub use workers::Workers;
#[cfg(all(test, feature = "fuse"))]
pub(crate) use workers::THREADS;

/// How large a part is. The last one of a file is shorter.
pub const PART: u64 = 1 << 20;
/// All pools of a directory have at most this share of its file system.
const SHARE_PERCENT: u64 = 80;
/// Nothing is written with less than this free.
const FREE_PERCENT: u64 = 10;
/// How much of the opened parts is remembered: a program that reads on in small steps wants the
/// same one each time.
const OPENED_BYTES: u64 = 8 * PART;
/// At most so many, as all are looked through for each read.
const OPENED: usize = 64;
/// How old the answer may be on how full the disk is.
const LOOK_EVERY: Duration = Duration::from_secs(1);

/// One version of a file never changes, so neither does a part of it (`I-CC1`).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Part {
    /// Its namespace.
    pub namespace: Uuid,
    /// Its file.
    pub file: Uuid,
    /// Which version of it.
    pub version: u64,
    /// Which part, from 0.
    pub number: u64,
}

impl Part {
    fn of(&self) -> (Uuid, Uuid) {
        (self.namespace, self.file)
    }
}

/// Whose content a pool has. No other identity gets it (`I-Acc6`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Owner {
    /// The tenant.
    pub tenant: Uuid,
    /// What the server says for who asks.
    pub whose: [u8; 16],
}

/// A key and which nonce comes next. It is never written anywhere: its page stays out of a swap and
/// of core dumps, also in a program of somebody else (ADR-031 §12 K7).
struct Key {
    bytes: LockedSecret32,
    next: AtomicU64,
}

impl Key {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            bytes: LockedSecret32::random().map_err(std::io::Error::other)?,
            next: AtomicU64::new(0),
        })
    }

    /// No two parts under one key have the same number.
    fn nonce(number: u64) -> [u8; GCM_NONCE_LEN] {
        let mut nonce = [0; GCM_NONCE_LEN];
        nonce[..8].copy_from_slice(&number.to_be_bytes());
        nonce
    }
}

struct Kept {
    /// The name of its file, and its nonce.
    number: u64,
    key: Arc<Key>,
    /// Of the plaintext.
    len: usize,
    is_pinned: bool,
    /// Where it stands in one of the two orders of [`Index`], if it is not pinned.
    used: u64,
    is_replaced: bool,
}

impl Kept {
    /// What it takes, as [`l2_entry_fits_capacity`] counts it.
    fn takes(&self) -> u64 {
        takes(self.len) + TRAILER as u64
    }
}

const TRAILER: usize = 4;

/// Without the CRC, which the kernel adds.
const fn takes(len: usize) -> u64 {
    len as u64 + GCM_TAG_LEN as u64
}

type Versions = BTreeMap<(u64, u64), Kept>;

#[derive(Default)]
struct Index {
    files: HashMap<(Uuid, Uuid), Versions>,
    /// The bytes on the disk, with those that are being written.
    bytes: u64,
    /// Counts the uses.
    clock: u64,
    /// What may go, by its last use.
    by_use: BTreeMap<u64, Part>,
    /// What goes first: the file has another version now.
    replaced: BTreeMap<u64, Part>,
    /// The content that was opened last, the newest at the end. It goes with the key.
    opened: VecDeque<(Part, Content)>,
}

/// Of a part. Overwritten when nobody has it any more.
pub type Content = Arc<Zeroizing<Vec<u8>>>;

impl Index {
    fn get_mut(&mut self, part: &Part) -> Option<&mut Kept> {
        let versions = self.files.get_mut(&part.of())?;
        versions.get_mut(&(part.version, part.number))
    }

    fn opened(&self, part: &Part) -> Option<Content> {
        let last = self.opened.iter().rev();
        let that = last.into_iter().find(|(of, _)| of == part);
        that.map(|(_, content)| Arc::clone(content))
    }

    fn remember(&mut self, part: Part, content: &Content) {
        if self.opened(&part).is_some() {
            return;
        }
        let len = |content: &Content| content.len() as u64;
        let mut bytes: u64 = self.opened.iter().map(|(_, content)| len(content)).sum();
        while self.opened.len() >= OPENED || l1_needs_eviction(bytes, len(content), OPENED_BYTES) {
            let Some((_, first)) = self.opened.pop_front() else {
                // It is larger than all that is remembered.
                return;
            };
            bytes -= len(&first);
        }
        self.opened.push_back((part, Arc::clone(content)));
    }

    fn touch(&mut self, part: &Part) {
        self.clock += 1;
        let now = self.clock;
        let Some(kept) = self.get_mut(part) else {
            return;
        };
        let (used, is_replaced) = (kept.used, kept.is_replaced);
        if kept.is_pinned && !is_replaced {
            return;
        }
        kept.used = now;
        let order = if is_replaced {
            &mut self.replaced
        } else {
            &mut self.by_use
        };
        order.remove(&used);
        order.insert(now, *part);
    }

    fn take(&mut self, part: &Part) -> Option<Kept> {
        let versions = self.files.get_mut(&part.of())?;
        let kept = versions.remove(&(part.version, part.number))?;
        if versions.is_empty() {
            self.files.remove(&part.of());
        }
        self.by_use.remove(&kept.used);
        self.replaced.remove(&kept.used);
        self.bytes = self.bytes.saturating_sub(kept.takes());
        Some(kept)
    }

    /// What makes room next. Never a pinned part of the version that the file has.
    fn next_to_go(&self) -> Option<Part> {
        let first = self.replaced.values().next();
        first.or_else(|| self.by_use.values().next()).copied()
    }
}

/// Why a part is not in the pool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NotKept {
    /// There is no room, or the disk failed.
    NoRoom,
    /// The pool is wiped, or this is not the content.
    Refused,
}

/// A part that is ready for the disk.
pub struct Sealed {
    part: Part,
    number: u64,
    /// Of the plaintext.
    len: usize,
    bytes: Vec<u8>,
    is_pinned: bool,
}

/// The parts that one mount keeps for one identity.
pub struct Pool {
    owner: Owner,
    max_bytes: u64,
    /// `None`: wiped, and nothing is kept any more.
    key: RwLock<Option<Arc<Key>>>,
    index: Mutex<Index>,
    /// When the disk was looked at last.
    looked: Mutex<Option<Instant>>,
    /// The most that this pool may have now. 0 where the disk is too full.
    most: AtomicU64,
    /// Whoever writes a part has it for reading, and the end of the pool waits for them.
    writers: RwLock<()>,
    /// Another program has the pool now, and its files stay.
    is_handed_over: AtomicBool,
    disk: Box<dyn DiskSpace>,
    dirs: dirs::PoolDirs,
}

impl Pool {
    /// A new one below `dir`, with at most `max_bytes`.
    ///
    /// # Errors
    /// Others could change what is in `dir`, or it cannot be written.
    pub fn make(dir: &Path, owner: Owner, max_bytes: u64) -> std::io::Result<Self> {
        // First what can fail and leaves nothing.
        let key = Key::new()?;
        let dirs = dirs::PoolDirs::make(dir)?;
        let disk = dirs.space();
        // How full the disk is where the tests run is not what they are about.
        #[cfg(test)]
        let disk = {
            drop(disk);
            tests::Disk::roomy()
        };
        Ok(Self::with(dirs, Box::new(disk), key, owner, max_bytes))
    }

    fn with(
        dirs: dirs::PoolDirs,
        disk: Box<dyn DiskSpace>,
        key: Key,
        owner: Owner,
        max_bytes: u64,
    ) -> Self {
        let this = Self {
            owner,
            max_bytes,
            key: RwLock::new(Some(Arc::new(key))),
            index: Mutex::default(),
            looked: Mutex::default(),
            most: AtomicU64::default(),
            writers: RwLock::default(),
            is_handed_over: AtomicBool::default(),
            disk,
            dirs,
        };
        this.look_if_due();
        this
    }

    /// Whose content it has.
    #[must_use]
    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    /// The pool's name in its directory.
    #[must_use]
    pub fn id(&self) -> &str {
        self.dirs.id()
    }

    /// The bytes that it has on the disk.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.index.lock().bytes
    }

    /// Whose the part is and what it is, which its seal binds.
    fn bound(&self, part: &Part, len: usize) -> [u8; 88] {
        let mut all = [0; 88];
        let fields: [&[u8]; 7] = [
            self.owner.tenant.as_bytes(),
            &self.owner.whose,
            part.namespace.as_bytes(),
            part.file.as_bytes(),
            &part.version.to_be_bytes(),
            &part.number.to_be_bytes(),
            &(len as u64).to_be_bytes(),
        ];
        let mut at = 0;
        for field in fields {
            all[at..at + field.len()].copy_from_slice(field);
            at += field.len();
        }
        all
    }

    #[cfg(test)]
    fn keep(&self, part: Part, plain: &[u8], hash: &[u8], pinned: bool) -> Result<(), NotKept> {
        self.put(&self.seal(part, plain, hash, pinned)?)
    }

    /// Seals a part that was fetched, if `hash` is its SHA-256. It does not block, so whoever has
    /// the content can drop it before the disk is asked for anything.
    ///
    /// # Errors
    /// It may not be kept.
    pub fn seal(
        &self,
        part: Part,
        plain: &[u8],
        hash: &[u8],
        is_pinned: bool,
    ) -> Result<Sealed, NotKept> {
        let mode = if is_pinned {
            CACHE_MODE_PINNED
        } else {
            CACHE_MODE_ORGANIC
        };
        let is_right = digest_of(plain) == hash;
        if !can_serve_chunk_from_cache(mode, is_right, false, true) {
            tracing::warn!("content came without its hash, and is not kept (I-CC13)");
            return Err(NotKept::Refused);
        }
        let Some(key) = self.key.read().clone() else {
            return Err(NotKept::Refused);
        };
        let number = key.next.fetch_add(1, Ordering::Relaxed);
        let mut text = Zeroizing::new(Vec::with_capacity(plain.len() + TRAILER));
        text.extend_from_slice(plain);
        text.extend_from_slice(&crc32fast::hash(plain).to_le_bytes());
        let bound = self.bound(&part, plain.len());
        let sealed = Aead::new().seal_with_nonce(
            key.bytes.as_zeroizing(),
            Key::nonce(number),
            &text,
            &bound,
        );
        Ok(Sealed {
            part,
            number,
            len: plain.len(),
            bytes: sealed.map_err(|_| NotKept::Refused)?,
            is_pinned,
        })
    }

    /// Keeps a part, if there is room. It may block, and has neither content nor a key meanwhile.
    ///
    /// # Errors
    /// It is not here.
    pub fn put(&self, sealed: &Sealed) -> Result<(), NotKept> {
        // Before it looks whether the pool is wiped: see `remove_files`.
        let _writes = self.writers.read();
        if self.is_wiped() {
            return Err(NotKept::Refused);
        }
        let (part, number, len) = (sealed.part, sealed.number, sealed.len);
        if !self.reserve(&part, len) {
            return if self.has(&part) {
                Ok(())
            } else {
                Err(NotKept::NoRoom)
            };
        }
        let written = self.dirs.write(number, &sealed.bytes);
        let mut index = self.index.lock();
        // Wiped meanwhile, which takes the key first, or another was faster.
        let key = self.key.read().clone();
        let is_wiped = key.is_none();
        let is_here = index.get_mut(&part).is_some();
        let (Ok(()), Some(key), false) = (&written, key, is_here) else {
            index.bytes = index.bytes.saturating_sub(takes(len) + TRAILER as u64);
            drop(index);
            self.dirs.remove(number);
            if let Err(e) = written {
                tracing::debug!(error = %e, "a part is not kept (I-CC7)");
                return Err(NotKept::NoRoom);
            }
            return if is_wiped {
                Err(NotKept::Refused)
            } else {
                Ok(())
            };
        };
        let kept = Kept {
            number,
            key,
            len,
            is_pinned: sealed.is_pinned,
            used: 0,
            is_replaced: false,
        };
        let versions = index.files.entry(part.of()).or_default();
        versions.insert((part.version, part.number), kept);
        if !sealed.is_pinned {
            index.clock += 1;
            let now = index.clock;
            index.by_use.insert(now, part);
            index.get_mut(&part).expect("just put there").used = now;
        }
        let bytes = index.bytes;
        drop(index);
        self.dirs.tell_size(bytes);
        Ok(())
    }

    /// Makes room for `len` bytes and counts them. `false`: the part is here, or does not fit.
    fn reserve(&self, part: &Part, len: usize) -> bool {
        let most = self.most();
        let mut gone = Vec::new();
        let mut index = self.index.lock();
        let is_here = index.get_mut(part).is_some();
        // Nothing goes for a part that would not fit into the empty pool.
        let can_fit = !is_here && l2_entry_fits_capacity(0, takes(len), most);
        let fits = can_fit
            && loop {
                if l2_entry_fits_capacity(index.bytes, takes(len), most) {
                    break true;
                }
                let Some(oldest) = index.next_to_go() else {
                    break false;
                };
                gone.extend(index.take(&oldest).map(|kept| kept.number));
            };
        if fits {
            index.bytes += takes(len) + TRAILER as u64;
        }
        drop(index);
        for number in gone {
            self.dirs.remove(number);
        }
        fits
    }

    /// The most that this pool may have, as the disk was a moment ago.
    fn most(&self) -> u64 {
        self.look_if_due();
        self.most.load(Ordering::Relaxed).min(self.max_bytes)
    }

    /// One looks, and nobody waits for that.
    fn look_if_due(&self) {
        let Some(mut looked) = self.looked.try_lock() else {
            return;
        };
        if looked.is_some_and(|at| at.elapsed() < LOOK_EVERY) {
            return;
        }
        let most = match self.disk.space() {
            Ok((total, free)) if free >= total / 100 * FREE_PERCENT => {
                // Another user may say of a pool what is not so.
                let of_all = total.saturating_sub(free);
                let others = self
                    .disk
                    .of_others()
                    .min(of_all.saturating_sub(self.bytes()));
                (total / 100 * SHARE_PERCENT).saturating_sub(others)
            }
            _ => 0,
        };
        self.most.store(most, Ordering::Relaxed);
        *looked = Some(Instant::now());
    }

    /// Whether the part is here.
    #[must_use]
    pub fn has(&self, part: &Part) -> bool {
        self.index.lock().get_mut(part).is_some()
    }

    /// The part, or `None`: ask the server (`I-CC7`). It may block.
    #[must_use]
    pub fn serve(&self, part: &Part) -> Option<Content> {
        let (number, len, is_pinned, opened) = {
            let mut index = self.index.lock();
            index.touch(part);
            let opened = index.opened(part);
            let kept = index.get_mut(part)?;
            (kept.number, kept.len, kept.is_pinned, opened)
        };
        let mode = if is_pinned {
            CACHE_MODE_PINNED
        } else {
            CACHE_MODE_ORGANIC
        };
        if opened.is_some() {
            // Never on to the disk with it: one that hangs would keep the content beyond a wipe.
            return opened
                .filter(|_| can_serve_chunk_from_cache(mode, true, self.is_wiped(), true));
        }
        let sealed = self.dirs.read(number, len + TRAILER + GCM_TAG_LEN);
        // Not before: a disk that hangs would keep the key beyond a wipe.
        let key = {
            let mut index = self.index.lock();
            let now = index.get_mut(part).filter(|now| now.number == number);
            now.map(|now| Arc::clone(&now.key))
        };
        let opened = match (sealed, key) {
            (Ok(sealed), Some(key)) => self.open(part, &key, number, len, &sealed).map(Arc::new),
            _ => None,
        };
        // Only what had its hash got in. Looked at after the opening: a wipe meanwhile counts.
        let mut index = self.index.lock();
        // A wipe takes the key first and then all of the index.
        if can_serve_chunk_from_cache(mode, true, self.is_wiped(), opened.is_some()) {
            if let Some(content) = &opened {
                index.remember(*part, content);
            }
            return opened;
        }
        // It may have made room for another meanwhile, and then nothing is wrong.
        let is_that = index.get_mut(part).is_some_and(|now| now.number == number);
        let bad = if is_that { index.take(part) } else { None };
        drop(index);
        if let Some(bad) = bad {
            tracing::warn!("a part on the disk cannot be read, and is fetched again (I-CC7)");
            self.dirs.remove(bad.number);
        }
        None
    }

    fn open(
        &self,
        part: &Part,
        key: &Key,
        number: u64,
        len: usize,
        sealed: &[u8],
    ) -> Option<Zeroizing<Vec<u8>>> {
        let bound = self.bound(part, len);
        let text = Aead::new().open(
            key.bytes.as_zeroizing(),
            &Key::nonce(number),
            sealed,
            &bound,
        );
        let mut text = Zeroizing::new(text.ok()?);
        let len = len.min(text.len());
        let crc = text.split_off(len);
        (crc == crc32fast::hash(&text).to_le_bytes()).then_some(text)
    }

    /// The file has this version now: its other parts go first, pinned or not.
    pub fn has_version(&self, namespace: Uuid, file: Uuid, version: u64) {
        let mut index = self.index.lock();
        let Some(versions) = index.files.get(&(namespace, file)) else {
            return;
        };
        let others = versions.iter().filter(|(_, kept)| !kept.is_replaced);
        let others = others.filter(|((of, _), _)| *of != version);
        let others: Vec<_> = others.map(|((of, number), _)| (*of, *number)).collect();
        for (version, number) in others {
            let part = Part {
                namespace,
                file,
                version,
                number,
            };
            index.clock += 1;
            let now = index.clock;
            let Some(kept) = index.get_mut(&part) else {
                continue;
            };
            let used = std::mem::replace(&mut kept.used, now);
            kept.is_replaced = true;
            index.by_use.remove(&used);
            index.replaced.insert(now, part);
        }
    }

    /// How many of its files were removed. It goes up for as long as the disk works.
    #[must_use]
    pub fn removed(&self) -> u64 {
        self.dirs.removed()
    }

    #[cfg(all(test, feature = "fuse"))]
    pub(crate) fn while_one_writes(&self, then: impl FnOnce()) {
        let _writes = self.writers.read();
        then();
    }

    /// Who writes meanwhile waits.
    #[cfg(all(test, feature = "fuse"))]
    pub(crate) fn while_none_writes<T>(&self, then: impl FnOnce() -> T) -> T {
        let _none = self.writers.write();
        then()
    }

    /// Forgets the keys at once, and for good (`I-CC12`, `I-CC2`). What is on the disk says
    /// nothing any more. [`Self::remove_files`] takes it away.
    pub fn wipe(&self) {
        *self.key.write() = None;
        *self.index.lock() = Index::default();
    }

    fn is_wiped(&self) -> bool {
        self.key.read().is_none()
    }

    /// Takes the pool away from the disk, after [`Self::wipe`]. It may block.
    pub fn remove_files(&self) {
        self.wipe();
        if self.is_handed_over.load(Ordering::SeqCst) {
            return;
        }
        // Who comes after them finds no key.
        drop(self.writers.write());
        self.dirs.remove_all();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.remove_files();
    }
}

/// What a process of ours does that has a pool: it writes no core dump and lets no other process of its
/// user look into its memory, and the memory does not go to a swap. Says so if that fails.
pub fn guard_memory() {
    use rustix::mm::{mlockall, MlockAllFlags};
    use rustix::process::{getrlimit, set_dumpable_behavior, DumpableBehavior, Resource};
    if let Err(e) = set_dumpable_behavior(DumpableBehavior::NotDumpable) {
        tracing::warn!(error = %e, "others may read this program's memory, and with it the cache's key");
    }
    // With a limit the locking would succeed and a later allocation fail.
    let has_limit = getrlimit(Resource::Memlock).current.is_some();
    let all = MlockAllFlags::CURRENT | MlockAllFlags::FUTURE | MlockAllFlags::ONFAULT;
    if has_limit || mlockall(all).is_err() {
        tracing::warn!(
            "this program may not lock its memory (ulimit -l): a swap that is not encrypted can \
             get the key of its cache"
        );
    }
}

/// Reads all of `file` into exactly `len` bytes.
fn read_all(file: OwnedFd, len: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut all = Vec::with_capacity(len + 1);
    File::from(file)
        .take(len as u64 + 1)
        .read_to_end(&mut all)?;
    if all.len() == len {
        Ok(all)
    } else {
        Err(std::io::ErrorKind::InvalidData.into())
    }
}

#[cfg(test)]
mod tests;
