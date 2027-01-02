//! A pool goes from the program that staged it to a mount (ADR-031 §12 K10): what they say to each
//! other over the socket in the pool's directory, and what each does with the pool.

use std::collections::HashSet;
use std::io::{Error, ErrorKind, IoSlice, IoSliceMut, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use rustix::net::{
    recvmsg, sendmsg, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::Zeroize as _;

use super::{
    dirs, Arc, AtomicU64, Duration, Instant, Kept, Key, LockedSecret32, Ordering, Owner, Part,
    Pool, Uuid, Zeroizing,
};

/// How long one side waits for the other to say all that it has to say.
const SAYS_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });
/// How long a question may find nobody while the pool goes from one program to another.
const MOVES_WITHIN: Duration = Duration::from_secs(2);
/// A question has a path at most.
const LONGEST_QUESTION: u64 = 64 << 10;
/// The list of the parts of a hundred thousand files, with room to spare.
const LONGEST_ANSWER: u64 = 1 << 30;

/// What was staged with one path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Dataset {
    /// In the namespace.
    pub path: String,
    /// All its files together.
    pub bytes: u64,
    /// Each file with its version.
    pub files: Vec<(Uuid, u64)>,
}

/// What is asked of the program that has a staged pool.
#[derive(Debug, Deserialize, Serialize)]
pub enum Asks {
    /// To hand it over.
    HandOver {
        /// Whose pool it has to be.
        tenant: Uuid,
        /// Whose pool it has to be.
        whose: [u8; 16],
        /// The only one that it may have something of.
        namespace: Uuid,
        /// The pool may have no more.
        max_bytes: u64,
    },
    /// What is staged.
    Status,
    /// To give up what was staged with this path.
    Release(String),
    /// To give up all of it.
    ReleaseAll,
    /// To fetch what has changed since.
    Refresh,
}

/// The answer.
#[derive(Debug, Deserialize, Serialize)]
pub enum Says {
    /// With the lock and the listening socket.
    HandedOver(Handed, Vec<Dataset>),
    /// What is staged now.
    Staged(Vec<Dataset>),
    /// Why not.
    Refused(String),
    /// Nothing was staged with that path.
    NoSuch,
}

/// The parts of one version of a file.
#[derive(Debug, Deserialize, Serialize)]
struct HandedFile {
    namespace: Uuid,
    file: Uuid,
    version: u64,
    /// Of each part which one it is, the name of its file, and its length.
    parts: Vec<(u64, u64, u64)>,
}

/// What opens the parts of a pool, and where they are.
#[derive(Deserialize, Serialize)]
pub struct Handed {
    key: [u8; 32],
    /// No file of the pool has this name or a later one.
    next: u64,
    files: Vec<HandedFile>,
}

impl std::fmt::Debug for Handed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Handed({} files)", self.files.len())
    }
}

impl Drop for Handed {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

impl Pool {
    /// Keeps the part until it is released. `false`: it is not here.
    pub fn pin(&self, part: &Part) -> bool {
        let mut index = self.index.lock();
        let Some(kept) = index.get_mut(part) else {
            return false;
        };
        kept.is_pinned = true;
        kept.is_replaced = false;
        let used = kept.used;
        index.by_use.remove(&used);
        index.replaced.remove(&used);
        true
    }

    /// Drops what is pinned, but for these versions of files. It may block.
    pub fn release_others(&self, stay: &HashSet<(Uuid, u64)>) {
        let mut index = self.index.lock();
        let mut go = Vec::new();
        for ((namespace, file), versions) in &index.files {
            for ((version, number), kept) in versions {
                if kept.is_pinned && !stay.contains(&(*file, *version)) {
                    go.push(Part {
                        namespace: *namespace,
                        file: *file,
                        version: *version,
                        number: *number,
                    });
                }
            }
        }
        let gone: Vec<_> = go.iter().filter_map(|part| index.take(part)).collect();
        let bytes = index.bytes;
        drop(index);
        for kept in gone {
            self.dirs.remove(kept.number);
        }
        // Another program says it now.
        if self.is_handed_over.load(Ordering::SeqCst) {
            return;
        }
        self.dirs.tell_size(bytes);
    }

    /// Stops, for good, and says what another program needs to go on with the pool. Its files stay.
    /// `None`: it was wiped. It may block.
    pub fn hand_over(&self) -> Option<Handed> {
        let key = self.key.write().take()?;
        self.is_handed_over.store(true, Ordering::SeqCst);
        // Who writes now finds no key, and takes its file away again.
        drop(self.writers.write());
        let index = std::mem::take(&mut *self.index.lock());
        let mut files = Vec::with_capacity(index.files.len());
        for ((namespace, file), versions) in index.files {
            let mut now: Option<HandedFile> = None;
            for ((version, number), kept) in versions {
                // It never took a pool over itself, so it has one key.
                if !Arc::ptr_eq(&kept.key, &key) {
                    continue;
                }
                if now.as_ref().is_some_and(|now| now.version != version) {
                    files.extend(now.take());
                }
                let into = now.get_or_insert_with(|| HandedFile {
                    namespace,
                    file,
                    version,
                    parts: Vec::new(),
                });
                into.parts.push((number, kept.number, kept.len as u64));
            }
            files.extend(now);
        }
        Some(Handed {
            key: *key.bytes.as_bytes(),
            next: key.next.load(Ordering::SeqCst),
            files,
        })
    }

    /// Goes on with a pool that was handed over. What it writes itself is under a key of its own.
    ///
    /// # Errors
    /// It is not in `dir`, or `lock` is not its lock.
    pub fn take_over(
        dir: &Path,
        id: &str,
        lock: OwnedFd,
        handed: &Handed,
        owner: Owner,
        max_bytes: u64,
    ) -> std::io::Result<Self> {
        let own = Key::new()?;
        // The names of the files go on, so none is there already.
        own.next.store(handed.next, Ordering::SeqCst);
        let dirs = dirs::PoolDirs::take_over(dir, id, lock)?;
        let disk = dirs.space();
        #[cfg(test)]
        let disk = {
            drop(disk);
            crate::pool::tests::Disk::roomy()
        };
        let this = Self::with(dirs, Box::new(disk), own, owner, max_bytes);
        let key = Arc::new(Key {
            bytes: LockedSecret32::new(handed.key),
            next: AtomicU64::new(u64::MAX),
        });
        let mut index = this.index.lock();
        for of in &handed.files {
            for (number, name, len) in &of.parts {
                let kept = Kept {
                    number: *name,
                    key: Arc::clone(&key),
                    len: usize::try_from(*len).map_err(|_| ErrorKind::InvalidData)?,
                    is_pinned: true,
                    used: 0,
                    is_replaced: false,
                };
                index.bytes = index.bytes.saturating_add(kept.takes());
                let versions = index.files.entry((of.namespace, of.file)).or_default();
                versions.insert((of.version, *number), kept);
            }
        }
        drop(index);
        Ok(this)
    }

    /// The lock of its directory.
    #[must_use]
    pub fn lock(&self) -> BorrowedFd<'_> {
        self.dirs.lock()
    }

    /// Makes the socket where others ask this program for the pool.
    ///
    /// # Errors
    /// It cannot be made.
    pub fn listen(&self) -> std::io::Result<UnixListener> {
        self.dirs.listen()
    }
}

/// Only programs of the same user speak with each other.
fn is_same_user(stream: &UnixStream) -> std::io::Result<()> {
    let other = rustix::net::sockopt::socket_peercred(stream)?.uid;
    if other == rustix::process::geteuid() {
        return Ok(());
    }
    Err(Error::new(ErrorKind::PermissionDenied, "another user"))
}

/// A stream until then. Who reads and writes a byte now and then holds nobody up.
struct Until<'a>(&'a UnixStream, Instant);

impl Until<'_> {
    fn rest(&self) -> std::io::Result<Option<Duration>> {
        let rest = self.1.saturating_duration_since(Instant::now());
        if rest.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        Ok(Some(rest))
    }
}

impl std::io::Read for Until<'_> {
    fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
        self.0.set_read_timeout(self.rest()?)?;
        self.0.read(into)
    }
}

impl std::io::Write for Until<'_> {
    fn write(&mut self, from: &[u8]) -> std::io::Result<usize> {
        self.0.set_write_timeout(self.rest()?)?;
        // The time counts anew for each piece that the kernel makes of it.
        self.0.write(&from[..from.len().min(16 << 10)])
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn send<T: Serialize>(
    stream: &UnixStream,
    said: &T,
    with: &[BorrowedFd<'_>],
) -> std::io::Result<()> {
    let body = Zeroizing::new(postcard::to_allocvec(said).map_err(Error::other)?);
    let len = (body.len() as u64).to_be_bytes();
    let mut room = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut beside = SendAncillaryBuffer::new(&mut room);
    if !with.is_empty() && !beside.push(SendAncillaryMessage::ScmRights(with)) {
        return Err(ErrorKind::InvalidInput.into());
    }
    stream.set_write_timeout(Some(SAYS_WITHIN))?;
    let mut until = Until(stream, Instant::now() + SAYS_WITHIN);
    let sent = sendmsg(
        stream,
        &[IoSlice::new(&len)],
        &mut beside,
        SendFlags::NOSIGNAL,
    )?;
    until.write_all(&len[sent..])?;
    until.write_all(&body)
}

/// It may take long to begin, as the stream's own time says, and not to come to its end.
fn receive<T: DeserializeOwned>(
    stream: &UnixStream,
    longest: u64,
) -> std::io::Result<(T, Vec<OwnedFd>)> {
    let mut len = [0; 8];
    let mut room = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
    let mut beside = RecvAncillaryBuffer::new(&mut room);
    let got = recvmsg(
        stream,
        &mut [IoSliceMut::new(&mut len)],
        &mut beside,
        RecvFlags::CMSG_CLOEXEC,
    )?;
    let mut until = Until(stream, Instant::now() + SAYS_WITHIN);
    let mut with = Vec::new();
    for message in beside.drain() {
        if let RecvAncillaryMessage::ScmRights(files) = message {
            with.extend(files);
        }
    }
    until.read_exact(&mut len[got.bytes..])?;
    let len = u64::from_be_bytes(len);
    if len > longest {
        return Err(ErrorKind::InvalidData.into());
    }
    let len = usize::try_from(len).map_err(|_| ErrorKind::InvalidData)?;
    let mut body = Zeroizing::new(vec![0; len]);
    until.read_exact(&mut body)?;
    let said = postcard::from_bytes(&body).map_err(|_| ErrorKind::InvalidData)?;
    Ok((said, with))
}

/// What the other side of a new connection asks.
///
/// # Errors
/// It is another user, or says nothing that is known.
pub fn question(stream: &UnixStream) -> std::io::Result<Asks> {
    is_same_user(stream)?;
    stream.set_read_timeout(Some(SAYS_WITHIN))?;
    Ok(receive(stream, LONGEST_QUESTION)?.0)
}

/// Answers it.
///
/// # Errors
/// The other side is gone.
pub fn answer(stream: &UnixStream, says: &Says, with: &[BorrowedFd<'_>]) -> std::io::Result<()> {
    send(stream, says, with)
}

/// Asks the program that has the pool `id` in `dir`.
///
/// # Errors
/// There is none, it is another user's, or it says nothing.
pub fn ask(dir: &Path, id: &str, asks: &Asks) -> std::io::Result<(Says, Vec<OwnedFd>)> {
    let began = Instant::now();
    loop {
        let e = match ask_once(dir, id, asks) {
            Err(e) if began.elapsed() < MOVES_WITHIN => e,
            answer => return answer,
        };
        // It may be on its way from one program to another just now.
        if !matches!(
            e.kind(),
            ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof | ErrorKind::BrokenPipe
        ) {
            return Err(e);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ask_once(dir: &Path, id: &str, asks: &Asks) -> std::io::Result<(Says, Vec<OwnedFd>)> {
    let stream = dirs::connect(dir, id)?;
    is_same_user(&stream)?;
    // To fetch what has changed takes its time.
    let within = (!matches!(asks, Asks::Refresh)).then_some(SAYS_WITHIN);
    stream.set_read_timeout(within)?;
    send(&stream, asks, &[])?;
    receive(&stream, LONGEST_ANSWER)
}

/// A pool that was taken over, with all that belongs to it.
pub struct Taken {
    /// The pool.
    pub pool: Pool,
    /// What is staged in it.
    pub staged: Vec<Dataset>,
    /// Where others ask for it.
    pub door: UnixListener,
}

/// Asks for the pool `id` in `dir`, and goes on with it.
///
/// # Errors
/// Nobody has it, or it is not handed over. If that says so late, the pool is lost.
pub fn take_over(
    dir: &Path,
    id: &str,
    owner: Owner,
    namespace: Uuid,
    max_bytes: u64,
) -> std::io::Result<Taken> {
    let asks = Asks::HandOver {
        tenant: owner.tenant,
        whose: owner.whose,
        namespace,
        max_bytes,
    };
    let (says, with) = ask(dir, id, &asks)?;
    let (handed, staged) = match says {
        Says::HandedOver(handed, staged) => (handed, staged),
        Says::Refused(why) => return Err(Error::other(why)),
        Says::Staged(_) | Says::NoSuch => return Err(ErrorKind::InvalidData.into()),
    };
    let [lock, door] = <[OwnedFd; 2]>::try_from(with).map_err(|_| ErrorKind::InvalidData)?;
    let pool = Pool::take_over(dir, id, lock, &handed, owner, max_bytes)?;
    let door = UnixListener::from(door);
    Ok(Taken { pool, staged, door })
}

/// The pools in `dir` that a program of this user can be asked for.
///
/// # Errors
/// `dir` cannot be read.
pub fn pools(dir: &Path) -> std::io::Result<Vec<String>> {
    dirs::with_socket(dir)
}

#[cfg(test)]
mod tests;
