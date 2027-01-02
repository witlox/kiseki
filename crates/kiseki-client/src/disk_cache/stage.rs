//! Staging (ADR-031 §12 K10): a dataset is fetched before a job into a pool, and the mount of the
//! job goes on with it.

use std::collections::HashSet;
use std::future::Future;
use std::os::fd::AsFd as _;
use std::os::unix::net::UnixStream;
use std::sync::Weak;

use kiseki_common::ids::{NamespaceId, OrgId};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;

use super::{
    apart, np, watch, Arc, CacheOptions, DiskCache, Duration, Instant, NoVersion, NotKept, Owner,
    Part, Pool, Remote, State, UnixListener, Version, PART, TRIES,
};
use crate::client_cache_kernel::staging_within_bounds;
use crate::fuse_fs::goes_on;
use crate::key_watch::{CacheLimits, PlaintextCache};
use crate::pool::{answer, check_dir, guard_memory, question, Asks, Dataset, Says};
use crate::posix::PosixServer;

/// How many names below the path a file or a directory may be.
const MOST_LEVELS: u64 = 10;
const MOST_FILES: u64 = if cfg!(test) { 40 } else { 100_000 };
/// How many names one directory may have, links and all.
const MOST_NAMES: u64 = 2 * MOST_FILES;
/// How many parts are fetched at once, and of how many files.
const AT_ONCE: usize = 16;
/// How long to wait for a server that can tell what may be kept.
const TOLD_WITHIN: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
/// How long between two looks at a file that is being written.
const LOOK_AGAIN: Duration = Duration::from_millis(500);
/// How many may ask at once for what is staged.
const ASK_AT_ONCE: usize = 16;

/// Why nothing was staged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotStaged {
    /// By the policy, HIPAA, or since reads are recorded.
    NotAllowed,
    /// No server said whether it is allowed.
    NotKnown,
    /// More directories below each other, or more files, than can be staged.
    TooLarge(String),
    /// The pool, or the disk.
    NoRoom,
    /// The file had another version each time.
    Changes(String),
    /// An errno of a file.
    Failed(String, i32),
    /// Whoever asked gave it less time.
    TooSlow,
    /// Whoever asked does not want it any more.
    Stopped,
    /// The tenant's key, or the policy.
    Dropped,
}

impl std::fmt::Display for NotStaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAllowed => f.write_str(
                "it is not allowed: by the cluster's or the tenant's cache policy, or since HIPAA \
                 applies or reads are recorded",
            ),
            Self::NotKnown => f.write_str("no server said whether it is allowed"),
            Self::TooLarge(what) => write!(
                f,
                "{what}: a dataset has at most {MOST_LEVELS} levels of directories, {MOST_FILES} \
                 files and as many directories"
            ),
            Self::NoRoom => f.write_str(
                "there is no room: in the cache, whose size its options and the policy limit, or \
                 on its disk",
            ),
            Self::Changes(path) => write!(f, "{path:?} is being written"),
            Self::Failed(path, e) => {
                write!(f, "{path:?}: {}", std::io::Error::from_raw_os_error(*e))
            }
            Self::TooSlow => f.write_str("it took longer than it was given"),
            Self::Stopped => f.write_str("it was stopped"),
            Self::Dropped => f.write_str(
                "the cache was dropped: the tenant's key is gone or was not confirmed, or it may \
                 not be kept any more",
            ),
        }
    }
}

/// How a program that staged something ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ended {
    /// A mount has the pool.
    HandedOver,
    /// All was released.
    Released,
    /// The tenant's key is gone or was not confirmed, or it may not be kept any more.
    Dropped,
}

/// A file of a dataset.
struct Found {
    path: String,
    id: uuid::Uuid,
    node: np::Node,
}

impl DiskCache {
    /// What there is to be kept in, and whether staging is allowed.
    fn stages_into(&self) -> Result<(Arc<Pool>, bool), NotStaged> {
        let using = self.using().ok_or(NotStaged::Dropped)?;
        Ok((using.pool, using.terms.staging))
    }

    /// Fetches all that is below `path`, and keeps it until it is released. What was staged with
    /// this path before and is not there any more goes.
    pub(crate) async fn stage(&self, path: &str) -> Result<(), NotStaged> {
        let _one = self.0.staging.lock().await;
        let stop = std::future::pending();
        self.stage_one(path, Duration::MAX, stop).await
    }

    /// The same for a program that reads from this cache itself, and may be the first thing that it
    /// asks for. Nothing of it stays if it takes longer than `within`, or if `stop` is done first.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) async fn stage_here(
        &self,
        path: &str,
        within: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<(), NotStaged> {
        tokio::pin!(stop);
        let began = Instant::now();
        let first = async {
            self.begin().await?;
            Ok(self.0.staging.lock().await)
        };
        let _one = tokio::select! {
            first = tokio::time::timeout(within, first) => {
                first.unwrap_or(Err(NotStaged::TooSlow))?
            }
            () = &mut stop => return Err(NotStaged::Stopped),
        };
        let left = within.saturating_sub(began.elapsed());
        self.stage_one(path, left, stop).await
    }

    /// Gives up what was staged with this path. `false`: nothing was.
    ///
    /// # Errors
    /// Why not now.
    #[cfg_attr(not(feature = "native"), allow(dead_code))]
    pub(crate) fn release_here(&self, path: &str) -> Result<bool, String> {
        let pool = self.0.state.lock().pool.clone();
        let Some(pool) = pool else { return Ok(false) };
        match self.release(&pool, Some(path)) {
            Says::NoSuch => Ok(false),
            Says::Refused(why) => Err(why),
            Says::Staged(_) | Says::HandedOver(..) => Ok(true),
        }
    }

    /// With `staging` locked.
    async fn stage_one(
        &self,
        path: &str,
        within: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<(), NotStaged> {
        let (pool, is_allowed) = self.stages_into()?;
        let staged = self.fetch_below(&pool, path, is_allowed, within, stop);
        let staged = staged.await;
        let (staged, result) = match staged {
            Ok(dataset) => (Some(dataset), Ok(())),
            Err(e) => (None, Err(e)),
        };
        let stay = {
            let mut state = self.0.state.lock();
            if !state
                .pool
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, &pool))
            {
                return Err(NotStaged::Dropped);
            }
            if let Some(dataset) = staged {
                state.staged.retain(|other| other.path != dataset.path);
                state.staged.push(dataset);
            }
            state.stay()
        };
        apart(move || pool.release_others(&stay)).await;
        result
    }

    async fn fetch_below(
        &self,
        pool: &Arc<Pool>,
        path: &str,
        is_allowed: bool,
        within: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<Dataset, NotStaged> {
        if !staging_within_bounds(is_allowed, 0, MOST_LEVELS, 0, MOST_FILES) {
            return Err(NotStaged::NotAllowed);
        }
        let parts = Arc::new(Semaphore::new(AT_ONCE));
        let fetched = async {
            let found = self.files_below(path, is_allowed).await?;
            self.fetch_files(pool, path, found, &parts).await
        };
        let fetched = tokio::select! {
            fetched = tokio::time::timeout(within, fetched) => {
                fetched.unwrap_or(Err(NotStaged::TooSlow))
            }
            () = stop => Err(NotStaged::Stopped),
        };
        // What was given up may still be writing a part, which nobody would release.
        let all = u32::try_from(AT_ONCE).unwrap_or(u32::MAX);
        drop(parts.acquire_many(all).await);
        fetched
    }

    async fn fetch_files(
        &self,
        pool: &Arc<Pool>,
        path: &str,
        found: Vec<Found>,
        parts: &Arc<Semaphore>,
    ) -> Result<Dataset, NotStaged> {
        let files = Arc::new(Semaphore::new(AT_ONCE));
        let mut under_way = JoinSet::new();
        let mut dataset = Dataset {
            path: path.to_owned(),
            bytes: 0,
            files: Vec::with_capacity(found.len()),
        };
        let mut add = |done: Result<Result<(uuid::Uuid, Version), NotStaged>, _>| {
            // An error: the program ends.
            let (id, version) = done.map_err(|_| NotStaged::Dropped)??;
            dataset.bytes = dataset.bytes.saturating_add(version.size);
            dataset.files.push((id, version.number));
            Ok(())
        };
        for file in found {
            let one = Arc::clone(&files).acquire_owned().await;
            let (this, pool, parts) = (self.clone(), Arc::clone(pool), Arc::clone(parts));
            under_way.spawn(async move {
                let _one = one;
                let version = this.stage_file(&pool, &file, &parts).await?;
                Ok((file.id, version))
            });
            while let Some(done) = under_way.try_join_next() {
                add(done)?;
            }
        }
        while let Some(done) = under_way.join_next().await {
            add(done)?;
        }
        Ok(dataset)
    }

    /// The files of the tree. No symbolic link is followed.
    async fn files_below(&self, path: &str, is_allowed: bool) -> Result<Vec<Found>, NotStaged> {
        let failed = |path: &str| {
            let path = path.to_owned();
            move |e| NotStaged::Failed(path, e)
        };
        let mut node = np::Node {
            kind: np::NodeKind::Root.into(),
            id: Vec::new(),
        };
        for name in path.split('/').filter(|name| !name.is_empty()) {
            node = self.look_up(node, name).await.map_err(failed(path))?;
        }
        let mut files = Vec::new();
        let mut directories = 0_u64;
        let mut open = vec![(node, path.trim_end_matches('/').to_owned(), 0)];
        while let Some((node, path, level)) = open.pop() {
            let id = uuid::Uuid::from_slice(&node.id).unwrap_or_default();
            let name = path.clone();
            match node.kind() {
                np::NodeKind::File => files.push(Found { path, id, node }),
                np::NodeKind::Root | np::NodeKind::Directory => {
                    directories += 1;
                    let named = |found: Vec<(String, np::Node)>| {
                        let of = |(name, node)| (node, format!("{path}/{name}"), level + 1);
                        found.into_iter().map(of).collect::<Vec<_>>()
                    };
                    let below = self.names(&node).await.map_err(failed(&path))?;
                    if below.len() as u64 > MOST_NAMES {
                        let what = format!("more than {MOST_NAMES} names in {path:?}");
                        return Err(NotStaged::TooLarge(what));
                    }
                    open.extend(named(below));
                }
                // A link in the tree is not what it leads to. One that was asked for is an error.
                _ if level > 0 => {}
                _ => return Err(NotStaged::Failed(path, libc::ELOOP)),
            }
            let most = directories.max(files.len() as u64);
            if !staging_within_bounds(is_allowed, level, MOST_LEVELS, most, MOST_FILES) {
                let files = files.len();
                let what = format!("{directories} directories and {files} files down to {name:?}");
                return Err(NotStaged::TooLarge(what));
            }
        }
        Ok(files)
    }

    async fn look_up(&self, parent: np::Node, name: &str) -> Result<np::Node, i32> {
        let (control, namespace_id) = self.0.remote.header();
        let request = np::PathLookupRequest {
            control,
            namespace_id,
            parent: Some(parent),
            name: name.to_owned(),
        };
        let asked = self.0.remote.ask("path_lookup", &request, &[]);
        let (found, _): (np::PathLookupResponse, _) = asked.await?;
        found.attr.and_then(|attr| attr.node).ok_or(libc::EIO)
    }

    async fn names(&self, node: &np::Node) -> Result<Vec<(String, np::Node)>, i32> {
        let mut names = Vec::new();
        let mut after = String::new();
        loop {
            let (control, namespace_id) = self.0.remote.header();
            let request = np::ReadDirRequest {
                control,
                namespace_id,
                node: Some(node.clone()),
                after: after.clone(),
            };
            let asked = self.0.remote.ask("read_dir", &request, &[]);
            let (part, _): (np::ReadDirResponse, _) = asked.await?;
            let more = goes_on(&part, &mut after)?;
            let entries = part.entries.into_iter();
            names.extend(entries.filter_map(|entry| Some((entry.name, entry.node?))));
            if !more || names.len() as u64 > MOST_NAMES {
                return Ok(names);
            }
        }
    }

    /// Has all parts of one version of the file, and says which.
    async fn stage_file(
        &self,
        pool: &Arc<Pool>,
        file: &Found,
        at_once: &Arc<Semaphore>,
    ) -> Result<Version, NotStaged> {
        for again in 0..TRIES {
            if again > 0 {
                tokio::time::sleep(LOOK_AGAIN).await;
            }
            let asked = self.ask_for(file.node.clone(), (0, 0), None, true).await;
            // None: something of it is not stored.
            let Some(version) = asked.map_err(|e| failed(file, e))?.version else {
                continue;
            };
            let namespace = self.0.remote.namespace.0;
            pool.has_version(namespace, file.id, version.number);
            if self.stage_version(pool, file, version, at_once).await? {
                return Ok(version);
            }
        }
        Err(NotStaged::Changes(file.path.clone()))
    }

    /// `false`: the file has another version now.
    async fn stage_version(
        &self,
        pool: &Arc<Pool>,
        file: &Found,
        version: Version,
        at_once: &Arc<Semaphore>,
    ) -> Result<bool, NotStaged> {
        let mut under_way = JoinSet::new();
        let namespace = self.0.remote.namespace.0;
        let ended =
            |done: Result<Result<bool, NotStaged>, _>| done.unwrap_or(Err(NotStaged::Dropped));
        for number in 0..version.size.div_ceil(PART) {
            let part = Part {
                namespace,
                file: file.id,
                version: version.number,
                number,
            };
            if pool.pin(&part) {
                continue;
            }
            let one = Arc::clone(at_once).acquire_owned().await;
            let one = one.map_err(|_| NotStaged::Dropped)?;
            let range = (number * PART, (version.size - number * PART).min(PART));
            let (this, pool, node) = (self.clone(), Arc::clone(pool), file.node.clone());
            under_way.spawn(async move { this.stage_part(&pool, node, part, range, one).await });
            while let Some(done) = under_way.try_join_next() {
                if !ended(done).map_err(|e| of_file(file, e))? {
                    return Ok(false);
                }
            }
        }
        while let Some(done) = under_way.join_next().await {
            if !ended(done).map_err(|e| of_file(file, e))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn stage_part(
        &self,
        pool: &Arc<Pool>,
        node: np::Node,
        part: Part,
        range: (u64, u64),
        one: OwnedSemaphorePermit,
    ) -> Result<bool, NotStaged> {
        let began = Instant::now();
        let got = loop {
            let got = self.ask_for(node.clone(), range, Some(part.version), true);
            let got = got.await;
            let got = got.map_err(|e| NotStaged::Failed(String::new(), errno(e)))?;
            match got.may_keep {
                np::MayKeep::Yes => break got,
                np::MayKeep::No => return Err(NotStaged::Dropped),
                np::MayKeep::Unspecified if began.elapsed() > TOLD_WITHIN => {
                    return Err(NotStaged::NotKnown)
                }
                np::MayKeep::Unspecified => tokio::time::sleep(LOOK_AGAIN).await,
            }
        };
        let is_that = got.version.map(|version| version.number) == Some(part.version);
        if !is_that || got.data.len() as u64 != range.1 {
            return Ok(false);
        }
        let pool = Arc::clone(pool);
        let keep = move || {
            // Until it is on the disk, also if nobody waits for that any more.
            let _one = one;
            let sealed = pool.seal(part, &got.data, &got.sha256, true);
            // What waits for the disk has no content (K11).
            drop(got);
            sealed.and_then(|sealed| pool.put(&sealed))?;
            // It may be there because it was read.
            pool.pin(&part).then_some(()).ok_or(NotKept::NoRoom)
        };
        match apart(keep).await {
            Some(Ok(())) => Ok(true),
            Some(Err(NotKept::Refused)) => Err(NotStaged::Dropped),
            Some(Err(NotKept::NoRoom)) | None => Err(NotStaged::NoRoom),
        }
    }

    /// Answers those that ask for what is staged in the pool, for as long as this has it.
    pub(super) fn attend(&self, pool: &Arc<Pool>, door: UnixListener) -> std::io::Result<()> {
        door.set_nonblocking(true)?;
        let door = {
            let _in = self.0.rt.enter();
            Arc::new(tokio::net::UnixListener::from_std(door)?)
        };
        let (this, of) = (Arc::downgrade(&self.0), Arc::downgrade(pool));
        let places = Arc::new(Semaphore::new(ASK_AT_ONCE));
        let attends = self.0.rt.spawn(async move {
            loop {
                let Ok(place) = Arc::clone(&places).acquire_owned().await else {
                    return;
                };
                let Ok((stream, _)) = door.accept().await else {
                    tokio::time::sleep(LOOK_AGAIN).await;
                    continue;
                };
                let (this, of, door) = (Weak::clone(&this), Weak::clone(&of), Arc::clone(&door));
                let attend = move || {
                    let _place = place;
                    let (Some(this), Some(pool)) = (this.upgrade(), of.upgrade()) else {
                        return;
                    };
                    let stream = stream.into_std();
                    let done = stream.and_then(|stream| {
                        stream.set_nonblocking(false)?;
                        Self(this).say(&stream, &pool, &door)
                    });
                    if let Err(e) = done {
                        tracing::debug!(error = %e, "somebody who asked for a staged cache has no answer");
                    }
                };
                let thread = std::thread::Builder::new().name("kiseki-cache".to_owned());
                let _ = thread.spawn(attend);
            }
        });
        let mut state = self.0.state.lock();
        if state
            .pool
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, pool))
        {
            state.attends = Some(attends.abort_handle());
        } else {
            attends.abort();
        }
        Ok(())
    }

    /// On a thread that may block.
    pub(super) fn say(
        &self,
        stream: &UnixStream,
        pool: &Arc<Pool>,
        door: &tokio::net::UnixListener,
    ) -> std::io::Result<()> {
        let asks = question(stream)?;
        if !self.has(pool) {
            // It came in while the pool went to a mount. Who asks tries again there.
            return Err(std::io::ErrorKind::ConnectionReset.into());
        }
        let says = match asks {
            Asks::HandOver {
                tenant,
                whose,
                namespace,
                max_bytes,
            } => match self.give(pool, Owner { tenant, whose }, namespace, max_bytes) {
                Ok(says) => {
                    let with = [pool.lock(), door.as_fd()];
                    let told = answer(stream, &says, &with);
                    // Whether it arrived or not: nobody can tell.
                    self.0.ended.send_replace(Some(Ended::HandedOver));
                    return told;
                }
                Err(why) => Says::Refused(why.to_owned()),
            },
            Asks::Status => Says::Staged(self.0.state.lock().staged.clone()),
            Asks::Release(path) => self.release(pool, Some(&path)),
            Asks::ReleaseAll => self.release(pool, None),
            Asks::Refresh => self.refresh(),
        };
        let told = answer(stream, &says, &[]);
        // Nothing is staged in it any more, and nobody gets it.
        if self.0.hands_over && self.has_nothing(pool) {
            self.0.ended.send_if_modified(|ended| {
                let is_first = ended.is_none();
                ended.get_or_insert(Ended::Released);
                is_first
            });
        }
        told
    }

    /// Whether this program still has the pool, and nothing is staged in it.
    fn has_nothing(&self, pool: &Arc<Pool>) -> bool {
        let state = self.0.state.lock();
        let is_that = |now: &Arc<Pool>| Arc::ptr_eq(now, pool);
        state.pool.as_ref().is_some_and(is_that) && state.staged.is_empty()
    }

    fn has(&self, pool: &Arc<Pool>) -> bool {
        let state = self.0.state.lock();
        state
            .pool
            .as_ref()
            .is_some_and(|now| Arc::ptr_eq(now, pool))
    }

    /// The pool leaves this program.
    pub(super) fn give(
        &self,
        pool: &Arc<Pool>,
        to: Owner,
        namespace: uuid::Uuid,
        max_bytes: u64,
    ) -> Result<Says, &'static str> {
        let staged = {
            let mut state = self.0.state.lock();
            if !self.0.hands_over {
                return Err("a mount has it already");
            }
            let is_that = |now: &Arc<Pool>| Arc::ptr_eq(now, pool);
            if !state.pool.as_ref().is_some_and(is_that) {
                return Err("it was dropped");
            }
            if *pool.owner() != to {
                return Err("it was staged by another identity");
            }
            // The mount hears of a "no" for its own bucket only (K4).
            if namespace != self.0.remote.namespace.0 {
                return Err("it was staged from another bucket");
            }
            if state.staged.is_empty() {
                return Err("all of it was released");
            }
            if pool.bytes() > max_bytes {
                return Err("it has more than the mount may keep");
            }
            state.pool = None;
            state.wipes += 1;
            if let Some(attends) = state.attends.take() {
                attends.abort();
            }
            std::mem::take(&mut state.staged)
        };
        let handed = pool.hand_over().ok_or("it was dropped")?;
        Ok(Says::HandedOver(handed, staged))
    }

    /// Gives up what was staged with `path`, or everything.
    fn release(&self, pool: &Arc<Pool>, path: Option<&str>) -> Says {
        let Ok(_one) = self.0.staging.try_lock() else {
            return Says::Refused("a refresh is under way".to_owned());
        };
        let (stay, staged) = {
            let mut state = self.0.state.lock();
            let before = state.staged.len();
            state
                .staged
                .retain(|of| path.is_some_and(|path| of.path != path));
            if path.is_some() && state.staged.len() == before {
                return Says::NoSuch;
            }
            (state.stay(), state.staged.clone())
        };
        pool.release_others(&stay);
        Says::Staged(staged)
    }

    /// Fetches what has changed of each dataset.
    fn refresh(&self) -> Says {
        // Nothing is released before all of it is done.
        let _one = self.0.staging.blocking_lock();
        let staged = self.0.state.lock().staged.clone();
        for dataset in staged {
            if let Err(e) = self.0.rt.block_on(self.stage_one(
                &dataset.path,
                Duration::MAX,
                std::future::pending(),
            )) {
                return Says::Refused(format!("{:?} is as it was: {e}", dataset.path));
            }
        }
        Says::Staged(self.0.state.lock().staged.clone())
    }
}

impl State {
    /// The versions of files that some dataset has.
    pub(super) fn stay(&self) -> HashSet<(uuid::Uuid, u64)> {
        let files = self.staged.iter().flat_map(|dataset| &dataset.files);
        files.copied().collect()
    }
}

fn errno(e: NoVersion) -> i32 {
    match e {
        NoVersion::Errno(e) => e,
        NoVersion::OldServer => libc::ENOSYS,
    }
}

fn failed(file: &Found, e: NoVersion) -> NotStaged {
    NotStaged::Failed(file.path.clone(), errno(e))
}

fn of_file(file: &Found, e: NotStaged) -> NotStaged {
    match e {
        NotStaged::Failed(_, e) => NotStaged::Failed(file.path.clone(), e),
        e => e,
    }
}

/// Which server, and what it is asked for.
pub struct Source {
    /// The server.
    pub server: Arc<dyn PosixServer>,
    /// Its tenant.
    pub tenant: OrgId,
    /// Its namespace.
    pub namespace: NamespaceId,
}

struct Watched(DiskCache);

impl PlaintextCache for Watched {
    fn wipe(&self, _destroyed: bool) {
        self.0.wipe();
    }

    fn resume(&self) {}
}

/// A program that has staged something, until a mount takes it.
pub struct Stager {
    cache: DiskCache,
    ended: watch::Receiver<Option<Ended>>,
}

impl Stager {
    /// Stages all below each of `paths`, within `timeout` and before `stop` is done. From now on the process writes no core
    /// dump, and no other process of the user reads its memory.
    ///
    /// # Errors
    /// Nothing is staged, and nothing is left.
    pub fn stage(
        rt: &tokio::runtime::Handle,
        from: Source,
        options: CacheOptions,
        paths: &[String],
        timeout: Option<Duration>,
        stop: impl Future<Output = ()>,
    ) -> Result<Self, String> {
        check_dir(&options.dir).map_err(|e| e.to_string())?;
        guard_memory();
        let remote = Remote {
            server: from.server,
            tenant: from.tenant,
            namespace: from.namespace,
        };
        let cache =
            DiskCache::with(remote, rt.clone(), options, true).map_err(|e| e.to_string())?;
        let ended = cache.0.ended.subscribe();
        let this = Self { cache, ended };
        let within = timeout.unwrap_or(Duration::MAX);
        let staged = rt.block_on(async {
            tokio::select! {
                staged = tokio::time::timeout(within, this.stage_all(paths)) => staged
                    .unwrap_or_else(|_| Err("it took longer than --timeout".to_owned())),
                () = stop => Err("it was stopped".to_owned()),
            }
        });
        match staged {
            Ok(()) => Ok(this),
            Err(why) => {
                this.cache.end();
                Err(why)
            }
        }
    }

    async fn stage_all(&self, paths: &[String]) -> Result<(), String> {
        let cache = &self.cache;
        let remote = cache.0.remote.clone();
        let ask = move || {
            let remote = remote.clone();
            async move { remote.server.tenant_key_state(remote.tenant).await }
        };
        let limits = CacheLimits::from_env();
        let confirmed = crate::key_watch::first_answer(ask.clone(), limits).await;
        if confirmed.is_none() {
            return Err("the tenant's key is not confirmed".to_owned());
        }
        let watched = Arc::new(Watched(cache.clone()));
        let watch = crate::key_watch::watch(ask, limits, watched, confirmed);
        cache.0.rt.spawn(watch);
        cache.begin().await.map_err(|e| e.to_string())?;
        cache.0.rt.spawn(cache.clone().tend());
        for path in paths {
            cache.stage(path).await.map_err(|e| e.to_string())?;
        }
        cache.open_door().await.map_err(|e| e.to_string())?;
        // What was staged first may have been in another pool than the last.
        if *self.ended.borrow() == Some(Ended::Dropped) {
            return Err(NotStaged::Dropped.to_string());
        }
        Ok(())
    }

    /// The pool's id, which the mount gets.
    #[must_use]
    pub fn id(&self) -> Option<String> {
        let state = self.cache.0.state.lock();
        state.pool.as_ref().map(|pool| pool.id().to_owned())
    }

    /// What is staged.
    #[must_use]
    pub fn staged(&self) -> Vec<Dataset> {
        self.cache.0.state.lock().staged.clone()
    }

    /// Waits until a mount has the pool, or it is of no more use, or `stop` is done. What no mount
    /// has is gone then.
    pub fn attend(mut self, stop: impl Future<Output = ()>) -> Option<Ended> {
        let rt = self.cache.0.rt.clone();
        let ended = rt.block_on(async {
            tokio::select! {
                ended = self.ended.wait_for(Option::is_some) => ended.ok().and_then(|ended| *ended),
                () = stop => None,
            }
        });
        self.cache.end();
        ended
    }
}

impl DiskCache {
    /// Asks for the policy until there is a pool.
    async fn begin(&self) -> Result<(), NotStaged> {
        let began = Instant::now();
        loop {
            // Who gives up waiting for it does not stop it while it makes a pool.
            let this = self.clone();
            let asked = self.0.rt.spawn(async move { this.ask_policy().await });
            if !asked.await.unwrap_or(false) {
                return Err(NotStaged::NotAllowed);
            }
            let (is_there, says) = {
                let state = self.0.state.lock();
                (state.pool.is_some(), state.says)
            };
            if is_there {
                return Ok(());
            }
            if says == np::MayKeep::No {
                return Err(NotStaged::NotAllowed);
            }
            if began.elapsed() > TOLD_WITHIN {
                return Err(if says == np::MayKeep::Yes {
                    // It could not be made, and the log says why.
                    NotStaged::NoRoom
                } else {
                    NotStaged::NotKnown
                });
            }
            tokio::time::sleep(LOOK_AGAIN).await;
        }
    }

    async fn open_door(&self) -> std::io::Result<()> {
        let dropped = || std::io::Error::other(NotStaged::Dropped.to_string());
        let pool = self.0.state.lock().pool.clone().ok_or_else(dropped)?;
        let of = Arc::clone(&pool);
        let door = apart(move || of.listen()).await.ok_or_else(dropped)??;
        self.attend(&pool, door)
    }
}

#[cfg(test)]
impl Stager {
    pub(super) fn cache_of_it(&self) -> DiskCache {
        self.cache.clone()
    }
}
