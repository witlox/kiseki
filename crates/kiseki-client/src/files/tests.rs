use std::sync::atomic::AtomicUsize;

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::ShardId;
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
use kiseki_proto::v1::native as np;

use super::*;
use crate::posix::{CallError, Embedded};

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const SPACE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const SOON: Duration = Duration::from_secs(20);

const MAKE: How = How {
    read: true,
    write: true,
    create: true,
    exclusive: false,
    truncate: false,
    append: false,
};
const READ: How = How {
    read: true,
    write: false,
    create: false,
    exclusive: false,
    truncate: false,
    append: false,
};

const APPEND: How = How {
    append: true,
    read: false,
    ..MAKE
};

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

/// What the server does next.
#[derive(Default)]
struct Does {
    refuses_writes: AtomicBool,
    /// It has done a write, and says that it failed.
    fails_after_a_write: AtomicBool,
    /// More than was asked for, or the same again.
    says_too_much: AtomicBool,
    /// Every verb is asked for too often.
    is_busy: AtomicBool,
    looks: AtomicUsize,
    key: Mutex<Option<TenantKeyState>>,
    writes: AtomicUsize,
    /// Its connection, if it has one. Each write goes over it, as one does over TLS.
    connection: Mutex<Option<std::net::TcpStream>>,
}

struct Server(Embedded, Arc<Does>);

#[async_trait::async_trait]
impl PosixServer for Server {
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
        let is_set = |what: &AtomicBool| what.load(Ordering::SeqCst);
        if is_set(&self.1.is_busy) {
            return Err(CallError::Refused(PosixErrno::TooMany));
        }
        if verb == "getattr" {
            self.1.looks.fetch_add(1, Ordering::SeqCst);
        }
        if verb == "write" {
            self.1.writes.fetch_add(1, Ordering::SeqCst);
            if let Some(connection) = &mut *self.1.connection.lock() {
                use std::io::Write as _;
                let parts = [std::io::IoSlice::new(&bulk), std::io::IoSlice::new(&meta)];
                if connection.write_vectored(&parts).is_err() {
                    return Err(CallError::Refused(PosixErrno::Io));
                }
            }
            if self.1.refuses_writes.load(Ordering::SeqCst) {
                return Err(CallError::Refused(PosixErrno::NoSpace));
            }
        }
        let (mut meta, mut bulk) = self.0.call(verb, meta, bulk).await?;
        if verb == "write" && is_set(&self.1.fails_after_a_write) {
            return Err(CallError::Refused(PosixErrno::Io));
        }
        if is_set(&self.1.says_too_much) {
            match verb {
                "read" | "read_version" => bulk.extend_from_slice(&[0x41; 64]),
                "read_dir" => {
                    let mut said: np::ReadDirResponse = postcard::from_bytes(&meta).unwrap();
                    said.entries.reverse();
                    said.more = true;
                    meta = postcard::to_allocvec(&said).unwrap();
                }
                "readlink" => {
                    let target = "a/".repeat(2049);
                    meta = postcard::to_allocvec(&np::ReadlinkResponse { target }).unwrap();
                }
                _ => {}
            }
        }
        Ok((meta, bulk))
    }

    async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
        match &*self.1.key.lock() {
            None => Ok(TenantKeyState::Healthy {
                age: Duration::ZERO,
            }),
            Some(TenantKeyState::Destroyed) => Ok(TenantKeyState::Destroyed),
            Some(_) => Err(GatewayError::ServiceUnavailable("cut off".into())),
        }
    }
}

/// Staging is allowed.
struct Rules;

#[async_trait::async_trait]
impl CacheRules for Rules {
    async fn policy(&self, _: OrgId) -> Result<InForce, CannotTell> {
        Ok(InForce {
            staging: true,
            modes: Modes {
                pinned: true,
                organic: true,
                bypass: true,
            },
            ..InForce::default()
        })
    }
    async fn may_keep(&self, _: OrgId, _: NamespaceId) -> Result<bool, CannotTell> {
        Ok(true)
    }
}

fn opened(
    gateway: &Arc<InMemoryGateway>,
    does: &Arc<Does>,
    cache: Option<CacheOptions>,
) -> Result<Arc<Files>, Failure> {
    let server = Embedded::new(Arc::new(Arc::clone(gateway)), TENANT);
    let server = server.with_cache_rules(Arc::new(Rules));
    let limits = CacheLimits {
        key_health_interval_ms: 50,
        max_disconnect_seconds: 1,
    };
    let server = Server(server, Arc::clone(does));
    Files::on(Runtime::new()?, server, TENANT, SPACE, cache, limits)
}

fn files() -> (Arc<Files>, Arc<Does>) {
    let does = Arc::new(Does::default());
    (opened(&gateway(), &does, None).unwrap(), does)
}

fn put(files: &Arc<Files>, path: &str, data: &[u8]) {
    let file = files.open_file(path, MAKE).unwrap();
    file.write(0, data).unwrap();
    file.close().unwrap();
}

fn read(file: &OpenFile, at: u64, size: usize) -> Result<Vec<u8>, Failure> {
    let mut all = vec![0; size];
    let had = file.read(at, size, |from, part| {
        all[from..from + part.len()].copy_from_slice(part);
    })?;
    all.truncate(had);
    Ok(all)
}

fn content(files: &Arc<Files>, path: &str) -> Result<Vec<u8>, i32> {
    let file = files.open_file(path, READ).map_err(|e| e.errno)?;
    read(&file, 0, 1 << 20).map_err(|e| e.errno)
}

fn until(mut done: impl FnMut() -> bool) {
    let began = std::time::Instant::now();
    while !done() {
        assert!(began.elapsed() < SOON);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_handle_reads_what_it_wrote_before_it_is_stored() {
    let gateway = gateway();
    let (one, does) = (opened(&gateway, &Arc::default(), None).unwrap(), files().1);
    let other = opened(&gateway, &does, None).unwrap();
    let file = one.open_file("f", MAKE).unwrap();
    file.write(0, b"0123").unwrap();
    file.write(6, b"far").unwrap();
    assert_eq!(read(&file, 0, 64).unwrap(), b"0123\0\0far");
    assert_eq!(read(&file, 9, 4).unwrap(), b"", "behind the end");
    assert_eq!(file.stat().unwrap().size, 9);
    assert_eq!(content(&other, "f").unwrap(), b"", "nobody said stored");
    file.fsync().unwrap();
    assert_eq!(content(&other, "f").unwrap(), b"0123\0\0far");
    file.set_size(2).unwrap();
    assert_eq!(content(&other, "f").unwrap(), b"01");
    file.close().unwrap();
    assert_eq!(read(&file, 0, 1).unwrap_err().errno, libc::EBADF);
}

/// Each flag does what open(2) says, and what makes no sense is an error.
#[test]
fn a_file_is_opened_as_it_was_asked_for() {
    let (files, _) = files();
    let open = |how| files.open_file("f", how);
    assert_eq!(open(READ).err().unwrap().errno, libc::ENOENT);
    put(&files, "f", b"old");
    let exclusive = How {
        exclusive: true,
        ..MAKE
    };
    assert_eq!(open(exclusive).err().unwrap().errno, libc::EEXIST);
    let end = open(APPEND).unwrap();
    end.write(0, b" and").unwrap();
    end.write(0, b" new").unwrap();
    assert_eq!(read(&end, 0, 1).unwrap_err().errno, libc::EBADF);
    end.close().unwrap();
    assert_eq!(content(&files, "f").unwrap(), b"old and new");
    let reader = open(READ).unwrap();
    assert_eq!(reader.write(0, b"x").unwrap_err().errno, libc::EBADF);
    let truncate = How {
        truncate: true,
        ..MAKE
    };
    open(truncate).unwrap().close().unwrap();
    assert_eq!(content(&files, "f").unwrap(), b"");
    for how in [
        How::default(),
        How {
            truncate: true,
            ..READ
        },
        How {
            create: true,
            ..READ
        },
    ] {
        assert_eq!(open(how).err().unwrap().errno, libc::EINVAL, "{how:?}");
    }
    files.mkdir("d").unwrap();
    let directory = files.open_file("d", READ).err().unwrap();
    assert_eq!(directory.errno, libc::EISDIR);
}

/// Who is not told of a write that was not stored believes that it was.
#[test]
fn a_write_that_is_not_stored_is_told() {
    let (files, does) = files();
    for by_close in [true, false] {
        let file = files.open_file("f", MAKE).unwrap();
        file.write(0, b"lost").unwrap();
        does.refuses_writes.store(true, Ordering::SeqCst);
        let told = if by_close { file.close() } else { file.fsync() };
        let why = told.unwrap_err();
        assert_eq!(why.errno, libc::ENOSPC);
        assert!(why.why.contains("in whole or in part"), "{why}");
        does.refuses_writes.store(false, Ordering::SeqCst);
        if !by_close {
            // It would leave a gap.
            assert_eq!(file.write(4, b"more").unwrap_err().errno, libc::EIO);
            assert_eq!(file.close().unwrap_err().errno, libc::EIO);
        }
        assert_eq!(content(&files, "f").unwrap(), b"");
    }
    does.refuses_writes.store(true, Ordering::SeqCst);
    let why = files.store("f", Some(0), b"lost").unwrap_err();
    assert_eq!(why.errno, libc::ENOSPC);
    does.refuses_writes.store(false, Ordering::SeqCst);
    files.store("f", Some(1), b"long").unwrap();
    assert_eq!(content(&files, "f").unwrap(), b"\0long");
    files.store("f", None, b"all").unwrap();
    assert_eq!(content(&files, "f").unwrap(), b"all");
}

/// Who believes that it is lost writes it again, and then a log has it twice.
#[test]
fn a_write_that_failed_may_be_stored() {
    let (files, does) = files();
    put(&files, "log", b"start\n");
    let file = files.open_file("log", APPEND).unwrap();
    file.write(0, b"line\n").unwrap();
    does.fails_after_a_write.store(true, Ordering::SeqCst);
    let why = file.close().unwrap_err();
    assert!(why.why.contains("may be stored"), "{why}");
    assert!(why.why.contains("look"), "{why}");
    does.fails_after_a_write.store(false, Ordering::SeqCst);
    assert_eq!(content(&files, "log").unwrap(), b"start\nline\n");
}

/// What was taken is not written again, so nothing may fail after that.
#[test]
fn an_append_says_where_it_ends_and_asks_once() {
    let (files, does) = files();
    put(&files, "log", b"start\n");
    let file = files.open_file("log", APPEND).unwrap();
    let before = does.looks.load(Ordering::SeqCst);
    for n in 1..=100 {
        assert_eq!(file.write(0, b"line\n").unwrap(), 6 + 5 * n);
        // Nobody answers, and nobody is needed.
        does.is_busy.store(true, Ordering::SeqCst);
    }
    assert_eq!(does.looks.load(Ordering::SeqCst), before + 1);
    does.is_busy.store(false, Ordering::SeqCst);
    file.close().unwrap();
    assert_eq!(files.stat("log").unwrap().size, 506);
}

/// A tenant that asks for more than it may has its writes wait for as long as that takes. Whoever
/// has enough of it loses nothing.
#[test]
fn what_waits_can_be_interrupted_and_stored_later() {
    let (files, does) = files();
    let file = files.open_file("f", MAKE).unwrap();
    file.write(0, b"here").unwrap();
    does.is_busy.store(true, Ordering::SeqCst);
    for _ in 0..2 {
        let (told, is_over) = crate::interrupt::unless(|| true, || file.fsync());
        assert_eq!((told.unwrap_err().errno, is_over), (libc::EINTR, true));
    }
    does.is_busy.store(false, Ordering::SeqCst);
    file.write(4, b" still").unwrap();
    file.fsync().unwrap();
    assert_eq!(content(&files, "f").unwrap(), b"here still");
    // A file that is closed has nobody who could store it later, and says so.
    file.write(0, b"gone").unwrap();
    does.is_busy.store(true, Ordering::SeqCst);
    let (told, _) = crate::interrupt::unless(|| true, || file.close());
    let why = told.unwrap_err();
    assert!(why.why.contains("or not at all"), "{why}");
}

/// The write that goes over the limit stores those before it, and may lose them.
#[test]
fn a_write_that_loses_earlier_ones_says_so() {
    let (files, does) = files();
    let file = files.open_file("f", MAKE).unwrap();
    file.write(0, &vec![1; 60 << 20]).unwrap();
    does.refuses_writes.store(true, Ordering::SeqCst);
    let why = file.write(60 << 20, &vec![1; 8 << 20]).unwrap_err();
    assert_eq!(why.errno, libc::ENOSPC);
    assert!(why.why.contains("not stored before"), "{why}");
}

/// A node is not trusted with the memory of a program.
#[test]
fn an_answer_that_is_longer_than_the_question_is_refused() {
    let gateway = gateway();
    let dir = tempfile::tempdir().unwrap();
    let cache = CacheOptions {
        dir: dir.path().to_owned(),
        mode: None,
        max_bytes: None,
        pool: None,
    };
    for cache in [None, Some(cache)] {
        let is_cached = cache.is_some();
        let does = Arc::new(Does::default());
        let files = opened(&gateway, &does, cache).unwrap();
        put(&files, "f", b"0123456789");
        if is_cached {
            until(|| {
                content(&files, "f").unwrap();
                files.counted().unwrap().bytes > 0
            });
            put(&files, "f", b"0123456789");
        }
        let file = files.open_file("f", READ).unwrap();
        does.says_too_much.store(true, Ordering::SeqCst);
        let mut most = 0;
        let had = file.read(0, 4, |at, part| most = most.max(at + part.len()));
        assert!(most <= 4, "{most} bytes were put where 4 have room");
        assert_eq!(had.unwrap_err().errno, libc::EIO);
        assert_eq!(files.fs().read(file.ino, 2, 4), Err(libc::EIO), "a mount");
        does.says_too_much.store(false, Ordering::SeqCst);
        assert_eq!(read(&file, 0, 4).unwrap(), b"0123");
    }
}

/// A listing that begins again would never end, and a target has a limit as on a mount.
#[test]
fn a_listing_that_goes_back_and_an_endless_target_are_refused() {
    let (files, does) = files();
    put(&files, "a", b"");
    put(&files, "b", b"");
    let fs = files.fs();
    let made = fs.symlink_in(1, "link", "a").unwrap();
    fs.forget(made.ino, 1);
    assert_eq!(files.list("/").unwrap().len(), 3);
    does.says_too_much.store(true, Ordering::SeqCst);
    assert_eq!(files.list("/").unwrap_err().errno, libc::EIO);
    assert_eq!(files.stat("link").unwrap_err().errno, libc::EIO);
}

static PIPES: AtomicUsize = AtomicUsize::new(0);

extern "C" fn heard(_: libc::c_int) {
    PIPES.fetch_add(1, Ordering::SeqCst);
}

/// A program in C that has done nothing about `SIGPIPE` is ended by it.
#[test]
#[allow(unsafe_code)]
fn a_connection_that_breaks_is_an_error_and_no_signal() {
    let handler: extern "C" fn(libc::c_int) = heard;
    // SAFETY: the handler does nothing but count, which a handler may.
    unsafe { libc::signal(libc::SIGPIPE, handler as libc::sighandler_t) };
    let (files, does) = files();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let connection = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    drop(listener.accept().unwrap());
    *does.connection.lock() = Some(connection);
    // The first one is on its way before the other side says that it is gone.
    until(|| files.store("f", Some(0), b"lost").is_err());
    let file = files.open_file("f", MAKE).unwrap();
    file.write(0, b"lost").unwrap();
    assert_eq!(file.fsync().unwrap_err().errno, libc::EIO);
    drop(file);
    assert_eq!(PIPES.load(Ordering::SeqCst), 0);
}

/// A large file is not held in memory until it is closed.
#[test]
fn a_large_write_is_stored_on_the_way() {
    let (files, does) = files();
    let file = files.open_file("f", MAKE).unwrap();
    let part = vec![7_u8; 24 << 20];
    for n in 0..3 {
        assert_eq!(does.writes.load(Ordering::SeqCst), 0, "{n}");
        file.write(n * part.len() as u64, &part).unwrap();
    }
    assert!(does.writes.load(Ordering::SeqCst) >= 9);
    assert_eq!(read(&file, (72 << 20) - 2, 9).unwrap(), [7, 7]);
}

#[test]
fn a_path_leads_where_it_leads_on_a_mount() {
    let (files, _) = files();
    files.mkdir("/a").unwrap();
    files.mkdir("a/b/").unwrap();
    put(&files, "a/b/f", b"in b");
    put(&files, "top", b"at the top");
    let fs = files.fs();
    let link = |dir: &str, name: &str, target: &str| {
        let dir = walk(fs, dir, Last::Follow).unwrap();
        let ino = dir.there().unwrap().ino;
        let made = fs.symlink_in(ino, name, target).unwrap();
        fs.forget(made.ino, 1);
    };
    link("a", "up", "../top");
    link("a", "down", "b/");
    link("a", "out", "../../top");
    link("a", "host", "/etc/passwd");
    link("a", "round", "round");
    link("a", "new", "b/made");
    for (path, leads) in [
        ("//a/./b//f", Ok(&b"in b"[..])),
        ("a/b/../b/f", Ok(b"in b")),
        ("a/up", Ok(b"at the top")),
        ("a/down/f", Ok(b"in b")),
        ("a/down/../up", Ok(b"at the top")),
        ("a/out", Err(libc::EXDEV)),
        ("../top", Err(libc::EXDEV)),
        ("a/host", Err(libc::EXDEV)),
        ("a/round", Err(libc::ELOOP)),
        ("a/b/f/x", Err(libc::ENOTDIR)),
        ("a/b/f/", Err(libc::ENOTDIR)),
        ("a/c/f", Err(libc::ENOENT)),
        ("", Err(libc::ENOENT)),
    ] {
        assert_eq!(
            content(&files, path).as_deref(),
            leads.as_ref().copied(),
            "{path}"
        );
    }
    put(&files, "a/new", b"through a link");
    assert_eq!(content(&files, "a/b/made").unwrap(), b"through a link");
    for root in ["/", ".", "a/.."] {
        assert_eq!(files.stat(root).unwrap().kind, FileKind::Directory);
        assert_eq!(files.unlink(root).unwrap_err().errno, libc::EBUSY);
    }
    let names = |path: &str| -> Vec<_> {
        let all = files.list(path).unwrap();
        all.iter().map(|e| (e.name.clone(), e.kind)).collect()
    };
    assert_eq!(
        names("/"),
        [
            ("a".to_owned(), FileKind::Directory),
            ("top".to_owned(), FileKind::Regular)
        ]
    );
    assert_eq!(files.list("top").unwrap_err().errno, libc::ENOTDIR);
    // Of a link the name goes, and not what it leads to.
    files.rename("a/up", "a/b/up").unwrap();
    files.unlink("a/down").unwrap();
    assert_eq!(content(&files, "top").unwrap(), b"at the top");
    assert_eq!(files.rename("a/up", "x").unwrap_err().errno, libc::ENOENT);
    assert_eq!(files.rmdir("a").unwrap_err().errno, libc::ENOTEMPTY);
    assert_eq!(files.unlink("top/").unwrap_err().errno, libc::EISDIR);
    assert_eq!(
        fs.known(),
        1,
        "it has the bucket itself in mind, and no more"
    );
}

#[test]
fn threads_share_a_bucket_and_a_file() {
    let (files, _) = files();
    let one = files.open_file("one", MAKE).unwrap();
    std::thread::scope(|threads| {
        for n in 0..8_u8 {
            let (files, one) = (&files, &one);
            threads.spawn(move || {
                let own = format!("own-{n}");
                for _ in 0..10 {
                    put(files, &own, &[n; 300]);
                    assert_eq!(content(files, &own).unwrap(), [n; 300]);
                    one.write(u64::from(n) * 100, &[n; 100]).unwrap();
                    one.fsync().unwrap();
                }
            });
        }
    });
    let all = content(&files, "one").unwrap();
    assert!((0..800).all(|at| usize::from(all[at]) == at / 100));
    let busy = files.close().unwrap_err();
    assert_eq!(busy.errno, libc::EBUSY, "{busy}");
    one.close().unwrap();
    files.close().unwrap();
    assert_eq!(files.stat("one").unwrap_err().errno, libc::EBADF);
}

/// `I-CC12`, `I-CC6`: what is here of the tenant goes with its key, and who wrote is told.
#[test]
fn a_destroyed_key_takes_the_content_with_it() {
    for is_final in [true, false] {
        let gateway = gateway();
        let does = Arc::new(Does::default());
        let files = opened(&gateway, &does, None).unwrap();
        put(&files, "f", b"words");
        let file = files.open_file("f", MAKE).unwrap();
        file.write(0, b"unsent").unwrap();
        *does.key.lock() = Some(if is_final {
            TenantKeyState::Destroyed
        } else {
            TenantKeyState::Healthy {
                age: Duration::ZERO,
            }
        });
        until(|| read(&file, 0, 9).is_err());
        let why = files.stat("f").unwrap_err();
        assert_eq!(why.errno, libc::EIO);
        assert_eq!(why.why.contains("was destroyed, and with it"), is_final);
        // As a mount that comes up without the key.
        let late = opened(&gateway, &does, None).err().unwrap();
        assert_eq!(late.errno, libc::EIO, "{late}");
        *does.key.lock() = None;
        if is_final {
            std::thread::sleep(Duration::from_millis(300));
            assert!(read(&file, 0, 9).is_err(), "it came back");
        } else {
            until(|| read(&file, 0, 9).is_ok());
            assert_eq!(read(&file, 0, 9).unwrap(), b"words");
        }
        let lost = file.close().unwrap_err();
        // Of a destroyed key it is known what is left: nothing.
        assert_eq!(
            lost.why.contains("in whole or in part"),
            !is_final,
            "{lost}"
        );
    }
}

/// A fork has none of the threads, and would wait for them for ever.
#[test]
fn a_fork_is_told_to_open_its_own() {
    let (mut files, _) = files();
    Arc::get_mut(&mut files).unwrap().process += 1;
    for told in [
        files.stat("/").map(drop),
        files.stage("/", None),
        files.release("/"),
        files.close(),
        files.counted().map(drop),
    ] {
        let why = told.unwrap_err();
        assert!(why.why.contains("open it again"), "{why}");
    }
    // Dropped, it waits for nobody.
    drop(files);
}

/// A dataset is fetched once, and read from the disk.
#[test]
fn what_was_staged_is_read_from_the_disk_until_it_is_released() {
    let gateway = gateway();
    let dir = tempfile::tempdir().unwrap();
    let cache = |mode| CacheOptions {
        dir: dir.path().to_owned(),
        mode: Some(mode),
        max_bytes: None,
        pool: None,
    };
    let does = Arc::new(Does::default());
    let pinned = crate::client_cache_kernel::CACHE_MODE_PINNED;
    let files = opened(&gateway, &does, Some(cache(pinned))).unwrap();
    files.mkdir("set").unwrap();
    for n in 0..3_u8 {
        put(&files, &format!("set/{n}"), &[n; 5000]);
    }
    let slow = files.stage("set", Some(Duration::ZERO)).unwrap_err();
    assert_eq!(slow.errno, libc::ETIMEDOUT, "{slow}");
    assert_eq!(files.stage("none", None).unwrap_err().errno, libc::ENOENT);
    does.is_busy.store(true, Ordering::SeqCst);
    let (told, _) = crate::interrupt::unless(|| true, || files.stage("set", None));
    assert_eq!(told.unwrap_err().errno, libc::EINTR);
    does.is_busy.store(false, Ordering::SeqCst);
    // It waits until the other one has ended.
    files.stage("set", Some(SOON)).unwrap();
    let before = files.counted().unwrap();
    assert!(before.bytes >= 15_000, "{before:?}");
    for n in 0..3_u8 {
        assert_eq!(content(&files, &format!("set/{n}")).unwrap(), [n; 5000]);
    }
    let now = files.counted().unwrap();
    assert_eq!(now.from_disk, before.from_disk + 3, "{now:?}");
    assert_eq!(now.from_server, before.from_server, "{now:?}");
    files.release("set").unwrap();
    assert_eq!(files.counted().unwrap().bytes, 0);
    assert_eq!(files.release("set").unwrap_err().errno, libc::ENOENT);
    drop(files);
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 0, "the files of the cache stay");

    let (plain, _) = self::files();
    let why = plain.stage("set", None).unwrap_err();
    assert!(why.why.contains("cache directory"), "{why}");
}
