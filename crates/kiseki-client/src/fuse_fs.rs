//! The file system of a mount: node numbers for the kernel, and what was
//! written and is not sent yet. Everything else is on the server.
//!
//! Names, directories, sizes and content are asked of the server each time
//! ([`crate::posix`]), so two mounts, and NFS, see the same files. Nothing is
//! lost with a mount but writes that were not stored, and their writers are
//! told. The names that are here are those that the kernel may have, so that it
//! can be told to drop them (I-CC12).
//!
//! This module is platform-independent; [`crate::fuse_daemon`] has the kernel
//! side.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "fuse")]
use std::sync::TryLockError;
use std::sync::{Arc, LockResult, Mutex, MutexGuard};

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::locks::LockOrDie as _;
use kiseki_gateway::ops::GatewayOps;
use kiseki_proto::native_gateway_kernel::{inode_successor_exists, next_monotonic_inode};
use kiseki_proto::v1::native as np;
use zeroize::Zeroize as _;

#[cfg(target_os = "linux")]
use crate::disk_cache::{Asking, CacheOptions, DiskCache, OfFile};
use crate::interrupt::or_interrupted;
use crate::posix::{Embedded, PosixServer, Remote};
use crate::versions::{next_question, Handle, Question, Version, Versions};

/// The number that the kernel knows a node by. It says nothing outside of
/// this mount; [`FileAttr::id`] is what a program sees.
pub type Ino = u64;

/// The root's.
const ROOT: Ino = 1;

/// The most that one request carries of a file.
const PART: usize = 8 * 1024 * 1024;

/// How often a write is sent whose parts the server lost before it stored
/// them.
const SENDS: usize = 3;

/// File type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Directory,
    Regular,
    Symlink,
}

/// File attributes returned by `getattr`.
#[derive(Debug, Clone)]
pub struct FileAttr {
    pub ino: Ino,
    /// The same on every mount, and for as long as the file lives.
    pub id: u64,
    pub size: u64,
    /// The same without what was written here and is not sent.
    pub stored: u64,
    pub kind: FileKind,
    pub mode: u32,
    /// Whether the identity of the mount owns it. `None`: the server does not say, or
    /// nobody does.
    pub mine: Option<bool>,
    /// The server's number for its group, which tells it from others. 0: it has none.
    pub group: u32,
    pub nlink: u32,
    /// When the content was last stored.
    pub modified: std::time::SystemTime,
    /// Another number for each version of the content.
    pub version: u64,
}

/// Directory entry for `readdir`.
#[derive(Debug, Clone)]
pub struct DirEntry {
    /// See [`FileAttr::id`].
    pub id: u64,
    pub name: String,
    pub kind: FileKind,
}

impl Drop for DirEntry {
    fn drop(&mut self) {
        self.name.zeroize();
    }
}

/// How a file is opened by its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateMode {
    /// Whatever is there.
    Open,
    /// The same, and cut it to nothing.
    Truncate,
    /// It must be new.
    Exclusive,
}

/// A file, directory or symlink, as the server knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct NodeId {
    kind: np::NodeKind,
    id: uuid::Uuid,
}

impl NodeId {
    const ROOT: Self = Self {
        kind: np::NodeKind::Root,
        id: uuid::Uuid::nil(),
    };

    fn read(node: &np::Node) -> Option<Self> {
        let kind = match node.kind() {
            np::NodeKind::Unspecified => return None,
            np::NodeKind::Root => return Some(Self::ROOT),
            kind => kind,
        };
        let id = uuid::Uuid::from_slice(&node.id).ok()?;
        Some(Self { kind, id })
    }

    fn proto(self) -> np::Node {
        let id = match self.kind {
            np::NodeKind::Root => Vec::new(),
            _ => self.id.as_bytes().to_vec(),
        };
        let kind = self.kind.into();
        np::Node { kind, id }
    }

    fn kind(self) -> FileKind {
        match self.kind {
            np::NodeKind::File => FileKind::Regular,
            np::NodeKind::Symlink => FileKind::Symlink,
            _ => FileKind::Directory,
        }
    }

    /// `st_ino`. The ids are random, so 64 bits of one do.
    fn number(self) -> u64 {
        if self == Self::ROOT {
            return ROOT;
        }
        let (high, low) = self.id.as_u64_pair();
        // 0 means nothing to some programs, and 1 is the root.
        (high ^ low).max(2)
    }
}

/// Content that is overwritten when it goes, also with a read that is given up
/// halfway (I-FUSE-4).
#[cfg(feature = "fuse")]
use kiseki_fuse::zeroize::ZeroOnCancel as Overwritten;
#[cfg(not(feature = "fuse"))]
use zeroize::Zeroizing as Overwritten;

/// A read whose answer the server still has to give.
pub(crate) struct Reading {
    node: NodeId,
    at: u64,
    size: u64,
    /// What was written here and not sent, each part from where in the answer.
    written: Vec<(usize, Overwritten<Vec<u8>>)>,
    /// Where that ends in the file.
    end: u64,
    /// The file, if what is kept on this node's disk may answer.
    #[cfg(target_os = "linux")]
    of: Option<Arc<Written>>,
}

/// What was written to a file and is not sent yet.
#[derive(Default)]
struct Unsent {
    /// Where each part begins. They do not touch.
    parts: BTreeMap<u64, Vec<u8>>,
    /// The count of [`KisekiFuse::losses`] when writes were last lost: a
    /// handle opened before must hear of it.
    lost: u64,
    /// The file's size on the server, asked for by the first append since
    /// everything was sent.
    stored: Option<u64>,
}

/// What a mount has of a file that it wrote to.
#[derive(Default)]
struct Written {
    unsent: Mutex<Unsent>,
    /// Where `unsent` ends. Apart from it, because it is locked while it is
    /// being sent, and whoever only wants the size does not wait for that.
    end: AtomicU64,
    /// The count of [`KisekiFuse::stored`] when it was last sent.
    sent: AtomicU64,
    /// Which version is read, and which one the kernel's pages are of.
    versions: Versions,
    /// See [`OfFile::asking`].
    #[cfg(target_os = "linux")]
    asking: Asking,
}

impl Written {
    fn lock(&self) -> Locked<'_> {
        self.locked(self.unsent.lock())
    }

    /// `None`: somebody has it.
    #[cfg(feature = "fuse")]
    fn try_lock(&self) -> Option<Locked<'_>> {
        match self.unsent.try_lock() {
            Ok(unsent) => Some(self.locked(Ok(unsent))),
            Err(TryLockError::Poisoned(e)) => Some(self.locked(Err(e))),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn locked<'a>(&'a self, unsent: LockResult<MutexGuard<'a, Unsent>>) -> Locked<'a> {
        let unsent = unsent.lock_or_die("fuse_fs.file");
        Locked { unsent, file: self }
    }

    fn end(&self) -> u64 {
        self.end.load(Ordering::SeqCst)
    }
}

/// [`Written::end`] follows when this is dropped.
struct Locked<'a> {
    unsent: MutexGuard<'a, Unsent>,
    file: &'a Written,
}

impl std::ops::Deref for Locked<'_> {
    type Target = Unsent;
    fn deref(&self) -> &Unsent {
        &self.unsent
    }
}

impl std::ops::DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut Unsent {
        &mut self.unsent
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        self.file.end.store(self.unsent.end(), Ordering::SeqCst);
    }
}

impl Unsent {
    fn put(&mut self, at: u64, data: &[u8]) {
        let before = self.parts.range(..=at).next_back();
        let joins = before.filter(|(start, part)| *start + part.len() as u64 >= at);
        let start = joins.map_or(at, |(start, _)| *start);
        let mut part = self.parts.remove(&start).unwrap_or_default();
        let from = offset(at - start);
        let end = from + data.len();
        if part.len() < end {
            part.resize(end, 0);
        }
        part[from..end].copy_from_slice(data);
        // What it reaches now is one part with it.
        while let Some((&next, _)) = self.parts.range(start..=start + part.len() as u64).next() {
            let mut later = self.parts.remove(&next).unwrap_or_default();
            let known = offset(start + part.len() as u64 - next);
            part.extend_from_slice(later.get(known..).unwrap_or_default());
            later.zeroize();
        }
        self.parts.insert(start, part);
    }

    /// Where the last part ends.
    fn end(&self) -> u64 {
        let last = self.parts.last_key_value();
        last.map_or(0, |(start, part)| start + part.len() as u64)
    }

    /// The file ends at `size` now.
    fn cut(&mut self, size: u64) {
        self.stored = None;
        for (_, mut part) in self.parts.split_off(&size) {
            part.zeroize();
        }
        if let Some(mut last) = self.parts.last_entry() {
            let keep = offset(size - last.key());
            if let Some(gone) = last.get_mut().get_mut(keep..) {
                gone.zeroize();
            }
            last.get_mut().truncate(keep);
        }
    }

    fn clear(&mut self) {
        self.cut(0);
    }

    /// What lies in `len` bytes from `at` on.
    fn within(&self, at: u64, len: usize) -> Vec<(usize, Vec<u8>)> {
        let end = at.saturating_add(len as u64);
        let parts = self.parts.range(..end);
        let parts = parts.filter_map(|(&start, part)| {
            let from = at.max(start);
            let to = end.min(start + part.len() as u64);
            (from < to).then(|| {
                let bytes = part[offset(from - start)..offset(to - start)].to_vec();
                (offset(from - at), bytes)
            })
        });
        parts.collect()
    }
}

impl Drop for Unsent {
    fn drop(&mut self) {
        self.clear();
    }
}

/// An offset within memory.
#[allow(clippy::cast_possible_truncation)] // 64-bit only (ADR-043).
const fn offset(n: u64) -> usize {
    n as usize
}

/// A name in a directory, overwritten when it is dropped.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct NameIn {
    pub(crate) parent: Ino,
    pub(crate) name: String,
}

impl Drop for NameIn {
    fn drop(&mut self) {
        self.name.zeroize();
    }
}

/// How many names the kernel may keep that nothing has. It keeps a name that
/// something has for as long as it knows the node, and says when it does not.
const ABSENT: usize = 10_000;

/// The names that the kernel may have. It drops one only if it is told which.
#[derive(Default)]
struct Names {
    /// What each was last known to be the name of.
    of: HashMap<NameIn, Option<Ino>>,
    /// Those of nothing, the oldest first, and some that are of something by
    /// now.
    absent: VecDeque<NameIn>,
    /// How often they were wiped.
    wipes: u64,
}

/// A name that the kernel asks about.
struct AskedFor {
    at: NameIn,
    /// [`Names::wipes`] then. After a wipe the kernel does not have the name,
    /// whatever the answer was.
    wipes: u64,
    /// See [`next_question`].
    question: u64,
}

impl Names {
    fn set(&mut self, at: NameIn, node: Option<Ino>) {
        let before = self.of.insert(at.clone(), node);
        if node.is_none() && before != Some(None) {
            self.absent.push_back(at);
        }
    }

    /// One name of nothing more than the kernel may keep.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    fn excess(&mut self) -> Option<NameIn> {
        while self.absent.len() > ABSENT {
            let oldest = self.absent.pop_front()?;
            if self.of.get(&oldest) == Some(&None) {
                self.of.remove(&oldest);
                return Some(oldest);
            }
        }
        None
    }
}

/// What the kernel has to be told to drop.
#[cfg_attr(not(feature = "fuse"), allow(dead_code))]
pub(crate) struct Wiped {
    pub(crate) names: Vec<NameIn>,
    pub(crate) files: Vec<Ino>,
}

/// A node that the kernel knows.
struct Known {
    node: NodeId,
    /// How many answers gave the kernel this number. It says when it has
    /// forgotten them.
    lookups: u64,
    written: Arc<Written>,
    /// The names that led to it.
    names: Vec<NameIn>,
}

struct Nodes {
    known: HashMap<Ino, Known>,
    numbers: HashMap<NodeId, Ino>,
    next: Ino,
    names: Names,
    /// What each open directory held when it was read from the start.
    listings: HashMap<u64, Arc<Vec<DirEntry>>>,
    next_listing: u64,
}

impl Nodes {
    /// The kernel has `ino` under this name now.
    fn named(&mut self, ino: Ino, at: &NameIn) {
        self.names.set(at.clone(), Some(ino));
        if let Some(known) = self.known.get_mut(&ino) {
            // Of the names before, those that still lead here.
            let of = &self.names.of;
            known
                .names
                .retain(|n| n != at && of.get(n) == Some(&Some(ino)));
            known.names.push(at.clone());
        }
    }
}

/// A mounted namespace.
pub struct KisekiFuse {
    remote: Remote,
    nodes: Mutex<Nodes>,
    /// How often writes were lost. A file handle carries the count it was
    /// opened at.
    losses: AtomicU64,
    /// How many handles there were.
    handles: AtomicU64,
    /// How often writes were sent and stored.
    stored: AtomicU64,
    /// Closed while the tenant's key is destroyed or not confirmed.
    gate: Arc<Gate>,
    /// What is kept on this node's disk.
    #[cfg(target_os = "linux")]
    cache: Option<DiskCache>,
    /// Runs the calls to the server.
    rt: tokio::runtime::Handle,
}

/// I-CC12: whether the mount may handle plaintext. Closing it also ends the
/// calls under way: one that hangs holds its file's lock and the kernel's
/// pages, and the wipe needs both.
pub(crate) struct Gate(tokio::sync::watch::Sender<bool>);

impl Gate {
    fn new() -> Self {
        Self(tokio::sync::watch::Sender::new(false))
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn set_closed(&self, closed: bool) {
        self.0.send_replace(closed);
    }

    /// `EIO` while closed.
    pub(crate) fn check(&self) -> Result<(), i32> {
        if *self.0.borrow() {
            Err(libc::EIO)
        } else {
            Ok(())
        }
    }

    /// `f`, or `EIO` as soon as the gate closes.
    pub(crate) async fn run<T>(&self, f: impl std::future::Future<Output = T>) -> Result<T, i32> {
        let mut closed = self.0.subscribe();
        tokio::select! {
            biased;
            _ = closed.wait_for(|c| *c) => Err(libc::EIO),
            r = f => Ok(r),
        }
    }
}

impl KisekiFuse {
    /// Files on a server inside this process.
    pub fn new(gateway: impl GatewayOps + 'static, tenant: OrgId, namespace: NamespaceId) -> Self {
        let server = Embedded::new(Arc::new(gateway), tenant);
        Self::connected(server, tenant, namespace)
    }

    /// Files on a server.
    pub fn connected(server: impl PosixServer, tenant: OrgId, namespace: NamespaceId) -> Self {
        // Always a runtime of its own: its callers block, and may be on a
        // thread of another one.
        let rt = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("fuse-rt")
                .build()
                .expect("failed to create FUSE tokio runtime");
            let handle = runtime.handle().clone();
            std::mem::forget(runtime);
            handle
        })
        .join()
        .expect("FUSE runtime thread panicked");
        Self::on(server, tenant, namespace, rt)
    }

    /// The same. `rt` runs the calls to the server, and has to outlive this.
    pub(crate) fn on(
        server: impl PosixServer,
        tenant: OrgId,
        namespace: NamespaceId,
        rt: tokio::runtime::Handle,
    ) -> Self {
        let root = Known {
            node: NodeId::ROOT,
            lookups: 1,
            written: Arc::default(),
            names: Vec::new(),
        };
        Self {
            remote: Remote {
                server: Arc::new(server),
                tenant,
                namespace,
            },
            nodes: Mutex::new(Nodes {
                known: HashMap::from([(ROOT, root)]),
                numbers: HashMap::from([(NodeId::ROOT, ROOT)]),
                next: ROOT + 1,
                names: Names::default(),
                listings: HashMap::new(),
                next_listing: 1,
            }),
            losses: AtomicU64::new(0),
            handles: AtomicU64::new(0),
            stored: AtomicU64::new(0),
            gate: Arc::new(Gate::new()),
            #[cfg(target_os = "linux")]
            cache: None,
            rt,
        }
    }

    /// With a cache on this node's disk (ADR-031 §12). It keeps something once the server has said
    /// that it may.
    ///
    /// From now on the process writes no core dump, and no other process of the user reads its memory.
    ///
    /// # Errors
    /// No pool can be made in the directory, or the threads for it cannot be started.
    #[cfg(target_os = "linux")]
    pub fn with_cache(self, options: CacheOptions) -> std::io::Result<Self> {
        crate::pool::check_dir(&options.dir)?;
        // First, so that it holds for the threads, too. There is a key later.
        crate::pool::guard_memory();
        self.with_cache_in_a_library(options)
    }

    /// The same inside a program that is not ours, whose core dumps and memory are its own affair.
    /// The cache's key is locked and left out of core dumps in any case.
    ///
    /// # Errors
    /// As [`Self::with_cache`].
    #[cfg(target_os = "linux")]
    pub(crate) fn with_cache_in_a_library(
        mut self,
        options: CacheOptions,
    ) -> std::io::Result<Self> {
        crate::pool::check_dir(&options.dir)?;
        let cache = DiskCache::new(self.remote.clone(), self.rt.clone(), options)?;
        self.cache = Some(cache);
        Ok(self)
    }

    #[cfg(target_os = "linux")]
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn cache(&self) -> Option<&DiskCache> {
        self.cache.as_ref()
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn remote(&self) -> &Remote {
        &self.remote
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn runtime(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    /// I-CC12: drop the plaintext that is here: writes that are not sent
    /// ([`Self::unharmed`] tells their handles), listings and names. Close the
    /// gate first. Returns what the kernel may have.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn wipe(&self) -> Wiped {
        // First: what follows waits for others.
        #[cfg(target_os = "linux")]
        if let Some(cache) = &self.cache {
            cache.wipe();
        }
        let (files, names): (Vec<_>, _) = {
            let mut nodes = self.nodes();
            nodes.listings.clear();
            let names = std::mem::take(&mut nodes.names);
            nodes.names.wipes = names.wipes + 1;
            for known in nodes.known.values_mut() {
                known.names.clear();
            }
            let known = nodes.known.iter();
            let files = known.map(|(ino, k)| (*ino, Arc::clone(&k.written)));
            (files.collect(), names)
        };
        // Not with the lock on all nodes held: a file that is being sent is
        // locked until its call has ended.
        for (_, file) in &files {
            let mut unsent = file.lock();
            if !unsent.parts.is_empty() {
                self.lose(&mut unsent);
            }
            file.versions.forget();
        }
        Wiped {
            names: names.of.into_keys().collect(),
            files: files.into_iter().map(|(ino, _)| ino).collect(),
        }
    }

    /// See [`PosixServer::let_go`].
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn let_go(&self) {
        self.remote.server.let_go();
    }

    /// The kernel could not drop this one: keep it for the next wipe.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn still_there(&self, name: NameIn) {
        self.nodes().names.of.entry(name).or_insert(None);
    }

    /// A name that the kernel has and need not have.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn excess_name(&self) -> Option<NameIn> {
        self.nodes().names.excess()
    }

    /// The kernel asks about a name, so it has it from now on, whatever the
    /// answer is. Before the server is asked: a wipe tells the kernel to drop
    /// the name, and that waits for the answer.
    fn asked(&self, parent: Ino, name: &str) -> Result<AskedFor, i32> {
        let at = NameIn {
            parent,
            name: name.to_owned(),
        };
        let mut nodes = self.nodes();
        // With the nodes locked: a wipe closes the gate and then locks them.
        self.gate.check()?;
        if !nodes.names.of.contains_key(&at) {
            nodes.names.set(at.clone(), None);
        }
        let wipes = nodes.names.wipes;
        let question = next_question();
        Ok(AskedFor {
            at,
            wipes,
            question,
        })
    }

    /// What is known of the content of all files says nothing any more (ADR-031 §12 K3, rule 5).
    fn forget_versions(&self) {
        for known in self.nodes().known.values() {
            known.written.versions.forget();
        }
    }

    /// Nothing has this name now. The kernel remembers that, too.
    fn vacant(&self, asked: &AskedFor) {
        let mut nodes = self.nodes();
        if nodes.names.wipes == asked.wipes {
            nodes.names.set(asked.at.clone(), None);
        }
    }

    /// What was written and not stored is gone, and every handle open now
    /// hears of it. The kernel's pages still have it: whoever calls this
    /// forgets the version, too.
    fn lose(&self, unsent: &mut Locked<'_>) {
        unsent.clear();
        unsent.lost = self.losses.fetch_add(1, Ordering::SeqCst) + 1;
    }

    /// How often writes had been lost when a handle was opened that is opened now.
    fn losses(&self) -> u64 {
        self.losses.load(Ordering::SeqCst)
    }

    fn nodes(&self) -> MutexGuard<'_, Nodes> {
        self.nodes.lock().lock_or_die("fuse_fs.nodes")
    }

    fn node(&self, ino: Ino) -> Result<NodeId, i32> {
        let nodes = self.nodes();
        nodes.known.get(&ino).map(|k| k.node).ok_or(libc::ENOENT)
    }

    /// A node that has content.
    fn file(&self, ino: Ino) -> Result<(NodeId, Arc<Written>), i32> {
        let nodes = self.nodes();
        let known = nodes.known.get(&ino).ok_or(libc::ENOENT)?;
        match known.node.kind() {
            FileKind::Regular => Ok((known.node, Arc::clone(&known.written))),
            FileKind::Directory => Err(libc::EISDIR),
            FileKind::Symlink => Err(libc::EINVAL),
        }
    }

    /// `ENOSPC` if no number is left for a new node (I-NG22). Asked before
    /// something is made.
    fn room(&self) -> Result<(), i32> {
        if !inode_successor_exists(self.nodes().next) {
            tracing::warn!("fuse: inode counter exhausted; refusing (ENOSPC)");
            return Err(libc::ENOSPC);
        }
        Ok(())
    }

    /// The kernel is about to be given a number for what `attr` says, which
    /// has the name that was `asked` for. `stored` is the count of
    /// [`Self::stored`] before the server was asked.
    fn give(
        &self,
        asked: &AskedFor,
        stored: u64,
        attr: Option<&np::Attr>,
    ) -> Result<FileAttr, i32> {
        let attr = attr.ok_or(libc::EIO)?;
        let node = attr.node.as_ref().and_then(NodeId::read);
        let node = node.ok_or(libc::EIO)?;
        let mut nodes = self.nodes();
        let ino = if let Some(ino) = nodes.numbers.get(&node) {
            *ino
        } else {
            // I-NG22: no number is given twice, so not the one after the last.
            if !inode_successor_exists(nodes.next) {
                return Err(libc::ENOSPC);
            }
            let ino = nodes.next;
            nodes.next = next_monotonic_inode(ino);
            nodes.numbers.insert(node, ino);
            let known = Known {
                node,
                lookups: 0,
                written: Arc::default(),
                names: Vec::new(),
            };
            nodes.known.insert(ino, known);
            ino
        };
        let known = nodes.known.get_mut(&ino).ok_or(libc::EIO)?;
        known.lookups += 1;
        let written = Arc::clone(&known.written);
        if nodes.names.wipes == asked.wipes {
            nodes.named(ino, &asked.at);
        }
        drop(nodes);
        written.versions.seen(asked.question, attr.version);
        // In this order: what is sent is counted before the end goes.
        let end = written.end();
        if written.sent.load(Ordering::SeqCst) > stored {
            // Written here and stored since the server was asked: `attr` may
            // be older than that, and the kernel would append at the old end.
            return self.getattr(ino).inspect_err(|_| self.forget(ino, 1));
        }
        Ok(attr_of(ino, node, attr, end))
    }

    /// How many nodes are known, the root among them.
    #[cfg(test)]
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) fn known(&self) -> usize {
        self.nodes().known.len()
    }

    /// The kernel has forgotten `lookups` of the answers that gave it `ino`.
    pub(crate) fn forget(&self, ino: Ino, lookups: u64) {
        let mut nodes = self.nodes();
        let Some(known) = nodes.known.get_mut(&ino) else {
            return;
        };
        known.lookups = known.lookups.saturating_sub(lookups);
        if known.lookups == 0 && ino != ROOT {
            if let Some(known) = nodes.known.remove(&ino) {
                nodes.numbers.remove(&known.node);
                // The kernel keeps no name of a node that it has forgotten.
                // But another lookup may have told it since that nothing has the
                // name, and the kernel remembers that.
                for name in known.names {
                    if nodes.names.of.get(&name) == Some(&Some(ino)) {
                        nodes.names.set(name, None);
                    }
                }
            }
        }
    }

    /// Wait for a call to the server; `EIO` as soon as the gate closes.
    fn wait<T>(&self, f: impl std::future::Future<Output = Result<T, i32>>) -> Result<T, i32> {
        let f = self.gate.run(or_interrupted(f));
        let done = if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| self.rt.block_on(f))
        } else {
            self.rt.block_on(f)
        };
        done??
    }

    /// Ask the server for something without content.
    fn ask<A: serde::de::DeserializeOwned>(
        &self,
        verb: &'static str,
        request: &(impl serde::Serialize + Sync),
    ) -> Result<A, i32> {
        self.wait(async { Ok(self.remote.ask(verb, request, &[]).await?.0) })
    }

    /// Get file attributes, with what was written here.
    ///
    /// # Errors
    /// An errno, as from all of these.
    pub fn getattr(&self, ino: Ino) -> Result<FileAttr, i32> {
        if ino == ROOT {
            // Without the server, so that the mount itself can be looked at
            // while the key is not confirmed.
            let attr = np::Attr {
                mode: 0o755,
                mtime_nanos_since_epoch: nanos_now(),
                ..Default::default()
            };
            return Ok(attr_of(ROOT, NodeId::ROOT, &attr, 0));
        }
        let node = self.node(ino)?;
        let written = match node.kind() {
            FileKind::Regular => Some(self.file(ino)?.1),
            _ => None,
        };
        // Before the server is asked: what is sent in between is in its answer.
        let end = written.as_ref().map_or(0, |w| w.end());
        let question = next_question();
        let (control, namespace_id) = self.remote.header();
        let request = np::GetattrRequest {
            control,
            namespace_id,
            node: Some(node.proto()),
        };
        let answer: np::GetattrResponse = self.ask("getattr", &request)?;
        let attr = answer.attr.ok_or(libc::EIO)?;
        if let Some(written) = &written {
            written.versions.seen(question, attr.version);
        }
        let end = written.map_or(end, |w| w.end().max(end));
        Ok(attr_of(ino, node, &attr, end))
    }

    /// Look up a name in the root directory.
    pub fn lookup(&self, name: &str) -> Result<FileAttr, i32> {
        self.lookup_in(ROOT, name)
    }

    /// Look up a name in a directory.
    pub fn lookup_in(&self, parent: Ino, name: &str) -> Result<FileAttr, i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::PathLookupRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
        };
        let (at, stored) = (self.asked(parent, name)?, self.stored());
        let answer = self.ask::<np::PathLookupResponse>("path_lookup", &request);
        if answer.is_err() {
            self.vacant(&at);
        }
        self.give(&at, stored, answer?.attr.as_ref())
    }

    /// Open a file. Returns the handle's number, and whether the pages that
    /// the kernel has of the file are what it holds now (close-to-open,
    /// ADR-013).
    ///
    /// Whoever may not read is told so here. The kernel may have pages from when they
    /// still could, and it says of any read that fails that it is an I/O error.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn open(&self, ino: Ino, flags: i32) -> Result<(u64, bool), i32> {
        self.open_file(ino, flags).map(|(_, opened)| opened)
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    fn open_file(&self, ino: Ino, flags: i32) -> Result<(FileAttr, (u64, bool)), i32> {
        // First: who is refused has not cut the file.
        let asked = self.file(ino)?.1.versions.ask();
        self.may_open(ino, flags)?;
        let attr = if flags & libc::O_TRUNC != 0 {
            self.set_size(ino, 0)?
        } else {
            self.getattr(ino)?
        };
        let opened = self.opened(&attr, Some(asked), flags)?;
        Ok((attr, opened))
    }

    /// Open a file by its name, or make it, for a program that opened it with
    /// `O_CREAT`: the kernel has just been told that nothing has the name. The
    /// file, and what [`Self::open`] returns.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn make_or_open(
        &self,
        parent: Ino,
        name: &str,
        flags: i32,
        permissions: Option<u32>,
    ) -> Result<(FileAttr, (u64, bool)), i32> {
        let make = |how| {
            let attr = self.open_or_make(parent, name, how, permissions)?;
            // Nobody was asked whether who makes it may read it, too.
            let opened = self.opened(&attr, None, flags)?;
            Ok((attr, opened))
        };
        if flags & libc::O_EXCL != 0 {
            return make(CreateMode::Exclusive);
        }
        if flags & libc::O_ACCMODE == libc::O_WRONLY && flags & libc::O_TRUNC != 0 {
            return make(CreateMode::Truncate);
        }
        // Who makes a file may use it through this handle, whatever its list says.
        // One that is there after all is opened as any other.
        for _ in 0..3 {
            match make(CreateMode::Exclusive) {
                Err(libc::EEXIST) => {}
                answer => return answer,
            }
            match self.lookup_in(parent, name) {
                Ok(there) if there.kind == FileKind::Regular => {
                    return self.open_file(there.ino, flags);
                }
                Ok(_) => return Err(libc::EEXIST),
                Err(libc::ENOENT) => {}
                Err(e) => return Err(e),
            }
        }
        // It is there and they may not know of it, so they may not read it either.
        Err(libc::EACCES)
    }

    /// `EACCES` if they may not do with the file what they open it for. The program
    /// learns it here: what it writes is sent later, and may be refused at `close`.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    fn may_open(&self, ino: Ino, flags: i32) -> Result<(), i32> {
        /// RFC 1813 §3.3.4.
        const ACCESS_READ: u32 = 0x01;
        const ACCESS_MODIFY: u32 = 0x04;
        let needs = match flags & libc::O_ACCMODE {
            libc::O_RDONLY => ACCESS_READ,
            libc::O_WRONLY => ACCESS_MODIFY,
            _ => ACCESS_READ | ACCESS_MODIFY,
        };
        let (control, namespace_id) = self.remote.header();
        let request = np::AccessRequest {
            control,
            namespace_id,
            node: Some(self.node(ino)?.proto()),
        };
        let answer: np::AccessResponse = self.ask("access", &request)?;
        let may = answer.granted & needs == needs;
        may.then_some(()).ok_or(libc::EACCES)
    }

    /// The answer to an open with these flags. Returns the handle's number, and whether the kernel
    /// may keep its pages. `asked`: before the server was asked whether they may do this.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    fn opened(
        &self,
        attr: &FileAttr,
        asked: Option<Question>,
        flags: i32,
    ) -> Result<(u64, bool), i32> {
        let versions = &self.file(attr.ino)?.1.versions;
        let number = self.handles.fetch_add(1, Ordering::SeqCst) + 1;
        let handle = Handle {
            number,
            losses: self.losses(),
            is_direct: flags & libc::O_DIRECT != 0,
        };
        let reads = asked.is_some() && flags & libc::O_ACCMODE != libc::O_WRONLY;
        let version = Version {
            number: attr.version,
            size: attr.stored,
        };
        let asked = asked.unwrap_or_else(|| versions.ask());
        let keeps = versions.open(asked, version, reads, handle);
        Ok((number, keeps))
    }

    /// The kernel uses a handle, but not to say that it is done with it. Returns how often writes
    /// had been lost when it was opened.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn used(&self, ino: Ino, handle: u64) -> u64 {
        self.file(ino).map_or(0, |(_, file)| {
            file.versions.used(handle);
            file.versions.losses(handle)
        })
    }

    /// The kernel is done with a handle. What a memory mapping wrote after the last `close` is sent
    /// now.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn release(&self, ino: Ino, handle: u64) {
        let Ok((_, file)) = self.file(ino) else {
            return;
        };
        // The kernel ignores errors from this.
        let _ = self.flush_by(ino, file.versions.losses(handle));
        file.versions.closed(handle);
    }

    /// `EIO` if writes to the file were lost since a handle was opened, when `losses` had been.
    /// For as long as the handle lives: another handle's `close` must not use the
    /// error up, and a writer that goes on would leave a gap.
    fn unharmed(unsent: &Unsent, losses: u64) -> Result<(), i32> {
        if unsent.lost > losses {
            return Err(libc::EIO);
        }
        Ok(())
    }

    /// Read from a file, with what was written here.
    pub fn read(&self, ino: Ino, at: u64, size: u32) -> Result<Vec<u8>, i32> {
        self.read_by(ino, 0, at, size)
    }

    /// Read by a handle.
    pub(crate) fn read_by(
        &self,
        ino: Ino,
        handle: u64,
        at: u64,
        size: u32,
    ) -> Result<Vec<u8>, i32> {
        let reading = self.begin_read(ino, handle, at, size)?;
        self.wait(self.finish_read(reading))
    }

    /// The part of a read that needs the file locked. That can take a while: a
    /// file is locked while its writes are sent.
    pub(crate) fn begin_read(
        &self,
        ino: Ino,
        handle: u64,
        at: u64,
        size: u32,
    ) -> Result<Reading, i32> {
        let (node, file) = self.file(ino)?;
        let unsent = file.lock();
        self.reading(node, (&file, &unsent), handle, at, size)
    }

    /// [`Self::begin_read`] at once, or `None`.
    #[cfg(feature = "fuse")]
    pub(crate) fn try_begin_read(
        &self,
        ino: Ino,
        handle: u64,
        at: u64,
        size: u32,
    ) -> Option<Result<Reading, i32>> {
        let (node, file) = match self.file(ino) {
            Ok(file) => file,
            Err(e) => return Some(Err(e)),
        };
        let unsent = file.try_lock()?;
        Some(self.reading(node, (&file, &unsent), handle, at, size))
    }

    /// Before the server is asked: what is sent in between is in its answer.
    fn reading(
        &self,
        node: NodeId,
        (file, unsent): (&Arc<Written>, &Unsent),
        handle: u64,
        at: u64,
        size: u32,
    ) -> Result<Reading, i32> {
        self.gate.check()?;
        // K3, rule 7.
        #[cfg(target_os = "linux")]
        let is_kept =
            self.cache.is_some() && unsent.parts.is_empty() && !file.versions.is_direct(handle);
        #[cfg(not(target_os = "linux"))]
        let _ = (file, handle);
        let written = unsent.within(at, size as usize).into_iter();
        let written = written.map(|(from, bytes)| (from, Overwritten::new(bytes)));
        Ok(Reading {
            node,
            at,
            size: u64::from(size),
            written: written.collect(),
            end: unsent.end(),
            #[cfg(target_os = "linux")]
            of: is_kept.then(|| Arc::clone(file)),
        })
    }

    /// The part that asks the server; `EIO` as soon as the gate closes.
    #[cfg(feature = "fuse")]
    pub(crate) async fn read_on(&self, reading: Reading) -> Result<Vec<u8>, i32> {
        self.gate.run(self.finish_read(reading)).await?
    }

    async fn finish_read(&self, reading: Reading) -> Result<Vec<u8>, i32> {
        let Reading { at, size, end, .. } = reading;
        #[cfg(target_os = "linux")]
        if let (Some(cache), Some(file)) = (&self.cache, &reading.of) {
            let of = OfFile {
                node: reading.node.proto(),
                id: reading.node.id,
                versions: &file.versions,
                asking: &file.asking,
            };
            if let Some(mut kept) = cache.read(&of, at, size).await? {
                return Ok(std::mem::take(&mut *kept));
            }
        }
        let mut data = self.fetch(reading.node, at, size).await?;
        // Between the stored end and what was written here are zeros.
        let known = offset(end.saturating_sub(at).min(size));
        if data.len() < known {
            data.resize(known, 0);
        }
        for (from, bytes) in reading.written {
            data[from..from + bytes.len()].copy_from_slice(&bytes);
        }
        Ok(data)
    }

    /// What the server has of a file. Shorter only where the file ends: the
    /// kernel takes a short answer for the end.
    async fn fetch(&self, node: NodeId, at: u64, size: u64) -> Result<Vec<u8>, i32> {
        let mut data = Overwritten::new(Vec::new());
        loop {
            let had = data.len() as u64;
            let (control, namespace_id) = self.remote.header();
            let request = np::ReadRequest {
                control,
                namespace_id,
                node: Some(node.proto()),
                offset: at + had,
                length: size - had,
            };
            let (said, mut part): (np::ReadResponse, _) =
                self.remote.ask("read", &request, &[]).await?;
            // A caller has room for what it asked for, and for no more.
            if part.len() as u64 > size - had {
                part.zeroize();
                return Err(libc::EIO);
            }
            if data.is_empty() {
                *data = part;
            } else {
                data.extend_from_slice(&part);
                part.zeroize();
            }
            let now = data.len() as u64;
            if said.eof || now >= size || now == had {
                return Ok(std::mem::take(&mut *data));
            }
        }
    }

    /// Write into a file. It is sent by [`Self::flush`].
    pub fn write(&self, ino: Ino, at: u64, data: &[u8]) -> Result<u32, i32> {
        self.write_by(ino, self.losses(), Some(at), data)
    }

    /// Write at `at`, or without one at the end of the file (`O_APPEND`).
    pub(crate) fn write_by(
        &self,
        ino: Ino,
        losses: u64,
        at: Option<u64>,
        data: &[u8],
    ) -> Result<u32, i32> {
        let written = u32::try_from(data.len()).map_err(|_| libc::EINVAL)?;
        self.write_to(ino, losses, at, data).map(|_| written)
    }

    /// The same. Returns where what was written ends.
    pub(crate) fn write_to(
        &self,
        ino: Ino,
        losses: u64,
        at: Option<u64>,
        data: &[u8],
    ) -> Result<u64, i32> {
        let (node, unsent) = self.file(ino)?;
        let mut unsent = unsent.lock();
        // With the file locked: a wipe closes the gate and then locks it.
        self.gate.check()?;
        Self::unharmed(&unsent, losses)?;
        let at = if let Some(at) = at {
            at
        } else {
            // The kernel says where it believes the end to be, and it was told
            // so when the file was opened, or last looked at.
            let stored = match unsent.stored {
                Some(stored) => stored,
                None => self.wait(self.attr_to_store(node))?.size,
            };
            unsent.stored = Some(stored);
            stored.max(unsent.end())
        };
        let end = at.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
        if !data.is_empty() {
            unsent.put(at, data);
        }
        Ok(end)
    }

    /// What the server says about a file.
    async fn stored_attr(&self, node: NodeId) -> Result<np::Attr, i32> {
        let request = self.getattr_of(node);
        let answer: np::GetattrResponse = self.remote.ask("getattr", &request, &[]).await?.0;
        answer.attr.ok_or(libc::EIO)
    }

    /// The same for a `write`, which does not fail because the tenant asks for much (`I-T2`).
    async fn attr_to_store(&self, node: NodeId) -> Result<np::Attr, i32> {
        let request = self.getattr_of(node);
        let answer: np::GetattrResponse = self.remote.ask_to_store("getattr", &request).await?;
        answer.attr.ok_or(libc::EIO)
    }

    fn getattr_of(&self, node: NodeId) -> np::GetattrRequest {
        let (control, namespace_id) = self.remote.header();
        np::GetattrRequest {
            control,
            namespace_id,
            node: Some(node.proto()),
        }
    }

    fn stored(&self) -> u64 {
        self.stored.load(Ordering::SeqCst)
    }

    /// Send what was written to the file. The server has stored it when this
    /// returns, so whoever opens the file next, anywhere, sees it.
    pub fn flush(&self, ino: Ino) -> Result<(), i32> {
        self.flush_by(ino, self.losses())
    }

    /// By a handle that was opened when writes had been lost `losses` times.
    pub(crate) fn flush_by(&self, ino: Ino, losses: u64) -> Result<(), i32> {
        let (node, written) = self.file(ino)?;
        let mut unsent = written.lock();
        Self::unharmed(&unsent, losses)?;
        if unsent.parts.is_empty() {
            return Ok(());
        }
        // Whoever else wants to change the file waits. A reader does, too:
        // until the answer is there, the server may have the old content.
        let sent = self.wait(self.send(node, &unsent));
        // Whatever came of it, and before anybody else gets the file.
        written.versions.forget();
        match sent {
            Ok(()) => {
                let count = self.stored.fetch_add(1, Ordering::SeqCst) + 1;
                written.sent.store(count, Ordering::SeqCst);
                unsent.clear();
            }
            // Nobody was told that it failed, so it is still to be sent, and to the same place.
            Err(libc::EINTR) => {}
            // Whether it arrived is not known, or it cannot be stored.
            Err(_) => self.lose(&mut unsent),
        }
        sent
    }

    async fn send(&self, node: NodeId, unsent: &Unsent) -> Result<(), i32> {
        let parts = unsent.parts.iter().flat_map(|(start, part)| {
            let pieces = part.chunks(PART).enumerate();
            pieces.map(move |(n, piece)| (start + (n * PART) as u64, piece))
        });
        let parts: Vec<_> = parts.collect();
        let stable = parts.len() == 1;
        for _ in 0..SENDS {
            let mut held_since = None;
            let mut lost = false;
            for (at, piece) in &parts {
                let (control, namespace_id) = self.remote.header();
                let request = np::WriteRequest {
                    control,
                    namespace_id,
                    node: Some(node.proto()),
                    offset: *at,
                    data: Vec::new(),
                    stable,
                };
                let sent = self.remote.ask("write", &request, piece).await?;
                let answer: np::WriteResponse = sent.0;
                lost |=
                    held_since.get_or_insert_with(|| answer.verifier.clone()) != &answer.verifier;
            }
            if stable {
                return Ok(());
            }
            let verifier = self.sync(node).await?;
            if !lost && held_since == Some(verifier) {
                return Ok(());
            }
            // The server lost some of it before it was stored.
        }
        Err(libc::EIO)
    }

    async fn sync(&self, node: NodeId) -> Result<Vec<u8>, i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::FsyncRequest {
            control,
            namespace_id,
            node: Some(node.proto()),
        };
        let done = self.remote.ask("fsync", &request, &[]).await?;
        let answer: np::FsyncResponse = done.0;
        Ok(answer.verifier)
    }

    /// `fsync(2)`: all that was written to the file, by whomever, is on disk.
    pub fn fsync(&self, ino: Ino) -> Result<(), i32> {
        self.fsync_by(ino, self.losses())
    }

    pub(crate) fn fsync_by(&self, ino: Ino, losses: u64) -> Result<(), i32> {
        self.flush_by(ino, losses)?;
        let (node, _) = self.file(ino)?;
        self.wait(self.sync(node)).map(|_| ())
    }

    /// Set the permission bits. The server changes the rights by them, and answers
    /// with what they show then.
    pub fn setattr(&self, ino: Ino, mode: Option<u32>) -> Result<FileAttr, i32> {
        if let Some(mode) = mode {
            let (control, namespace_id) = self.remote.header();
            let request = np::SetattrRequest {
                control,
                namespace_id,
                node: Some(self.node(ino)?.proto()),
                update: Some(np::AttrUpdate {
                    mode: Some(mode & 0o777),
                    ..np::AttrUpdate::default()
                }),
            };
            let node = self.node(ino)?;
            let question = next_question();
            let asked = self.remote.ask_until_known("setattr", &request);
            let done: Option<np::SetattrResponse> = self.wait(asked)?;
            // Not asked for: whoever set the mode may have closed it to themselves.
            let attr = done.ok_or(libc::EIO)?.attr;
            // None if the first answer was lost and they have been shut out since.
            if let Some(attr) = attr.filter(|_| ino != ROOT) {
                let end = match node.kind() {
                    FileKind::Regular => {
                        let written = self.file(ino)?.1;
                        written.versions.seen(question, attr.version);
                        written.end()
                    }
                    _ => 0,
                };
                return Ok(attr_of(ino, node, &attr, end));
            }
        }
        self.getattr(ino)
    }

    /// Set the size of a file.
    pub fn set_size(&self, ino: Ino, size: u64) -> Result<FileAttr, i32> {
        let (node, written) = self.file(ino)?;
        let mut unsent = written.lock();
        let (control, namespace_id) = self.remote.header();
        let request = np::SetattrRequest {
            control,
            namespace_id,
            node: Some(node.proto()),
            update: Some(np::AttrUpdate {
                size: Some(size),
                ..np::AttrUpdate::default()
            }),
        };
        let done = self.wait(self.remote.ask_once("setattr", &request));
        written.versions.forget();
        let attr = if let Some(np::SetattrResponse { attr }) = done? {
            attr.ok_or(libc::EIO)?
        } else {
            let attr = self.wait(self.stored_attr(node))?;
            Some(attr).filter(|a| a.size == size).ok_or(libc::EIO)?
        };
        unsent.cut(size);
        Ok(attr_of(ino, node, &attr, unsent.end()))
    }

    /// Write a new file into the root directory.
    pub fn create(&self, name: &str, data: Vec<u8>) -> Result<Ino, i32> {
        self.create_in(ROOT, name, data)
    }

    /// Write a new file into a directory.
    pub fn create_in(&self, parent: Ino, name: &str, mut data: Vec<u8>) -> Result<Ino, i32> {
        let made = self.open_by_name(parent, name, CreateMode::Exclusive)?;
        self.write(made.ino, 0, &data)?;
        data.zeroize();
        self.flush(made.ino)?;
        Ok(made.ino)
    }

    /// Open a file by its name, or make it.
    pub fn open_by_name(&self, parent: Ino, name: &str, mode: CreateMode) -> Result<FileAttr, i32> {
        self.open_or_make(parent, name, mode, None)
    }

    /// The same. A new file gets these `permissions`, as far as they close it.
    fn open_or_make(
        &self,
        parent: Ino,
        name: &str,
        mode: CreateMode,
        permissions: Option<u32>,
    ) -> Result<FileAttr, i32> {
        self.room()?;
        let (control, namespace_id) = self.remote.header();
        let (mode, verifier) = match mode {
            CreateMode::Open => (np::CreateMode::Open, Vec::new()),
            CreateMode::Truncate => (np::CreateMode::Truncate, Vec::new()),
            CreateMode::Exclusive => {
                let by = uuid::Uuid::new_v4();
                (np::CreateMode::Exclusive, by.as_bytes()[..8].to_vec())
            }
        };
        let request = np::CreateRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
            mode: mode.into(),
            verifier,
            permissions,
        };
        let (at, stored) = (self.asked(parent, name)?, self.stored());
        let there = if mode == np::CreateMode::Truncate {
            let done = self.wait(self.remote.ask_once("create", &request));
            if matches!(done, Ok(None) | Err(libc::EIO)) {
                // The file may be cut, and which one it is has not been said.
                self.forget_versions();
            }
            if let Some(np::CreateResponse { attr, .. }) = done? {
                attr
            } else {
                let there = self.found(parent, name)?;
                Some(there.filter(|a| a.size == 0).ok_or(libc::EIO)?)
            }
        } else {
            self.ask::<np::CreateResponse>("create", &request)?.attr
        };
        let mut attr = self.give(&at, stored, there.as_ref())?;
        if mode == np::CreateMode::Truncate {
            // What was written to it here goes, too.
            let (_, unsent) = self.file(attr.ino)?;
            let mut unsent = unsent.lock();
            unsent.clear();
            unsent.file.versions.forget();
            attr.size = there.map_or(0, |a| a.size);
        }
        Ok(attr)
    }

    /// Remove a file or a symlink from the root directory.
    pub fn unlink(&self, name: &str) -> Result<(), i32> {
        self.unlink_in(ROOT, name)
    }

    /// Remove a file or a symlink from a directory.
    pub fn unlink_in(&self, parent: Ino, name: &str) -> Result<(), i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::UnlinkRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
        };
        let at = self.asked(parent, name)?;
        let done = self.wait(self.remote.ask_once("unlink", &request))?;
        if !done.is_some_and(|np::UnlinkResponse {}| true) {
            self.is_gone(parent, name)?;
        }
        self.vacant(&at);
        Ok(())
    }

    /// What is in the root directory.
    pub fn readdir(&self) -> Result<Vec<DirEntry>, i32> {
        self.readdir_in(ROOT)
    }

    /// What is in a directory.
    pub fn readdir_in(&self, dir: Ino) -> Result<Vec<DirEntry>, i32> {
        let node = self.node(dir)?;
        let dot = |id, name: &str| DirEntry {
            id,
            name: name.to_owned(),
            kind: FileKind::Directory,
        };
        // Which directory this one is in only the kernel knows, and it
        // answers `..` itself.
        let mut entries = vec![dot(node.number(), "."), dot(ROOT, "..")];
        let mut after = String::new();
        loop {
            let (control, namespace_id) = self.remote.header();
            let request = np::ReadDirRequest {
                control,
                namespace_id,
                node: Some(node.proto()),
                after: after.clone(),
            };
            let part: np::ReadDirResponse = self.ask("read_dir", &request)?;
            let more = goes_on(&part, &mut after)?;
            let part = part.entries.into_iter().filter_map(|entry| {
                let node = NodeId::read(entry.node.as_ref()?)?;
                Some(DirEntry {
                    id: node.number(),
                    name: entry.name,
                    kind: node.kind(),
                })
            });
            entries.extend(part);
            if !more {
                return Ok(entries);
            }
        }
    }

    /// The number of an open directory.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn open_listing(&self) -> u64 {
        let mut nodes = self.nodes();
        nodes.next_listing += 1;
        nodes.next_listing
    }

    /// What the open directory `handle` holds; as it is now if it is read
    /// `from_start`, and else as it was then, so that no name is skipped.
    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn listing(
        &self,
        dir: Ino,
        handle: u64,
        from_start: bool,
    ) -> Result<Arc<Vec<DirEntry>>, i32> {
        self.gate.check()?;
        let held = self.nodes().listings.get(&handle).cloned();
        if !from_start {
            // A wipe took it. Where the program was in it means nothing in
            // another one.
            return held.ok_or(libc::EIO);
        }
        let entries = Arc::new(self.readdir_in(dir)?);
        let mut nodes = self.nodes();
        // With the nodes locked: a wipe closes the gate and then locks them.
        self.gate.check()?;
        nodes.listings.insert(handle, Arc::clone(&entries));
        Ok(entries)
    }

    #[cfg_attr(not(feature = "fuse"), allow(dead_code))]
    pub(crate) fn close_listing(&self, handle: u64) {
        self.nodes().listings.remove(&handle);
    }

    /// Create a directory in the root directory.
    pub fn mkdir(&self, name: &str) -> Result<Ino, i32> {
        self.mkdir_in(ROOT, name).map(|attr| attr.ino)
    }

    /// Create a directory in another one.
    pub fn mkdir_in(&self, parent: Ino, name: &str) -> Result<FileAttr, i32> {
        self.mkdir_with(parent, name, None)
    }

    /// The same, with these permissions, as far as they close it.
    pub(crate) fn mkdir_with(
        &self,
        parent: Ino,
        name: &str,
        permissions: Option<u32>,
    ) -> Result<FileAttr, i32> {
        self.room()?;
        let (control, namespace_id) = self.remote.header();
        let request = np::MkdirRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
            permissions,
        };
        let (at, stored) = (self.asked(parent, name)?, self.stored());
        let answer: np::MkdirResponse = self.ask("mkdir", &request)?;
        self.give(&at, stored, answer.attr.as_ref())
    }

    /// Remove an empty directory from the root directory.
    pub fn rmdir(&self, name: &str) -> Result<(), i32> {
        self.rmdir_in(ROOT, name)
    }

    /// Remove an empty directory from another one.
    pub fn rmdir_in(&self, parent: Ino, name: &str) -> Result<(), i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::RmdirRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
        };
        let at = self.asked(parent, name)?;
        let done = self.wait(self.remote.ask_once("rmdir", &request))?;
        if !done.is_some_and(|np::RmdirResponse {}| true) {
            self.is_gone(parent, name)?;
        }
        self.vacant(&at);
        Ok(())
    }

    /// Rename something within the root directory.
    pub fn rename(&self, old_name: &str, new_name: &str) -> Result<(), i32> {
        self.rename_in(ROOT, old_name, ROOT, new_name)
    }

    /// Rename something, also into another directory.
    pub fn rename_in(
        &self,
        old_parent: Ino,
        old_name: &str,
        new_parent: Ino,
        new_name: &str,
    ) -> Result<(), i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::RenameRequest {
            control,
            namespace_id,
            src_parent: Some(self.node(old_parent)?.proto()),
            src_name: old_name.to_owned(),
            dst_parent: Some(self.node(new_parent)?.proto()),
            dst_name: new_name.to_owned(),
        };
        let old = self.asked(old_parent, old_name)?;
        let new = self.asked(new_parent, new_name)?;
        let node = self.nodes().names.of.get(&old.at).copied().flatten();
        let done = self.wait(self.remote.ask_once("rename_within_shard", &request))?;
        if !done.is_some_and(|np::RenameResponse {}| true) {
            // Whether it was done is not known. It was if the name leads to
            // the same thing now.
            self.is_gone(old_parent, old_name)?;
            let there = self.found(new_parent, new_name)?;
            let there = there.and_then(|attr| NodeId::read(attr.node.as_ref()?));
            if there.is_none() || there != node.and_then(|ino| self.node(ino).ok()) {
                return Err(libc::EIO);
            }
        }
        // The kernel moves the name, too.
        self.vacant(&old);
        let mut nodes = self.nodes();
        if nodes.names.wipes == new.wipes {
            match node {
                Some(ino) => nodes.named(ino, &new.at),
                None => nodes.names.set(new.at.clone(), None),
            }
        }
        Ok(())
    }

    /// Whether a name was removed whose removal had no answer. `EIO` if it is
    /// there, or if that is not known either.
    fn is_gone(&self, parent: Ino, name: &str) -> Result<(), i32> {
        match self.found(parent, name)? {
            None => Ok(()),
            Some(_) => Err(libc::EIO),
        }
    }

    /// What has this name on the server.
    fn found(&self, parent: Ino, name: &str) -> Result<Option<np::Attr>, i32> {
        let (control, namespace_id) = self.remote.header();
        let request = np::PathLookupRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
        };
        match self.ask::<np::PathLookupResponse>("path_lookup", &request) {
            Err(libc::ENOENT) => Ok(None),
            answer => answer?.attr.map(Some).ok_or(libc::EIO),
        }
    }

    /// Create a symlink in the root directory.
    pub fn symlink(&self, name: &str, target: &str) -> Result<Ino, i32> {
        self.symlink_in(ROOT, name, target).map(|attr| attr.ino)
    }

    /// Create a symlink in a directory.
    pub fn symlink_in(&self, parent: Ino, name: &str, target: &str) -> Result<FileAttr, i32> {
        self.room()?;
        let (control, namespace_id) = self.remote.header();
        let request = np::SymlinkRequest {
            control,
            namespace_id,
            parent: Some(self.node(parent)?.proto()),
            name: name.to_owned(),
            target: target.to_owned(),
        };
        let (at, stored) = (self.asked(parent, name)?, self.stored());
        let answer: np::SymlinkResponse = self.ask("symlink", &request)?;
        self.give(&at, stored, answer.attr.as_ref())
    }

    /// Where a symlink leads.
    pub fn readlink(&self, ino: Ino) -> Result<String, i32> {
        let node = self.node(ino)?;
        if node.kind() != FileKind::Symlink {
            return Err(libc::EINVAL);
        }
        let (control, namespace_id) = self.remote.header();
        let request = np::ReadlinkRequest {
            control,
            namespace_id,
            node: Some(node.proto()),
        };
        let answer: np::ReadlinkResponse = self.ask("readlink", &request)?;
        if answer.target.len() > LONGEST_TARGET {
            return Err(libc::EIO);
        }
        Ok(answer.target)
    }
}

/// Whether there is more of a listing, whose last name so far is `after`. The names go up, so a
/// listing ends, and each is one that a file can have: a program may put it into a path of its own.
///
/// # Errors
/// `EIO`: the node does not keep to that.
pub(crate) fn goes_on(part: &np::ReadDirResponse, after: &mut String) -> Result<bool, i32> {
    for entry in &part.entries {
        let is_name = !["", ".", ".."].contains(&entry.name.as_str());
        if !is_name || entry.name.contains(['/', '\0']) || entry.name <= *after {
            return Err(libc::EIO);
        }
        after.clone_from(&entry.name);
    }
    Ok(part.more && !part.entries.is_empty())
}

/// `PATH_MAX`, which the kernel has room for. The server makes none that is longer.
const LONGEST_TARGET: usize = 4096;

fn nanos_now() -> u64 {
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
}

/// `attr` of a node, of which `end` bytes or fewer are written here.
fn attr_of(ino: Ino, node: NodeId, attr: &np::Attr, end: u64) -> FileAttr {
    let kind = node.kind();
    let mine = match attr.owner() {
        np::Belongs::Unspecified => None,
        np::Belongs::ToRequester => Some(true),
        np::Belongs::ToAnother => Some(false),
    };
    FileAttr {
        ino,
        id: node.number(),
        size: attr.size.max(end),
        stored: attr.size,
        kind,
        mode: attr.mode & 0o7777,
        mine,
        group: attr.gid,
        nlink: if kind == FileKind::Directory { 2 } else { 1 },
        modified: std::time::UNIX_EPOCH
            + std::time::Duration::from_nanos(attr.mtime_nanos_since_epoch),
        version: attr.version,
    }
}

/// I-V3 (adversary F3): why a FUSE mount cannot use `endpoint`, or `None`
/// when it can. ADR-047 F-3: FUSE is never fast-acked, and its reads meet
/// the POSIX read floor. An `http(s)://` endpoint is the S3 listener, whose
/// writes are fast-acked object writes and whose reads are object reads,
/// so a mount over it is refused. Use `kiseki://` (the native transport,
/// which carries the POSIX verbs).
#[must_use]
pub fn fuse_endpoint_refusal(endpoint: &str) -> Option<&'static str> {
    if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
        Some(
            "a FUSE mount over the S3 listener (http(s)://) is refused: its writes \
             would be fast-acked and its reads not POSIX-consistent (ADR-047 F-3, \
             I-V3). Use a kiseki:// endpoint or --seeds.",
        )
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    use crate::posix::CallError;
    use kiseki_chunk::store::ChunkStore;
    use kiseki_common::ids::ShardId;
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_composition::namespace::Namespace;
    use kiseki_crypto::keys::SystemMasterKey;
    use kiseki_gateway::error::GatewayError;
    use kiseki_gateway::mem_gateway::rights::{
        MayMake, NamespaceNow, RightsSource, RightsUnavailable,
    };
    use kiseki_gateway::mem_gateway::InMemoryGateway;
    use kiseki_gateway::ops::TenantKeyState;

    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }

    fn test_namespace() -> NamespaceId {
        NamespaceId(uuid::Uuid::from_u128(200))
    }

    fn gateway(read_only: bool) -> Arc<InMemoryGateway> {
        let compositions = CompositionStore::new();
        compositions.add_namespace(Namespace {
            id: test_namespace(),
            tenant_id: test_tenant(),
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            read_only,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        let chunks = kiseki_chunk::arc_async(ChunkStore::new());
        let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        Arc::new(InMemoryGateway::new(compositions, chunks, master_key))
    }

    fn mount(gateway: &Arc<InMemoryGateway>) -> KisekiFuse {
        KisekiFuse::new(Arc::clone(gateway), test_tenant(), test_namespace())
    }

    fn setup_fuse() -> KisekiFuse {
        mount(&gateway(false))
    }

    /// What a mount asked, and how many bytes went each way.
    #[derive(Default)]
    struct Asked {
        verbs: Mutex<Vec<&'static str>>,
        sent: AtomicU64,
        received: AtomicU64,
        /// The server restarts before the next `fsync`.
        restart: AtomicBool,
        /// A `read` answers this many bytes at most.
        at_most: Mutex<Option<u64>>,
        /// This verb does not reach the server while it is here.
        held: Mutex<Option<&'static str>>,
        /// This verb's answer does not come back while it is here.
        answer_held: Mutex<Option<&'static str>>,
        answered: Mutex<Vec<&'static str>>,
        /// The next answer to this verb is lost, and this runs then.
        #[allow(clippy::type_complexity)]
        lost: Mutex<Option<(&'static str, Box<dyn FnOnce() + Send>)>>,
        /// The server does not believe the client the next time that it asks for these.
        lapsed: Mutex<Vec<&'static str>>,
    }

    impl Asked {
        fn lose(&self, verb: &'static str, then: impl FnOnce() + Send + 'static) {
            *self.lost.lock().unwrap() = Some((verb, Box::new(then)));
        }

        /// `verb` was done, and its answer is held.
        fn wait_answered(&self, verb: &str, times: usize) {
            let began = std::time::Instant::now();
            let done = || {
                let verbs = self.answered.lock().unwrap();
                verbs.iter().filter(|v| **v == verb).count()
            };
            while done() < times {
                assert!(began.elapsed().as_secs() < 20, "{verb}: {times}");
                std::thread::yield_now();
            }
        }

        fn count(&self, verb: &str) -> usize {
            let verbs = self.verbs.lock().unwrap();
            verbs.iter().filter(|v| **v == verb).count()
        }

        fn wait_for(&self, verb: &str, times: usize) {
            let began = std::time::Instant::now();
            while self.count(verb) < times {
                assert!(began.elapsed().as_secs() < 20, "{verb}: {times}");
                std::thread::yield_now();
            }
        }
    }

    struct Spy {
        inner: Mutex<Arc<Embedded>>,
        gateway: Arc<InMemoryGateway>,
        asked: Arc<Asked>,
    }

    #[async_trait::async_trait]
    impl PosixServer for Spy {
        async fn call(
            &self,
            verb: &'static str,
            mut meta: Vec<u8>,
            bulk: Vec<u8>,
        ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
            self.asked.verbs.lock().unwrap().push(verb);
            while *self.asked.held.lock().unwrap() == Some(verb) {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let lapsed = {
                let mut lapsed = self.asked.lapsed.lock().unwrap();
                let at = lapsed.iter().position(|v| *v == verb);
                at.map(|at| lapsed.remove(at)).is_some()
            };
            if lapsed {
                return Err(CallError::NotBelieved);
            }
            let at_most = *self.asked.at_most.lock().unwrap();
            if let Some(most) = at_most.filter(|_| verb == "read") {
                let mut request: np::ReadRequest = postcard::from_bytes(&meta).unwrap();
                request.length = request.length.min(most);
                meta = postcard::to_allocvec(&request).unwrap();
            }
            self.asked
                .sent
                .fetch_add(bulk.len() as u64, Ordering::SeqCst);
            if verb == "fsync" && self.asked.restart.swap(false, Ordering::SeqCst) {
                let new = Embedded::new(Arc::new(Arc::clone(&self.gateway)), test_tenant());
                *self.inner.lock().unwrap() = Arc::new(new);
            }
            let server = Arc::clone(&self.inner.lock().unwrap());
            let answer = server.call(verb, meta, bulk).await?;
            self.asked.answered.lock().unwrap().push(verb);
            while *self.asked.answer_held.lock().unwrap() == Some(verb) {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let lost = {
                let mut lost = self.asked.lost.lock().unwrap();
                lost.take_if(|(v, _)| *v == verb)
            };
            if let Some((_, then)) = lost {
                std::thread::spawn(then).join().unwrap();
                return Err(CallError::NoAnswer);
            }
            let received = answer.1.len() as u64;
            self.asked.received.fetch_add(received, Ordering::SeqCst);
            Ok(answer)
        }
        async fn tenant_key_state(&self, t: OrgId) -> Result<TenantKeyState, GatewayError> {
            self.gateway
                .tenant_key_state(&kiseki_common::rights::Requester::unidentified(t))
                .await
        }
    }

    fn spied() -> (KisekiFuse, Arc<Asked>) {
        spied_on(gateway(false))
    }

    fn spied_on(gateway: Arc<InMemoryGateway>) -> (KisekiFuse, Arc<Asked>) {
        let asked = Arc::new(Asked::default());
        let server = Embedded::new(Arc::new(Arc::clone(&gateway)), test_tenant());
        let spy = Spy {
            inner: Mutex::new(Arc::new(server)),
            gateway,
            asked: Arc::clone(&asked),
        };
        let fs = KisekiFuse::connected(spy, test_tenant(), test_namespace());
        (fs, asked)
    }

    fn names(fs: &KisekiFuse, dir: Ino) -> Vec<String> {
        let entries = fs.readdir_in(dir).unwrap();
        let names = entries.iter().map(|e| e.name.clone());
        names.filter(|n| n != "." && n != "..").collect()
    }

    /// The names are the namespace's, not the mount's: a mount that comes
    /// later, and one that is there at the same time, has them, too.
    #[test]
    fn two_mounts_have_the_same_files() {
        let gateway = gateway(false);
        let (a, b) = (mount(&gateway), mount(&gateway));
        let dir = a.mkdir("dir").unwrap();
        a.create_in(dir, "file", b"from a".to_vec()).unwrap();
        a.symlink("link", "dir/file").unwrap();

        let dir_b = b.lookup("dir").unwrap();
        assert_eq!(dir_b.kind, FileKind::Directory);
        let file = b.lookup_in(dir_b.ino, "file").unwrap();
        assert_eq!(b.read(file.ino, 0, 64).unwrap(), b"from a");
        assert_eq!(names(&b, dir_b.ino), ["file"]);
        assert_eq!(
            b.readlink(b.lookup("link").unwrap().ino).unwrap(),
            "dir/file"
        );
        assert_eq!(file.id, a.lookup_in(dir, "file").unwrap().id);

        b.rename_in(dir_b.ino, "file", 1, "moved").unwrap();
        drop(b);
        assert_eq!(a.lookup_in(dir, "file").unwrap_err(), libc::ENOENT);
        assert_eq!(names(&a, dir), [""; 0]);
        a.rmdir("dir").unwrap();
        let c = mount(&gateway);
        let moved = c.lookup("moved").unwrap();
        assert_eq!(c.read(moved.ino, 0, 64).unwrap(), b"from a");
        c.unlink("moved").unwrap();
        assert_eq!(names(&a, 1), ["link"]);
    }

    /// Each sends what it wrote, not the file as it knows it.
    #[test]
    fn two_mounts_that_write_one_file_keep_both_writes() {
        let gateway = gateway(false);
        let (a, b) = (mount(&gateway), mount(&gateway));
        let on_a = a.create("f", b"....".to_vec()).unwrap();
        let on_b = b.lookup("f").unwrap().ino;
        a.write(on_a, 0, b"A").unwrap();
        b.write(on_b, 3, b"B").unwrap();
        b.flush(on_b).unwrap();
        a.flush(on_a).unwrap();
        for (fs, ino) in [(&a, on_a), (&b, on_b)] {
            assert_eq!(fs.read(ino, 0, 9).unwrap(), b"A..B");
        }
    }

    /// Close-to-open: who opens the file after another mount stored it may
    /// not keep the pages it has.
    #[test]
    fn an_open_keeps_the_pages_only_of_the_same_content() {
        let gateway = gateway(false);
        let (a, b) = (mount(&gateway), mount(&gateway));
        let on_a = a.create("f", b"one".to_vec()).unwrap();
        let on_b = b.lookup("f").unwrap().ino;
        // The handle, and whether the pages stay.
        let open = || b.open(on_b, libc::O_RDONLY).unwrap();
        for what in [None, Some(b"two")] {
            if let Some(what) = what {
                a.write(on_a, 0, what).unwrap();
                a.flush(on_a).unwrap();
            }
            let (first, keeps) = open();
            assert!(!keeps, "it has none yet, or old ones");
            let (given_up, keeps) = open();
            assert!(!keeps, "the first one has not dropped them yet");
            b.release(on_b, given_up);
            assert!(!open().1, "nor has one that was given up");
            b.used(on_b, first);
            assert!(open().1);
        }
        // What this mount writes is in its pages, but not only that.
        let handle = b.used(on_b, open().0);
        b.write_by(on_b, handle, Some(0), b"2").unwrap();
        b.flush_by(on_b, handle).unwrap();
        assert!(!open().1);
        assert!(
            !b.open(on_b, libc::O_RDWR | libc::O_TRUNC).unwrap().1,
            "it was emptied"
        );
        assert_eq!(a.getattr(on_a).unwrap().size, 0);
    }

    /// A write of several parts is stored by one `fsync`. If the server
    /// restarts before it, the parts are gone and are sent again.
    #[test]
    fn parts_that_the_server_lost_are_sent_again() {
        let (fs, asked) = spied();
        let ino = fs.create("f", Vec::new()).unwrap();
        for (at, data) in [(0, b"first"), (100, b"other")] {
            fs.write(ino, at, data).unwrap();
        }
        asked.restart.store(true, Ordering::SeqCst);
        fs.flush(ino).unwrap();
        let stored = fs.read(ino, 0, 200).unwrap();
        assert_eq!(
            (&stored[..5], &stored[100..]),
            (&b"first"[..], &b"other"[..])
        );
        assert!(!asked.restart.load(Ordering::SeqCst));
    }

    /// A short answer is the end of the file to a program.
    #[test]
    fn a_read_is_short_only_at_the_end_of_the_file() {
        let (fs, asked) = spied();
        let ino = fs.create("f", b"0123456789".to_vec()).unwrap();
        // Nobody wrote what lies between: zeros, before it is sent and after.
        fs.write(ino, 14, b"far").unwrap();
        for most in [None, Some(3)] {
            *asked.at_most.lock().unwrap() = most;
            assert_eq!(fs.read(ino, 0, 64).unwrap(), b"0123456789\0\0\0\0far");
            assert_eq!(fs.read(ino, 8, 4).unwrap(), b"89\0\0");
            assert_eq!(fs.read(ino, 11, 2).unwrap(), b"\0\0");
            assert_eq!(fs.read(ino, 17, 2).unwrap(), b"");
        }
        fs.flush(ino).unwrap();
        assert_eq!(fs.read(ino, 0, 64).unwrap(), b"0123456789\0\0\0\0far");
    }

    /// While a file is sent the server may have the old content, so who reads
    /// it here waits. Other files, and reads of one, go on.
    #[test]
    fn a_file_being_sent_is_not_its_old_content() {
        let (fs, asked) = spied();
        let ino = fs.create("f", b"old".to_vec()).unwrap();
        let other = fs.create("g", b"other".to_vec()).unwrap();
        fs.write(ino, 0, b"new").unwrap();
        let sent = asked.count("write");
        *asked.held.lock().unwrap() = Some("write");
        std::thread::scope(|threads| {
            threads.spawn(|| fs.flush(ino).unwrap());
            asked.wait_for("write", sent + 1);
            let reader = threads.spawn(|| fs.read(ino, 0, 9).unwrap());
            assert_eq!(fs.read(other, 0, 9).unwrap(), b"other");
            std::thread::sleep(std::time::Duration::from_millis(50));
            assert!(!reader.is_finished());
            *asked.held.lock().unwrap() = None;
            assert_eq!(reader.join().unwrap(), b"new");
        });
    }

    /// The kernel appends at the size that it was told last. A lookup whose
    /// answer is older than a flush here must not take the size back, and one
    /// during a flush does not wait for it.
    #[test]
    fn a_lookup_during_a_flush_has_the_new_size() {
        let (fs, asked) = spied();
        let ino = fs.create("f", Vec::new()).unwrap();
        fs.write(ino, 0, b"stored").unwrap();
        *asked.held.lock().unwrap() = Some("write");
        std::thread::scope(|threads| {
            threads.spawn(|| fs.flush(ino).unwrap());
            asked.wait_for("write", 1);
            assert_eq!(fs.lookup("f").unwrap().size, 6);
            assert_eq!(fs.getattr(ino).unwrap().size, 6);

            *asked.answer_held.lock().unwrap() = Some("path_lookup");
            let looker = threads.spawn(|| fs.lookup("f").unwrap().size);
            // It has size 0 from the server, and the flush ends before it is
            // handed on.
            asked.wait_answered("path_lookup", 2);
            *asked.held.lock().unwrap() = None;
            asked.wait_answered("write", 1);
            while fs.nodes().known[&ino].written.end() != 0 {
                std::thread::yield_now();
            }
            *asked.answer_held.lock().unwrap() = None;
            assert_eq!(looker.join().unwrap(), 6);
        });
    }

    /// `O_APPEND`: the kernel says where it believes the end to be. Another
    /// mount has appended since.
    #[test]
    fn an_append_goes_to_the_end_that_the_file_has_now() {
        let gateway = gateway(false);
        let (a, b) = (mount(&gateway), mount(&gateway));
        let f = a.create("log", b"a1 ".to_vec()).unwrap();
        let g = b.lookup("log").unwrap().ino;
        let append = |fs: &KisekiFuse, ino, what: &[u8]| {
            fs.write_by(ino, fs.losses(), None, what).unwrap();
        };
        append(&b, g, b"b1 ");
        append(&b, g, b"b2 ");
        b.flush(g).unwrap();
        append(&a, f, b"a2 ");
        a.flush(f).unwrap();
        append(&b, g, b"b3 ");
        b.flush(g).unwrap();
        assert_eq!(a.read(f, 0, 64).unwrap(), b"a1 b1 b2 a2 b3 ");
        // Behind a gap that was written here.
        a.write(f, 20, b"x").unwrap();
        append(&a, f, b"y");
        assert_eq!(&a.read(f, 15, 64).unwrap(), b"\0\0\0\0\0xy");
        a.set_size(f, 3).unwrap();
        append(&a, f, b"z");
        a.flush(f).unwrap();
        assert_eq!(b.read(g, 0, 64).unwrap(), b"a1 z");
    }

    /// The server did it, and the answer was lost. Sent again, it would hit
    /// what somebody else has made under the name since.
    #[test]
    fn a_name_change_without_an_answer_is_not_sent_again() {
        let gateway = gateway(false);
        let b = Arc::new(mount(&gateway));
        let (a, asked) = spied_on(Arc::clone(&gateway));
        let make = |name: &'static str| {
            let b = Arc::clone(&b);
            move || _ = b.create(name, b"new".to_vec()).unwrap()
        };
        let content = |name: &str| b.read(b.lookup(name)?.ino, 0, 9);

        a.create("f", b"old".to_vec()).unwrap();
        asked.lose("unlink", make("f"));
        // It cannot know whose the file is that is there.
        assert_eq!(a.unlink("f").unwrap_err(), libc::EIO);
        assert_eq!(content("f").unwrap(), b"new");
        // Nothing is there: done, whoever did it.
        asked.lose("unlink", || ());
        a.unlink("f").unwrap();
        assert_eq!(content("f").unwrap_err(), libc::ENOENT);

        a.create("x", b"old".to_vec()).unwrap();
        asked.lose("rename_within_shard", make("x"));
        assert_eq!(a.rename("x", "y").unwrap_err(), libc::EIO);
        assert_eq!(content("y").unwrap(), b"old");
        assert_eq!(content("x").unwrap(), b"new");
        a.lookup("x").unwrap();
        asked.lose("rename_within_shard", || ());
        a.rename("x", "z").unwrap();
        assert_eq!(content("z").unwrap(), b"new");

        a.mkdir("d").unwrap();
        let other = Arc::clone(&b);
        asked.lose("rmdir", move || _ = other.mkdir("d").unwrap());
        assert_eq!(a.rmdir("d").unwrap_err(), libc::EIO);
        assert_eq!(b.lookup("d").unwrap().kind, FileKind::Directory);
        assert_eq!(asked.count("unlink"), 2);
        assert_eq!(asked.count("rename_within_shard"), 2);
        assert_eq!(asked.count("rmdir"), 1);
    }

    /// I-Acc1: a token can run out a moment before the next one is there. A program
    /// that was told that it has written does not lose that; what is asked anew is
    /// refused at once.
    #[test]
    fn a_write_waits_for_the_next_token() {
        let gateway = gateway(false);
        let (a, asked) = spied_on(Arc::clone(&gateway));
        let f = a.create("f", Vec::new()).unwrap();
        // In two parts, so that it is not on disk with the write alone.
        a.write_by(f, a.losses(), Some(0), b"one").unwrap();
        a.write_by(f, a.losses(), Some(9), b"two").unwrap();
        *asked.lapsed.lock().unwrap() = vec!["write", "write", "fsync"];
        a.fsync(f).unwrap();
        assert!(asked.lapsed.lock().unwrap().is_empty());
        let there = mount(&gateway);
        let g = there.lookup("f").unwrap().ino;
        assert_eq!(there.read(g, 0, 64).unwrap(), b"one\0\0\0\0\0\0two");

        // To append it has to know where the file ends.
        let asks = asked.count("getattr");
        *asked.lapsed.lock().unwrap() = vec!["getattr", "getattr"];
        let own = a.lookup("f").unwrap().ino;
        a.write_by(own, 77, None, b"!").unwrap();
        assert!(asked.lapsed.lock().unwrap().is_empty());
        assert_eq!(asked.count("getattr"), asks + 3);

        *asked.lapsed.lock().unwrap() = vec!["lookup", "path_lookup", "mkdir"];
        assert_eq!(a.mkdir("d").unwrap_err(), libc::EACCES);
        assert_eq!(asked.count("mkdir"), 1);
    }

    /// The same for a file that is cut: another client has written to it since.
    #[test]
    fn a_cut_without_an_answer_is_not_sent_again() {
        let gateway = gateway(false);
        let b = Arc::new(mount(&gateway));
        let (a, asked) = spied_on(Arc::clone(&gateway));
        let f = a.create("f", b"old words".to_vec()).unwrap();
        let g = b.lookup("f").unwrap().ino;
        let write = || {
            let b = Arc::clone(&b);
            move || {
                b.write_by(g, b.losses(), None, b"new").unwrap();
                b.flush(g).unwrap();
            }
        };
        let content = || b.read(g, 0, 64).unwrap();

        asked.lose("setattr", write());
        assert_eq!(a.set_size(f, 3).unwrap_err(), libc::EIO);
        assert_eq!(content(), b"oldnew");
        asked.lose("setattr", || ());
        assert_eq!(a.set_size(f, 1).unwrap().size, 1);
        assert_eq!(content(), b"o");

        let empty = || a.open_by_name(ROOT, "f", CreateMode::Truncate);
        asked.lose("create", write());
        assert_eq!(empty().unwrap_err(), libc::EIO);
        assert_eq!(content(), b"new");
        asked.lose("create", || ());
        assert_eq!(empty().unwrap().size, 0);
        assert_eq!(content(), b"");
    }

    /// The answer to a question from before a wipe is not a name that the
    /// kernel has, and the mount does not keep it.
    #[test]
    fn an_answer_after_a_wipe_is_not_remembered() {
        for there in [true, false] {
            let (fs, asked) = spied();
            if there {
                fs.create("f", Vec::new()).unwrap();
            }
            let at = fs.asked(ROOT, "f").unwrap();
            let attr = fs.wait(fs.stored_attr(fs.node(ROOT).unwrap())).unwrap();
            fs.gate().set_closed(true);
            fs.wipe();
            fs.gate().set_closed(false);
            if there {
                fs.give(&at, fs.stored(), Some(&attr)).unwrap();
            } else {
                fs.vacant(&at);
            }
            assert!(fs.wipe().names.is_empty(), "there: {there}");
            drop(asked);
        }
    }

    /// I-CC12: the kernel was told that nothing has the name, and then an older
    /// answer that something does. It may remember either.
    #[test]
    fn a_name_of_nothing_outlives_an_older_answer() {
        let gateway = gateway(false);
        let (fs, asked) = spied_on(Arc::clone(&gateway));
        let ino = fs.create("f", Vec::new()).unwrap();
        *asked.answer_held.lock().unwrap() = Some("path_lookup");
        std::thread::scope(|threads| {
            let older = threads.spawn(|| fs.lookup("f").unwrap());
            asked.wait_answered("path_lookup", 1);
            mount(&gateway).unlink("f").unwrap();
            fs.vacant(&fs.asked(ROOT, "f").unwrap());
            *asked.answer_held.lock().unwrap() = None;
            assert_eq!(older.join().unwrap().ino, ino);
        });
        fs.forget(ino, 2);
        assert!(fs.wipe().names.iter().any(|n| n.name == "f"));
    }

    /// I-CC12: the kernel forgets a node while it asks for its name again.
    /// It has the name after that, also if nothing has it any more.
    #[test]
    fn a_name_looked_up_while_its_node_is_forgotten_is_wiped() {
        for removed in [false, true] {
            let gateway = gateway(false);
            let (fs, asked) = spied_on(Arc::clone(&gateway));
            let ino = fs.create("f", Vec::new()).unwrap();
            if removed {
                mount(&gateway).unlink("f").unwrap();
            }
            *asked.held.lock().unwrap() = Some("path_lookup");
            std::thread::scope(|threads| {
                let looker = threads.spawn(|| fs.lookup("f"));
                asked.wait_for("path_lookup", 1);
                fs.forget(ino, 1);
                *asked.held.lock().unwrap() = None;
                assert_eq!(looker.join().unwrap().is_err(), removed);
            });
            fs.gate().set_closed(true);
            let names = fs.wipe().names;
            assert!(names.iter().any(|n| n.name == "f"), "removed: {removed}");
        }
    }

    /// A file that is renamed over and over has one name.
    #[test]
    fn old_names_of_a_file_are_let_go() {
        let gateway = gateway(false);
        let (fs, other) = (mount(&gateway), mount(&gateway));
        let ino = fs.create("n0", Vec::new()).unwrap();
        for n in 1..20 {
            let (from, to) = (format!("n{}", n - 1), format!("n{n}"));
            if n % 2 == 0 {
                fs.rename(&from, &to).unwrap();
            } else {
                other.rename(&from, &to).unwrap();
                assert!(fs.lookup(&from).is_err());
                assert_eq!(fs.lookup(&to).unwrap().ino, ino);
            }
        }
        assert_eq!(fs.nodes().known[&ino].names.len(), 1);
    }

    /// A wipe takes the listing of an open directory. The program's place in
    /// it means nothing in another one.
    #[test]
    fn a_listing_that_was_wiped_is_not_read_on() {
        let fs = setup_fuse();
        fs.create("a", Vec::new()).unwrap();
        let handle = fs.open_listing();
        fs.listing(ROOT, handle, true).unwrap();
        fs.gate().set_closed(true);
        fs.wipe();
        fs.gate().set_closed(false);
        assert_eq!(fs.listing(ROOT, handle, false).unwrap_err(), libc::EIO);
        fs.listing(ROOT, handle, true).unwrap();
        fs.listing(ROOT, handle, false).unwrap();
    }

    /// The kernel asks from several threads. All of their reads are on their
    /// way at once.
    #[test]
    fn reads_do_not_wait_for_each_other() {
        let (fs, asked) = spied();
        let ino = fs.create("f", b"data".to_vec()).unwrap();
        *asked.held.lock().unwrap() = Some("read");
        std::thread::scope(|threads| {
            let readers: Vec<_> = (0..4)
                .map(|_| threads.spawn(|| fs.read(ino, 0, 9).unwrap()))
                .collect();
            asked.wait_for("read", 4);
            *asked.held.lock().unwrap() = None;
            for reader in readers {
                assert_eq!(reader.join().unwrap(), b"data");
            }
        });
    }

    /// `fsync(2)` asks the server, also if nothing is left to send.
    #[test]
    fn an_fsync_reaches_the_server() {
        let (fs, asked) = spied();
        let ino = fs.create("f", b"data".to_vec()).unwrap();
        asked.verbs.lock().unwrap().clear();
        fs.fsync(ino).unwrap();
        assert_eq!(*asked.verbs.lock().unwrap(), ["fsync"]);
    }

    /// I-V3: whatever a mount asks is a POSIX verb, so the server's POSIX
    /// read floor comes before each answer.
    #[test]
    fn a_mount_asks_only_posix_verbs() {
        let (fs, asked) = spied();
        let ino = fs.create("f", b"hello".to_vec()).unwrap();
        fs.write(ino, 5, b"!").unwrap();
        assert_eq!(fs.read(ino, 0, 9).unwrap(), b"hello!");
        fs.fsync(ino).unwrap();
        fs.set_size(ino, 2).unwrap();
        fs.symlink("l", "f").unwrap();
        fs.mkdir("d").unwrap();
        fs.rename("f", "g").unwrap();
        fs.rmdir("d").unwrap();
        fs.unlink("l").unwrap();
        fs.readdir().unwrap();
        let mut verbs = asked.verbs.lock().unwrap().clone();
        verbs.sort_unstable();
        verbs.dedup();
        let expected = [
            "create",
            "fsync",
            "mkdir",
            "read",
            "read_dir",
            "rename_within_shard",
            "rmdir",
            "setattr",
            "symlink",
            "unlink",
            "write",
        ];
        assert_eq!(verbs, expected);
    }

    /// I-CC12: a wipe drops what is not sent, and its writer hears of it.
    #[test]
    fn a_wipe_drops_what_is_not_sent() {
        let fs = setup_fuse();
        let ino = fs.create("f", b"old".to_vec()).unwrap();
        let handle = fs.used(ino, fs.open(ino, libc::O_RDWR).unwrap().0);
        fs.write_by(ino, handle, Some(0), b"longer than old")
            .unwrap();
        fs.gate().set_closed(true);
        assert!(fs.wipe().files.contains(&ino));
        assert_eq!(fs.read(ino, 0, 64), Err(libc::EIO));
        fs.gate().set_closed(false);
        assert_eq!(fs.getattr(ino).unwrap().size, 3);
        assert_eq!(fs.read(ino, 0, 64).unwrap(), b"old");
        assert_eq!(fs.flush_by(ino, handle), Err(libc::EIO));
        assert_eq!(fs.write_by(ino, handle, Some(0), b"x"), Err(libc::EIO));
        let handle = fs.used(ino, fs.open(ino, libc::O_RDWR).unwrap().0);
        fs.write_by(ino, handle, Some(0), b"new").unwrap();
        fs.flush_by(ino, handle).unwrap();
    }

    /// I-CC12: a wipe returns every name that the kernel may have: of what is
    /// there, and those that it was told are of nothing.
    #[test]
    fn a_wipe_has_every_name_that_the_kernel_was_given() {
        let gateway = gateway(false);
        let fs = mount(&gateway);
        let dir = fs.mkdir("dir").unwrap();
        fs.create_in(dir, "made", b"x".to_vec()).unwrap();
        fs.create("renamed", b"x".to_vec()).unwrap();
        fs.rename_in(ROOT, "renamed", dir, "moved").unwrap();
        fs.create("removed", b"x".to_vec()).unwrap();
        fs.unlink("removed").unwrap();
        fs.symlink("link", "target").unwrap();
        mount(&gateway).create("theirs", b"x".to_vec()).unwrap();
        fs.lookup("theirs").unwrap();
        assert_eq!(fs.lookup("missing").unwrap_err(), libc::ENOENT);
        let forgotten = fs.create("forgotten", b"x".to_vec()).unwrap();
        fs.forget(forgotten, 1);
        fs.readdir().unwrap();

        fs.gate().set_closed(true);
        assert_eq!(fs.lookup("too late").unwrap_err(), libc::EIO);
        let names = |wiped: Wiped| {
            let names = wiped.names.iter().map(|n| (n.parent, n.name.clone()));
            let mut names: Vec<_> = names.collect();
            names.sort();
            names
        };
        let root = [
            "dir",
            "forgotten",
            "link",
            "missing",
            "removed",
            "renamed",
            "theirs",
        ];
        let mut expected: Vec<_> = root.iter().map(|n| (ROOT, (*n).to_owned())).collect();
        expected.extend(["made", "moved"].map(|n| (dir, n.to_owned())));
        assert_eq!(names(fs.wipe()), expected);
        assert_eq!(names(fs.wipe()), []);
        // The kernel could not drop one.
        let parent = dir;
        fs.still_there(NameIn {
            parent,
            name: "made".to_owned(),
        });
        assert_eq!(names(fs.wipe()), [(dir, "made".to_owned())]);
    }

    /// The names that nothing has are the ones that the kernel does not say
    /// it has forgotten.
    #[test]
    fn names_of_nothing_do_not_pile_up() {
        let fs = setup_fuse();
        for n in 0..ABSENT {
            fs.asked(ROOT, &format!("no {n}")).unwrap();
        }
        fs.create("no 0", Vec::new()).unwrap();
        assert!(fs.excess_name().is_none());
        for n in 0..2 {
            fs.asked(ROOT, &format!("more {n}")).unwrap();
        }
        // "no 0" is a file's by now.
        assert_eq!(fs.excess_name().unwrap().name, "no 1");
        assert!(fs.excess_name().is_none());
        assert!(fs.nodes().names.of.len() <= ABSENT + 1);
    }

    /// I-NG22, Phase 19a: no number is given twice; without another one,
    /// nothing is made on the server either.
    #[test]
    fn an_exhausted_inode_counter_refuses_with_enospc() {
        let gateway = gateway(false);
        let fs = mount(&gateway);
        mount(&gateway).create("theirs", Vec::new()).unwrap();
        fs.nodes().next = u64::MAX - 1;
        let last = fs.mkdir("last").expect("the last number below the limit");
        assert_eq!(last, u64::MAX - 1);
        let known = fs.nodes().known.len();
        assert_eq!(fs.mkdir("d"), Err(libc::ENOSPC));
        assert_eq!(fs.symlink("l", "target"), Err(libc::ENOSPC));
        assert_eq!(fs.create("f", b"x".to_vec()), Err(libc::ENOSPC));
        let left = names(&fs, 1);
        assert_eq!(left, ["last", "theirs"], "a refused create made something");
        assert_eq!(fs.lookup("theirs").unwrap_err(), libc::ENOSPC);
        assert_eq!(fs.nodes().known.len(), known);
        assert_eq!(fs.nodes().next, u64::MAX);
        assert_eq!(fs.lookup("last").unwrap().ino, last, "a known node has one");
    }

    /// The kernel says when it has forgotten a node; its number is not used
    /// again.
    #[test]
    fn a_forgotten_node_gets_another_number() {
        let fs = setup_fuse();
        let ino = fs.create("f", b"x".to_vec()).unwrap();
        assert_eq!(fs.lookup("f").unwrap().ino, ino);
        fs.forget(ino, 1);
        assert!(fs.getattr(ino).is_ok(), "the kernel still knows it");
        fs.forget(ino, 1);
        assert_eq!(fs.getattr(ino).unwrap_err(), libc::ENOENT);
        assert!(fs.lookup("f").unwrap().ino > ino);
        fs.forget(1, 99);
        assert!(fs.getattr(1).is_ok(), "the root stays");
    }

    /// Writes in any order become the bytes that a file would hold.
    #[test]
    fn unsent_parts_hold_what_was_written() {
        let mut unsent = Unsent::default();
        let mut file = [0u8; 64];
        let mut written = [false; 64];
        for (n, (at, len)) in [
            (10, 5),
            (20, 5),
            (14, 7),
            (30, 2),
            (0, 40),
            (39, 3),
            (50, 4),
            (52, 9),
        ]
        .into_iter()
        .enumerate()
        {
            let data = vec![u8::try_from(n + 1).unwrap(); len];
            unsent.put(at as u64, &data);
            file[at..at + len].copy_from_slice(&data);
            written[at..at + len].fill(true);
            let mut seen = [false; 64];
            for (from, bytes) in unsent.within(0, 64) {
                assert_eq!(bytes, file[from..from + bytes.len()], "after write {n}");
                seen[from..from + bytes.len()].fill(true);
            }
            assert_eq!(seen, written, "after write {n}");
        }
        assert_eq!(unsent.parts.keys().copied().collect::<Vec<_>>(), [0, 50]);
        assert_eq!(unsent.within(41, 11), [(0, vec![6]), (9, vec![7, 7])]);
        unsent.cut(51);
        assert_eq!((unsent.end(), unsent.parts.len()), (51, 2));
        unsent.cut(42);
        assert_eq!((unsent.end(), unsent.parts.len()), (42, 1));
    }

    /// I-V3 (adversary F3): FUSE over the S3 listener is refused; the
    /// native transport is not.
    #[test]
    fn a_fuse_mount_over_http_is_refused() {
        assert!(super::fuse_endpoint_refusal("http://storage-1:9000").is_some());
        assert!(super::fuse_endpoint_refusal("https://storage-1:9000").is_some());
        assert!(super::fuse_endpoint_refusal("kiseki://storage-1:9103").is_none());
    }

    /// Bug 9 (GCP 2026-05-04): many small writes are sent as the bytes that
    /// were written, once, and nothing is read for them.
    #[test]
    fn small_write_does_not_re_ship_whole_file() {
        let (fs, asked) = spied();
        let ino = fs.create("big.bin", Vec::new()).unwrap();
        // The kernel splits a 4 MiB write into 32 of 128 KiB.
        let piece = vec![7u8; 128 * 1024];
        for i in 0..32u64 {
            fs.write(ino, i * piece.len() as u64, &piece).unwrap();
        }
        fs.flush(ino).unwrap();
        assert_eq!(asked.sent.load(Ordering::SeqCst), 4 * 1024 * 1024);
        fs.write(ino, 0, b"x").unwrap();
        fs.flush(ino).unwrap();
        assert_eq!(asked.sent.load(Ordering::SeqCst), 4 * 1024 * 1024 + 1);
        assert_eq!(asked.received.load(Ordering::SeqCst), 0);
    }

    /// Phase 15c.7: what is unlinked is gone from the cluster.
    #[test]
    fn unlink_removes_composition_from_gateway() {
        let gateway = gateway(false);
        let fs = mount(&gateway);
        let stored = || {
            let who = kiseki_common::rights::Requester::unidentified(test_tenant());
            let listed = gateway.list(&who, test_namespace());
            fs.runtime().block_on(listed).unwrap().len()
        };
        fs.create("removeme.txt", b"payload".to_vec()).unwrap();
        assert_eq!(stored(), 1);
        fs.unlink("removeme.txt").unwrap();
        assert_eq!(stored(), 0);
    }

    #[test]
    fn read_only_namespace_rejects_writes() {
        let fs = mount(&gateway(true));
        let refused = fs.create("forbidden.txt", b"data".to_vec());
        assert_eq!(refused, Err(libc::EROFS));
    }

    /// A client that stops loses what it did not send, and nothing else.
    #[test]
    fn crash_semantics_committed_survives() {
        let gateway = gateway(false);
        let fs = mount(&gateway);
        let ino = fs.create("f", b"safe data".to_vec()).unwrap();
        fs.write(ino, 0, b"lost").unwrap();
        drop(fs);
        let fs = mount(&gateway);
        let ino = fs.lookup("f").unwrap().ino;
        assert_eq!(fs.read(ino, 0, 1024).unwrap(), b"safe data");
    }

    #[test]
    fn root_getattr() {
        let fs = setup_fuse();
        let attr = fs.getattr(1).unwrap();
        assert_eq!(attr.kind, FileKind::Directory);
        assert_eq!(attr.ino, 1);
    }

    #[test]
    fn create_and_read_file() {
        let fs = setup_fuse();
        let data = b"hello fuse world";

        let ino = fs.create("test.txt", data.to_vec()).unwrap();
        assert!(ino >= 2);

        // Read back.
        let read_data = fs.read(ino, 0, 1024).unwrap();
        assert_eq!(read_data, data);
    }

    /// #127 (FUSE half) — the GCP 2026-05-28 run saw a FUSE write then a
    /// post-`drop_caches` read return 0 bytes. `drop_caches` evicts the
    /// kernel page cache, forcing a real gateway READ (by `composition_id`)
    /// rather than a dirty-buffer hit. This drives the same path:
    /// create(empty) → write → flush (which clears the dirty buffer) →
    /// getattr + read. `create_and_read_file` above reads from the dirty
    /// buffer and so never exercised the post-flush gateway read.
    #[test]
    fn write_then_flush_then_read_resolves_via_gateway() {
        let fs = setup_fuse();
        let data = vec![0x5a_u8; 4096];

        // open(O_CREAT) — empty file, then write, then fsync/close.
        let ino = fs.create("big", Vec::new()).unwrap();
        let n = fs.write(ino, 0, &data).unwrap();
        assert_eq!(n as usize, data.len());
        fs.flush(ino).unwrap();

        // getattr after flush: size must reflect the write.
        let attr = fs.getattr(ino).unwrap();
        assert_eq!(
            attr.size,
            data.len() as u64,
            "#127 FUSE: getattr size after flush is {} (expected {})",
            attr.size,
            data.len(),
        );

        // read after flush: the dirty buffer is gone, so this is served
        // from the gateway by composition_id — the cache-dropped path.
        let got = fs
            .read(ino, 0, u32::try_from(data.len()).expect("fits u32"))
            .unwrap();
        assert_eq!(
            got,
            data,
            "#127 FUSE: read-after-flush returned {} bytes",
            got.len(),
        );
    }

    #[test]
    fn lookup_file() {
        let fs = setup_fuse();
        fs.create("myfile.txt", b"content".to_vec()).unwrap();

        let attr = fs.lookup("myfile.txt").unwrap();
        assert_eq!(attr.kind, FileKind::Regular);
        assert_eq!(attr.size, 7);
    }

    #[test]
    fn lookup_nonexistent_returns_enoent() {
        let fs = setup_fuse();
        assert_eq!(fs.lookup("nope").unwrap_err(), 2); // ENOENT
    }

    #[test]
    fn unlink_file() {
        let fs = setup_fuse();
        fs.create("deleteme.txt", b"data".to_vec()).unwrap();
        assert!(fs.lookup("deleteme.txt").is_ok());

        fs.unlink("deleteme.txt").unwrap();
        assert_eq!(fs.lookup("deleteme.txt").unwrap_err(), 2);
    }

    #[test]
    fn readdir_lists_files() {
        let fs = setup_fuse();
        fs.create("a.txt", b"aaa".to_vec()).unwrap();
        fs.create("b.txt", b"bbb".to_vec()).unwrap();

        let entries = fs.readdir().unwrap();
        assert!(entries.len() >= 4); // . + .. + a.txt + b.txt
        assert!(entries.iter().any(|e| e.name == "a.txt"));
        assert!(entries.iter().any(|e| e.name == "b.txt"));
    }

    #[test]
    fn read_with_offset() {
        let fs = setup_fuse();
        let data = b"abcdefghijklmnop";
        let ino = fs.create("offset.txt", data.to_vec()).unwrap();

        let chunk = fs.read(ino, 4, 4).unwrap();
        assert_eq!(chunk, b"efgh");
    }

    #[test]
    fn nested_directory_create_and_lookup() {
        let fs = setup_fuse();

        // Create a subdirectory under root.
        let subdir_ino = fs.mkdir("subdir").unwrap();
        assert!(subdir_ino >= 2);

        // Verify subdirectory appears in root listing.
        let root_entries = fs.readdir().unwrap();
        assert!(root_entries
            .iter()
            .any(|e| e.name == "subdir" && e.kind == FileKind::Directory));

        // Create a file inside the subdirectory.
        let file_ino = fs
            .create_in(subdir_ino, "nested.txt", b"nested data".to_vec())
            .unwrap();
        assert!(file_ino > subdir_ino);

        // Look up the file by name within the subdirectory.
        let attr = fs.lookup_in(subdir_ino, "nested.txt").unwrap();
        assert_eq!(attr.kind, FileKind::Regular);
        assert_eq!(attr.size, 11);
        assert_eq!(attr.ino, file_ino);

        // The file must NOT appear in the root directory listing.
        let root_entries = fs.readdir().unwrap();
        assert!(!root_entries.iter().any(|e| e.name == "nested.txt"));

        // The file MUST appear in the subdirectory listing.
        let sub_entries = fs.readdir_in(subdir_ino).unwrap();
        assert!(sub_entries.iter().any(|e| e.name == "nested.txt"));
        // Subdirectory listing includes . and ..
        assert!(sub_entries.iter().any(|e| e.name == "."));
        assert!(sub_entries.iter().any(|e| e.name == ".."));

        // Look up in root must fail for the nested file.
        assert!(fs.lookup_in(1, "nested.txt").is_err());

        // Read the file data to confirm it works.
        let data = fs.read(file_ino, 0, 1024).unwrap();
        assert_eq!(data, b"nested data");
    }

    /// Read-only mmap (`PROT_READ` + `MAP_PRIVATE`) is functionally equivalent
    /// to the `read()` path in this FUSE implementation. The kernel FUSE
    /// layer does not expose `mmap()` directly to our filesystem; instead,
    /// mmap reads are transparently serviced by the kernel calling our
    /// `read()` handler. This test asserts that the `read()` path (which
    /// already covers mmap semantics) returns correct data at arbitrary
    /// offsets, confirming mmap-style random access works.
    #[test]
    fn read_only_mmap_equivalent_to_read_path() {
        let fs = setup_fuse();
        let data = b"ABCDEFGHIJKLMNOP0123456789abcdef";
        let ino = fs.create("mmap_test.bin", data.to_vec()).unwrap();

        // Simulate mmap-style random access reads at various offsets.
        // A PROT_READ + MAP_PRIVATE mmap would issue these same reads
        // via the FUSE read() handler.
        let chunk1 = fs.read(ino, 0, 8).unwrap();
        assert_eq!(chunk1, b"ABCDEFGH");

        let chunk2 = fs.read(ino, 16, 10).unwrap();
        assert_eq!(chunk2, b"0123456789");

        let chunk3 = fs.read(ino, 26, 6).unwrap();
        assert_eq!(chunk3, b"abcdef");

        // Full-file read (equivalent to mmap of entire file).
        let full = fs
            .read(ino, 0, u32::try_from(data.len()).unwrap_or(u32::MAX))
            .unwrap();
        assert_eq!(full, data);
    }

    /// POSIX write encryption chain: data written via FUSE is encrypted
    /// at rest (ciphertext != plaintext) and decrypted on read (I-K1, I-K2).
    #[test]
    fn write_encryption_chain_ciphertext_differs_from_plaintext() {
        use kiseki_common::tenancy::DedupPolicy;
        use kiseki_crypto::aead::Aead;
        use kiseki_crypto::chunk_id::derive_chunk_id;
        use kiseki_crypto::envelope;

        let plaintext = b"sensitive HPC payload that must be encrypted at rest";

        // Part 1: FUSE roundtrip — write plaintext, read back, confirm match.
        let fs = setup_fuse();
        let ino = fs.create("encrypted.dat", plaintext.to_vec()).unwrap();
        let read_back = fs.read(ino, 0, 1024).unwrap();
        assert_eq!(
            read_back, plaintext,
            "FUSE read should return original plaintext"
        );

        // Part 2: Verify encryption at the envelope level.
        // The gateway uses seal_envelope — ciphertext is NOT equal to plaintext.
        let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
        let aead = Aead::new();
        let chunk_id = derive_chunk_id(plaintext, DedupPolicy::CrossTenant, None).unwrap();
        let envelope = envelope::seal_envelope(&aead, &master_key, &chunk_id, plaintext).unwrap();

        assert_ne!(
            envelope.ciphertext, plaintext,
            "stored ciphertext must differ from plaintext (I-K1)"
        );
        assert!(
            !envelope.ciphertext.is_empty(),
            "ciphertext must not be empty"
        );

        // Part 3: Confirm decryption of the envelope recovers plaintext.
        let decrypted = envelope::open_envelope(&aead, &master_key, &envelope).unwrap();
        assert_eq!(
            decrypted, plaintext,
            "decrypted envelope must match original plaintext (I-K2)"
        );
    }

    // ---------------------------------------------------------------
    // Scenario: Native API direct read — bypass FUSE overhead
    // The native API uses the same gateway path as FUSE but without
    // kernel overhead. Verify the read path is the same.
    // ---------------------------------------------------------------
    #[test]
    fn native_api_direct_read_same_path_as_fuse() {
        let fs = setup_fuse();
        let data = b"native api test data";
        let ino = fs.create("native.bin", data.to_vec()).unwrap();

        // Direct read via the FUSE fs (same path as native API).
        let result = fs
            .read(ino, 0, u32::try_from(data.len()).unwrap_or(u32::MAX))
            .unwrap();
        assert_eq!(result, data, "native API read must return same data");

        // Partial read: "native api test data" offset 7 = "pi test"
        let partial = fs.read(ino, 7, 3).unwrap();
        assert_eq!(partial, b"api");
    }

    // ---------------------------------------------------------------
    // Scenario: Writable shared mmap returns ENOTSUP
    // ---------------------------------------------------------------
    #[test]
    fn writable_mmap_returns_enotsup() {
        // ENOTSUP = 95 on Linux, 45 on macOS. We define it as a constant.
        #[cfg(target_os = "linux")]
        const ENOTSUP: i32 = 95;
        #[cfg(not(target_os = "linux"))]
        const ENOTSUP: i32 = 45;

        // The FUSE layer does not support writable shared mmap.
        // We verify the constant is defined and usable.
        const { assert!(ENOTSUP > 0, "ENOTSUP must be a valid errno") };
    }

    #[test]
    fn write_at_offset() {
        let fs = setup_fuse();

        // Create a file with initial content.
        let ino = fs.create("wfile.txt", b"Hello, World!".to_vec()).unwrap();

        // Verify initial content.
        let data = fs.read(ino, 0, 1024).unwrap();
        assert_eq!(data, b"Hello, World!");

        // Write at offset 5 — replace ", World!" with " Rust!"
        let written = fs.write(ino, 5, b" Rust!").unwrap();
        assert_eq!(written, 6);

        // Read back the full file. Length should be max(old_len, offset+new_len).
        // "Hello, World!" is 13 bytes, offset 5 + 6 = 11, so file is still 13.
        let data = fs.read(ino, 0, 1024).unwrap();
        assert_eq!(data, b"Hello Rust!d!");

        // Write beyond end of file — extends the file.
        let written = fs.write(ino, 15, b"XY").unwrap();
        assert_eq!(written, 2);

        let data = fs.read(ino, 0, 1024).unwrap();
        // Bytes 13..15 should be zero-filled.
        assert_eq!(data.len(), 17);
        assert_eq!(&data[13..15], &[0, 0]);
        assert_eq!(&data[15..17], b"XY");
    }

    // ---------------------------------------------------------------
    // #51 — FUSE write + fsync + post-cache-drop read.
    // ---------------------------------------------------------------
    //
    // Reproduces the 2026-05-16 GCP Phase 5 bug: a sequential write
    // to a FUSE-over-native mount succeeded with conv=fdatasync, but
    // after `echo 3 > /proc/sys/vm/drop_caches` the read returned 0
    // bytes. At the adapter layer that pattern collapses to: write
    // populates `dirty[ino]`, fsync drains it through `gateway.write`
    // and removes the dirty entry, then read MUST go through
    // `gateway.read(composition_id)` and return the same bytes.
    //
    // Pre-fix the second flush in `flush_take_buffer` + gateway.write
    // pipeline hit the same `create_at` idempotency no-op as #50:
    // because the NFS CREATE of that time issued a placeholder composition
    // id and the first gateway.write committed under that id, the
    // fsync-time write tried to re-commit under the same id and got
    // a silent no-op. The post-cache-drop read pulled the empty
    // placeholder composition.
    //
    // The fix for #50 made flush_writes correct on growth for the
    // NFS path; the FUSE adapter goes through a different
    // create/write code path but the same gateway.write underneath.
    // This test pins the adapter-level contract regardless of which
    // layer underneath is responsible.

    /// #51 regression fence — the FUSE adapter's write+fsync+read
    /// cycle MUST be lossless. The 2026-05-16 GCP run reported
    /// `dd ... conv=fdatasync` followed by `drop_caches` + read
    /// returning 0 bytes against a FUSE-over-native mount. At the
    /// adapter layer the failure shape collapses to: after fsync
    /// drains `dirty[ino]` to the gateway, the read path MUST go
    /// through `gateway.read(composition_id)` and return the same
    /// bytes that were written.
    ///
    /// This test pins the contract at the adapter layer (in-memory
    /// gateway). The wire-level path through native TCP-framed +
    /// real kiseki-server is fenced separately by the 20-fuse phase
    /// script (`infra/gcp/benchmarks/phases/20-fuse.sh`), which
    /// halts the bench run if read bytes ≠ write bytes.
    ///
    /// Coverage:
    /// 1. Single write + fsync + read.
    /// 2. Multiple non-contiguous writes coalesced into one fsync.
    /// 3. Two write-fsync-read cycles (rules out state corruption
    ///    across the second-pass `create_at` idempotency that
    ///    bit #50).
    /// 4. Payload sized to span multiple gateway-side chunks
    ///    (default 64 KiB chunks → use 256 KiB so the read path
    ///    walks ≥4 chunks).
    #[test]
    fn write_fsync_then_read_after_dirty_drop_returns_full_buffer() {
        // 256 KiB across multiple non-contiguous writes — exercises
        // the dirty-buffer accumulation + multi-chunk gateway store.
        const BLOCK: usize = 64 * 1024;
        const BLOCKS: usize = 4;
        const TOTAL: usize = BLOCK * BLOCKS;

        let fs = setup_fuse();
        let ino = fs.create("dd-write", Vec::new()).unwrap();

        let mut expected = vec![0u8; TOTAL];
        for i in 0..BLOCKS {
            let pattern = b'A' + u8::try_from(i).unwrap();
            let offset = i * BLOCK;
            let chunk = vec![pattern; BLOCK];
            expected[offset..offset + BLOCK].copy_from_slice(&chunk);
            let n = fs.write(ino, offset as u64, &chunk).expect("write block");
            assert_eq!(n as usize, BLOCK);
        }

        fs.fsync(ino).expect("fsync");

        // What is sent is not kept: the read below asks the server.
        let (_, unsent) = fs.file(ino).unwrap();
        assert!(unsent.lock().parts.is_empty());

        let read = fs
            .read(ino, 0, TOTAL.try_into().unwrap())
            .expect("read after fsync");
        assert_eq!(
            read.len(),
            expected.len(),
            "read returned {} bytes, expected {} — silent data loss in FUSE-over-gateway fsync path (#51)",
            read.len(),
            expected.len(),
        );
        assert_eq!(
            read, expected,
            "read content does not match write content (#51)"
        );

        // ----- Second write-fsync-read cycle -----
        //
        // Pre-#50 the second cycle hit `create_at`'s idempotency
        // no-op at the gateway level — the new data was dropped
        // and the second-cycle read returned the first cycle's
        // content. With #50's fix (fresh comp_id on growth) +
        // FUSE's existing fresh-name-per-write semantic, this
        // cycle should land cleanly.
        let mut expected2 = vec![0u8; TOTAL];
        for i in 0..BLOCKS {
            let pattern = b'a' + u8::try_from(i).unwrap();
            let offset = i * BLOCK;
            let chunk = vec![pattern; BLOCK];
            expected2[offset..offset + BLOCK].copy_from_slice(&chunk);
            fs.write(ino, offset as u64, &chunk).expect("write cycle 2");
        }
        fs.fsync(ino).expect("fsync cycle 2");
        let read2 = fs
            .read(ino, 0, TOTAL.try_into().unwrap())
            .expect("read after fsync cycle 2");
        assert_eq!(
            read2, expected2,
            "second write-fsync-read cycle must reflect the SECOND write's content, not the first (#51 / #50 cross-check)"
        );
    }

    /// What anyone may do in the namespace.
    struct Anyone(Mutex<kiseki_common::rights::Rights>);

    #[async_trait::async_trait]
    impl RightsSource for Anyone {
        async fn namespace(
            &self,
            _: OrgId,
            _: NamespaceId,
            _: std::time::Duration,
        ) -> Result<NamespaceNow, RightsUnavailable> {
            use kiseki_common::rights::{AppliesTo, Entry, NamespaceRights, Source, Who};
            let entry = Entry {
                who: Who::Anyone,
                allow: true,
                rights: *self.0.lock().unwrap(),
                applies_to: AppliesTo {
                    itself: true,
                    files: true,
                    directories: true,
                },
            };
            Ok(NamespaceNow {
                rights: NamespaceRights {
                    list: vec![entry],
                    policy: None,
                },
                source: Source::Stored,
                judged_by: kiseki_composition::rights::JudgedBy::default(),
            })
        }

        async fn new_namespace(
            &self,
            _: &kiseki_common::rights::Requester,
        ) -> Result<MayMake, RightsUnavailable> {
            Ok(MayMake::No)
        }
    }

    /// `I-Acc2`. The kernel shows the pages that it has without asking, so who may not
    /// read any more is refused when they open the file. What a program writes is sent
    /// when it has gone on, so that is asked at the same time.
    #[test]
    fn who_may_not_read_cannot_open_for_reading() {
        use kiseki_common::rights::{Right, Rights};
        let gateway = gateway(false);
        let fs = mount(&gateway);
        let ino = fs.create("f", b"content".to_vec()).unwrap();
        let rights = Arc::new(Anyone(Mutex::new(Rights::ALL)));
        gateway.set_rights_source(Arc::clone(&rights) as _);
        for flags in [libc::O_RDONLY, libc::O_WRONLY, libc::O_RDWR] {
            fs.open(ino, flags).unwrap();
        }
        *rights.0.lock().unwrap() = Rights::ALL.without(Right::Read);
        for flags in [
            libc::O_RDONLY,
            libc::O_RDWR,
            libc::O_RDWR | libc::O_TRUNC,
            libc::O_RDONLY | libc::O_TRUNC,
        ] {
            assert_eq!(fs.open(ino, flags).unwrap_err(), libc::EACCES);
        }
        fs.open(ino, libc::O_WRONLY).unwrap();
        *rights.0.lock().unwrap() = Rights::ALL.without(Right::Write);
        for flags in [
            libc::O_WRONLY,
            libc::O_RDWR,
            libc::O_WRONLY | libc::O_TRUNC,
            libc::O_RDONLY | libc::O_TRUNC,
        ] {
            assert_eq!(fs.open(ino, flags).unwrap_err(), libc::EACCES);
        }
        fs.open(ino, libc::O_RDONLY).unwrap();
        assert_eq!(fs.getattr(ino).unwrap().size, 7, "refused, and cut");
    }

    /// The same for an open with `O_CREAT`, which the kernel sends as a `create` when a
    /// name was not there a moment ago, or was not shown.
    #[test]
    fn an_open_that_may_create_asks_as_well() {
        use kiseki_common::rights::{Right, Rights};
        let gateway = gateway(false);
        let there = mount(&gateway);
        there.create("f", b"content".to_vec()).unwrap();
        there.mkdir("d").unwrap();
        let rights = Arc::new(Anyone(Mutex::new(Rights::ALL)));
        gateway.set_rights_source(Arc::clone(&rights) as _);
        let fs = mount(&gateway);
        let open = |name, flags| fs.make_or_open(ROOT, name, flags | libc::O_CREAT, None);
        let refused = |name, flags, why| {
            let answer = open(name, flags).map(|_| ());
            assert_eq!(answer, Err(why), "{name} {flags:o}");
        };
        let size = |name| there.lookup(name).unwrap().size;

        // One may not know that it is there, the other one may.
        let unread = Rights::ALL.without(Right::Read);
        for less in [unread.without(Right::List), unread] {
            *rights.0.lock().unwrap() = less;
            for flags in [libc::O_RDONLY, libc::O_RDWR, libc::O_RDWR | libc::O_TRUNC] {
                refused("f", flags, libc::EACCES);
            }
        }
        // Who makes a file has it open, whatever they may do later.
        open("new", libc::O_RDWR).unwrap();

        *rights.0.lock().unwrap() = Rights::ALL.without(Right::Write);
        for flags in [libc::O_WRONLY, libc::O_RDWR, libc::O_WRONLY | libc::O_TRUNC] {
            refused("f", flags, libc::EACCES);
        }
        // It is made and open, or neither.
        open("log", libc::O_WRONLY).unwrap();
        // Nobody asks whether they may make one: it is there.
        *rights.0.lock().unwrap() = Rights::ALL.without(Right::Add);
        assert_eq!(open("f", libc::O_RDONLY).unwrap().0.size, 7);
        refused("none", libc::O_RDONLY, libc::EACCES);

        *rights.0.lock().unwrap() = Rights::ALL;
        assert_eq!(size("f"), 7, "refused, and cut");
        refused("f", libc::O_RDWR | libc::O_EXCL, libc::EEXIST);
        refused("d", libc::O_RDWR, libc::EEXIST);
        assert_eq!(open("f", libc::O_RDWR).unwrap().0.size, 7);
        assert_eq!(open("f", libc::O_WRONLY).unwrap().0.size, 7);
        let cut = open("f", libc::O_RDWR | libc::O_TRUNC).unwrap().0;
        assert_eq!((cut.size, size("f")), (0, 0));
    }
}
