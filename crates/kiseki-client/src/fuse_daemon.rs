//! FUSE daemon — bridges [`KisekiFuse`] to libfuse 3.x via the
//! `kiseki-fuse` safe wrapper.
//!
//! Feature-gated behind `fuse`. Provides [`mount`] to bind a
//! `KisekiFuse` to a mount point through libfuse's low-level API on the
//! dedicated `kiseki-fuse-session` `std::thread`.
//!
//! libfuse calls from several threads at once. Nothing here is locked for a
//! mount as a whole: [`KisekiFuse`] locks a file while its writes are sent,
//! and nothing during any other call to the server.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use kiseki_fuse::filesystem::OpContext;
use kiseki_fuse::reply::{
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
};
use kiseki_fuse::types::{FileAttr as KFuseAttr, FileType as KFuseFileType, SetAttrRequest};
use kiseki_fuse::{caps, ConnectionInfo, FuseError, KisekiFuseConfig, OpenOptions};

use crate::fuse_fs::{CreateMode, FileKind, KisekiFuse, NameIn};
use crate::key_watch::{CacheLimits, PlaintextCache};

/// For how long the kernel may use a name or attributes without asking:
/// another mount, or NFS, may have changed them (I-V3).
const TTL: Duration = Duration::ZERO;

/// Maximum readahead bytes we negotiate on FUSE init.
///
/// The kernel default on Linux is typically 128 KiB; for a 16 MiB
/// sequential read that means 128 separate FUSE READ requests instead
/// of one. Bumping to 16 MiB lets the kernel issue 1–2 large requests
/// per chunk, dramatically reducing per-call overhead on cold reads.
/// Pinned by `max_readahead_is_at_least_one_mib_so_large_reads_dont_chunk_to_default`.
pub(crate) const MAX_READAHEAD_BYTES: u32 = 16 * 1024 * 1024;

/// Appends without the kernel's pages can be asynchronous, and then the kernel
/// sends the parts of a large one side by side. The mount could not tell their
/// order, since it puts each at the end that the file has.
fn in_order(flags: i32) -> Result<(), i32> {
    let both = libc::O_APPEND | libc::O_DIRECT;
    if flags & both == both {
        return Err(libc::EINVAL);
    }
    Ok(())
}

/// How the kernel treats the pages of an open file.
///
/// `keep` says that the pages it has are what the file holds now. Without
/// `FOPEN_KEEP_CACHE` it drops them, and a program that reads the same files
/// again and again gets each of them from the server every time.
///
/// With `O_DIRECT` it has to be told `FOPEN_DIRECT_IO` (GH#37): otherwise it
/// refuses the open or uses its pages after all. The two exclude each other.
///
/// With `O_APPEND`, too: the mount decides where the bytes go
/// ([`KisekiFuse::write_by`]), and the kernel would put them into its pages
/// where it believes the end to be.
#[must_use]
pub fn open_options_for_flags(flags: i32, keep: bool) -> OpenOptions {
    let direct_io = flags & (libc::O_DIRECT | libc::O_APPEND) != 0;
    OpenOptions {
        fh: 0,
        keep_cache: keep && !direct_io,
        direct_io,
        nonseekable: false,
        cache_readdir: false,
    }
}

fn kind_of(kind: FileKind) -> KFuseFileType {
    match kind {
        FileKind::Directory => KFuseFileType::Directory,
        FileKind::Regular => KFuseFileType::RegularFile,
        FileKind::Symlink => KFuseFileType::Symlink,
    }
}

fn to_kiseki_fuse_attr(attr: &crate::fuse_fs::FileAttr) -> KFuseAttr {
    KFuseAttr {
        ino: attr.id,
        size: attr.size,
        blocks: attr.size.div_ceil(512),
        atime: attr.modified,
        mtime: attr.modified,
        ctime: attr.modified,
        kind: kind_of(attr.kind),
        perm: attr.mode as u16,
        nlink: attr.nlink,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        ttl: TTL,
    }
}

/// A name as the server has it.
fn text(name: &OsStr) -> Result<&str, i32> {
    name.to_str().ok_or(libc::EILSEQ)
}

/// POSIX `off_t` is signed; the kernel never sends a negative one.
fn at(offset: i64) -> u64 {
    u64::try_from(offset).unwrap_or(0)
}

/// A [`KisekiFuse`] as libfuse calls it.
pub struct FuseDaemon {
    fs: KisekiFuse,
}

fn entry(reply: ReplyEntry, made: Result<crate::fuse_fs::FileAttr, i32>) {
    match made {
        Ok(attr) => reply.entry(attr.ino, &to_kiseki_fuse_attr(&attr), 0),
        Err(e) => reply.error(FuseError::Errno(e)),
    }
}

fn done(reply: ReplyEmpty, done: Result<(), i32>) {
    match done {
        Ok(()) => reply.ok(),
        Err(e) => reply.error(FuseError::Errno(e)),
    }
}

fn attributes(reply: ReplyAttr, now: Result<crate::fuse_fs::FileAttr, i32>) {
    match now {
        Ok(attr) => reply.attr(&to_kiseki_fuse_attr(&attr)),
        Err(e) => reply.error(FuseError::Errno(e)),
    }
}

impl FuseDaemon {
    /// Create a new FUSE daemon wrapping a `KisekiFuse` instance.
    #[must_use]
    pub fn new(fs: KisekiFuse) -> Self {
        Self { fs }
    }
}

impl kiseki_fuse::Filesystem for FuseDaemon {
    /// Negotiate kernel-side caching + readahead. Called once on mount
    /// before any other op.
    ///
    /// `EXPORT_SUPPORT` is enabled so the mount can be re-exported
    /// over NFS — matches the `init_declares_export_support_flag`
    /// pin in `tests/fuse_linux.rs`.
    fn init(&self, conn: &mut ConnectionInfo) {
        conn.max_readahead = MAX_READAHEAD_BYTES;
        // Only opt-in to capabilities the kernel offers.
        conn.want |= conn.capable & caps::EXPORT_SUPPORT;
        // `open` says whether the pages are good. With this the kernel would
        // drop them for each new modification time, this mount's own included.
        conn.want &= !caps::AUTO_INVAL_DATA;
    }

    fn lookup(&self, _ctx: &OpContext, parent: u64, name: &OsStr, reply: ReplyEntry) {
        // Not `ENOENT` for a name in another encoding, although nothing has
        // it: the kernel would remember that, and with it the name.
        let name = text(name);
        entry(reply, name.and_then(|name| self.fs.lookup_in(parent, name)));
    }

    fn forget(&self, _ctx: &OpContext, ino: u64, nlookup: u64) {
        self.fs.forget(ino, nlookup);
    }

    fn getattr(&self, _ctx: &OpContext, ino: u64, reply: ReplyAttr) {
        attributes(reply, self.fs.getattr(ino));
    }

    fn setattr(&self, _ctx: &OpContext, ino: u64, attr: SetAttrRequest, reply: ReplyAttr) {
        let valid = attr.valid;
        // The kernel sets the times along with a size; storing it does that.
        let times = !valid.size && (valid.atime || valid.mtime || valid.ctime);
        let now = if valid.uid || valid.gid || times {
            // Nothing keeps them. Better said than ignored.
            Err(libc::EOPNOTSUPP)
        } else if valid.size {
            self.fs.set_size(ino, attr.size)
        } else {
            self.fs.setattr(ino, valid.mode.then_some(attr.mode))
        };
        attributes(reply, now);
    }

    fn open(&self, _ctx: &OpContext, ino: u64, flags: i32, reply: ReplyOpen) {
        // The kernel leaves `O_TRUNC` to the open (`FUSE_ATOMIC_O_TRUNC`).
        let opened = in_order(flags).and_then(|()| self.fs.open(ino, flags & libc::O_TRUNC != 0));
        match opened {
            Ok((fh, keep)) => reply.opened(OpenOptions {
                fh,
                ..open_options_for_flags(flags, keep)
            }),
            Err(e) => reply.error(FuseError::Errno(e)),
        }
    }

    fn read(&self, _ctx: &OpContext, ino: u64, _fh: u64, offset: i64, size: u32, reply: ReplyData) {
        match self.fs.read(ino, at(offset), size) {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(FuseError::Errno(e)),
        }
    }

    fn write(
        &self,
        _ctx: &OpContext,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        flags: i32,
        _lock_owner: Option<kiseki_fuse::LockOwner>,
        reply: kiseki_fuse::reply::ReplyWrite,
    ) {
        let at = (flags & libc::O_APPEND == 0).then(|| at(offset));
        let written = in_order(flags).and_then(|()| self.fs.write_by(ino, fh, at, data));
        match written {
            Ok(written) => reply.written(written as usize),
            Err(e) => reply.error(FuseError::Errno(e)),
        }
    }

    fn flush(
        &self,
        _ctx: &OpContext,
        ino: u64,
        fh: u64,
        _lock_owner: kiseki_fuse::LockOwner,
        reply: ReplyEmpty,
    ) {
        done(reply, self.fs.flush_by(ino, fh));
    }

    fn fsync(&self, _ctx: &OpContext, ino: u64, fh: u64, _datasync: bool, reply: ReplyEmpty) {
        done(reply, self.fs.fsync_by(ino, fh));
    }

    fn release(
        &self,
        _ctx: &OpContext,
        ino: u64,
        fh: u64,
        _flags: i32,
        _lock_owner: Option<kiseki_fuse::LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        // What a memory mapping wrote after the last `close`. The kernel
        // ignores errors from release.
        let _ = self.fs.flush_by(ino, fh);
        reply.ok();
    }

    fn create(
        &self,
        _ctx: &OpContext,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        let how = if flags & libc::O_EXCL != 0 {
            CreateMode::Exclusive
        } else if flags & libc::O_TRUNC != 0 {
            CreateMode::Truncate
        } else {
            CreateMode::Open
        };
        let name = in_order(flags).and_then(|()| text(name));
        let made = name.and_then(|name| self.fs.open_by_name(parent, name, how));
        match made {
            Ok(attr) => {
                let (fh, keep) = self.fs.opened(&attr);
                let opts = OpenOptions {
                    fh,
                    ..open_options_for_flags(flags, keep)
                };
                reply.created(attr.ino, &to_kiseki_fuse_attr(&attr), 0, opts);
            }
            Err(e) => reply.error(FuseError::Errno(e)),
        }
    }

    fn unlink(&self, _ctx: &OpContext, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        done(reply, text(name).and_then(|n| self.fs.unlink_in(parent, n)));
    }

    fn mkdir(
        &self,
        _ctx: &OpContext,
        parent: u64,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        entry(reply, text(name).and_then(|n| self.fs.mkdir_in(parent, n)));
    }

    fn rmdir(&self, _ctx: &OpContext, parent: u64, name: &OsStr, reply: ReplyEmpty) {
        done(reply, text(name).and_then(|n| self.fs.rmdir_in(parent, n)));
    }

    fn rename(
        &self,
        _ctx: &OpContext,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: ReplyEmpty,
    ) {
        // `RENAME_NOREPLACE`, `RENAME_EXCHANGE`: "not supported by the file
        // system", rather than a plain rename that replaces the file.
        if flags != 0 {
            reply.error(FuseError::Errno(libc::EINVAL));
            return;
        }
        let names = text(name).and_then(|name| Ok((name, text(newname)?)));
        let renamed = names.and_then(|(from, to)| self.fs.rename_in(parent, from, newparent, to));
        done(reply, renamed);
    }

    fn opendir(&self, _ctx: &OpContext, _ino: u64, _flags: i32, reply: ReplyOpen) {
        reply.opened(OpenOptions {
            fh: self.fs.open_listing(),
            ..open_options_for_flags(0, false)
        });
    }

    fn readdir(&self, _ctx: &OpContext, ino: u64, fh: u64, offset: i64, mut reply: ReplyDirectory) {
        let entries = match self.fs.listing(ino, fh, offset <= 0) {
            Ok(entries) => entries,
            Err(e) => {
                reply.error(FuseError::Errno(e));
                return;
            }
        };
        for (i, entry) in entries.iter().enumerate().skip(at(offset) as usize) {
            #[allow(clippy::cast_possible_wrap)]
            let next = (i + 1) as i64;
            if reply.add(entry.id, next, kind_of(entry.kind), entry.name.as_bytes()) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _ctx: &OpContext, _ino: u64, fh: u64, _flags: i32, reply: ReplyEmpty) {
        self.fs.close_listing(fh);
        reply.ok();
    }

    fn symlink(&self, _ctx: &OpContext, parent: u64, name: &OsStr, link: &Path, reply: ReplyEntry) {
        let names = text(name).and_then(|name| Ok((name, text(link.as_os_str())?)));
        let made = names.and_then(|(name, target)| self.fs.symlink_in(parent, name, target));
        entry(reply, made);
    }

    fn readlink(&self, _ctx: &OpContext, ino: u64, reply: ReplyData) {
        match self.fs.readlink(ino) {
            Ok(target) => reply.readlink(Path::new(&target)),
            Err(e) => reply.error(FuseError::Errno(e)),
        }
    }
}

/// Mount a `KisekiFuse` instance at the given path.
///
/// Blocks until the filesystem is unmounted. Feature-gated behind
/// `fuse`. `read_write = true` flips the mount to RW (default RO
/// matches the HPC compute-node use case where writes go via S3).
///
/// Internally:
/// 1. Wraps `fs` in a [`FuseDaemon`].
/// 2. Builds (or reuses) a tokio multi-thread runtime that the bridge
///    spawns its async finalize tasks on.
/// 3. Calls `kiseki_fuse::mount` which spins up the dedicated
///    `kiseki-fuse-session` thread (I-FUSE-5) under a watchdog
///    (I-FUSE-8 default = abort on session-thread crash).
/// 4. Joins the watchdog — returns when the kernel unmounts the FS.
pub fn mount(fs: KisekiFuse, mountpoint: &Path, read_write: bool) -> Result<(), std::io::Error> {
    mount_with(fs, mountpoint, read_write, CacheLimits::from_env())
}

/// [`mount`] with its own limits on how long the mount may cache plaintext
/// without word that the tenant's key still exists (I-CC12, I-CC6).
pub fn mount_with(
    fs: KisekiFuse,
    mountpoint: &Path,
    read_write: bool,
    limits: CacheLimits,
) -> Result<(), std::io::Error> {
    let (gate, rt) = (Arc::clone(fs.gate()), fs.runtime().clone());
    let remote = fs.remote().clone();
    let ask = move || {
        let remote = remote.clone();
        async move { remote.server.tenant_key_state(remote.tenant).await }
    };
    // Nothing is served before the key is confirmed once: the tenant may
    // have been shredded while the gateway still holds its keys.
    let (tx, rx) = std::sync::mpsc::channel();
    let first = crate::key_watch::first_answer(ask.clone(), limits);
    rt.spawn(async move { tx.send(first.await) });
    let confirmed = rx.recv().ok().flatten();
    if confirmed.is_none() {
        tracing::warn!("the tenant's key is not confirmed; the mount answers EIO until it is");
        gate.set_closed(true);
    }
    let own = Arc::new(FuseDaemon::new(fs));
    let daemon: Arc<dyn kiseki_fuse::Filesystem> = Arc::clone(&own) as _;
    let mut mount_options = vec!["-o".to_owned(), "fsname=kiseki".to_owned()];
    if read_write {
        tracing::info!(
            mountpoint = %mountpoint.display(),
            "FUSE mount posture: read-write (default). Use --read-only for RO datasets.",
        );
    } else {
        // Loud log on the RO posture — F-2 (2026-05-15): operators
        // missed this on GCP perf runs because the prior default was
        // silently RO and the first POSIX write returned EROFS with
        // no daemon-side context.
        tracing::warn!(
            mountpoint = %mountpoint.display(),
            "FUSE mount posture: READ-ONLY (--read-only). All writes \
             through this mount will fail with EROFS.",
        );
        mount_options.push("-o".to_owned());
        mount_options.push("ro".to_owned());
    }
    let config = KisekiFuseConfig {
        mount_options,
        ..KisekiFuseConfig::default()
    };
    // kiseki_fuse::mount needs an ambient tokio runtime (the Bridge's
    // async finalize tasks spawn there). The CLI's main is sync, and
    // KisekiFuse uses its own runtime internally via the same `spawn
    // + mem::forget` pattern as `bin/kiseki_client.rs`. We use that
    // pattern here so the runtime survives the mount-call boundary.
    let mount_result = if tokio::runtime::Handle::try_current().is_ok() {
        kiseki_fuse::mount(daemon, mountpoint, config)
    } else {
        let rt_handle = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("kiseki-fuse-rt")
                .build()
                .expect("failed to build kiseki-fuse tokio runtime");
            let handle = runtime.handle().clone();
            std::mem::forget(runtime);
            handle
        })
        .join()
        .expect("kiseki-fuse runtime spawn thread panicked");
        let _enter = rt_handle.enter();
        kiseki_fuse::mount(daemon, mountpoint, config)
    };
    let watchdog =
        mount_result.map_err(|e| std::io::Error::other(format!("FUSE mount failed: {e}")))?;
    let cache = Arc::new(MountCache {
        daemon: own,
        gate,
        pages: watchdog.page_cache(),
    });
    let names = Arc::clone(&cache);
    let watch = rt.spawn(crate::key_watch::watch(ask, limits, cache, confirmed));
    let trim = rt.spawn(trim_names(names));
    let ended = watchdog.join();
    watch.abort();
    trim.abort();
    ended.map_err(|e| std::io::Error::other(format!("FUSE session exited with error: {e}")))
}

/// Keep the kernel from remembering names without number that nothing has.
/// Apart from the requests: the kernel waits for those before it drops a name.
async fn trim_names(cache: Arc<MountCache>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let cache = Arc::clone(&cache);
        let trim = move || {
            while let Some(name) = cache.daemon.fs.excess_name() {
                cache.drop_name(name);
            }
        };
        let _ = tokio::task::spawn_blocking(trim).await;
    }
}

/// The plaintext a mount holds: the kernel's pages of its files and the names
/// that it knows, writes that are not sent, and the names in open directories.
struct MountCache {
    daemon: Arc<FuseDaemon>,
    gate: Arc<crate::fuse_fs::Gate>,
    pages: kiseki_fuse::PageCache,
}

impl MountCache {
    fn drop_name(&self, name: NameIn) {
        if let Err(e) = self.pages.drop_name(name.parent, &name.name) {
            // Without the name: it is the tenant's.
            tracing::error!(parent = name.parent, error = %e, "a cached name not dropped; tried again");
            self.daemon.fs.still_there(name);
        }
    }
}

impl PlaintextCache for MountCache {
    fn wipe(&self, _destroyed: bool) {
        // In this order: no new plaintext, then what is here, then what the
        // kernel has. It waits for a read under way before it drops the page,
        // and for a lookup before it drops the name, so none slips in
        // afterwards.
        self.gate.set_closed(true);
        let wiped = self.daemon.fs.wipe();
        // Before the kernel is asked, which can take its time, and again
        // after: a request under way can have opened a new connection.
        self.daemon.fs.let_go();
        for ino in wiped.files {
            if let Err(e) = self.pages.drop_pages(ino) {
                tracing::error!(ino, error = %e, "cached pages not dropped; tried again");
            }
        }
        // After the content, which matters more: a program can hold up a name
        // for a while.
        for name in wiped.names {
            self.drop_name(name);
        }
        self.daemon.fs.let_go();
    }

    fn resume(&self) {
        self.gate.set_closed(false);
    }
}

#[cfg(test)]
mod read_perf_caps_tests {
    use super::*;

    /// FUSE 2026-05-04 GCP perf disaster: parallel reads measured
    /// 5.78 MB/s aggregate. Root cause was the kernel-default caps —
    /// ~128 KiB readahead (forces N round trips for an N×128 KiB
    /// read) and `keep_cache = false` on open (defeats the page cache
    /// between opens). Pin both fixes here.
    #[test]
    fn open_flags_set_keep_cache_so_repeat_reads_hit_page_cache() {
        assert!(open_options_for_flags(libc::O_RDONLY, true).keep_cache);
        assert!(open_options_for_flags(libc::O_WRONLY | libc::O_APPEND, true).direct_io);
        // Another content than the pages were read from.
        assert!(!open_options_for_flags(libc::O_RDONLY, false).keep_cache);
        assert!(!open_options_for_flags(libc::O_DIRECT, true).keep_cache);
    }

    // It asserts on a compile-time constant on purpose: a regression pin.
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn max_readahead_is_at_least_one_mib_so_large_reads_dont_chunk_to_default() {
        const MIN: u32 = 1024 * 1024;
        assert!(
            MAX_READAHEAD_BYTES >= MIN,
            "FUSE MAX_READAHEAD_BYTES = {MAX_READAHEAD_BYTES}; must be \
             >= {MIN} so the kernel doesn't fall back to its 128 KiB \
             default readahead and fan a single 16 MiB read out into \
             ~128 separate FUSE READ requests.",
        );
    }

    /// Bug 7 (GCP 2026-05-04): every time was 1 January 1970. They are when
    /// the content was stored.
    #[test]
    fn the_times_are_the_files() {
        let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let attr = to_kiseki_fuse_attr(&crate::fuse_fs::FileAttr {
            ino: 42,
            id: 4242,
            size: 1024,
            kind: FileKind::Regular,
            mode: 0o644,
            nlink: 1,
            modified,
            version: 7,
        });
        assert_eq!(
            (attr.mtime, attr.ctime, attr.ino),
            (modified, modified, 4242)
        );
    }
}
