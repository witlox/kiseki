//! What a mount does with its [`Pool`] (ADR-031 §12 K3 to K5, K9, K11): which version a read is of,
//! which parts are worth keeping, and whether anything may be kept.
//!
//! A read that cannot be answered from here goes to the server as if there were no cache.

use std::collections::HashMap;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_proto::v1::native as np;
use kiseki_proto::v1::CacheMode;
use parking_lot::Condvar;
use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};
use zeroize::Zeroizing;

use crate::client_cache_kernel::{
    is_cache_mode_allowed, resolve_effective_cache_mode, CACHE_MODE_BYPASS, CACHE_MODE_ORGANIC,
    CACHE_MODE_PINNED,
};
use crate::pool::{
    remove_abandoned, take_over, Content, Dataset, NotKept, Owner, Part, Pool, Workers, PART,
};
use crate::posix::{NoVersion, OfVersion, Remote};
use crate::versions::{Now, Version, Versions};

mod stage;

pub use stage::{Ended, NotStaged, Source, Stager};

/// How often the policy is asked for (K4).
const ASK_EVERY: Duration = Duration::from_secs(30);
/// When to look once more for pools that nobody has, after a staged one was not to be had.
const LOOK_AGAIN_AFTER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
/// For how long what is there is served after the last question that got a *yes*.
const YES_HOLDS: Duration = Duration::from_secs(300);
/// An open file shows a change after this at most, whatever a policy says.
const LONGEST_TTL_MS: u64 = 5000;
/// What may wait to be written to the disk, with what is being fetched for it.
const MOST_WAITING: u64 = 64 << 20;
/// How long nothing is fetched whole after that was in vain.
const IN_VAIN_FOR: Duration = Duration::from_secs(5);
/// How long a whole part may take. After that who waits for it asks for its bytes only.
const FETCH_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
/// How long a read waits for the disk, and how long it is left alone after that.
const DISK_WITHIN: Duration = Duration::from_secs(2);
const DISK_RESTS: Duration = Duration::from_secs(30);
/// How long the end of a mount waits without any file going.
const END_WITHIN: Duration = Duration::from_secs(5);
/// How long a file is read without the cache that had another version each time.
const RESTLESS_FOR: Duration = Duration::from_secs(5);
/// How long a server is not asked again for what it did not know.
const OLD_SERVER_FOR: Duration = Duration::from_secs(60);
/// How often a read begins anew because the file has another version.
const TRIES: usize = 3;

/// What a mount is started with.
#[derive(Clone, Debug)]
pub struct CacheOptions {
    /// Below it the mount makes its pool.
    pub dir: PathBuf,
    /// One of the `CACHE_MODE_*`. `None`: what the policy has as its default.
    pub mode: Option<u8>,
    /// At most so much, also if the policy allows more.
    pub max_bytes: Option<u64>,
    /// The id of a pool that was staged for this mount (K10).
    pub pool: Option<String>,
}

/// What a mount took from the first policy that let it keep something. A later one changes nothing
/// of it (`I-CC10`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Terms {
    mode: u8,
    max_bytes: u64,
    ttl_ms: u64,
    staging: bool,
}

impl Terms {
    /// `is_staged`: what is staged is for this mount, or this program stages it.
    fn of(policy: &np::GetCachePolicyResponse, asked: &CacheOptions, is_staged: bool) -> Self {
        let has = |mode: CacheMode| policy.modes().any(|allowed| allowed == mode);
        let may = |code| {
            is_cache_mode_allowed(
                code,
                has(CacheMode::Pinned),
                has(CacheMode::Organic),
                has(CacheMode::Bypass),
            )
        };
        // No mode has this number.
        let wanted = asked.mode.unwrap_or(u8::MAX);
        let organic = may(CACHE_MODE_ORGANIC);
        // Where only what was staged may be kept, a mount for which something was keeps that.
        let is_pinned = is_staged && !organic && may(CACHE_MODE_PINNED);
        let default = if is_pinned {
            CACHE_MODE_PINNED
        } else {
            CACHE_MODE_ORGANIC
        };
        let mode = resolve_effective_cache_mode(
            policy.enabled,
            wanted,
            // To keep nothing is always allowed.
            wanted == CACHE_MODE_BYPASS || may(wanted),
            default,
            is_pinned || organic,
            organic,
        );
        Self {
            mode,
            max_bytes: policy.max_bytes.min(asked.max_bytes.unwrap_or(u64::MAX)),
            ttl_ms: policy.metadata_ttl_ms.min(LONGEST_TTL_MS),
            staging: policy.staging,
        }
    }
}

/// What came of fetching a whole part.
enum Fetched {
    Is(Zeroizing<Vec<u8>>),
    /// The file has another version.
    Other,
    Failed(NoVersion),
}

type Answer = watch::Receiver<Option<Arc<Fetched>>>;

struct Fetch {
    number: u64,
    answer: Answer,
    task: tokio::task::AbortHandle,
}

impl Drop for Fetch {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// What reads have asked for lately (K9).
#[derive(Default)]
struct Habits {
    /// Of each file the part that was read last.
    last: HashMap<(uuid::Uuid, u64), u64>,
    /// How many bytes of a part were asked for since when.
    asked: HashMap<Part, (Instant, u64)>,
}

impl Habits {
    /// How many files and parts are remembered.
    const MOST: usize = 4096;
    const LATELY: Duration = Duration::from_secs(60);

    /// `asked` bytes of `part`, which has `len`, are read, from the start of the file or not.
    /// Whether the part is worth fetching whole.
    fn read(
        &mut self,
        part: &Part,
        (asked, len): (u64, u64),
        from_start: bool,
        now: Instant,
    ) -> bool {
        let file = (part.file, part.version);
        if self.last.len() >= Self::MOST && !self.last.contains_key(&file) {
            self.last.clear();
        }
        let before = self.last.insert(file, part.number);
        let goes_on = before.is_some_and(|before| before.checked_add(1) == Some(part.number));
        if self.asked.len() >= Self::MOST && !self.asked.contains_key(part) {
            let lately = |since: Instant| now.duration_since(since) < Self::LATELY;
            self.asked.retain(|_, (since, _)| lately(*since));
            if self.asked.len() >= Self::MOST {
                self.asked.clear();
            }
        }
        let (since, sum) = self.asked.entry(*part).or_insert((now, 0));
        if now.duration_since(*since) >= Self::LATELY {
            (*since, *sum) = (now, 0);
        }
        *sum = sum.saturating_add(asked);
        goes_on || from_start || *sum > len / 2
    }
}

#[derive(Default)]
struct State {
    /// The key is not confirmed: nothing is kept until it is.
    is_closed: bool,
    /// How often a pool was given up, or all was dropped.
    wipes: u64,
    terms: Option<Terms>,
    pool: Option<Arc<Pool>>,
    /// Those that are wiped, and whose files are not gone yet.
    leaving: Vec<Arc<Pool>>,
    /// One is being made.
    is_making: bool,
    /// When the last question was asked that got an answer about keeping.
    heard: Option<Instant>,
    /// What it was.
    says: np::MayKeep,
    last_yes: Option<Instant>,
    /// Until then a server was too old.
    old_server: Option<Instant>,
    /// Until then nothing is fetched whole.
    in_vain: Option<Instant>,
    /// Until then the disk is left alone.
    disk_rests: Option<Instant>,
    fetches: HashMap<Part, Fetch>,
    fetched: u64,
    habits: Habits,
    /// What is staged in the pool.
    staged: Vec<Dataset>,
    /// Answers those that ask for it.
    attends: Option<tokio::task::AbortHandle>,
    /// The staged pool of the options was asked for.
    has_asked: bool,
}

/// A pool, and if it was staged what is in it and where others ask for it.
type Made = std::io::Result<(Pool, Option<(Vec<Dataset>, UnixListener)>)>;

/// What a read goes by.
#[derive(Clone)]
struct Using {
    pool: Arc<Pool>,
    terms: Terms,
}

struct Inner {
    remote: Remote,
    /// Runs the calls to the server that more than one read may wait for. Nothing that touches the
    /// disk: the end of a runtime waits for that.
    rt: tokio::runtime::Handle,
    options: CacheOptions,
    workers: Workers,
    state: Mutex<State>,
    /// See [`MOST_WAITING`].
    waiting: Arc<AtomicU64>,
    /// Rings when the mount goes on after a wipe.
    resumed: tokio::sync::Notify,
    /// Rings when a pool has left.
    left: Condvar,
    /// One stages at a time.
    staging: tokio::sync::Mutex<()>,
    /// This program stages for a mount, and gives the pool to it.
    hands_over: bool,
    /// How it ended with what this program staged.
    ended: watch::Sender<Option<Ended>>,
    counts: Counts,
}

/// How reads were answered.
#[derive(Default)]
struct Counts {
    from_disk: AtomicU64,
    from_server: AtomicU64,
    /// Reads that had no cache to ask.
    aside: AtomicU64,
}

/// What a cache has done so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Counted {
    /// Parts of reads that came from the disk.
    pub from_disk: u64,
    /// Parts of reads that came from a server.
    pub from_server: u64,
    /// Reads that went past the cache.
    pub aside: u64,
    /// How much is on the disk now.
    pub bytes: u64,
    /// How often all was dropped.
    pub wipes: u64,
}

/// Counts what waits while it lives.
struct Waits(Arc<AtomicU64>, u64);

impl Waits {
    fn try_new(all: &Arc<AtomicU64>, bytes: u64) -> Option<Self> {
        let before = all.fetch_add(bytes, Ordering::Relaxed);
        let this = Self(Arc::clone(all), bytes);
        (before + bytes <= MOST_WAITING).then_some(this)
    }
}

impl Drop for Waits {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

/// How one part of a read is answered.
enum Way {
    /// It is in the pool, as far as is known.
    Opened(oneshot::Receiver<Option<Content>>),
    Fetched(Answer),
    /// These bytes only.
    Range,
}

/// The part of the file from which one read takes some bytes.
struct Piece {
    part: Part,
    /// Of the whole part.
    len: u64,
    /// The bytes of it that are wanted.
    from: u64,
    to: u64,
}

fn pieces(
    namespace: uuid::Uuid,
    file: uuid::Uuid,
    version: Version,
    at: u64,
    end: u64,
) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut at = at;
    while at < end {
        let number = at / PART;
        let start = number * PART;
        let to = (end - start).min(PART);
        let part = Part {
            namespace,
            file,
            version: version.number,
            number,
        };
        pieces.push(Piece {
            part,
            len: (version.size - start).min(PART),
            from: at - start,
            to,
        });
        at = start + to;
    }
    pieces
}

/// Of which file a read is.
pub(crate) struct OfFile<'a> {
    pub(crate) node: np::Node,
    pub(crate) id: uuid::Uuid,
    pub(crate) versions: &'a Versions,
    pub(crate) asking: &'a Asking,
}

/// One question at a time is asked about the version of a file.
#[derive(Default)]
pub(crate) struct Asking {
    /// When the last one was asked that failed, and how it did. Who began to wait before that need
    /// not ask, too. Who began later does: the servers may be back.
    failed: tokio::sync::Mutex<Option<(Instant, NoVersion)>>,
    /// Until then the file is read without the cache.
    restless: Mutex<Option<Instant>>,
    /// Until then no part of it is fetched whole, since one could not be had.
    in_vain: Arc<Mutex<Option<Instant>>>,
}

fn is_before(until: Option<Instant>) -> bool {
    until.is_some_and(|until| Instant::now() < until)
}

/// Does what may block on a thread of its own.
async fn apart<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tell, done) = oneshot::channel();
    let thread = std::thread::Builder::new().name("kiseki-cache".to_owned());
    let job = move || {
        let _ = tell.send(job());
    };
    thread.spawn(job).ok()?;
    done.await.ok()
}

/// The cache of a mount. Clones are the same one.
#[derive(Clone)]
pub(crate) struct DiskCache(Arc<Inner>);

impl DiskCache {
    /// Nothing is kept before [`Self::tend`] has heard that it may be.
    pub(crate) fn new(
        remote: Remote,
        rt: tokio::runtime::Handle,
        options: CacheOptions,
    ) -> std::io::Result<Self> {
        Self::with(remote, rt, options, false)
    }

    fn with(
        remote: Remote,
        rt: tokio::runtime::Handle,
        options: CacheOptions,
        hands_over: bool,
    ) -> std::io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            remote,
            rt,
            options,
            workers: Workers::start()?,
            state: Mutex::default(),
            waiting: Arc::default(),
            resumed: tokio::sync::Notify::new(),
            left: Condvar::new(),
            staging: tokio::sync::Mutex::default(),
            hands_over,
            ended: watch::Sender::new(None),
            counts: Counts::default(),
        })))
    }

    /// For a library: a mount has nobody who asks.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) fn counted(&self) -> Counted {
        let counts = &self.0.counts;
        let state = self.0.state.lock();
        Counted {
            from_disk: counts.from_disk.load(Ordering::Relaxed),
            from_server: counts.from_server.load(Ordering::Relaxed),
            aside: counts.aside.load(Ordering::Relaxed),
            bytes: state.pool.as_ref().map_or(0, |pool| pool.bytes()),
            wipes: state.wipes,
        }
    }

    /// Asks for the policy, again and again. Ends if this mount keeps nothing whatever is said.
    pub(crate) async fn tend(self) {
        let dir = self.0.options.dir.clone();
        if let Some(Err(e)) = apart(move || remove_abandoned(&dir)).await {
            tracing::warn!(error = %e, "pools that nobody holds are not removed from the cache directory");
        }
        while self.ask_policy().await {
            let spread = u32::from(uuid::Uuid::new_v4().as_bytes()[0]);
            let pause = ASK_EVERY / 10 * 9 + ASK_EVERY / 10 * spread / 255;
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                () = self.0.resumed.notified() => {}
            }
        }
    }

    /// Whether to ask again later.
    pub(crate) async fn ask_policy(&self) -> bool {
        let wipes = {
            let state = self.0.state.lock();
            if state.is_closed {
                return true;
            }
            state.wipes
        };
        let asked = Instant::now();
        // One question may not take the time of the next.
        let answer = tokio::time::timeout(ASK_EVERY, self.0.remote.cache_policy()).await;
        let policy = match answer {
            Ok(Ok(policy)) => policy,
            Ok(Err(e)) => {
                tracing::debug!(error = ?e, "no answer on what may be kept");
                return true;
            }
            Err(_) => return true,
        };
        self.heard(asked, policy.may_keep());
        if policy.may_keep() != np::MayKeep::Yes {
            return true;
        }
        let terms = *self.0.state.lock().terms.get_or_insert_with(|| {
            let options = &self.0.options;
            let is_staged = self.0.hands_over || options.pool.is_some();
            let terms = Terms::of(&policy, options, is_staged);
            tracing::info!(?terms, "the policy of this mount's cache");
            terms
        });
        if terms.mode == CACHE_MODE_BYPASS || terms.max_bytes == 0 {
            tracing::warn!("this mount keeps nothing in its cache directory: the policy does not allow it, or it was asked not to");
            return false;
        }
        let Ok(whose) = <[u8; 16]>::try_from(policy.whose.as_slice()) else {
            self.give_up(&mut self.0.state.lock());
            return true;
        };
        let owner = Owner {
            tenant: self.0.remote.tenant.0,
            whose,
        };
        self.own(owner, terms, wipes).await;
        true
    }

    /// Has a pool of this owner, unless all was dropped since there were as many `wipes`.
    async fn own(&self, owner: Owner, terms: Terms, wipes: u64) {
        let (wipes, has_asked) = {
            let mut state = self.0.state.lock();
            let pool = state.pool.as_ref();
            if state.is_closed
                || state.wipes != wipes
                || pool.is_some_and(|pool| *pool.owner() == owner)
            {
                return;
            }
            // Before there is a new one, which can fail.
            self.give_up(&mut state);
            state.is_making = true;
            let has_asked = std::mem::replace(&mut state.has_asked, true);
            (state.wipes, has_asked)
        };
        let dir = self.0.options.dir.clone();
        let staged = self.0.options.pool.clone().filter(|_| !has_asked);
        if staged.is_some() && !terms.staging {
            tracing::warn!("what was staged for this mount is not used: the policy does not allow staging any more");
        }
        let staged = staged.filter(|_| terms.staging);
        let (namespace, this) = (self.0.remote.namespace.0, self.clone());
        let begin = move || {
            if let Some(id) = staged {
                match take_over(&dir, &id, owner, namespace, terms.max_bytes) {
                    Ok(taken) => return Ok((taken.pool, Some((taken.staged, taken.door)))),
                    Err(e) => {
                        tracing::warn!(error = %e, "the staged cache is not to be had, and what was staged is fetched again when it is read");
                        this.looks_again();
                    }
                }
            }
            Pool::make(&dir, owner, terms.max_bytes).map(|pool| (pool, None))
        };
        let made = apart(begin).await;
        let Some((pool, door)) = self.has_begun(made, wipes) else {
            return;
        };
        let Some(door) = door else {
            tracing::info!(pool = pool.id(), "a cache was made");
            return;
        };
        tracing::info!(pool = pool.id(), "the staged cache is this mount's now");
        // A refresh may have been under way, and the next one begins after this.
        let (stay, of) = (self.0.state.lock().stay(), Arc::clone(&pool));
        apart(move || of.release_others(&stay)).await;
        if let Err(e) = self.attend(&pool, door) {
            tracing::warn!(error = %e, "nobody can ask this mount for what is staged");
        }
    }

    /// Who had the staged pool may have ended without it, and its files take up room.
    fn looks_again(&self) {
        let dir = self.0.options.dir.clone();
        self.0.rt.spawn(async move {
            tokio::time::sleep(LOOK_AGAIN_AFTER).await;
            apart(move || remove_abandoned(&dir)).await
        });
    }

    /// Puts the pool in use, and says where others ask for it if it was staged.
    fn has_begun(
        &self,
        made: Option<Made>,
        wipes: u64,
    ) -> Option<(Arc<Pool>, Option<UnixListener>)> {
        let mut state = self.0.state.lock();
        state.is_making = false;
        self.0.left.notify_all();
        let (pool, taken) = match made? {
            Ok((pool, taken)) => (Arc::new(pool), taken),
            Err(e) => {
                tracing::error!(error = %e, "no cache can be made in the cache directory (I-CC7)");
                return None;
            }
        };
        // What was given up meanwhile has the pool leave, too.
        let is_late = state.is_closed || state.wipes != wipes;
        state.pool = Some(Arc::clone(&pool));
        if is_late {
            self.give_up(&mut state);
            return None;
        }
        let (staged, door) = taken.unzip();
        state.staged = staged.unwrap_or_default();
        Some((pool, door))
    }

    /// Forgets the key of the pool at once, and all that is on its way to it. Its files go later.
    fn give_up(&self, state: &mut State) {
        state.wipes += 1;
        state.fetches.clear();
        state.habits = Habits::default();
        state.in_vain = None;
        state.staged.clear();
        if let Some(attends) = state.attends.take() {
            attends.abort();
        }
        let Some(pool) = state.pool.take() else {
            return;
        };
        self.0.ended.send_replace(Some(Ended::Dropped));
        pool.wipe();
        state.leaving.push(Arc::clone(&pool));
        let remove = || {
            let (this, pool) = (self.clone(), Arc::clone(&pool));
            move || {
                pool.remove_files();
                let mut state = this.0.state.lock();
                state.leaving.retain(|other| !Arc::ptr_eq(other, &pool));
                this.0.left.notify_all();
            }
        };
        let thread = std::thread::Builder::new().name("kiseki-cache".to_owned());
        if thread.spawn(remove()).is_err() && !self.0.workers.try_do(remove()) {
            tracing::warn!("a wiped pool is left for the next mount to remove");
        }
    }

    /// K4: an answer to a question that was asked `asked`.
    fn heard(&self, asked: Instant, says: np::MayKeep) {
        let mut state = self.0.state.lock();
        if state.heard.is_some_and(|heard| asked < heard) {
            return;
        }
        state.heard = Some(asked);
        state.says = says;
        match says {
            np::MayKeep::Yes => state.last_yes = Some(asked),
            np::MayKeep::Unspecified => {}
            np::MayKeep::No => {
                // A mount has one bucket, so all of it goes. The next yes makes a new pool.
                state.last_yes = None;
                self.give_up(&mut state);
            }
        }
    }

    /// What reads go by now. `None`: there is no cache for them.
    fn using(&self) -> Option<Using> {
        let state = self.0.state.lock();
        if state.is_closed || state.last_yes.is_none_or(|yes| yes.elapsed() > YES_HOLDS) {
            return None;
        }
        if is_before(state.old_server) || is_before(state.disk_rests) {
            return None;
        }
        Some(Using {
            pool: Arc::clone(state.pool.as_ref()?),
            terms: state.terms?,
        })
    }

    /// `I-CC12`, `I-CC6`: forgets the keys of the pool at once, and all that is on its way to it.
    /// Nothing is kept until [`Self::resume`].
    pub(crate) fn wipe(&self) {
        let mut state = self.0.state.lock();
        state.is_closed = true;
        state.last_yes = None;
        state.says = np::MayKeep::Unspecified;
        self.give_up(&mut state);
    }

    pub(crate) fn resume(&self) {
        self.0.state.lock().is_closed = false;
        self.0.resumed.notify_one();
    }

    /// The mount ends: the files go before this returns, unless the disk hangs.
    pub(crate) fn end(&self) {
        self.wipe();
        let removed = |state: &State| state.leaving.iter().map(|pool| pool.removed()).sum::<u64>();
        let mut state = self.0.state.lock();
        while state.is_making || !state.leaving.is_empty() {
            let before = removed(&state);
            let waited = self.0.left.wait_for(&mut state, END_WITHIN);
            if waited.timed_out() && removed(&state) == before {
                tracing::warn!("no file of the cache could be removed for {END_WITHIN:?}: they stay, sealed, for the next mount to remove");
                return;
            }
        }
    }

    /// Bytes of a file. `None`: ask the server as without a cache.
    ///
    /// # Errors
    /// An errno.
    pub(crate) async fn read(
        &self,
        file: &OfFile<'_>,
        at: u64,
        size: u64,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, i32> {
        let read = self.read_if_kept(file, at, size).await;
        if matches!(read, Ok(None)) {
            self.0.counts.aside.fetch_add(1, Ordering::Relaxed);
        }
        read
    }

    async fn read_if_kept(
        &self,
        file: &OfFile<'_>,
        at: u64,
        size: u64,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, i32> {
        if is_before(*file.asking.restless.lock()) {
            return Ok(None);
        }
        for _ in 0..TRIES {
            let Some(using) = self.using() else {
                return Ok(None);
            };
            let read = async {
                let Some(version) = self.version_of(file, using.terms.ttl_ms).await? else {
                    return Ok(None);
                };
                let content = self.read_version(file, &using, version, at, size).await?;
                if content.is_none() {
                    file.versions.doubt(version);
                }
                Ok(content.map(Some))
            };
            match read.await {
                Ok(Some(content)) => return Ok(content),
                // Another version, or none.
                Ok(None) => {}
                Err(NoVersion::Errno(e)) => return Err(e),
                Err(NoVersion::OldServer) => {
                    self.0.state.lock().old_server = Some(Instant::now() + OLD_SERVER_FOR);
                    file.versions.forget();
                    return Ok(None);
                }
            }
        }
        *file.asking.restless.lock() = Some(Instant::now() + RESTLESS_FOR);
        Ok(None)
    }

    /// The version that a read is of, confirmed or asked for if it has to be (K3).
    async fn version_of(
        &self,
        file: &OfFile<'_>,
        ttl_ms: u64,
    ) -> Result<Option<Version>, NoVersion> {
        let began = Instant::now();
        let counts = || match file.versions.at(began, ttl_ms) {
            Now::Counts(version) => Some(version),
            Now::WasLast(_) | Now::Unknown => None,
        };
        let version = if let Some(version) = counts() {
            Some(version)
        } else {
            let mut failed = file.asking.failed.lock().await;
            // Whoever had it before has asked for this one, too.
            if let Some((_, e)) = failed.filter(|(at, _)| *at >= began) {
                return Err(e);
            }
            if counts().is_none() {
                let at = Instant::now();
                let asked = self.ask_version(file, ttl_ms).await;
                *failed = asked.err().map(|e| (at, e));
                asked?;
            }
            counts()
        };
        if let Some(version) = version.filter(|v| file.versions.is_new(v.number)) {
            if let Some(using) = self.using() {
                let namespace = self.0.remote.namespace.0;
                using.pool.has_version(namespace, file.id, version.number);
            }
        }
        Ok(version)
    }

    /// Has the version confirmed, or asks which it is.
    async fn ask_version(&self, file: &OfFile<'_>, ttl_ms: u64) -> Result<(), NoVersion> {
        if !self.is_confirmed(file, ttl_ms).await? {
            let asked = file.versions.ask();
            let answer = self.ask(file, (0, 0), None, true).await?;
            file.versions.strict(asked, answer.version);
        }
        Ok(())
    }

    async fn is_confirmed(&self, file: &OfFile<'_>, ttl_ms: u64) -> Result<bool, NoVersion> {
        if file.versions.at(Instant::now(), ttl_ms) == Now::Unknown {
            return Ok(false);
        }
        let asked = file.versions.ask();
        let answer = self.ask(file, (0, 0), None, false).await?;
        let number = answer.version.map(|version| version.number);
        Ok(file.versions.confirmed(asked, number))
    }

    async fn ask(
        &self,
        file: &OfFile<'_>,
        range: (u64, u64),
        version: Option<u64>,
        is_strict: bool,
    ) -> Result<OfVersion, NoVersion> {
        self.ask_for(file.node.clone(), range, version, is_strict)
            .await
    }

    async fn ask_for(
        &self,
        node: np::Node,
        range: (u64, u64),
        version: Option<u64>,
        is_strict: bool,
    ) -> Result<OfVersion, NoVersion> {
        let asked = Instant::now();
        let remote = &self.0.remote;
        let answer = remote.read_version(node, range, version, is_strict).await?;
        self.heard(asked, answer.may_keep);
        Ok(answer)
    }

    /// Bytes of one version. `None`: the file has another.
    async fn read_version(
        &self,
        file: &OfFile<'_>,
        using: &Using,
        version: Version,
        at: u64,
        size: u64,
    ) -> Result<Option<Zeroizing<Vec<u8>>>, NoVersion> {
        let end = at.saturating_add(size).min(version.size);
        let namespace = self.0.remote.namespace.0;
        let pieces = pieces(namespace, file.id, version, at, end);
        // All begin before the first is waited for.
        let ways: Vec<_> = pieces
            .iter()
            .map(|piece| self.way(file, using, piece, at))
            .collect();
        let length = usize::try_from(end.saturating_sub(at)).unwrap_or(0);
        let mut content = Zeroizing::new(Vec::with_capacity(length));
        for (piece, way) in pieces.iter().zip(ways) {
            if !self.take(file, using, piece, way, &mut content).await? {
                return Ok(None);
            }
        }
        Ok(Some(content))
    }

    fn way(&self, file: &OfFile<'_>, using: &Using, piece: &Piece, at: u64) -> Way {
        let is_worth_it = {
            let mut state = self.0.state.lock();
            let sizes = (piece.to - piece.from, piece.len);
            let habits = &mut state.habits;
            let is_worth_it = habits.read(&piece.part, sizes, at == 0, Instant::now());
            if let Some(fetch) = state.fetches.get(&piece.part) {
                return Way::Fetched(fetch.answer.clone());
            }
            is_worth_it
        };
        if using.pool.has(&piece.part) {
            let (tell, opened) = oneshot::channel();
            let (pool, part) = (Arc::clone(&using.pool), piece.part);
            let open = move || {
                // Who gave up meanwhile needs it no more.
                if !tell.is_closed() {
                    let _ = tell.send(pool.serve(&part));
                }
            };
            if self.0.workers.try_do(open) {
                return Way::Opened(opened);
            }
        }
        if is_worth_it {
            if let Some(answer) = self.fetch(file, using, piece) {
                return Way::Fetched(answer);
            }
        }
        Way::Range
    }

    /// Puts what `piece` says into `content`. `false`: the file has another version.
    async fn take(
        &self,
        file: &OfFile<'_>,
        using: &Using,
        piece: &Piece,
        way: Way,
        content: &mut Vec<u8>,
    ) -> Result<bool, NoVersion> {
        let mut put = |whole: &[u8]| {
            let wanted = whole.get(index(piece.from)..index(piece.to));
            content.extend_from_slice(wanted.unwrap_or_default());
            wanted.is_some()
        };
        let mut way = way;
        if let Way::Opened(opened) = way {
            way = match tokio::time::timeout(DISK_WITHIN, opened).await {
                Ok(Ok(Some(whole))) => {
                    self.0.counts.from_disk.fetch_add(1, Ordering::Relaxed);
                    return Ok(put(&whole));
                }
                // It was worth keeping before.
                Ok(_) => {
                    let again = self.fetch(file, using, piece);
                    again.map_or(Way::Range, Way::Fetched)
                }
                Err(_) => {
                    tracing::warn!("the disk of the cache does not answer, and is left alone for a while (I-CC7)");
                    self.0.state.lock().disk_rests = Some(Instant::now() + DISK_RESTS);
                    Way::Range
                }
            };
        }
        self.0.counts.from_server.fetch_add(1, Ordering::Relaxed);
        if let Way::Fetched(mut answer) = way {
            // An error: it was given up, since all is dropped.
            if let Ok(fetched) = answer.wait_for(Option::is_some).await.map(|f| f.clone()) {
                match fetched.as_deref() {
                    Some(Fetched::Is(whole)) => return Ok(put(whole)),
                    Some(Fetched::Other) => return Ok(false),
                    Some(Fetched::Failed(NoVersion::OldServer)) => {
                        return Err(NoVersion::OldServer)
                    }
                    // Of bytes, perhaps, that this read does not want (I-CC7).
                    Some(Fetched::Failed(NoVersion::Errno(_))) | None => {}
                }
            }
        }
        let range = (piece.part.number * PART + piece.from, piece.to - piece.from);
        let answer = self
            .ask(file, range, Some(piece.part.version), true)
            .await?;
        let is_that = answer.version.map(|version| version.number) == Some(piece.part.version);
        let is_whole = answer.data.len() as u64 == range.1;
        content.extend_from_slice(&answer.data);
        Ok(is_that && is_whole)
    }

    /// Fetches a whole part, once however many want it, and keeps it. `None`: it would not be kept.
    fn fetch(&self, file: &OfFile<'_>, using: &Using, piece: &Piece) -> Option<Answer> {
        let part = piece.part;
        let mut state = self.0.state.lock();
        if let Some(fetch) = state.fetches.get(&part) {
            return Some(fetch.answer.clone());
        }
        let is_that = |pool: &Arc<Pool>| Arc::ptr_eq(pool, &using.pool);
        let is_in_vain = is_before(state.in_vain) || is_before(*file.asking.in_vain.lock());
        // What is pinned is what was staged, and nothing else (K10).
        let is_kept = using.terms.mode == CACHE_MODE_ORGANIC && state.says == np::MayKeep::Yes;
        if !is_kept || is_in_vain || !state.pool.as_ref().is_some_and(is_that) {
            return None;
        }
        let waits = Waits::try_new(&self.0.waiting, piece.len)?;
        state.fetched += 1;
        let number = state.fetched;
        let (tell, answer) = watch::channel(None);
        let (this, using, node) = (self.clone(), using.clone(), file.node.clone());
        let in_vain = Arc::clone(&file.asking.in_vain);
        let len = piece.len;
        let task = async move {
            let range = (part.number * PART, len);
            let got = this.ask_for(node, range, Some(part.version), true);
            let got = tokio::time::timeout(FETCH_WITHIN, got).await;
            let got = got.unwrap_or(Err(NoVersion::Errno(libc::EIO)));
            if got.is_err() {
                // It may be about this file only.
                *in_vain.lock() = Some(Instant::now() + IN_VAIN_FOR);
            }
            let mut hash = Vec::new();
            let mut may_keep = false;
            let fetched = match got {
                Err(e) => Fetched::Failed(e),
                Ok(got)
                    if got.version.map(|version| version.number) == Some(part.version)
                        && got.data.len() as u64 == len =>
                {
                    may_keep = got.may_keep == np::MayKeep::Yes;
                    hash = got.sha256;
                    Fetched::Is(got.data)
                }
                Ok(_) => Fetched::Other,
            };
            let fetched = Arc::new(fetched);
            if !may_keep {
                // First: who comes now asks anew.
                this.done(&part, number);
                tell.send_replace(Some(fetched));
                return;
            }
            // Whoever waits has it before the disk does.
            tell.send_replace(Some(Arc::clone(&fetched)));
            let this_too = this.clone();
            // The content goes when `state.fetches` forgets it, and not when a thread is free.
            let fetched = Arc::downgrade(&fetched);
            let keep = move || {
                if let Some(fetched) = fetched.upgrade() {
                    this.keep(&using, part, fetched, &hash);
                }
                this.done(&part, number);
                drop(waits);
            };
            if !this_too.0.workers.try_do(keep) {
                this_too.done(&part, number);
            }
        };
        let task = self.0.rt.spawn(task).abort_handle();
        let fetch = Fetch {
            number,
            answer: answer.clone(),
            task,
        };
        state.fetches.insert(part, fetch);
        Some(answer)
    }

    /// On a thread that may block.
    fn keep(&self, using: &Using, part: Part, fetched: Arc<Fetched>, hash: &[u8]) {
        let Fetched::Is(plain) = &*fetched else {
            return;
        };
        let sealed = using.pool.seal(part, plain, hash, false);
        drop(fetched);
        if sealed.and_then(|sealed| using.pool.put(&sealed)) == Err(NotKept::NoRoom) {
            self.0.state.lock().in_vain = Some(Instant::now() + IN_VAIN_FOR);
        }
    }

    fn done(&self, part: &Part, number: u64) {
        let mut state = self.0.state.lock();
        if state
            .fetches
            .get(part)
            .is_some_and(|fetch| fetch.number == number)
        {
            state.fetches.remove(part);
        }
    }
}

/// In a part.
fn index(at: u64) -> usize {
    usize::try_from(at).unwrap_or(usize::MAX)
}

#[cfg(all(test, feature = "fuse"))]
mod tests;
