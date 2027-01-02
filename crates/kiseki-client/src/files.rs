//! The files of a bucket for a program that has no mount: what the C library (`ffi.rs`) and
//! the Python one (`python.rs`) are made of.
//!
//! It is the file system of a mount ([`KisekiFuse`]) without the kernel in front of it. So who the
//! caller is, what it may do, what a read sees of what was written before (I-V3) and what happens
//! when the tenant's key is gone (I-CC12) is decided by the same code. What the kernel does for a
//! mount is done here: it goes along a path, and has files open.
//!
//! Every call blocks. None may be made on a thread of an async runtime.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NamespaceId, OrgId};
use parking_lot::{Mutex, RwLock};
use tokio::task::AbortHandle;

use crate::disk_cache::{CacheOptions, Counted, DiskCache, NotStaged};
use crate::fuse_fs::{DirEntry, FileAttr, FileKind, Ino, KisekiFuse};
use crate::interrupt::or_interrupted;
use crate::key_watch::{CacheLimits, PlaintextCache};
use crate::posix::{namespace_of, PosixServer};
use crate::quiet::{for_good, Quiet};

mod options;
mod path;

pub use options::Options;
use path::{walk, Last, Place};

/// How much one file may have written and not stored. After that a write stores it all first.
const MOST_UNSTORED: u64 = 64 << 20;
/// How much is asked for at once. A server sends no more in one answer.
const PIECE: usize = 8 << 20;
/// How long the end waits for what is under way.
const END_WITHIN: Duration = Duration::from_secs(2);

/// Why something was not done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    /// As of a file system: what a mount would have answered.
    pub errno: i32,
    /// The same for a person, and what to do about it if that is known.
    pub why: String,
}

impl Failure {
    pub(crate) fn new(errno: i32, why: impl Into<String>) -> Self {
        let why = why.into();
        Self { errno, why }
    }

    /// What went wrong before there was a bucket.
    fn of_io(what: &str, e: &std::io::Error) -> Self {
        use std::io::ErrorKind as Kind;
        let errno = e.raw_os_error().unwrap_or(match e.kind() {
            Kind::PermissionDenied => libc::EACCES,
            Kind::NotFound => libc::ENOENT,
            Kind::TimedOut => libc::ETIMEDOUT,
            Kind::ConnectionRefused => libc::ECONNREFUSED,
            Kind::InvalidInput => libc::EINVAL,
            _ => libc::ENOTCONN,
        });
        Self::new(errno, format!("{what}: {e}"))
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Failure {}

/// What an errno says, without its number.
fn said(errno: i32) -> String {
    let text = std::io::Error::from_raw_os_error(errno).to_string();
    let end = text.rfind(" (os error").unwrap_or(text.len());
    text[..end].to_lowercase()
}

/// How a file is opened.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // As the flags of open(2).
pub struct How {
    /// To be read.
    pub read: bool,
    /// To be written.
    pub write: bool,
    /// Made if it is not there. It gets the rights that its directory hands down.
    pub create: bool,
    /// It must not be there, and is made.
    pub exclusive: bool,
    /// Cut to nothing.
    pub truncate: bool,
    /// Each write goes to the end that the file has then.
    pub append: bool,
}

impl How {
    fn flags(self) -> Result<i32, i32> {
        let changes = self.create || self.exclusive || self.truncate || self.append;
        let mut flags = match (self.read, self.write) {
            (true, false) if !changes => libc::O_RDONLY,
            (false, true) => libc::O_WRONLY,
            (true, true) => libc::O_RDWR,
            _ => return Err(libc::EINVAL),
        };
        for (is_set, flag) in [
            (self.create || self.exclusive, libc::O_CREAT),
            (self.exclusive, libc::O_EXCL),
            (self.truncate, libc::O_TRUNC),
            (self.append, libc::O_APPEND),
        ] {
            if is_set {
                flags |= flag;
            }
        }
        Ok(flags)
    }
}

/// The plaintext that is here: writes that are not stored, names, and the keys of the cache.
struct Held {
    fs: Arc<KisekiFuse>,
    is_destroyed: AtomicBool,
}

impl PlaintextCache for Held {
    fn wipe(&self, destroyed: bool) {
        self.is_destroyed.fetch_or(destroyed, Ordering::SeqCst);
        // In this order: no new plaintext, then what is here.
        self.fs.gate().set_closed(true);
        self.fs.wipe();
        self.fs.let_go();
    }

    fn resume(&self) {
        self.fs.gate().set_closed(false);
        if let Some(cache) = self.fs.cache() {
            cache.resume();
        }
    }
}

/// Ends with the last that uses it, and does not wait for what hangs.
struct Runtime(Option<tokio::runtime::Runtime>);

impl Runtime {
    fn new() -> Result<Self, Failure> {
        let cores = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
        let _quiet = Quiet::of_all();
        let made = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(cores.clamp(2, 4))
            .enable_all()
            .thread_name("kiseki-client")
            .on_thread_start(for_good)
            .build();
        let made = made.map_err(|e| Failure::of_io("the library's threads cannot start", &e))?;
        Ok(Self(Some(made)))
    }

    /// Waits for `f`, or says that the program was told to stop.
    fn wait<T>(&self, f: impl std::future::Future<Output = T>) -> Result<T, Failure> {
        let done = self.handle().block_on(or_interrupted(f));
        done.map_err(|e| Failure::new(e, "it was interrupted"))
    }

    fn handle(&self) -> tokio::runtime::Handle {
        #[allow(clippy::expect_used)] // Only `drop` takes it.
        self.0.as_ref().expect("it runs").handle().clone()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(runtime) = self.0.take() {
            runtime.shutdown_timeout(END_WITHIN);
        }
    }
}

/// What ends with the connection.
struct Inner {
    held: Arc<Held>,
    tasks: Vec<AbortHandle>,
    /// Last: the others need it to end.
    rt: Runtime,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _quiet = Quiet::of_broken_pipes();
        for task in &self.tasks {
            task.abort();
        }
        self.held.wipe(false);
        if let Some(cache) = self.held.fs.cache() {
            cache.end();
        }
    }
}

/// Files that are open, and whether there may be more.
#[derive(Default)]
struct Opened {
    files: usize,
    is_closed: bool,
}

/// A bucket, as one identity of a tenant has it. Any number of threads may use it at once.
pub struct Files {
    inner: ManuallyDrop<Inner>,
    opened: Mutex<Opened>,
    /// The process that opened it. A fork has none of its threads, and would wait for them.
    process: u32,
}

impl Drop for Files {
    fn drop(&mut self) {
        if self.process == std::process::id() {
            // Nothing uses `inner` after this, and it is taken once.
            drop(take(&mut self.inner));
        }
    }
}

/// See [`Files::drop`].
#[allow(unsafe_code)]
fn take(inner: &mut ManuallyDrop<Inner>) -> Inner {
    // SAFETY: only `Files::drop` calls this, which runs once and is the last that uses it.
    unsafe { ManuallyDrop::take(inner) }
}

impl Files {
    /// Connects to a cluster.
    ///
    /// # Errors
    /// An option is wrong, no node takes this program, or the tenant's key is not confirmed.
    pub fn open(options: &Options) -> Result<Arc<Self>, Failure> {
        let cache = options.cache()?;
        let rt = Runtime::new()?;
        let _quiet = Quiet::of_broken_pipes();
        let (server, tenant) = rt.wait(options.connected())??;
        let namespace = namespace_of(options.bucket());
        Self::on(
            rt,
            server,
            tenant,
            namespace,
            cache,
            CacheLimits::from_env(),
        )
    }

    fn on(
        rt: Runtime,
        server: impl PosixServer,
        tenant: OrgId,
        namespace: NamespaceId,
        cache: Option<CacheOptions>,
        limits: CacheLimits,
    ) -> Result<Arc<Self>, Failure> {
        let handle = rt.handle();
        let mut fs = KisekiFuse::on(server, tenant, namespace, handle.clone());
        if let Some(cache) = cache {
            // A mount only logs this, and who uses a library has no log.
            if !kiseki_crypto::keys::key_memory_lockable() {
                let why = "the cache directory: this program may not lock memory (ulimit -l), so \
                           the cache's key could get into a swap: allow 64 KiB, or open it without \
                           a cache";
                return Err(Failure::new(libc::EPERM, why));
            }
            // It starts threads of its own.
            let _quiet = Quiet::of_all();
            let made = fs.with_cache_in_a_library(cache);
            fs = made.map_err(|e| match Failure::of_io("the cache directory", &e) {
                // What is wrong with it, and not that something is not connected.
                Failure { errno, why } if errno == libc::ENOTCONN => {
                    Failure::new(libc::EINVAL, why)
                }
                other => other,
            })?;
        }
        let remote = fs.remote().clone();
        let ask = move || {
            let remote = remote.clone();
            async move { remote.server.tenant_key_state(remote.tenant).await }
        };
        // As a mount: the tenant may have been shredded while the node still has its keys.
        let confirmed = rt.wait(crate::key_watch::first_answer(ask.clone(), limits))?;
        if confirmed.is_none() {
            return Err(Failure::new(libc::EIO, key_is_gone(false)));
        }
        let held = Arc::new(Held {
            fs: Arc::new(fs),
            is_destroyed: AtomicBool::new(false),
        });
        let watched = Arc::clone(&held) as Arc<dyn PlaintextCache>;
        let watch = crate::key_watch::watch(ask, limits, watched, confirmed);
        let mut tasks = vec![handle.spawn(watch).abort_handle()];
        if let Some(cache) = held.fs.cache() {
            tasks.push(handle.spawn(cache.clone().tend()).abort_handle());
        }
        Ok(Arc::new(Self {
            inner: ManuallyDrop::new(Inner { held, tasks, rt }),
            opened: Mutex::default(),
            process: std::process::id(),
        }))
    }

    fn fs(&self) -> &KisekiFuse {
        &self.inner.held.fs
    }

    fn is_forked(&self) -> Result<(), Failure> {
        if self.process == std::process::id() {
            return Ok(());
        }
        let why = "it was opened before a fork, by the other process: open it again in this one";
        Err(Failure::new(libc::EINVAL, why))
    }

    /// Does `what` with `of`.
    fn call<T>(
        &self,
        (what, of): (&str, &str),
        call: impl FnOnce(&KisekiFuse) -> Result<T, i32>,
    ) -> Result<T, Failure> {
        self.is_forked()?;
        if self.opened.lock().is_closed {
            return Err(Failure::new(libc::EBADF, "it is closed"));
        }
        let _quiet = Quiet::of_broken_pipes();
        call(self.fs()).map_err(|e| self.failure((what, of), e))
    }

    fn failure(&self, (what, of): (&str, &str), errno: i32) -> Failure {
        let held = &self.inner.held;
        let why = if errno == libc::EIO && held.fs.gate().check().is_err() {
            key_is_gone(self.is_destroyed()).to_owned()
        } else {
            let trouble = held.fs.remote().server.trouble();
            match errno {
                libc::EIO => {
                    let why = "the storage node gave an error, or no answer in time";
                    let connection = trouble.connection;
                    let connection = connection.map(|e| format!("; connecting anew failed: {e}"));
                    format!("{why}{}", connection.unwrap_or_default())
                }
                libc::EACCES if trouble.token.is_some() => format!(
                    "the cluster does not take the token: {}",
                    trouble.token.unwrap_or_default()
                ),
                libc::EXDEV => "it leads out of the bucket".to_owned(),
                libc::EILSEQ => "the name is not UTF-8".to_owned(),
                other => said(other),
            }
        };
        Failure::new(errno, format!("{what} {of:?}: {why}"))
    }

    fn is_destroyed(&self) -> bool {
        self.inner.held.is_destroyed.load(Ordering::SeqCst)
    }

    /// Gives up the connection. It ends once nobody uses it any more.
    ///
    /// # Errors
    /// `EBUSY`: files are open. Nothing was done.
    pub fn close(&self) -> Result<(), Failure> {
        self.is_forked()?;
        let mut opened = self.opened.lock();
        if opened.files > 0 {
            let why = format!("{} files are open: close them first", opened.files);
            return Err(Failure::new(libc::EBUSY, why));
        }
        opened.is_closed = true;
        Ok(())
    }

    /// Opens a file.
    ///
    /// # Errors
    /// As open(2): `EACCES` if they may not do what they open it for.
    pub fn open_file(self: &Arc<Self>, path: &str, how: How) -> Result<OpenFile, Failure> {
        let (ino, handle) = self.call(("open", path), |fs| {
            let flags = how.flags()?;
            let makes = how.create || how.exclusive;
            if makes && path.ends_with('/') {
                return Err(libc::EISDIR);
            }
            let last = if how.exclusive {
                Last::Unasked
            } else {
                Last::Follow
            };
            let mut place = walk(fs, path, last)?;
            let there = match place.there() {
                Err(libc::ENOENT) if makes => None,
                there => Some(there?),
            };
            let Some(there) = there else {
                let (made, (handle, _)) =
                    fs.make_or_open(place.parent(), place.named()?, flags, None)?;
                return Ok((made.ino, handle));
            };
            if how.exclusive {
                return Err(libc::EEXIST);
            }
            let (handle, _) = fs.open(there.ino, flags)?;
            place.keep();
            Ok((there.ino, handle))
        })?;
        let file = OpenFile {
            files: Arc::clone(self),
            path: path.to_owned(),
            how,
            ino,
            handle,
            unstored: AtomicU64::new(0),
            is_closed: RwLock::new(false),
        };
        self.opened.lock().files += 1;
        Ok(file)
    }

    /// Writes `data` to the file at `path` and stores it. The file is made if it is not there.
    /// Without a place to write it `at`, it is all that the file has then.
    ///
    /// # Errors
    /// As [`Self::open_file`], [`OpenFile::write`] and [`OpenFile::close`].
    pub fn store(
        self: &Arc<Self>,
        path: &str,
        at: Option<u64>,
        data: &[u8],
    ) -> Result<(), Failure> {
        let how = How {
            write: true,
            create: true,
            truncate: at.is_none(),
            ..How::default()
        };
        let file = self.open_file(path, how)?;
        file.write(at.unwrap_or(0), data)?;
        file.close()
    }

    /// What is at `path`, or where a symbolic link leads that is there.
    ///
    /// # Errors
    /// As stat(2).
    pub fn stat(&self, path: &str) -> Result<FileAttr, Failure> {
        self.call(("stat", path), |fs| walk(fs, path, Last::Follow)?.there())
    }

    /// What is in a directory, without itself and the one above.
    ///
    /// # Errors
    /// As opendir(3).
    pub fn list(&self, path: &str) -> Result<Vec<DirEntry>, Failure> {
        self.call(("list", path), |fs| {
            let place = walk(fs, path, Last::Follow)?;
            let there = place.there()?;
            if there.kind != FileKind::Directory {
                return Err(libc::ENOTDIR);
            }
            let mut entries = fs.readdir_in(there.ino)?;
            entries.retain(|entry| ![".", ".."].contains(&entry.name.as_str()));
            Ok(entries)
        })
    }

    /// Does `change` with the directory and the name that `path` ends with.
    fn change(
        &self,
        (what, path): (&str, &str),
        change: impl FnOnce(&KisekiFuse, &Place<'_>, &str) -> Result<(), i32>,
    ) -> Result<(), Failure> {
        self.call((what, path), |fs| {
            let place = walk(fs, path, Last::Unasked)?;
            change(fs, &place, place.named()?)
        })
    }

    /// Makes a directory. It gets the rights that the one above hands down.
    ///
    /// # Errors
    /// As mkdir(2).
    pub fn mkdir(&self, path: &str) -> Result<(), Failure> {
        self.change(("mkdir", path), |fs, place, name| {
            let made = fs.mkdir_in(place.parent(), name)?;
            fs.forget(made.ino, 1);
            Ok(())
        })
    }

    /// Removes an empty directory.
    ///
    /// # Errors
    /// As rmdir(2).
    pub fn rmdir(&self, path: &str) -> Result<(), Failure> {
        let what = ("rmdir", path);
        self.change(what, |fs, place, name| fs.rmdir_in(place.parent(), name))
    }

    /// Removes a file or a symbolic link.
    ///
    /// # Errors
    /// As unlink(2).
    pub fn unlink(&self, path: &str) -> Result<(), Failure> {
        self.change(("unlink", path), |fs, place, name| {
            if path.ends_with('/') {
                return Err(libc::EISDIR);
            }
            fs.unlink_in(place.parent(), name)
        })
    }

    /// Gives something another name, in the place of the file that had it.
    ///
    /// # Errors
    /// As rename(2).
    pub fn rename(&self, from: &str, to: &str) -> Result<(), Failure> {
        let both = format!("{from} to {to}");
        self.call(("rename", &both), |fs| {
            // Asked for, so that it can be told whether it was moved if the answer is lost.
            let old = walk(fs, from, Last::Itself)?;
            old.there()?;
            let new = walk(fs, to, Last::Unasked)?;
            fs.rename_in(old.parent(), old.named()?, new.parent(), new.named()?)
        })
    }

    fn cache(&self) -> Result<&DiskCache, Failure> {
        self.is_forked()?;
        let why = "there is no cache: open it with a cache directory";
        let none = || Failure::new(libc::EINVAL, why);
        self.fs().cache().ok_or_else(none)
    }

    /// Fetches a file, or all that is below a directory, into the cache, where it stays until it
    /// is released (ADR-031 §12 K10).
    ///
    /// # Errors
    /// There is no cache, it is not allowed, it does not fit, or it took longer than `within`.
    /// Nothing of it stays then.
    pub fn stage(&self, path: &str, within: Option<Duration>) -> Result<(), Failure> {
        let cache = self.cache()?.clone();
        let _quiet = Quiet::of_broken_pipes();
        let of = path.to_owned();
        let within = within.unwrap_or(Duration::MAX);
        let rt = &self.inner.rt;
        // Who waits no more drops this.
        let (_waits, gone) = tokio::sync::oneshot::channel::<()>();
        let stop = async { drop(gone.await) };
        // On a thread of the library, since it starts others.
        let staging = rt
            .handle()
            .spawn(async move { cache.stage_here(&of, within, stop).await });
        let staged = rt.wait(staging)?.unwrap_or(Err(NotStaged::Dropped));
        staged.map_err(|e| {
            let errno = match &e {
                NotStaged::NotAllowed => libc::EACCES,
                NotStaged::NotKnown | NotStaged::Dropped => libc::EIO,
                NotStaged::TooLarge(_) => libc::EFBIG,
                NotStaged::NoRoom => libc::ENOSPC,
                NotStaged::Changes(_) => libc::EBUSY,
                NotStaged::Failed(_, e) => *e,
                NotStaged::TooSlow => libc::ETIMEDOUT,
                NotStaged::Stopped => libc::EINTR,
            };
            Failure::new(errno, format!("stage {path:?}: {e}"))
        })
    }

    /// Gives up what was staged with this path.
    ///
    /// # Errors
    /// `ENOENT`: nothing was. `EBUSY`: something is being staged.
    pub fn release(&self, path: &str) -> Result<(), Failure> {
        match self.cache()?.release_here(path) {
            Ok(true) => Ok(()),
            Ok(false) => {
                let why = format!("release {path:?}: nothing was staged with this path");
                Err(Failure::new(libc::ENOENT, why))
            }
            Err(why) => Err(Failure::new(
                libc::EBUSY,
                format!("release {path:?}: {why}"),
            )),
        }
    }

    /// What the cache has done. Without one, nothing.
    ///
    /// # Errors
    /// This is a fork of the process that opened it.
    pub fn counted(&self) -> Result<Counted, Failure> {
        self.is_forked()?;
        let cache = self.fs().cache();
        Ok(cache.map(DiskCache::counted).unwrap_or_default())
    }
}

fn key_is_gone(is_destroyed: bool) -> &'static str {
    if is_destroyed {
        "the tenant's key was destroyed, and with it all of its data"
    } else {
        "the cluster does not confirm that the tenant's key is there: it was destroyed, or no \
         node or key server answers. Nothing is read or written until it does"
    }
}

/// A file that is open. Any number of threads may use it at once.
pub struct OpenFile {
    files: Arc<Files>,
    path: String,
    how: How,
    ino: Ino,
    handle: u64,
    /// What was written since it was last stored.
    unstored: AtomicU64,
    /// Locked while the file is used, so that nothing is written after the last of it was stored.
    is_closed: RwLock<bool>,
}

impl OpenFile {
    /// Does `what` while the file is open.
    fn call<T>(
        &self,
        what: &str,
        may: bool,
        call: impl FnOnce(&KisekiFuse) -> Result<T, i32>,
    ) -> Result<T, Failure> {
        // First: the lock is as it was when the process forked.
        self.files.is_forked()?;
        let is_closed = self.is_closed.read();
        if *is_closed || !may {
            let why = if *is_closed {
                "it is closed"
            } else {
                "it was not opened for that"
            };
            let why = format!("{what} {:?}: {why}", self.path);
            return Err(Failure::new(libc::EBADF, why));
        }
        let _quiet = Quiet::of_broken_pipes();
        call(self.files.fs()).map_err(|e| self.files.failure((what, &self.path), e))
    }

    /// What was not stored before is not here any more, and every later write by this handle says
    /// so, too. The server may have it: the answer can be lost, or come after a part of it.
    fn and_lost(&self, e: Failure) -> Failure {
        if !self.how.write || self.files.is_destroyed() {
            return e;
        }
        let what = "what was written to this file and not stored before may be stored, in whole \
                    or in part, or not at all: open the file again, and look before you write that \
                    again";
        Failure::new(e.errno, format!("{}; {what}", e.why))
    }

    /// Has the server store all that was written to the file.
    fn store(
        &self,
        fs: &KisekiFuse,
        store: impl FnOnce(&KisekiFuse, u64) -> Result<(), i32>,
    ) -> Result<(), i32> {
        let losses = fs.used(self.ino, self.handle);
        let unstored = self.unstored.swap(0, Ordering::SeqCst);
        let stored = store(fs, losses);
        if stored == Err(libc::EINTR) {
            self.unstored.fetch_add(unstored, Ordering::SeqCst);
        }
        stored
    }

    /// Reads up to `size` bytes from `at` on, and has `put` take them, each part with where it is
    /// in them. Returns how many there were: fewer only where the file ends.
    ///
    /// # Errors
    /// As pread(2).
    pub fn read(
        &self,
        at: u64,
        size: usize,
        mut put: impl FnMut(usize, &[u8]),
    ) -> Result<usize, Failure> {
        self.call("read", self.how.read, |fs| {
            at.checked_add(size as u64).ok_or(libc::EINVAL)?;
            fs.used(self.ino, self.handle);
            let mut had = 0;
            while had < size {
                let wanted = (size - had).min(PIECE);
                #[allow(clippy::cast_possible_truncation)] // See `PIECE`.
                let part = fs.read_by(self.ino, self.handle, at + had as u64, wanted as u32)?;
                let part = zeroize::Zeroizing::new(part);
                put(had, &part);
                had += part.len();
                if part.len() < wanted {
                    break;
                }
            }
            Ok(had)
        })
    }

    /// Writes at `at`, or at the end if the file was opened to append. It is stored by the next
    /// [`Self::fsync`] or [`Self::close`] that says so, and no earlier. Returns where it ends in
    /// the file.
    ///
    /// # Errors
    /// As pwrite(2). If something that was written before may be lost, `why` says so.
    pub fn write(&self, at: u64, data: &[u8]) -> Result<u64, Failure> {
        let mut is_sent = false;
        let written = self.call("write", self.how.write, |fs| {
            at.checked_add(data.len() as u64).ok_or(libc::EFBIG)?;
            let losses = fs.used(self.ino, self.handle);
            if data.is_empty() {
                let to = (!self.how.append).then_some(at);
                return fs.write_to(self.ino, losses, to, data);
            }
            let mut at = at;
            #[allow(clippy::cast_possible_truncation)] // 64 MiB.
            for part in data.chunks(MOST_UNSTORED as usize) {
                let to = (!self.how.append).then_some(at);
                at = fs.write_to(self.ino, losses, to, part)?;
                let more = part.len() as u64;
                let unstored = self.unstored.fetch_add(more, Ordering::SeqCst) + more;
                if unstored >= MOST_UNSTORED {
                    is_sent = true;
                    self.store(fs, |fs, losses| fs.flush_by(self.ino, losses))?;
                }
            }
            Ok(at)
        });
        written.map_err(|e| {
            // By itself it asks at most how long the file is, and takes nothing if that fails.
            // `EIO`: also if earlier ones were lost before.
            if (is_sent && e.errno != libc::EINTR) || e.errno == libc::EIO {
                self.and_lost(e)
            } else {
                e
            }
        })
    }

    /// Stores all that was written to the file, by whomever. Once it returns `Ok`, that is on the
    /// disks of the cluster.
    ///
    /// # Errors
    /// As fsync(2). What was written and not stored before may be lost. `EINTR`: it is still here,
    /// and can be stored by another call.
    pub fn fsync(&self) -> Result<(), Failure> {
        let mut is_open = false;
        let stored = self.call("fsync", true, |fs| {
            is_open = true;
            self.store(fs, |fs, losses| fs.fsync_by(self.ino, losses))
        });
        stored.map_err(|e| {
            if is_open && e.errno != libc::EINTR {
                self.and_lost(e)
            } else {
                e
            }
        })
    }

    /// Has the file end at `size`.
    ///
    /// # Errors
    /// As ftruncate(2).
    pub fn set_size(&self, size: u64) -> Result<(), Failure> {
        self.call("truncate", self.how.write, |fs| {
            fs.set_size(self.ino, size).map(drop)
        })
    }

    /// The file as it is now, with what was written and not stored.
    ///
    /// # Errors
    /// As fstat(2).
    pub fn stat(&self) -> Result<FileAttr, Failure> {
        self.call("stat", true, |fs| fs.getattr(self.ino))
    }

    /// # Errors
    /// This is a fork of the process that opened it.
    #[cfg_attr(not(feature = "python"), allow(dead_code))]
    pub(crate) fn check_process(&self) -> Result<(), Failure> {
        self.files.is_forked()
    }

    /// Stores what was written, and closes the file, also if that fails. One that is closed stays so.
    ///
    /// # Errors
    /// What was written and not stored before may be lost.
    pub fn close(&self) -> Result<(), Failure> {
        self.files.is_forked()?;
        // Whoever writes at this moment is waited for, and who comes later is told.
        let mut is_closed = self.is_closed.write();
        if std::mem::replace(&mut *is_closed, true) {
            return Ok(());
        }
        let _quiet = Quiet::of_broken_pipes();
        let fs = self.files.fs();
        let stored = if self.how.write {
            fs.flush_by(self.ino, fs.used(self.ino, self.handle))
        } else {
            Ok(())
        };
        fs.release(self.ino, self.handle);
        fs.forget(self.ino, 1);
        self.files.opened.lock().files -= 1;
        stored.map_err(|e| self.and_lost(self.files.failure(("close", &self.path), e)))
    }
}

/// Nobody hears of a write that could not be stored here. Who wants to know calls
/// [`OpenFile::close`].
impl Drop for OpenFile {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

#[cfg(test)]
mod tests;
