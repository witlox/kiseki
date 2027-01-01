use std::sync::atomic::AtomicBool;

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_control::cache_policy::{InForce, Modes};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::cache_rules::{CacheRules, CannotTell};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::TenantKeyState;
use kiseki_proto::native_contract::posix_errno::PosixErrno;

use super::*;
use crate::client_cache_kernel::CACHE_MODE_PINNED;
use crate::fuse_fs::KisekiFuse;
use crate::posix::{CallError, Embedded, PosixServer};

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const SPACE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const KIB: u64 = 1 << 10;
/// The pages of an open file are not what these look at.
const RDONLY: i32 = libc::O_RDONLY;

fn gateway() -> Arc<InMemoryGateway> {
    let compositions = CompositionStore::new();
    compositions.add_namespace(Namespace {
        id: SPACE,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    let master = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    Arc::new(InMemoryGateway::new(compositions, chunks, master))
}

#[derive(Clone, Copy)]
struct Says {
    policy: Result<InForce, CannotTell>,
    may_keep: Result<bool, CannotTell>,
}

struct Rules(Arc<Mutex<Says>>);

#[async_trait::async_trait]
impl CacheRules for Rules {
    async fn policy(&self, _: OrgId) -> Result<InForce, CannotTell> {
        self.0.lock().policy
    }
    async fn may_keep(&self, _: OrgId, _: NamespaceId) -> Result<bool, CannotTell> {
        self.0.lock().may_keep
    }
}

/// Also gets whether the question was strict.
type Change = Box<dyn Fn(bool, &mut np::ReadVersionResponse, &mut Vec<u8>) + Send>;

/// What a mount asks, and what it is told.
#[derive(Default)]
struct Told {
    /// Of each `ReadVersion` the range, and whether it was strict.
    versions: Mutex<Vec<(u64, u64, bool)>>,
    /// How many plain reads there were.
    reads: AtomicU64,
    change: Mutex<Option<Change>>,
    whose: Mutex<Option<Vec<u8>>>,
    /// Questions for content are not answered while this is set.
    holds: AtomicBool,
    /// Questions for a version wait while this is set.
    holds_versions: AtomicBool,
    /// How many of them will fail.
    fail: AtomicU64,
    /// Questions for more content than this fail, unless it is 0, or get no answer.
    most: AtomicU64,
    stalls: AtomicBool,
    /// The next call of this verb is done, then this is, and there is no answer.
    loses: Mutex<Option<(&'static str, Box<dyn FnOnce() + Send>)>>,
    is_old: AtomicBool,
    is_cut_off: AtomicBool,
    /// A directory is read in parts of this many names, unless it is 0.
    names: AtomicU64,
}

struct Server {
    inner: Embedded,
    told: Arc<Told>,
}

#[async_trait::async_trait]
impl PosixServer for Server {
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
        let told = &self.told;
        if told.is_cut_off.load(Ordering::SeqCst) {
            // As a server says it that must not be asked again.
            return Err(CallError::NotBelieved);
        }
        let is_new = matches!(verb, "read_version" | "get_cache_policy");
        if is_new && told.is_old.load(Ordering::SeqCst) {
            return Err(CallError::UnknownVerb);
        }
        if verb == "read" {
            told.reads.fetch_add(1, Ordering::SeqCst);
        }
        let loses = {
            let mut loses = told.loses.lock();
            if loses.as_ref().is_some_and(|(lost, _)| *lost == verb) {
                loses.take()
            } else {
                None
            }
        };
        if let Some((_, then)) = loses {
            self.inner.call(verb, meta, bulk).await?;
            // It may be another mount, which waits for its own runtime.
            std::thread::spawn(then).join().unwrap();
            return Err(CallError::NoAnswer);
        }
        if verb != "read_version" {
            let (mut meta, bulk) = self.inner.call(verb, meta, bulk).await?;
            if let (true, Some(whose)) = (verb == "get_cache_policy", told.whose.lock().clone()) {
                let mut said: np::GetCachePolicyResponse = postcard::from_bytes(&meta).unwrap();
                said.whose = whose;
                meta = postcard::to_allocvec(&said).unwrap();
            }
            let most = usize::try_from(told.names.load(Ordering::SeqCst)).unwrap();
            if verb == "read_dir" && most > 0 {
                let mut said: np::ReadDirResponse = postcard::from_bytes(&meta).unwrap();
                said.more |= said.entries.len() > most;
                said.entries.truncate(most);
                meta = postcard::to_allocvec(&said).unwrap();
            }
            return Ok((meta, bulk));
        }
        let asked: np::ReadVersionRequest = postcard::from_bytes(&meta).unwrap();
        let range = (asked.offset, asked.length, asked.strict);
        told.versions.lock().push(range);
        while asked.length > 0 && told.holds.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        while asked.length == 0 && told.holds_versions.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let one_less = |n: u64| n.checked_sub(1);
        let fail = &told.fail;
        let fails = asked.length == 0
            && fail
                .try_update(Ordering::SeqCst, Ordering::SeqCst, one_less)
                .is_ok();
        let most = told.most.load(Ordering::SeqCst);
        if most > 0 && asked.length > most && told.stalls.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if fails || (most > 0 && asked.length > most) {
            return Err(CallError::Refused(PosixErrno::Io));
        }
        let (meta, mut data) = self.inner.call(verb, meta, bulk).await?;
        let mut said: np::ReadVersionResponse = postcard::from_bytes(&meta).unwrap();
        if let Some(change) = &*told.change.lock() {
            change(asked.strict, &mut said, &mut data);
        }
        Ok((postcard::to_allocvec(&said).unwrap(), data))
    }

    async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
        Ok(TenantKeyState::Healthy {
            age: Duration::ZERO,
        })
    }
}

impl Server {
    fn of(gateway: &Arc<InMemoryGateway>, policy: InForce) -> (Self, Arc<Told>, Arc<Mutex<Says>>) {
        let says = Arc::new(Mutex::new(Says {
            policy: Ok(policy),
            may_keep: Ok(true),
        }));
        let told = Arc::new(Told::default());
        let rules = Arc::new(Rules(Arc::clone(&says)));
        let server = Self {
            inner: Embedded::new(Arc::new(Arc::clone(gateway)), TENANT).with_cache_rules(rules),
            told: Arc::clone(&told),
        };
        (server, told, says)
    }
}

/// A mount with a cache.
struct Mount {
    fs: Arc<KisekiFuse>,
    told: Arc<Told>,
    says: Arc<Mutex<Says>>,
    dir: tempfile::TempDir,
}

impl Mount {
    fn of(gateway: &Arc<InMemoryGateway>) -> Self {
        Self::with(gateway, None, InForce::default())
    }

    fn with(gateway: &Arc<InMemoryGateway>, mode: Option<u8>, policy: InForce) -> Self {
        let this = Self::silent(gateway, mode, policy);
        assert!(this.ask_policy());
        this
    }

    /// It has not asked for the policy.
    fn silent(gateway: &Arc<InMemoryGateway>, mode: Option<u8>, policy: InForce) -> Self {
        let (fs, told, says, dir) = Self::parts(gateway, mode, policy);
        Self {
            fs: Arc::new(fs),
            told,
            says,
            dir,
        }
    }

    fn parts(
        gateway: &Arc<InMemoryGateway>,
        mode: Option<u8>,
        policy: InForce,
    ) -> (KisekiFuse, Arc<Told>, Arc<Mutex<Says>>, tempfile::TempDir) {
        let (server, told, says) = Server::of(gateway, policy);
        let dir = tempfile::tempdir().unwrap();
        let options = CacheOptions {
            dir: dir.path().to_owned(),
            mode,
            max_bytes: None,
            pool: None,
        };
        let fs = KisekiFuse::connected(server, TENANT, SPACE);
        (fs.with_cache(options).unwrap(), told, says, dir)
    }

    /// Waits until the files of the pools that were given up are gone. How many pools there are.
    fn pools(&self) -> usize {
        while !self.cache().0.state.lock().leaving.is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        std::fs::read_dir(self.dir.path()).unwrap().count()
    }

    fn cache(&self) -> &DiskCache {
        self.fs.cache().unwrap()
    }

    fn ask_policy(&self) -> bool {
        self.fs.runtime().block_on(self.cache().ask_policy())
    }

    /// Opens the file and reads that much by the new handle.
    fn read(&self, name: &str, at: u64, size: u64) -> Vec<u8> {
        let ino = self.fs.lookup(name).unwrap().ino;
        let handle = self.fs.open(ino, RDONLY).unwrap().0;
        self.read_open(ino, handle, at, size)
    }

    fn read_open(&self, ino: u64, handle: u64, at: u64, size: u64) -> Vec<u8> {
        self.fs.used(ino, handle);
        let size = u32::try_from(size).unwrap();
        let read = self.fs.read_by(ino, handle, at, size).unwrap();
        self.settle();
        read
    }

    /// Waits until nothing is on its way to the disk.
    fn settle(&self) {
        let began = Instant::now();
        while !self.cache().0.state.lock().fetches.is_empty() {
            assert!(began.elapsed().as_secs() < 20, "a fetch does not end");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The content that was asked for since the last time: how many bytes in how many questions.
    fn fetched(&self) -> (usize, u64) {
        let asked = std::mem::take(&mut *self.told.versions.lock());
        let content = asked.iter().filter(|(_, length, _)| *length > 0);
        assert!(content.clone().all(|(.., strict)| *strict));
        (
            content.clone().count(),
            content.map(|(_, len, _)| len).sum(),
        )
    }

    /// How many bytes are in its pool, or `None` if it has none.
    fn kept(&self) -> Option<u64> {
        let state = self.cache().0.state.lock();
        state.pool.as_ref().map(|pool| pool.bytes())
    }

    fn write(&self, name: &str, data: &[u8]) {
        let ino = match self.fs.lookup(name) {
            Ok(there) => there.ino,
            Err(_) => self.fs.create(name, Vec::new()).unwrap(),
        };
        self.fs.set_size(ino, 0).unwrap();
        self.fs.write(ino, 0, data).unwrap();
        self.fs.flush(ino).unwrap();
    }
}

mod staging;

/// Content of which no two parts are alike.
fn content(seed: u8, len: u64) -> Vec<u8> {
    let bytes = (0..len).map(|at| (at / 251) as u8 ^ (at % 256) as u8 ^ seed);
    bytes.collect()
}

/// `I-CC1`: what was read once comes from the disk, whoever reads it by whatever handle.
#[test]
fn what_was_read_is_read_from_the_disk() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(1, 2 * PART + 700);
    mount.write("f", &data);
    let size = data.len() as u64;
    assert_eq!(mount.read("f", 0, size), data);
    assert_eq!(mount.fetched(), (3, size));
    for (at, size) in [
        (0, size),
        (PART - 5, 10),
        (2 * PART, 9000),
        (size, 5),
        (3, 0),
    ] {
        let end = (at + size).min(data.len() as u64);
        assert_eq!(mount.read("f", at, size), data[index(at)..index(end)]);
    }
    assert_eq!(mount.fetched(), (0, 0));
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 0);
}

/// `I-V3`: a program that opens a file sees what was written before by any mount, and one that has
/// it open does so once the time is over (`I-CC5`).
#[test]
fn a_change_is_seen_at_the_next_open_and_after_the_time() {
    let gateway = gateway();
    let policy = InForce {
        ttl_ms: 400,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    let other = Mount::of(&gateway);
    mount.write("f", b"first");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"first");
    let began = Instant::now();
    other.write("f", b"second");
    let at_once = mount.read_open(ino, handle, 0, 9);
    if began.elapsed() < Duration::from_millis(300) {
        assert_eq!(at_once, b"first", "it is not asked for yet");
    }
    std::thread::sleep(Duration::from_millis(410));
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"second");
    other.write("f", b"third");
    assert_eq!(mount.read("f", 0, 9), b"third");
    // Somebody looked at it, and was told that it has changed.
    other.write("f", b"fourth");
    mount.fs.getattr(ino).unwrap();
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"fourth");
}

/// `I-CC3`: a mount sees its own writes at once, before they are sent and afterwards.
#[test]
fn a_mount_reads_what_it_wrote() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"one");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, libc::O_RDWR).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"one");
    mount.fs.write(ino, 0, b"two").unwrap();
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"two");
    mount.fs.flush(ino).unwrap();
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"two");
    mount.fs.set_size(ino, 1).unwrap();
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"t");
}

/// K3, rule 7.
#[test]
fn what_is_opened_for_direct_reads_is_not_kept() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"one");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY | libc::O_DIRECT).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"one");
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 1);
    assert_eq!(mount.kept(), Some(0));
}

/// K4: "no" takes all away and brings nothing in, "cannot tell" neither.
#[test]
fn what_may_be_kept_is_what_the_server_says() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    for (name, data) in [("f", b"f"), ("g", b"g"), ("h", b"h")] {
        mount.write(name, data);
    }
    mount.read("f", 0, 9);
    let kept = mount.kept();
    assert_ne!(kept, Some(0));

    mount.says.lock().may_keep = Err(CannotTell);
    mount.ask_policy();
    mount.fetched();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched(), (0, 0), "what is there is served");
    assert_eq!(mount.read("g", 0, 9), b"g");
    assert_eq!(mount.kept(), kept, "nothing is added");

    mount.says.lock().may_keep = Ok(false);
    // The answer to a read says it, too.
    assert_eq!(mount.read("h", 0, 9), b"h");
    assert_eq!((mount.kept(), mount.pools()), (None, 0));
    mount.fetched();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!((mount.fetched(), mount.kept()), ((0, 0), None));

    mount.says.lock().may_keep = Ok(true);
    mount.ask_policy();
    mount.read("f", 0, 9);
    assert_eq!(mount.kept(), kept);
}

/// K4: without a "yes" what is there is served for 300 s, from when the question was asked.
#[test]
fn a_yes_does_not_hold_for_ever() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let cache = mount.cache();
    let Some(long_ago) = Instant::now().checked_sub(YES_HOLDS) else {
        return;
    };
    cache.0.state.lock().last_yes = Some(long_ago + Duration::from_secs(20));
    assert!(cache.using().is_some());
    cache.0.state.lock().last_yes = Some(long_ago);
    assert!(cache.using().is_none());
}

/// An answer that comes late does not take the place of a later one.
#[test]
fn the_last_question_decides_whether_something_may_be_kept() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let cache = mount.cache();
    let _in = mount.fs.runtime().enter();
    let early = Instant::now();
    let late = early + Duration::from_millis(1);
    cache.heard(late, np::MayKeep::No);
    cache.heard(early, np::MayKeep::Yes);
    assert_ne!(cache.0.state.lock().says, np::MayKeep::Yes);
    assert_eq!(mount.kept(), None);
    std::thread::sleep(Duration::from_millis(2));
    assert!(mount.ask_policy());
    let later = Instant::now();
    cache.heard(later, np::MayKeep::Yes);
    cache.heard(late, np::MayKeep::No);
    assert!(cache.using().is_some());
}

/// K4: a "no" while a part is on its way to the disk, and one that the read itself hears.
#[test]
fn nothing_is_kept_that_was_begun_before_a_no() {
    let gateway = gateway();
    let policy = InForce {
        ttl_ms: 1,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    mount.write("f", b"f");
    mount.write("g", b"g");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"f");
    let pool = Arc::clone(mount.cache().0.state.lock().pool.as_ref().unwrap());

    mount.told.holds.store(true, Ordering::SeqCst);
    let (fs, other) = (Arc::clone(&mount.fs), mount.fs.lookup("g").unwrap().ino);
    let reads = std::thread::spawn(move || fs.read(other, 0, 9));
    while mount.cache().0.state.lock().fetches.is_empty() {
        std::thread::sleep(Duration::from_millis(1));
    }
    // This one is served from the disk otherwise.
    std::thread::sleep(Duration::from_millis(3));
    mount.says.lock().may_keep = Ok(false);
    let (fs, before) = (Arc::clone(&mount.fs), mount.told.versions.lock().len());
    let hears = std::thread::spawn(move || fs.read_by(ino, handle, 0, 9));
    while mount.kept().is_some() {
        std::thread::sleep(Duration::from_millis(1));
    }
    mount.told.holds.store(false, Ordering::SeqCst);
    assert_eq!(hears.join().unwrap().unwrap(), b"f");
    assert_eq!(reads.join().unwrap().unwrap(), b"g");
    let asked = mount.told.versions.lock()[before..].to_vec();
    assert!(asked.iter().any(|(_, length, _)| *length == 1), "{asked:?}");
    mount.settle();
    assert_eq!((pool.bytes(), mount.kept(), mount.pools()), (0, None, 0));
}

/// `I-CC12`: after a wipe nothing is left, on the disk or on its way there, and when the key is
/// confirmed again there is a new pool.
#[test]
fn a_wipe_takes_all_of_it() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.write("g", b"g");
    mount.read("f", 0, 9);
    let pool = Arc::clone(mount.cache().0.state.lock().pool.as_ref().unwrap());

    mount.told.holds.store(true, Ordering::SeqCst);
    let ino = mount.fs.lookup("g").unwrap().ino;
    mount.fs.open(ino, RDONLY).unwrap();
    let fs = Arc::clone(&mount.fs);
    let reads = std::thread::spawn(move || fs.read(ino, 0, 9));
    while mount.cache().0.state.lock().fetches.is_empty() {
        std::thread::sleep(Duration::from_millis(1));
    }
    mount.fs.gate().set_closed(true);
    mount.fs.wipe();
    assert_eq!(reads.join().unwrap(), Err(libc::EIO));
    mount.told.holds.store(false, Ordering::SeqCst);
    assert_eq!((mount.kept(), pool.bytes()), (None, 0));
    assert_eq!(mount.pools(), 0);
    assert!(mount.ask_policy());
    assert_eq!(mount.kept(), None, "the key is not confirmed");

    mount.fs.gate().set_closed(false);
    mount.cache().resume();
    assert!(mount.ask_policy());
    mount.fetched();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched(), (1, 1));
    assert_ne!(mount.kept(), Some(0));
}

/// A pool that is made while all is dropped is not used.
#[test]
fn a_wipe_meanwhile_leaves_no_pool() {
    let gateway = gateway();
    let mount = Mount::silent(&gateway, None, InForce::default());
    let (cache, owner) = (
        mount.cache(),
        Owner {
            tenant: TENANT.0,
            whose: [1; 16],
        },
    );
    let terms = Terms {
        mode: CACHE_MODE_ORGANIC,
        max_bytes: 1 << 30,
        ttl_ms: 5000,
        staging: false,
    };
    cache.wipe();
    mount.fs.runtime().block_on(cache.own(owner, terms, 1));
    assert_eq!(mount.kept(), None);
    cache.resume();
    mount.fs.runtime().block_on(cache.own(owner, terms, 0));
    assert_eq!(mount.kept(), None);
    let wipes = cache.0.state.lock().wipes;
    mount.fs.runtime().block_on(cache.own(owner, terms, wipes));
    assert_eq!(mount.kept(), Some(0));
}

/// `I-Acc6`: a mount whose certificate is replaced by one of somebody else has another pool.
#[test]
fn a_pool_is_of_one_identity() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.read("f", 0, 9);
    let kept = mount.kept();
    mount.ask_policy();
    assert_eq!(mount.kept(), kept, "nothing has changed");
    *mount.told.whose.lock() = Some(vec![7; 16]);
    mount.ask_policy();
    assert_eq!((mount.kept(), mount.pools()), (Some(0), 1));
    // Also if there can be no new one.
    mount.read("f", 0, 9);
    let mode = |mode| {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(mount.dir.path(), mode).unwrap();
    };
    mode(0o777);
    *mount.told.whose.lock() = Some(vec![8; 16]);
    assert!(mount.ask_policy());
    assert_eq!((mount.kept(), mount.pools()), (None, 0));
    mode(0o700);
    assert!(mount.ask_policy());
    assert_eq!((mount.kept(), mount.pools()), (Some(0), 1));
    // It is not said whose it is.
    *mount.told.whose.lock() = Some(Vec::new());
    assert!(mount.ask_policy());
    assert_eq!((mount.kept(), mount.pools()), (None, 0));
    let mount = Mount::silent(&gateway, None, InForce::default());
    *mount.told.whose.lock() = Some(Vec::new());
    assert!(mount.ask_policy());
    assert_eq!(mount.kept(), None);
}

/// `I-CC9`, `I-CC10`.
#[test]
fn a_mount_has_what_its_first_policy_allows() {
    let policy = |modes: &[CacheMode], enabled| np::GetCachePolicyResponse {
        enabled,
        modes: modes.iter().map(|mode| i32::from(*mode)).collect(),
        max_bytes: 100,
        metadata_ttl_ms: 9000,
        ..Default::default()
    };
    use CacheMode::{Bypass, Organic, Pinned};
    let (p, o, b) = (CACHE_MODE_PINNED, CACHE_MODE_ORGANIC, CACHE_MODE_BYPASS);
    for (modes, enabled, is_staged, wanted, gets) in [
        (&[Organic][..], true, false, None, o),
        (&[Organic], true, false, Some(p), o),
        (&[Organic, Pinned], true, false, Some(p), p),
        (&[Organic, Bypass], true, false, Some(b), b),
        (&[Organic], true, false, Some(b), b),
        // Nothing keeps a mount from keeping nothing.
        (&[Pinned], true, false, None, b),
        (&[Pinned], true, false, Some(p), p),
        (&[Organic, Pinned], false, false, Some(p), b),
        // Something was staged for it.
        (&[Pinned], true, true, None, p),
        (&[Pinned], true, true, Some(o), p),
        (&[Pinned], true, true, Some(b), b),
        (&[Pinned], false, true, None, b),
        (&[Organic, Pinned], true, true, None, o),
        (&[Bypass], true, true, None, b),
    ] {
        let options = CacheOptions {
            dir: PathBuf::new(),
            mode: wanted,
            max_bytes: None,
            pool: None,
        };
        let terms = Terms::of(&policy(modes, enabled), &options, is_staged);
        assert_eq!(terms.mode, gets, "{modes:?} {wanted:?}");
        assert_eq!((terms.max_bytes, terms.ttl_ms), (100, 5000));
        let options = CacheOptions {
            max_bytes: Some(7),
            ..options
        };
        assert_eq!(
            Terms::of(&policy(modes, enabled), &options, is_staged).max_bytes,
            7
        );
        let options = CacheOptions {
            max_bytes: Some(101),
            ..options
        };
        assert_eq!(
            Terms::of(&policy(modes, enabled), &options, is_staged).max_bytes,
            100
        );
    }

    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let terms = mount.cache().0.state.lock().terms;
    let only_pinned = Modes {
        pinned: true,
        ..Modes::default()
    };
    mount.says.lock().policy = Ok(InForce {
        modes: only_pinned,
        max_bytes: 1,
        ..InForce::default()
    });
    assert!(mount.ask_policy());
    assert_eq!(mount.cache().0.state.lock().terms, terms);
}

/// It asks on until something may be kept, and no more if this mount never keeps anything.
#[test]
fn a_mount_asks_for_as_long_as_the_answer_matters() {
    let gateway = gateway();
    let mount = Mount::silent(&gateway, None, InForce::default());
    for says in [Err(CannotTell), Ok(false)] {
        mount.says.lock().may_keep = says;
        assert!(mount.ask_policy());
        assert_eq!(mount.kept(), None);
        assert_eq!(mount.cache().0.state.lock().terms, None);
    }
    mount.says.lock().may_keep = Ok(true);
    assert!(mount.ask_policy());
    assert_eq!(mount.kept(), Some(0));

    let policy = InForce::default();
    let mount = Mount::silent(&gateway, Some(CACHE_MODE_BYPASS), policy);
    mount.says.lock().policy = Ok(InForce {
        modes: Modes {
            bypass: true,
            ..policy.modes
        },
        ..policy
    });
    assert!(!mount.ask_policy());
    assert_eq!(mount.kept(), None);
    mount.write("f", b"f");
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 1);
}

/// K9: a program that reads here and there does not fetch 256 times what it asks for, and one that
/// reads all does not ask 256 times.
#[test]
fn a_part_is_fetched_whole_once_it_is_worth_it() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(3, 8 * PART);
    mount.write("f", &data);
    let asks = |at, size, fetched| {
        let end = index(at + size);
        assert_eq!(mount.read("f", at, size), data[index(at)..end], "{at}");
        assert_eq!(mount.fetched(), fetched, "{at}");
    };
    // Here and there.
    asks(5 * PART + 4096, 4096, (1, 4096));
    asks(3 * PART, 4096, (1, 4096));
    // More than half of it.
    asks(3 * PART, 400 * KIB, (1, 400 * KIB));
    asks(3 * PART, 200 * KIB, (1, PART));
    asks(3 * PART + 9, 5, (0, 0));
    // The one after.
    asks(4 * PART, 5, (1, PART));
    asks(6 * PART, 5, (1, 5));
    // From the start.
    asks(0, 5, (1, PART));
}

#[test]
fn what_was_asked_for_long_ago_does_not_count() {
    let mut habits = Habits::default();
    let part = |number| Part {
        namespace: SPACE.0,
        file: uuid::Uuid::from_u128(1),
        version: 1,
        number,
    };
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    assert!(!habits.read(&part(5), (50, 100), false, at(0)));
    assert!(habits.read(&part(5), (1, 100), false, at(59)));
    assert!(!habits.read(&part(5), (50, 100), false, at(60)));
    // It does not grow for ever.
    for number in 0..3 * Habits::MOST as u64 {
        habits.read(&part(2 * number), (1, 100), false, at(61));
        let other = Part {
            file: uuid::Uuid::from_u128(u128::from(number)),
            ..part(0)
        };
        habits.read(&other, (1, 100), false, at(61));
    }
    assert!(habits.asked.len() <= Habits::MOST && habits.last.len() <= Habits::MOST);
}

/// One fetch for all who want the part, and one question for all who want the version.
#[test]
fn many_readers_ask_once() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(4, PART);
    mount.write("f", &data);
    let ino = mount.fs.lookup("f").unwrap().ino;
    mount.told.holds.store(true, Ordering::SeqCst);
    let readers: Vec<_> = (0..16)
        .map(|_| {
            let fs = Arc::clone(&mount.fs);
            std::thread::spawn(move || fs.read(ino, 0, 100_000).unwrap())
        })
        .collect();
    std::thread::sleep(Duration::from_millis(100));
    mount.told.holds.store(false, Ordering::SeqCst);
    for reader in readers {
        assert_eq!(reader.join().unwrap(), data[..100_000]);
    }
    let asked = mount.told.versions.lock().clone();
    assert_eq!(asked, [(0, 0, true), (0, PART, true)]);
}

/// K3, rule 4: a node that is behind says nothing, and one that agrees is believed.
#[test]
fn a_version_is_confirmed_by_any_node_and_replaced_by_none_that_may_be_behind() {
    let gateway = gateway();
    let policy = InForce {
        ttl_ms: 1,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    mount.write("f", b"f");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    mount.read_open(ino, handle, 0, 9);
    let asks = || {
        std::thread::sleep(Duration::from_millis(3));
        mount.told.versions.lock().clear();
        assert_eq!(mount.read_open(ino, handle, 0, 9), b"f");
        let asked = mount.told.versions.lock().clone();
        asked.iter().map(|(.., strict)| *strict).collect::<Vec<_>>()
    };
    // With a time this short it can be over before the read is done, and is asked for again.
    let asked = asks();
    assert_eq!(asked.first(), Some(&false));
    assert!(!asked.contains(&true), "{asked:?}");
    let is_behind = |strict: bool, said: &mut np::ReadVersionResponse, _: &mut Vec<u8>| {
        said.version = said.version.map(|v| v - u64::from(!strict));
    };
    *mount.told.change.lock() = Some(Box::new(is_behind));
    mount.fetched();
    assert!(asks().starts_with(&[false, true]));
    // It was not taken for the version of the file: that would not be on the disk.
    assert_eq!(mount.fetched(), (0, 0));
}

/// K3, rule 6: a file that changes while it is read gives bytes of one version.
#[test]
fn a_read_has_bytes_of_one_version() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let other = Mount::of(&gateway);
    let (old, new) = (content(1, 3 * PART), content(2, 3 * PART));
    mount.write("f", &old);
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, PART), old[..index(PART)]);
    other.write("f", &new);
    let size = u32::try_from(3 * PART).unwrap();
    let read = mount.fs.read_by(ino, handle, 0, size).unwrap();
    assert!(read == new, "the first part of the old one is on the disk");
}

/// Also if only some bytes are asked for, and the file changed since its version was.
#[test]
fn a_range_of_another_version_is_not_taken() {
    let gateway = gateway();
    let (mount, other) = (Mount::of(&gateway), Mount::of(&gateway));
    let (old, new) = (content(1, PART), content(2, PART));
    mount.write("f", &old);
    // Nothing is fetched whole.
    mount.told.most.store(100, Ordering::SeqCst);
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 10), old[..10]);
    other.write("f", &new);
    assert_eq!(mount.read_open(ino, handle, 50, 10), new[50..60]);
}

/// If the file has another version each time, the read ends all the same.
#[test]
fn a_read_that_is_told_of_ever_new_versions_ends() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    let other = |_: bool, said: &mut np::ReadVersionResponse, data: &mut Vec<u8>| {
        if !data.is_empty() {
            data.clear();
            said.version = said.version.map(|version| version + 1);
        }
    };
    *mount.told.change.lock() = Some(Box::new(other));
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched().0, TRIES);
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 1);
    // For a while it does not even try.
    mount.told.versions.lock().clear();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.told.versions.lock().len(), 0);
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 2);
}

/// Something is not stored: no version, no cache.
#[test]
fn a_file_without_a_version_is_read_without_the_cache() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let none = |_: bool, said: &mut np::ReadVersionResponse, data: &mut Vec<u8>| {
        assert!(data.is_empty());
        said.version = None;
    };
    *mount.told.change.lock() = Some(Box::new(none));
    assert_eq!(mount.fs.read(ino, 0, 9).unwrap(), b"f");
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 1);
    assert_eq!(mount.kept(), Some(0));
}

/// `I-CC7`, `I-CC13`: what cannot be read from the disk, and what came without its hash, is asked
/// for again.
#[test]
fn any_error_of_the_cache_is_a_miss() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.write("g", b"g");
    mount.read("f", 0, 9);
    let mut damaged = 0;
    let mut dirs = vec![mount.dir.path().to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let mut bytes = std::fs::read(&path).unwrap();
            // A sealed byte, its CRC and the seal. What else is there is shorter.
            if bytes.len() == 1 + 4 + 16 {
                bytes[0] ^= 1;
                std::fs::write(&path, bytes).unwrap();
                damaged += 1;
            }
        }
    }
    assert_eq!(damaged, 1);
    mount.fetched();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched(), (1, 1));
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched(), (0, 0));

    let kept = mount.kept();
    let bad =
        |_: bool, said: &mut np::ReadVersionResponse, _: &mut Vec<u8>| said.sha256 = vec![0; 32];
    *mount.told.change.lock() = Some(Box::new(bad));
    assert_eq!(mount.read("g", 0, 9), b"g");
    assert_eq!(mount.kept(), kept);
    // Which says nothing about others.
    *mount.told.change.lock() = None;
    mount.write("h", b"h");
    mount.read("h", 0, 9);
    assert_ne!(mount.kept(), kept);
}

/// While there is no room a program that reads in small steps does not fetch each part again and
/// again.
#[test]
fn nothing_is_fetched_whole_in_vain() {
    let gateway = gateway();
    let policy = InForce {
        max_bytes: 100,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    let data = content(1, PART);
    mount.write("f", &data);
    mount.read("f", 0, 10);
    assert_eq!(mount.fetched(), (1, PART));
    assert_eq!(mount.read("f", 0, 10), data[..10]);
    assert_eq!(mount.fetched(), (1, 10));
}

#[test]
fn so_much_waits_for_the_disk_and_no_more() {
    let all = Arc::default();
    let first = Waits::try_new(&all, MOST_WAITING).unwrap();
    assert!(Waits::try_new(&all, 1).is_none());
    drop(first);
    assert!(Waits::try_new(&all, 1).is_some());
}

/// K2: a server that does not know the verb is read from as before, and asked again later.
#[test]
fn an_older_server_is_no_error() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.write("g", b"g");
    mount.read("g", 0, 9);
    mount.told.is_old.store(true, Ordering::SeqCst);
    assert!(mount.ask_policy());
    for reads in 1..3 {
        assert_eq!(mount.read("f", 0, 9), b"f");
        assert_eq!(mount.told.reads.load(Ordering::SeqCst), reads);
    }
    mount.told.is_old.store(false, Ordering::SeqCst);
    mount.cache().0.state.lock().old_server = Some(Instant::now());
    mount.fetched();
    assert_eq!(mount.read("f", 0, 9), b"f");
    assert_eq!(mount.fetched(), (1, 1));
}

/// While no server answers, the cache serves until the time is over and no longer.
#[test]
fn without_a_server_the_time_ends() {
    let gateway = gateway();
    let policy = InForce {
        ttl_ms: 1000,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    mount.write("f", b"f");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let began = Instant::now();
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    mount.read_open(ino, handle, 0, 9);
    mount.told.is_cut_off.store(true, Ordering::SeqCst);
    let read = mount.fs.read_by(ino, handle, 0, 9);
    if began.elapsed() < Duration::from_millis(800) {
        assert_eq!(read.unwrap(), b"f");
    }
    std::thread::sleep(Duration::from_millis(1010));
    assert_eq!(mount.fs.read_by(ino, handle, 0, 9), Err(libc::EACCES));
}

/// The files go with the mount.
#[test]
fn the_end_of_a_mount_leaves_nothing() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.read("f", 0, 9);
    mount.cache().end();
    assert_eq!(std::fs::read_dir(mount.dir.path()).unwrap().count(), 0);
    mount.ask_policy();
    assert_eq!(mount.kept(), None);
}

/// Of a version that was replaced nothing is served, and it makes room first.
#[test]
fn the_pool_hears_of_a_new_version() {
    let gateway = gateway();
    let policy = InForce {
        max_bytes: 5 * PART / 2,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    let size = PART;
    for (name, seed) in [("f", 1), ("g", 2)] {
        mount.write(name, &content(seed, size));
        mount.read(name, 0, size);
    }
    // The one of `g` is newer, and `f` was used last.
    mount.read("f", 0, size);
    mount.write("f", &content(3, size));
    mount.fetched();
    assert!(mount.read("f", 0, size) == content(3, size));
    assert_eq!(mount.fetched(), (1, size));
    assert!(mount.read("g", 0, size) == content(2, size));
    assert_eq!(mount.fetched(), (0, 0));
}

/// `I-CC10`, K10: what is pinned is what was staged, and nothing else, since nothing makes it go.
#[test]
fn a_pinned_mount_keeps_nothing_that_was_only_read() {
    let gateway = gateway();
    let policy = InForce {
        modes: Modes {
            pinned: true,
            ..Modes::default()
        },
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, Some(CACHE_MODE_PINNED), policy);
    let data = content(1, PART);
    mount.write("f", &data);
    for _ in 0..2 {
        assert_eq!(mount.read("f", 0, 10), data[..10]);
        assert_eq!((mount.fetched(), mount.kept()), ((1, 10), Some(0)));
    }
}

/// While no server answers, reads of one file do not wait for each other's questions one by one.
/// One that began after the question asks once more: the servers may be back.
#[test]
fn who_waits_for_a_question_that_fails_does_not_ask_it_again() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let round = |fail| {
        mount.told.versions.lock().clear();
        mount.told.fail.store(fail, Ordering::SeqCst);
        mount.told.holds_versions.store(true, Ordering::SeqCst);
        let read = || {
            let fs = Arc::clone(&mount.fs);
            std::thread::spawn(move || fs.read(ino, 0, 9))
        };
        let first = read();
        while mount.told.versions.lock().is_empty() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let others: Vec<_> = (0..15).map(|_| read()).collect();
        std::thread::sleep(Duration::from_millis(200));
        mount.told.holds_versions.store(false, Ordering::SeqCst);
        assert_eq!(first.join().unwrap(), Err(libc::EIO));
        let others = others.into_iter().map(|other| other.join().unwrap());
        let others: Vec<_> = others.collect();
        let asked = mount.told.versions.lock().clone();
        let asked = asked.iter().filter(|(_, length, _)| *length == 0).count();
        (others, asked)
    };
    let failed = vec![Err(libc::EIO); 15];
    assert_eq!(round(100), (failed, 2));
    assert_eq!(round(1), (vec![Ok(b"f".to_vec()); 15], 2));
}

/// A version that counts for no time at all still counts for the read that asked for it.
#[test]
fn without_a_time_each_read_asks_once() {
    let gateway = gateway();
    let policy = InForce {
        ttl_ms: 0,
        ..InForce::default()
    };
    let mount = Mount::with(&gateway, None, policy);
    mount.write("f", b"f");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    mount.read_open(ino, handle, 0, 9);
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(1));
        mount.told.versions.lock().clear();
        assert_eq!(mount.read_open(ino, handle, 0, 9), b"f");
        assert_eq!(*mount.told.versions.lock(), [(0, 0, false)]);
    }
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), 0);
}

/// `I-CC7`: a part that cannot be had whole is no error of a read that wants some bytes of it.
#[test]
fn the_error_of_a_whole_part_is_not_the_reads() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(1, PART);
    mount.write("f", &data);
    mount.told.most.store(100, Ordering::SeqCst);
    assert_eq!(mount.read("f", 0, 10), data[..10]);
    assert_eq!(mount.fetched(), (2, PART + 10));
    // Not tried again at once, and other files are.
    assert_eq!(mount.read("f", 0, 10), data[..10]);
    assert_eq!(mount.fetched(), (1, 10));
    mount.write("g", b"g");
    assert_eq!(mount.read("g", 0, 9), b"g");
    assert_ne!(mount.kept(), Some(0));
}

/// Nor does it wait for one for ever.
#[test]
fn a_whole_part_that_does_not_come_is_given_up() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(1, PART);
    mount.write("f", &data);
    mount.told.most.store(100, Ordering::SeqCst);
    mount.told.stalls.store(true, Ordering::SeqCst);
    let began = Instant::now();
    assert_eq!(mount.read("f", 0, 10), data[..10]);
    assert_eq!(mount.fetched(), (2, PART + 10));
    assert!(began.elapsed() >= FETCH_WITHIN);
}

/// K3: any answer that names another version ends what was known.
#[test]
fn a_name_that_is_looked_up_says_which_version_the_file_has() {
    let gateway = gateway();
    let (mount, other) = (Mount::of(&gateway), Mount::of(&gateway));
    mount.write("f", b"first");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    let shows = |what: &[u8]| assert_eq!(mount.read_open(ino, handle, 0, 9), what);
    shows(b"first");
    other.write("f", b"second");
    mount.fs.lookup("f").unwrap();
    shows(b"second");
}

/// What waits for the disk has a limit, and beyond it only what is wanted is fetched.
#[test]
fn a_part_that_may_not_wait_is_not_fetched_whole() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    let data = content(1, PART);
    mount.write("f", &data);
    let waits = Waits::try_new(&mount.cache().0.waiting, MOST_WAITING).unwrap();
    assert_eq!(mount.read("f", 0, 10), data[..10]);
    assert_eq!((mount.fetched(), mount.kept()), ((1, 10), Some(0)));
    drop(waits);
    mount.read("f", 0, 10);
    assert_eq!(mount.fetched(), (1, PART));
}

/// `I-CC7`: a disk that hangs holds up one read for a moment, and not the end of the mount for
/// ever.
#[test]
fn a_disk_that_hangs_is_left_alone() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    mount.read("f", 0, 9);
    let pool = Arc::clone(mount.cache().0.state.lock().pool.as_ref().unwrap());
    let (release, hangs) = std::sync::mpsc::channel::<()>();
    let hangs = Arc::new(Mutex::new(hangs));
    let hang = || {
        let hangs = Arc::clone(&hangs);
        let job = move || {
            let _ = hangs.lock().recv();
        };
        mount.cache().0.workers.try_do(job)
    };
    let mut waiting = 0;
    // Refused twice: the first time not all may have taken theirs.
    let mut refused = 0;
    while refused < 2 {
        if hang() {
            waiting += 1;
        } else {
            refused += 1;
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    mount.fetched();
    // Nobody can take it, so it is a miss.
    let ino = mount.fs.lookup("f").unwrap().ino;
    assert_eq!(mount.fs.read(ino, 0, 9).unwrap(), b"f");
    assert_eq!(mount.fetched(), (1, 1));
    mount.settle();

    // One place in the queue, where it waits.
    release.send(()).unwrap();
    waiting -= 1;
    std::thread::sleep(Duration::from_millis(50));
    let began = Instant::now();
    assert_eq!(mount.fs.read(ino, 0, 9).unwrap(), b"f");
    let took = began.elapsed();
    assert!(took >= DISK_WITHIN && took.as_secs() < 8, "{took:?}");
    let reads = mount.told.reads.load(Ordering::SeqCst);
    let began = Instant::now();
    assert_eq!(mount.fs.read(ino, 0, 9).unwrap(), b"f");
    assert!(began.elapsed() < DISK_WITHIN);
    assert_eq!(mount.told.reads.load(Ordering::SeqCst), reads + 1);

    // Its files cannot go while one writes.
    pool.while_one_writes(|| {
        let began = Instant::now();
        mount.cache().end();
        let took = began.elapsed();
        assert!(took >= END_WITHIN && took < END_WITHIN * 2, "{took:?}");
        assert_eq!(mount.kept(), None);
    });
    assert_eq!(mount.pools(), 0);
    for _ in 0..waiting {
        release.send(()).unwrap();
    }
}

/// K3, rule 5: whether a file was cut is not known, so nothing is that was known of its content.
#[test]
fn a_cut_without_an_answer_ends_what_was_known() {
    let gateway = gateway();
    let (mount, other) = (Mount::of(&gateway), Mount::of(&gateway));
    mount.write("f", b"first");
    let ino = mount.fs.lookup("f").unwrap().ino;
    let handle = mount.fs.open(ino, RDONLY).unwrap().0;
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"first");
    let then = Box::new(move || other.write("f", b"second"));
    *mount.told.loses.lock() = Some(("create", then));
    let cut = mount
        .fs
        .open_by_name(1, "f", crate::fuse_fs::CreateMode::Truncate);
    assert_eq!(cut.unwrap_err(), libc::EIO);
    assert_eq!(mount.read_open(ino, handle, 0, 9), b"second");
}

/// What it does by itself: first what others left goes, and after a wipe it asks at once.
#[test]
fn a_mount_cleans_up_and_asks_by_itself() {
    let gateway = gateway();
    let mount = Mount::silent(&gateway, None, InForce::default());
    let id = "0123456789abcdef0123456789abcdef";
    let left = mount.dir.path().join(id);
    std::fs::create_dir(&left).unwrap();
    for name in ["lock", "size"] {
        std::fs::write(left.join(name), b"").unwrap();
    }
    std::fs::create_dir(left.join("parts")).unwrap();
    let within = |what: &str, is_so: &dyn Fn() -> bool| {
        let began = Instant::now();
        while !is_so() {
            assert!(began.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let tends = mount.fs.runtime().spawn(mount.cache().clone().tend());
    within("a pool", &|| mount.kept() == Some(0));
    assert!(!left.exists());
    mount.cache().wipe();
    assert_eq!(mount.kept(), None);
    mount.cache().resume();
    within("another pool", &|| mount.kept() == Some(0));
    tends.abort();
}

/// `I-CC1`: no other program of the user looks into the memory that has the key.
#[test]
fn a_program_with_a_cache_guards_its_memory() {
    use rustix::process::{dumpable_behavior, DumpableBehavior};
    let gateway = gateway();
    let _mount = Mount::silent(&gateway, None, InForce::default());
    assert_eq!(dumpable_behavior().unwrap(), DumpableBehavior::NotDumpable);
}

/// A real mount, which ends as a user ends it.
#[test]
fn an_unmount_takes_the_files_with_it() {
    let gateway = gateway();
    let (fs, told, _says, dir) = Mount::parts(&gateway, None, InForce::default());
    let cache = fs.cache().unwrap().clone();
    let at = tempfile::tempdir().unwrap();
    let mountpoint = at.path().to_owned();
    let mounts = std::thread::spawn(move || {
        let limits = crate::key_watch::CacheLimits {
            key_health_interval_ms: 100,
            max_disconnect_seconds: 10,
        };
        crate::fuse_daemon::mount_with(fs, &mountpoint, true, limits)
    });
    let has_pool = || cache.0.state.lock().pool.is_some();
    let began = Instant::now();
    while !has_pool() && !mounts.is_finished() && began.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    if mounts.is_finished() {
        let e = mounts.join().unwrap().unwrap_err();
        assert!(std::env::var_os("KISEKI_REQUIRE_FUSE").is_none(), "{e}");
        eprintln!("cannot mount FUSE here, skipped: {e}");
        return;
    }
    let has_part = || {
        let state = cache.0.state.lock();
        state.pool.as_ref().is_some_and(|pool| pool.bytes() > 0)
    };
    // Another file each time: after a hitch of the disk nothing is kept for up to 30 s.
    let mut of = 0;
    while !has_part() && began.elapsed() < Duration::from_secs(60) {
        let file = at.path().join(of.to_string());
        std::fs::write(&file, b"f").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"f");
        of += 1;
        std::thread::sleep(Duration::from_millis(200));
    }
    let is_kept = has_part();
    let ends = std::process::Command::new("fusermount3")
        .args(["-u", at.path().to_str().unwrap()])
        .output();
    assert!(ends.unwrap().status.success());
    mounts.join().unwrap().unwrap();
    assert!(is_kept, "{:?}", told.versions.lock());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// `I-CC12`: what waits for a thread has the content no longer than the cache is allowed to.
#[test]
fn what_waits_for_the_disk_is_forgotten_with_the_key() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.write("f", b"f");
    let (_release, hangs) = std::sync::mpsc::channel::<()>();
    let hangs = Arc::new(Mutex::new(hangs));
    let taken = Arc::new(AtomicU64::new(0));
    for _ in 0..crate::pool::THREADS {
        let (hangs, taken) = (Arc::clone(&hangs), Arc::clone(&taken));
        let job = move || {
            taken.fetch_add(1, Ordering::SeqCst);
            let _ = hangs.lock().recv();
        };
        assert!(mount.cache().0.workers.try_do(job));
    }
    while taken.load(Ordering::SeqCst) < crate::pool::THREADS as u64 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let ino = mount.fs.lookup("f").unwrap().ino;
    assert_eq!(mount.fs.read(ino, 0, 9).unwrap(), b"f");
    let content = {
        let state = mount.cache().0.state.lock();
        let fetch = state.fetches.values().next().unwrap();
        let fetched = fetch.answer.borrow().clone();
        Arc::downgrade(&fetched.unwrap())
    };
    // The task that fetched it has ended a moment later.
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(content.strong_count(), 1);
    mount.cache().wipe();
    assert_eq!(content.strong_count(), 0);
}

/// The end of a mount waits for as long as files go, and for a pool that is being made.
#[test]
fn the_end_of_a_mount_waits_for_a_pool_in_the_making() {
    let gateway = gateway();
    let mount = Mount::of(&gateway);
    mount.cache().0.state.lock().is_making = true;
    let cache = mount.cache().clone();
    let ends = std::thread::spawn(move || cache.end());
    std::thread::sleep(Duration::from_millis(100));
    assert!(!ends.is_finished());
    mount.cache().0.state.lock().is_making = false;
    mount.cache().0.left.notify_all();
    ends.join().unwrap();
}
