//! Where a pool lies: `<dir>/<pool id>/` with a lock, its size and its parts (K6, K8). Everything
//! is opened from the directory above it, and no symbolic link is followed.

use std::fs::File;
use std::io::{Error, ErrorKind, Write as _};
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rustix::fs::{
    chmodat, flock, fstat, fstatvfs, mkdirat, openat, renameat, statat, unlinkat, AtFlags, Dir,
    FlockOperation, Mode, OFlags, CWD,
};

const LOCK: &str = "lock";
const SIZE: &str = "size";
const PARTS: &str = "parts";
const SOCKET: &str = "socket";
/// How long a pool may be without its name or its lock before it counts as left.
const MAKING: Duration = Duration::from_secs(600);
const HERE: OFlags = OFlags::NOFOLLOW.union(OFlags::CLOEXEC);

/// How full the file system is, and what other pools have.
pub trait DiskSpace: Send + Sync {
    /// All bytes, and those that this user may still write.
    ///
    /// # Errors
    /// The file system does not say.
    fn space(&self) -> std::io::Result<(u64, u64)>;
    /// The bytes of the other pools of the directory that can be read.
    fn of_others(&self) -> u64;
}

/// How many names are looked at to see what other pools have.
const LOOKED_AT: usize = 1024;

fn open_dir(at: BorrowedFd<'_>, name: &str) -> std::io::Result<OwnedFd> {
    let flags = HERE | OFlags::RDONLY | OFlags::DIRECTORY;
    Ok(openat(at, name, flags, Mode::empty())?)
}

/// To go on from there only: that needs no right to list it.
fn pass_through(at: BorrowedFd<'_>, name: &str) -> std::io::Result<OwnedFd> {
    let flags = HERE | OFlags::PATH | OFlags::DIRECTORY;
    Ok(openat(at, name, flags, Mode::empty())?)
}

/// Nobody but this user and root can change what is in it.
fn is_safe(dir: &OwnedFd, path: &Path) -> std::io::Result<()> {
    let is = fstat(dir)?;
    let me = rustix::process::geteuid().as_raw();
    let of_others = is.st_uid != me && is.st_uid != 0;
    let mode = Mode::from_raw_mode(is.st_mode);
    let open_to_others = mode.intersects(Mode::WGRP | Mode::WOTH) && !mode.contains(Mode::SVTX);
    if of_others || open_to_others {
        let why = format!(
            "{}: others can change what is in it. The directory of a cache and all above it must \
             belong to the user of the mount or to root, and no other may write to them",
            path.display()
        );
        return Err(Error::new(ErrorKind::PermissionDenied, why));
    }
    Ok(())
}

/// Opens `path` step by step from the root. `for_pool`: others may not be able to change what is
/// in any of the directories.
fn walk(path: &Path, for_pool: bool) -> std::io::Result<OwnedFd> {
    let path = std::path::absolute(path)?;
    let mut at = open_dir(CWD, "/")?;
    let mut so_far = std::path::PathBuf::from("/");
    if for_pool {
        is_safe(&at, &so_far)?;
    }
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let name = match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => name,
            _ => return Err(Error::new(ErrorKind::InvalidInput, "a path without `..`")),
        };
        so_far.push(name);
        let name = name.to_str().ok_or(ErrorKind::InvalidInput)?;
        let next = if parts.peek().is_some() {
            pass_through(at.as_fd(), name)
        } else {
            open_dir(at.as_fd(), name)
        };
        at = next.map_err(|e| Error::new(e.kind(), format!("{}: {e}", so_far.display())))?;
        if for_pool {
            is_safe(&at, &so_far)?;
        }
    }
    Ok(at)
}

/// The directories of one pool. The lock is held for as long as this lives.
pub struct PoolDirs {
    above: Arc<OwnedFd>,
    removed: AtomicU64,
    id: String,
    pool: OwnedFd,
    parts: OwnedFd,
    size: File,
    lock: OwnedFd,
}

impl PoolDirs {
    pub fn make(dir: &Path) -> std::io::Result<Self> {
        Self::make_as(dir, uuid::Uuid::new_v4().simple().to_string())
    }

    fn make_as(dir: &Path, id: String) -> std::io::Result<Self> {
        let above = Arc::new(walk(dir, true)?);
        // Under another name until it is locked, so nobody takes it for one that was left.
        let making = format!(".{id}");
        mkdirat(&above, making.as_str(), Mode::RWXU)?;
        Self::fill(&above, id, &making).inspect_err(|_| {
            // It is empty if it could not even be opened.
            if unlinkat(&above, making.as_str(), AtFlags::REMOVEDIR).is_err() {
                let pool = open_dir(above.as_fd(), &making);
                let none = AtomicU64::new(0);
                let _ = pool.and_then(|pool| remove_pool(&above, &making, &pool, &none));
            }
        })
    }

    fn fill(above: &Arc<OwnedFd>, id: String, making: &str) -> std::io::Result<Self> {
        let pool = open_dir(above.as_fd(), making)?;
        let lock = create(&pool, LOCK)?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let size = File::from(create(&pool, SIZE)?);
        mkdirat(&pool, PARTS, Mode::RWXU)?;
        let parts = open_dir(pool.as_fd(), PARTS)?;
        renameat(above, making, above, id.as_str())?;
        Ok(Self {
            above: Arc::clone(above),
            removed: AtomicU64::new(0),
            id,
            pool,
            parts,
            size,
            lock,
        })
    }

    /// The pool `id` in `dir`, which `lock` came with.
    pub fn take_over(dir: &Path, id: &str, lock: OwnedFd) -> std::io::Result<Self> {
        let above = Arc::new(walk(dir, true)?);
        let pool = open_own(&above, id)?;
        let flags = HERE | OFlags::RDONLY | OFlags::NONBLOCK;
        let there = fstat(openat(&pool, LOCK, flags, Mode::empty())?)?;
        let given = fstat(&lock)?;
        if (there.st_dev, there.st_ino) != (given.st_dev, given.st_ino) {
            return Err(ErrorKind::InvalidData.into());
        }
        // It has it already, or nobody does.
        flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
        let size = openat(&pool, SIZE, HERE | OFlags::WRONLY, Mode::empty())?;
        let parts = open_dir(pool.as_fd(), PARTS)?;
        Ok(Self {
            above,
            removed: AtomicU64::new(0),
            id: id.to_owned(),
            pool,
            parts,
            size: File::from(size),
            lock,
        })
    }

    pub fn lock(&self) -> BorrowedFd<'_> {
        self.lock.as_fd()
    }

    pub fn listen(&self) -> std::io::Result<UnixListener> {
        let door = UnixListener::bind(socket_in(&self.pool))?;
        // Nobody else gets into the directory, whatever this is.
        chmodat(
            &self.pool,
            SOCKET,
            Mode::RUSR | Mode::WUSR,
            AtFlags::empty(),
        )?;
        Ok(door)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn space(&self) -> OfDirectory {
        OfDirectory {
            above: Arc::clone(&self.above),
            own: self.id.clone(),
        }
    }

    pub fn removed(&self) -> u64 {
        self.removed.load(Ordering::Relaxed)
    }

    /// Writes a new file. If that fails a part of it may be there, for [`Self::remove`].
    pub fn write(&self, number: u64, sealed: &[u8]) -> std::io::Result<()> {
        let mut file = File::from(create(&self.parts, &name(number))?);
        file.write_all(sealed)
    }

    pub fn read(&self, number: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let flags = HERE | OFlags::RDONLY;
        let file = openat(&self.parts, name(number), flags, Mode::empty())?;
        super::read_all(file, len)
    }

    pub fn remove(&self, number: u64) {
        let _ = unlinkat(&self.parts, name(number), AtFlags::empty());
    }

    /// For the other pools of the directory. Wrong for a moment does no harm.
    pub fn tell_size(&self, bytes: u64) {
        use std::os::unix::fs::FileExt as _;
        let _ = self.size.write_all_at(&bytes.to_le_bytes(), 0);
    }

    pub fn remove_all(&self) {
        if let Err(e) = remove_pool(&self.above, &self.id, &self.pool, &self.removed) {
            tracing::warn!(error = %e, "files of a wiped cache stay, sealed, for the next mount to remove");
        }
    }
}

fn name(number: u64) -> String {
    format!("{number:016x}")
}

fn create(dir: &OwnedFd, name: &str) -> std::io::Result<OwnedFd> {
    let flags = HERE | OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL;
    Ok(openat(dir, name, flags, Mode::RUSR | Mode::WUSR)?)
}

/// A path to a socket is short, and one to a cache need not be.
fn socket_in(pool: &OwnedFd) -> String {
    format!("/proc/self/fd/{}/{SOCKET}", pool.as_raw_fd())
}

/// A pool of this user.
fn open_own(above: &OwnedFd, id: &str) -> std::io::Result<OwnedFd> {
    if is_pool(id) != Some(false) {
        return Err(Error::new(ErrorKind::InvalidInput, "this is no pool's id"));
    }
    let pool = open_dir(above.as_fd(), id)?;
    if fstat(&pool)?.st_uid != rustix::process::geteuid().as_raw() {
        return Err(Error::new(
            ErrorKind::PermissionDenied,
            "another user's pool",
        ));
    }
    Ok(pool)
}

/// To the program that has the pool `id` in `dir`.
pub fn connect(dir: &Path, id: &str) -> std::io::Result<UnixStream> {
    let pool = open_own(&walk(dir, true)?, id)?;
    UnixStream::connect(socket_in(&pool))
}

/// The pools of this user in `dir` that have a socket.
pub fn with_socket(dir: &Path) -> std::io::Result<Vec<String>> {
    let above = walk(dir, true)?;
    let mut all = names(&above, usize::MAX)?;
    all.retain(|id| {
        let pool = open_own(&above, id);
        pool.is_ok_and(|pool| statat(&pool, SOCKET, AtFlags::SYMLINK_NOFOLLOW).is_ok())
    });
    Ok(all)
}

/// The names in a directory, without `.` and `..`, and `most` at most.
fn names(dir: &OwnedFd, most: usize) -> std::io::Result<Vec<String>> {
    let mut all = Vec::new();
    for entry in Dir::read_from(dir)? {
        if all.len() >= most {
            break;
        }
        if let Ok(name) = entry?.file_name().to_str() {
            if name != "." && name != ".." {
                all.push(name.to_owned());
            }
        }
    }
    Ok(all)
}

/// Removes what a pool has, and it. The lock goes last, so nobody takes it for one in the making.
/// What a pool does not have stays, and the pool with it.
/// `removed` counts the files.
fn remove_pool(
    above: &OwnedFd,
    name: &str,
    pool: &OwnedFd,
    removed: &AtomicU64,
) -> std::io::Result<()> {
    match open_dir(pool.as_fd(), PARTS) {
        Ok(parts) => {
            let mut stays = None;
            for part in names(&parts, usize::MAX)? {
                removed.fetch_add(1, Ordering::Relaxed);
                match unlinkat(&parts, part.as_str(), AtFlags::empty()) {
                    Ok(()) | Err(rustix::io::Errno::NOENT) => {}
                    Err(e) => stays = Some(e),
                }
            }
            if let Some(e) = stays {
                return Err(e.into());
            }
            unlinkat(pool, PARTS, AtFlags::REMOVEDIR)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    for file in [SOCKET, SIZE, LOCK] {
        match unlinkat(pool, file, AtFlags::empty()) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(unlinkat(above, name, AtFlags::REMOVEDIR)?)
}

/// Whether nothing is in it that a pool does not have.
fn has_only_parts(pool: &OwnedFd) -> std::io::Result<bool> {
    let is_ours = |name: &String| [LOCK, SIZE, PARTS, SOCKET].contains(&name.as_str());
    if !names(pool, 5)?.iter().all(is_ours) {
        return Ok(false);
    }
    let parts = match open_dir(pool.as_fd(), PARTS) {
        Ok(parts) => names(&parts, usize::MAX)?,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let is_part = |part: &String| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit());
    Ok(parts.iter().all(is_part))
}

/// Whether a pool can have this name, and whether it is one in the making.
fn is_pool(name: &str) -> Option<bool> {
    let id = name.strip_prefix('.').unwrap_or(name);
    let is_id = id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit());
    is_id.then_some(id.len() != name.len())
}

/// Whether pools can be made below `dir`.
///
/// # Errors
/// It is not there, a symbolic link is on the way to it, or others could change what is in it.
pub fn check_dir(dir: &Path) -> std::io::Result<()> {
    walk(dir, true).map(drop)
}

/// Removes the pools below `dir` that nobody holds and that this user may remove (`I-CC8`). How
/// many. The directory may be another user's: no link is followed, and nothing goes of a
/// directory that has something that a pool does not have.
///
/// # Errors
/// `dir` cannot be read.
pub fn remove_abandoned(dir: &Path) -> std::io::Result<usize> {
    remove_older(dir, MAKING)
}

fn remove_older(dir: &Path, making: Duration) -> std::io::Result<usize> {
    let above = walk(dir, false)?;
    let mut removed = 0;
    for name in names(&above, usize::MAX)? {
        if is_pool(&name).is_some_and(|unfinished| {
            let gone = remove_if_left(&above, &name, unfinished, making);
            gone.unwrap_or_else(|e| {
                tracing::debug!(error = %e, "a pool that was left cannot be removed");
                false
            })
        }) {
            removed += 1;
        }
    }
    Ok(removed)
}

fn remove_if_left(
    above: &OwnedFd,
    name: &str,
    unfinished: bool,
    making: Duration,
) -> std::io::Result<bool> {
    let pool = open_dir(above.as_fd(), name)?;
    let flags = HERE | OFlags::RDONLY | OFlags::NONBLOCK;
    let lock = match openat(&pool, LOCK, flags, Mode::empty()) {
        Ok(lock) => Some(lock),
        Err(rustix::io::Errno::NOENT) => None,
        Err(e) => return Err(e.into()),
    };
    if unfinished || lock.is_none() {
        let since = fstat(&pool)?.st_mtime;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = now.map_or(0, |now| now.as_secs());
        let age = now.saturating_sub(u64::try_from(since).unwrap_or(0));
        if age < making.as_secs() {
            return Ok(false);
        }
    }
    if let Some(lock) = &lock {
        match flock(lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(rustix::io::Errno::WOULDBLOCK) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    }
    if !has_only_parts(&pool)? {
        return Ok(false);
    }
    remove_pool(above, name, &pool, &AtomicU64::new(0))?;
    Ok(true)
}

/// The disk below the directory of the pools.
pub struct OfDirectory {
    above: Arc<OwnedFd>,
    own: String,
}

impl OfDirectory {
    fn size_of(&self, name: &str) -> std::io::Result<u64> {
        let pool = open_dir(self.above.as_fd(), name)?;
        let flags = HERE | OFlags::RDONLY | OFlags::NONBLOCK;
        let size = openat(&pool, SIZE, flags, Mode::empty())?;
        let size = super::read_all(size, 8)?;
        Ok(u64::from_le_bytes(size.try_into().unwrap_or_default()))
    }
}

impl DiskSpace for OfDirectory {
    fn space(&self) -> std::io::Result<(u64, u64)> {
        let is = fstatvfs(self.above.as_fd())?;
        let bytes = |blocks: u64| blocks.saturating_mul(is.f_frsize);
        Ok((bytes(is.f_blocks), bytes(is.f_bavail)))
    }

    fn of_others(&self) -> u64 {
        let all = names(&self.above, LOOKED_AT).unwrap_or_default();
        let pools = all.iter().filter(|name| is_pool(name).is_some());
        let others = pools.filter(|name| **name != self.own);
        let sizes = others.filter_map(|name| self.size_of(name).ok());
        sizes.fold(0, u64::saturating_add)
    }
}

#[cfg(test)]
mod tests;
