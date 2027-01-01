//! ADR-031 §12 K10: a dataset is fetched into a pool, and a mount goes on with it.

use std::os::fd::AsFd as _;
use std::path::Path;
use std::sync::OnceLock;

use super::*;

use crate::pool::{answer, ask, pools, question, Asks, Dataset, Says as Told2};

const ROOT: u64 = 1;
const LARGE: u64 = 2 * PART + 700;

fn allowed() -> InForce {
    InForce {
        staging: true,
        ..InForce::default()
    }
}

fn rt() -> &'static tokio::runtime::Handle {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let begin = || tokio::runtime::Runtime::new().unwrap();
    RT.get_or_init(begin).handle()
}

/// A program that stages, on another connection than the mounts.
struct Stages {
    dir: tempfile::TempDir,
    told: Arc<Told>,
    says: Arc<Mutex<Says>>,
    server: Option<Server>,
    max_bytes: Option<u64>,
}

impl Stages {
    fn of(gateway: &Arc<InMemoryGateway>, policy: InForce) -> Self {
        let (server, told, says) = Server::of(gateway, policy);
        let dir = tempfile::tempdir().unwrap();
        Self {
            dir,
            told,
            says,
            server: Some(server),
            max_bytes: None,
        }
    }

    fn stage(&mut self, paths: &[&str], timeout: Option<Duration>) -> Result<Stager, String> {
        self.stage_until(paths, timeout, std::future::pending())
    }

    fn stage_until(
        &mut self,
        paths: &[&str],
        timeout: Option<Duration>,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<Stager, String> {
        let source = Source {
            server: Arc::new(self.server.take().unwrap()),
            tenant: TENANT,
            namespace: SPACE,
        };
        let options = CacheOptions {
            dir: self.dir.path().to_owned(),
            mode: None,
            max_bytes: self.max_bytes,
            pool: None,
        };
        let paths: Vec<_> = paths.iter().map(|&path| path.to_owned()).collect();
        Stager::stage(rt(), source, options, &paths, timeout, stop)
    }

    fn is_empty(&self) -> bool {
        std::fs::read_dir(self.dir.path()).unwrap().count() == 0
    }
}

/// A mount that was given `pool` in `dir`, and has asked for the policy.
fn mount_with(
    gateway: &Arc<InMemoryGateway>,
    (dir, pool): (&Path, &str),
    mode: Option<u8>,
    max_bytes: Option<u64>,
    whose: Option<Vec<u8>>,
) -> Mount {
    let policy = InForce {
        modes: Modes {
            pinned: true,
            organic: true,
            bypass: true,
        },
        ..allowed()
    };
    mount_by(
        gateway,
        (dir, pool),
        (mode, max_bytes, whose),
        policy,
        SPACE,
    )
}

fn mount_by(
    gateway: &Arc<InMemoryGateway>,
    (dir, pool): (&Path, &str),
    (mode, max_bytes, whose): (Option<u8>, Option<u64>, Option<Vec<u8>>),
    policy: InForce,
    space: NamespaceId,
) -> Mount {
    let mount = silent_by(
        gateway,
        (dir, pool),
        (mode, max_bytes, whose),
        policy,
        space,
    );
    assert_eq!(mount.ask_policy(), mode != Some(CACHE_MODE_BYPASS));
    mount
}

/// It has not asked for the policy.
fn silent_by(
    gateway: &Arc<InMemoryGateway>,
    (dir, pool): (&Path, &str),
    (mode, max_bytes, whose): (Option<u8>, Option<u64>, Option<Vec<u8>>),
    policy: InForce,
    space: NamespaceId,
) -> Mount {
    let (server, told, says) = Server::of(gateway, policy);
    *told.whose.lock() = whose;
    let options = CacheOptions {
        dir: dir.to_owned(),
        mode,
        max_bytes,
        pool: Some(pool.to_owned()),
    };
    let fs = KisekiFuse::connected(server, TENANT, space);
    Mount {
        fs: Arc::new(fs.with_cache(options).unwrap()),
        told,
        says,
        dir: tempfile::tempdir().unwrap(),
    }
}

/// `/data/{small, large, empty, below/deep, link}` and `/other`, over a mount without a cache.
fn dataset(gateway: &Arc<InMemoryGateway>) -> Mount {
    let writer = Mount::silent(gateway, None, InForce::default());
    let data = writer.fs.mkdir("data").unwrap();
    let below = writer.fs.mkdir_in(data, "below").unwrap().ino;
    for (dir, name, seed, len) in [
        (data, "small", 1, 900),
        (data, "large", 2, LARGE),
        (data, "empty", 0, 0),
        (below, "deep", 3, PART),
        (ROOT, "other", 4, PART),
    ] {
        writer.fs.create_in(dir, name, content(seed, len)).unwrap();
    }
    writer.fs.symlink_in(data, "link", "/other").unwrap();
    writer
}

fn read(mount: &Mount, path: &str, len: u64) -> Vec<u8> {
    let mut at = ROOT;
    for name in path.split('/') {
        at = mount.fs.lookup_in(at, name).unwrap().ino;
    }
    let handle = mount.fs.open(at, RDONLY).unwrap().0;
    mount.read_open(at, handle, 0, len)
}

/// A path to a socket is at most 107 bytes long, and one to a directory for tests need not be.
fn short(dir: &std::fs::File) -> std::path::PathBuf {
    use std::os::fd::AsRawFd as _;
    format!("/proc/self/fd/{}", dir.as_raw_fd()).into()
}

/// Asks who has the pool. The paths of what is staged, or why not.
fn say(dir: &Path, id: &str, asks: &Asks) -> Result<Vec<String>, String> {
    match ask(dir, id, asks).unwrap().0 {
        Told2::Staged(sets) => Ok(sets.into_iter().map(|set| set.path).collect()),
        Told2::Refused(why) => Err(why),
        Told2::NoSuch => Err("nothing was staged with this path".to_owned()),
        Told2::HandedOver(..) => panic!("nobody asked for it"),
    }
}

/// `I-CC11`: a job reads what was staged from the disk, and the rest as ever.
#[test]
fn a_mount_reads_what_was_staged_from_the_disk() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["/data"], None).unwrap();
    let id = stager.id().unwrap();
    let [Dataset { path, bytes, files }] = &stager.staged()[..] else {
        panic!("{:?}", stager.staged());
    };
    assert_eq!((path.as_str(), *bytes), ("/data", 900 + LARGE + PART));
    assert_eq!(files.len(), 4, "a link is not what it leads to");

    let dir = stages.dir.path();
    let mount = mount_with(&gateway, (dir, &id), None, None, None);
    assert_eq!(
        stager.attend(std::future::pending()),
        Some(Ended::HandedOver)
    );
    for _ in 0..2 {
        assert_eq!(read(&mount, "data/small", 900), content(1, 900));
        assert_eq!(read(&mount, "data/large", LARGE), content(2, LARGE));
        assert_eq!(read(&mount, "data/below/deep", PART), content(3, PART));
        assert_eq!(read(&mount, "data/empty", 1), b"");
    }
    assert_eq!(mount.fetched(), (0, 0));
    // What it keeps itself is under a key of its own, and overwrites nothing.
    assert_eq!(read(&mount, "other", PART), content(4, PART));
    assert_eq!(mount.fetched(), (1, PART));
    assert_eq!(read(&mount, "other", PART), content(4, PART));
    assert_eq!(read(&mount, "data/large", LARGE), content(2, LARGE));
    assert_eq!(mount.fetched(), (0, 0));

    // It answers in the place of who staged it, and all goes with the mount.
    assert_eq!(pools(dir).unwrap(), std::slice::from_ref(&id));
    assert_eq!(say(dir, &id, &Asks::Status).unwrap(), ["/data"]);
    mount.cache().end();
    assert!(stages.is_empty());
}

/// `I-V3` before `I-CC11`: a staged file that was changed since is read as it is now. A refresh
/// fetches it, and what is not in the dataset any more goes.
#[test]
fn what_was_changed_since_is_read_as_it_is() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let mount = mount_with(&gateway, (dir, &id), Some(CACHE_MODE_PINNED), None, None);
    let data = writer.fs.lookup("data").unwrap().ino;
    let small = writer.fs.lookup_in(data, "small").unwrap().ino;
    writer.fs.write(small, 0, &content(9, 900)).unwrap();
    writer.fs.flush(small).unwrap();
    for _ in 0..2 {
        assert_eq!(read(&mount, "data/small", 900), content(9, 900));
    }
    assert_eq!(
        mount.fetched().1,
        1800,
        "nothing but what is staged is kept"
    );

    writer.fs.unlink_in(data, "large").unwrap();
    writer.fs.create_in(data, "new", content(5, 100)).unwrap();
    assert_eq!(say(dir, &id, &Asks::Refresh).unwrap(), ["data"]);
    assert_eq!(mount.fetched(), (2, 1000), "only what has changed");
    assert_eq!(read(&mount, "data/small", 900), content(9, 900));
    assert_eq!(read(&mount, "data/new", 100), content(5, 100));
    assert_eq!(read(&mount, "data/below/deep", PART), content(3, PART));
    assert_eq!(mount.fetched(), (0, 0));
    assert_eq!(mount.kept(), Some(PART + 1000 + 3 * 20));

    // One that fails leaves what there was.
    mount.told.most.store(500, Ordering::SeqCst);
    writer.fs.create_in(data, "newer", content(6, 400)).unwrap();
    writer.fs.create_in(data, "zz", content(6, 600)).unwrap();
    let why = say(dir, &id, &Asks::Refresh).unwrap_err();
    assert!(why.contains("zz"), "{why}");
    assert_eq!(mount.kept(), Some(PART + 1000 + 3 * 20));
    mount.told.versions.lock().clear();
    assert_eq!(read(&mount, "data/new", 100), content(5, 100));
    assert_eq!(mount.fetched(), (0, 0));
}

/// A pool has one mount, and it is of one identity. Who gets none goes on without it.
#[test]
fn a_pool_goes_to_one_mount_of_the_same_identity() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let gets = |mode, most, whose| {
        let mount = mount_with(&gateway, (dir, &id), mode, most, whose);
        assert_eq!(read(&mount, "data/small", 900), content(1, 900));
        (mount.kept() >= Some(PART), mount)
    };
    // Another identity, and one that may keep less than there is.
    assert!(!gets(None, None, Some(vec![1; 16])).0);
    assert!(!gets(None, Some(PART), None).0);
    assert!(!gets(Some(CACHE_MODE_BYPASS), None, None).0);
    let (has_it, first) = gets(None, None, None);
    assert!(has_it);
    assert_eq!(
        stager.attend(std::future::pending()),
        Some(Ended::HandedOver)
    );
    let (has_it, second) = gets(None, None, None);
    assert!(!has_it);
    assert!(first.kept() >= Some(PART), "it has lost it");
    assert_ne!(first.kept(), second.kept());
    // It is asked for once: a pool that is wiped has nothing staged any more.
    first.cache().wipe();
    assert!(first.cache().0.state.lock().staged.is_empty());
    first.cache().resume();
    assert!(first.ask_policy());
    assert_eq!(first.kept(), Some(0));
    for id in ["", "../x", &"0".repeat(32)] {
        let mount = mount_with(&gateway, (dir, id), None, None, None);
        assert_eq!(mount.kept(), Some(0), "{id}");
    }
}

/// Nothing is staged, and nothing is left, if not all of it can be.
#[test]
fn a_dataset_is_staged_whole_or_not_at_all() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let fails = |paths: &[&str], policy, set: &dyn Fn(&mut Stages), why: &str| {
        let mut stages = Stages::of(&gateway, policy);
        set(&mut stages);
        let within = Some(Duration::from_secs(3));
        let e = stages.stage(paths, within).err().expect(why);
        assert!(e.contains(why), "{e}");
        assert!(stages.is_empty(), "{why}");
    };
    let as_is = |_: &mut Stages| ();
    fails(&["data"], InForce::default(), &as_is, "not allowed");
    let off = InForce {
        enabled: false,
        ..allowed()
    };
    fails(&["data"], off, &as_is, "not allowed");
    let no = |stages: &mut Stages| stages.says.lock().may_keep = Ok(false);
    fails(&["data"], allowed(), &no, "not allowed");
    let who_knows = |stages: &mut Stages| stages.says.lock().may_keep = Err(CannotTell);
    fails(&["data"], allowed(), &who_knows, "no server said");
    fails(
        &["data", "nothing"],
        allowed(),
        &as_is,
        "\"nothing\": No such",
    );
    fails(&["data/link"], allowed(), &as_is, "symbolic links");
    let small = |stages: &mut Stages| stages.max_bytes = Some(2 * PART);
    fails(&["data"], allowed(), &small, "no room");
    let slow = |stages: &mut Stages| stages.told.holds.store(true, Ordering::SeqCst);
    fails(&["data"], allowed(), &slow, "--timeout");
    let broken = |stages: &mut Stages| stages.told.most.store(1000, Ordering::SeqCst);
    fails(
        &["data/large"],
        allowed(),
        &broken,
        "\"data/large\": Input/output",
    );
    let old = |stages: &mut Stages| stages.told.is_old.store(true, Ordering::SeqCst);
    fails(&["data"], allowed(), &old, "no server said");
    let restless = |stages: &mut Stages| {
        let count = AtomicU64::new(1 << 40);
        let change: Change = Box::new(move |_, said, _| {
            said.version = Some(count.fetch_add(1, Ordering::SeqCst));
        });
        *stages.told.change.lock() = Some(change);
    };
    fails(
        &["data/small"],
        allowed(),
        &restless,
        "\"data/small\" is being written",
    );
    // The content of another version, whatever its length is.
    let other = |stages: &mut Stages| {
        let change: Change = Box::new(|_, said, data| {
            if !data.is_empty() {
                said.version = said.version.map(|version| version + 1);
            }
        });
        *stages.told.change.lock() = Some(change);
    };
    fails(
        &["data/small"],
        allowed(),
        &other,
        "\"data/small\" is being written",
    );
    let unsure = |stages: &mut Stages| {
        let change: Change = Box::new(|_, said, data| {
            if !data.is_empty() {
                said.may_keep = np::MayKeep::Unspecified.into();
            }
        });
        *stages.told.change.lock() = Some(change);
    };
    fails(&["data/small"], allowed(), &unsure, "no server said");
    let forged = |stages: &mut Stages| {
        let change: Change = Box::new(|_, _, data| data.iter_mut().for_each(|byte| *byte ^= 1));
        *stages.told.change.lock() = Some(change);
    };
    fails(&["data/small"], allowed(), &forged, "dropped");

    let mut at = writer.fs.mkdir("deep").unwrap();
    for _ in 0..8 {
        at = writer.fs.mkdir_in(at, "d").unwrap().ino;
    }
    writer.fs.create_in(at, "f", content(1, 10)).unwrap();
    let last = writer.fs.mkdir_in(at, "d").unwrap().ino;
    writer.fs.create_in(last, "f", content(1, 10)).unwrap();
    let mut stages = Stages::of(&gateway, allowed());
    drop(stages.stage(&["deep"], None).unwrap());
    let beyond = writer.fs.mkdir_in(last, "d").unwrap().ino;
    writer.fs.create_in(beyond, "f", content(1, 10)).unwrap();
    fails(&["deep"], allowed(), &as_is, "10 levels");

    let many = writer.fs.mkdir("many").unwrap();
    for n in 0..40 {
        writer
            .fs
            .create_in(many, &n.to_string(), Vec::new())
            .unwrap();
    }
    let mut stages = Stages::of(&gateway, allowed());
    drop(stages.stage(&["many"], None).unwrap());
    writer.fs.create_in(many, "40", Vec::new()).unwrap();
    fails(&["many"], allowed(), &as_is, "41 files");
    let dirs = writer.fs.mkdir("dirs").unwrap();
    for n in 0..40 {
        writer.fs.mkdir_in(dirs, &n.to_string()).unwrap();
    }
    fails(&["dirs"], allowed(), &as_is, "41 directories");
    for n in 0..41 {
        let name = format!("l{n}");
        writer.fs.symlink_in(dirs, &name, "x").unwrap();
    }
    fails(&["dirs"], allowed(), &as_is, "more than 80 names");
}

/// What two datasets share stays until both are released. With nothing left the program ends.
#[test]
fn what_is_released_goes() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages
        .stage(&["data", "data/large", "other"], None)
        .unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let parts = || {
        let parts = dir.join(&id).join("parts");
        std::fs::read_dir(parts).unwrap().count()
    };
    assert_eq!(parts(), 1 + 3 + 1 + 1);
    let release = |path: &str| say(dir, &id, &Asks::Release(path.to_owned()));
    assert!(release("small").unwrap_err().contains("nothing was staged"));
    assert_eq!(release("data").unwrap(), ["data/large", "other"]);
    assert_eq!(parts(), 3 + 1);
    let asks_later = std::thread::scope(|threads| {
        let long = async { tokio::time::sleep(Duration::from_secs(20)).await };
        let ends = threads.spawn(|| stager.attend(long));
        assert_eq!(say(dir, &id, &Asks::ReleaseAll).unwrap(), [""; 0]);
        ends.join().unwrap()
    });
    assert_eq!(asks_later, Some(Ended::Released));
    assert!(stages.is_empty());
}

/// K4, K11: who stages gives up the pool as a mount does, and so does one that is told to end.
#[test]
fn a_staged_pool_goes_if_it_may_not_be_kept() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    stages.says.lock().may_keep = Ok(false);
    let cache = stager.cache_of_it();
    assert!(rt().block_on(cache.ask_policy()));
    assert_eq!(stager.attend(std::future::pending()), Some(Ended::Dropped));
    assert!(stages.is_empty());

    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    assert!(!stages.is_empty());
    assert_eq!(stager.attend(std::future::ready(())), None);
    assert!(stages.is_empty());
    assert!(ask(stages.dir.path(), &id, &Asks::Status).is_err());
}

/// The mount has it even if who staged it has not ended, and that one writes nothing any more.
#[test]
fn who_gave_the_pool_away_changes_nothing_in_it() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let cache = stager.cache_of_it();
    let before = cache.0.state.lock().pool.clone().unwrap();
    let dir = stages.dir.path();
    let mount = mount_with(&gateway, (dir, &id), None, None, None);
    let part = Part {
        namespace: SPACE.0,
        file: uuid::Uuid::from_u128(77),
        version: 1,
        number: 0,
    };
    let hash = kiseki_crypto::chunk_id::digest_of(b"late");
    assert!(before.seal(part, b"late", &hash, true).is_err());
    assert!(before.hand_over().is_none());
    assert_eq!(rt().block_on(cache.stage("other")), Err(NotStaged::Dropped));
    before.remove_files();
    drop((before, cache, stager));
    // The lock is still held, though its first holder is gone.
    assert_eq!(remove_abandoned(dir).unwrap(), 0);
    assert_eq!(read(&mount, "data/large", LARGE), content(2, LARGE));
    assert_eq!(mount.fetched(), (0, 0));
    drop(mount);
}

/// K10: a mount gets the pool while it is refreshed. The refresh ends, and the mount has all.
#[test]
fn a_pool_can_go_to_a_mount_while_it_is_refreshed() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let (dir, told) = (stages.dir.path(), &stages.told);
    let data = writer.fs.lookup("data").unwrap().ino;
    writer.fs.create_in(data, "new", content(5, 100)).unwrap();
    told.holds.store(true, Ordering::SeqCst);
    told.versions.lock().clear();
    std::thread::scope(|threads| {
        let refresh = threads.spawn(|| ask(dir, &id, &Asks::Refresh).map(|(says, _)| says));
        let is_fetching = || told.versions.lock().iter().any(|asked| asked.1 == 100);
        while !is_fetching() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let mount = mount_with(&gateway, (dir, &id), None, None, None);
        told.holds.store(false, Ordering::SeqCst);
        let says = refresh.join().unwrap();
        assert!(!matches!(says, Ok(Told2::Staged(_))), "{says:?}");
        assert_eq!(
            stager.attend(std::future::pending()),
            Some(Ended::HandedOver)
        );
        assert_eq!(read(&mount, "data/large", LARGE), content(2, LARGE));
        assert_eq!(read(&mount, "data/new", 100), content(5, 100));
        assert_eq!(mount.fetched(), (1, 100));
        assert_eq!(say(dir, &id, &Asks::Status).unwrap(), ["data"]);
    });
}

/// The refresh ends while the pool is on its way: the program does not end before it is there.
#[test]
fn a_refresh_that_ends_does_not_end_a_handover() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let (id, cache) = (stager.id().unwrap(), stager.cache_of_it());
    let (dir, told) = (stages.dir.path(), &stages.told);
    let data = writer.fs.lookup("data").unwrap().ino;
    writer.fs.create_in(data, "new", content(5, 100)).unwrap();
    told.holds.store(true, Ordering::SeqCst);
    told.versions.lock().clear();
    std::thread::scope(|threads| {
        let refresh = threads.spawn(|| ask(dir, &id, &Asks::Refresh).map(|(says, _)| says));
        while !told.versions.lock().iter().any(|asked| asked.1 == 100) {
            std::thread::sleep(Duration::from_millis(1));
        }
        let pool = cache.0.state.lock().pool.clone().unwrap();
        let (to, all) = (*pool.owner(), u64::MAX);
        assert!(cache.give(&pool, to, uuid::Uuid::nil(), all).is_err());
        let given = cache.give(&pool, to, SPACE.0, all);
        assert!(matches!(given, Ok(Told2::HandedOver(_, sets)) if sets.len() == 1));
        told.holds.store(false, Ordering::SeqCst);
        let says = refresh.join().unwrap();
        assert!(!matches!(says, Ok(Told2::Staged(_))), "{says:?}");
        // What it does after its answer.
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(*cache.0.ended.borrow(), None);
    });
}

/// Who is told to stop while it fetches does so at once, and leaves nothing.
#[test]
fn a_signal_is_heard_while_it_fetches() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    stages.told.holds.store(true, Ordering::SeqCst);
    let told = Arc::clone(&stages.told);
    let stop = async move {
        while told.versions.lock().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let why = stages.stage_until(&["data"], None, stop).err().unwrap();
    assert!(why.contains("stopped"), "{why}");
    assert!(stages.is_empty());
}

/// K4: a mount asks for its own bucket only, so it gets nothing of another.
#[test]
fn a_pool_does_not_go_to_a_mount_of_another_bucket() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let other = NamespaceId(uuid::Uuid::from_u128(0xabc));
    let none = (None, None, None);
    let mount = mount_by(&gateway, (dir, &id), none, allowed(), other);
    assert_eq!(mount.kept(), Some(0));
    let mount = mount_with(&gateway, (dir, &id), None, None, None);
    assert!(mount.kept() > Some(0));
    assert_eq!(
        stager.attend(std::future::pending()),
        Some(Ended::HandedOver)
    );
}

/// An admin can let only what was staged be kept. The switch for staging is also about having it.
#[test]
fn a_policy_can_allow_only_what_was_staged() {
    let gateway = gateway();
    dataset(&gateway);
    let only = |pinned, organic, staging| InForce {
        modes: Modes {
            pinned,
            organic,
            bypass: false,
        },
        staging,
        ..InForce::default()
    };
    let mut stages = Stages::of(&gateway, only(true, false, true));
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let gets = |policy| mount_by(&gateway, (dir, &id), (None, None, None), policy, SPACE);
    assert_eq!(gets(only(true, true, false)).kept(), Some(0));
    let mount = gets(only(true, false, true));
    for _ in 0..2 {
        assert_eq!(read(&mount, "data/large", LARGE), content(2, LARGE));
        assert_eq!(read(&mount, "other", PART), content(4, PART));
    }
    assert_eq!(mount.fetched().1, 2 * PART, "the other one is not kept");
    assert!(!Mount::silent(&gateway, None, only(true, false, true)).ask_policy());
    drop(stager);
}

/// K4: a server that cannot tell for a moment does not end what has taken hours.
#[test]
fn a_dataset_is_staged_though_a_server_cannot_tell_at_first() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let times = AtomicU64::new(0);
    let change: Change = Box::new(move |_, said, data| {
        if !data.is_empty() && times.fetch_add(1, Ordering::SeqCst) < 2 {
            said.may_keep = np::MayKeep::Unspecified.into();
        }
    });
    *stages.told.change.lock() = Some(change);
    assert!(stages.stage(&["data/small"], None).is_ok());
}

/// The files of a pool that was lost on its way go without waiting for the next mount.
#[test]
fn what_was_lost_on_the_way_is_removed() {
    let gateway = gateway();
    let stages = Stages::of(&gateway, allowed());
    let dir = stages.dir.path();
    let owner = Owner {
        tenant: TENANT.0,
        whose: [7; 16],
    };
    let lost = Pool::make(dir, owner, PART).unwrap();
    assert!(lost.hand_over().is_some());
    let path = dir.join(lost.id());
    let mount = mount_with(&gateway, (dir, lost.id()), None, None, None);
    drop(lost);
    assert!(path.exists() && mount.kept() == Some(0));
    for _ in 0..1000 {
        if !path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("it is still there");
}

/// Those who say nothing do not keep the others from an answer for ever.
#[test]
fn many_who_say_nothing_hold_nobody_up_for_long() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let pool = std::fs::File::open(dir.join(&id)).unwrap();
    let door = short(&pool).join("socket");
    let silent: Vec<_> = (0..20)
        .map(|_| std::os::unix::net::UnixStream::connect(&door).unwrap())
        .collect();
    // They are given up before this one is.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(say(dir, &id, &Asks::Status).unwrap(), ["data"]);
    drop(silent);
}

/// A directory with more names than one answer has is staged whole.
#[test]
fn a_directory_is_read_to_its_end() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    stages.told.names.store(2, Ordering::SeqCst);
    let stager = stages.stage(&["data"], None).unwrap();
    assert_eq!(stager.staged()[0].files.len(), 4);
}

/// The staged pool is asked for once, by who the mount was then.
#[test]
fn a_mount_that_was_refused_does_not_ask_again() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let mount = mount_with(&gateway, (dir, &id), None, None, Some(vec![1; 16]));
    *mount.told.whose.lock() = None;
    assert!(mount.ask_policy());
    assert_eq!(mount.kept(), Some(0));
    assert_eq!(say(dir, &id, &Asks::Status).unwrap(), ["data"]);
}

/// `I-CC12`: a wipe while the pool is on its way takes it, too.
#[test]
fn a_pool_that_comes_after_a_wipe_is_not_used() {
    let gateway = gateway();
    let stages = Stages::of(&gateway, allowed());
    let dir = stages.dir.path();
    let owner = Owner {
        tenant: TENANT.0,
        whose: [7; 16],
    };
    let from = Pool::make(dir, owner, PART).unwrap();
    let door = from.listen().unwrap();
    let as_it = (None, None, Some(vec![7; 16]));
    let mount = silent_by(&gateway, (dir, from.id()), as_it, allowed(), SPACE);
    std::thread::scope(|threads| {
        threads.spawn(|| {
            let (stream, _) = door.accept().unwrap();
            assert!(matches!(question(&stream), Ok(Asks::HandOver { .. })));
            mount.cache().wipe();
            mount.cache().resume();
            let says = Told2::HandedOver(from.hand_over().unwrap(), Vec::new());
            answer(&stream, &says, &[from.lock(), door.as_fd()]).unwrap();
        });
        mount.ask_policy();
    });
    assert_eq!(mount.kept(), None);
}

/// Who asks just when the pool leaves is not answered here, and asks again where it is then.
#[test]
fn a_question_that_comes_too_late_has_no_answer() {
    let gateway = gateway();
    dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let cache = stager.cache_of_it();
    let pool = cache.0.state.lock().pool.clone().unwrap();
    let door = {
        let _in = rt().enter();
        let dir = std::fs::File::open(stages.dir.path()).unwrap();
        tokio::net::UnixListener::bind(short(&dir).join("door")).unwrap()
    };
    let says = || {
        let (mut asks, hears) = std::os::unix::net::UnixStream::pair().unwrap();
        let question = postcard::to_allocvec(&Asks::Status).unwrap();
        let len = (question.len() as u64).to_be_bytes();
        std::io::Write::write_all(&mut asks, &[&len[..], &question].concat()).unwrap();
        cache.say(&hears, &pool, &door).map_err(|e| e.kind())
    };
    assert_eq!(says(), Ok(()));
    assert!(cache.give(&pool, *pool.owner(), SPACE.0, u64::MAX).is_ok());
    assert_eq!(says(), Err(std::io::ErrorKind::ConnectionReset));
}

/// What a mount had read before it became part of the dataset stays as the rest of it does.
#[test]
fn a_refresh_keeps_what_was_read_before() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let id = stager.id().unwrap();
    let dir = stages.dir.path();
    let data = writer.fs.lookup("data").unwrap().ino;
    writer.fs.create_in(data, "new", content(5, PART)).unwrap();
    writer.fs.create_in(ROOT, "more", content(6, PART)).unwrap();
    // The dataset, and one part besides.
    let most = Some(LARGE + 3 * PART + 2000);
    let mount = mount_with(&gateway, (dir, &id), None, most, None);
    assert_eq!(read(&mount, "data/new", PART), content(5, PART));
    assert_eq!(mount.fetched(), (1, PART));
    assert_eq!(say(dir, &id, &Asks::Refresh).unwrap(), ["data"]);
    assert_eq!(mount.fetched(), (0, 0), "it is there");
    for (name, seed) in [("other", 4), ("more", 6)] {
        assert_eq!(read(&mount, name, PART), content(seed, PART));
    }
    assert_eq!(mount.fetched(), (2, 2 * PART));
    assert_eq!(read(&mount, "data/new", PART), content(5, PART));
    assert_eq!(mount.fetched(), (0, 0), "it was evicted");
}

/// A refresh that fails waits for what it has on its way to the disk, and takes that away again.
#[test]
fn a_refresh_that_fails_leaves_nothing_behind() {
    let gateway = gateway();
    let writer = dataset(&gateway);
    let mut stages = Stages::of(&gateway, allowed());
    let stager = stages.stage(&["data"], None).unwrap();
    let (id, cache) = (stager.id().unwrap(), stager.cache_of_it());
    let dir = stages.dir.path();
    let data = writer.fs.lookup("data").unwrap().ino;
    writer.fs.create_in(data, "good", content(5, 400)).unwrap();
    writer.fs.create_in(data, "bad", content(6, 600)).unwrap();
    let was_told: Mutex<Option<Instant>> = Mutex::new(None);
    // The bad one is refused a while after the good one is on its way to the disk.
    let change: Change = Box::new(move |_, said, data| match data.len() {
        400 => drop(was_told.lock().get_or_insert_with(Instant::now)),
        600 if was_told
            .lock()
            .is_some_and(|at| at.elapsed().as_millis() > 100) =>
        {
            data.iter_mut().for_each(|byte| *byte ^= 1);
        }
        600 => said.may_keep = np::MayKeep::Unspecified.into(),
        _ => {}
    });
    *stages.told.change.lock() = Some(change);
    let pool = cache.0.state.lock().pool.clone().unwrap();
    let before = pool.bytes();
    std::thread::scope(|threads| {
        let refresh = pool.while_none_writes(|| {
            let refresh = threads.spawn(|| say(dir, &id, &Asks::Refresh));
            std::thread::sleep(Duration::from_millis(1500));
            assert!(!refresh.is_finished());
            refresh
        });
        assert!(refresh.join().unwrap().is_err());
    });
    assert_eq!(pool.bytes(), before);
}
