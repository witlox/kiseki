#![cfg(target_os = "linux")]
#![allow(unsafe_code)] // mmap(2), to look at a cached page
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! I-CC12, I-CC6: a mounted file's content leaves the client when the
//! tenant's key is destroyed, or has not been confirmed for too long. On a
//! real mount: the content sits in the kernel's page cache, where a read
//! never reaches the daemon.
//!
//! Skipped, with a message, where the machine cannot mount FUSE.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_client::fuse_daemon::mount_with;
use kiseki_client::fuse_fs::KisekiFuse;
use kiseki_client::key_watch::CacheLimits;
use kiseki_client::posix::{CallError, Embedded, PosixServer};
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::TenantKeyState;
use kiseki_proto::native_contract::posix_errno::PosixErrno;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(0xcc12));
const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(0xcc13));
const SECRET: &[u8] = b"the tenant's own words";

const HEALTHY: u8 = 0;
const DESTROYED: u8 = 1;
const NO_ANSWER: u8 = 2;

/// A closed mount can wait 10 s for the answer to one question before it asks
/// again.
const REOPENS: Duration = Duration::from_secs(15);

/// A server whose word about the key, and whose readiness to answer
/// reads, the test controls. It keeps serving reads after a "destroyed":
/// what the client still shows is then the client's own doing.
struct Server {
    inner: Embedded,
    key: AtomicU8,
    hang: AtomicBool,
    reads: AtomicU64,
    hang_writes: AtomicBool,
    fail_writes: AtomicBool,
    writes: AtomicU64,
    syncs: AtomicU64,
}

/// What a mount has of it.
struct Connection(Arc<Server>);

#[async_trait::async_trait]
impl PosixServer for Connection {
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
        let server = &self.0;
        let hang = match verb {
            "read" => {
                server.reads.fetch_add(1, Ordering::SeqCst);
                &server.hang
            }
            "write" => {
                server.writes.fetch_add(1, Ordering::SeqCst);
                &server.hang_writes
            }
            "fsync" => {
                server.syncs.fetch_add(1, Ordering::SeqCst);
                &server.hang_writes
            }
            _ => return server.inner.call(verb, meta, bulk).await,
        };
        while hang.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if verb == "write" && server.fail_writes.load(Ordering::SeqCst) {
            return Err(CallError::Refused(PosixErrno::Io));
        }
        server.inner.call(verb, meta, bulk).await
    }

    async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
        match self.0.key.load(Ordering::SeqCst) {
            HEALTHY => Ok(TenantKeyState::Healthy {
                age: Duration::ZERO,
            }),
            DESTROYED => Ok(TenantKeyState::Destroyed),
            _ => std::future::pending().await,
        }
    }
}

struct Mounted {
    dir: tempfile::TempDir,
    gateway: Arc<Server>,
    connection: Arc<std::fs::File>,
    alone: Option<std::sync::MutexGuard<'static, ()>>,
    /// Hears when the mount has ended.
    ended: std::sync::mpsc::Receiver<()>,
}

/// End every request to the mount with an error. The daemon lives in this
/// process, so a request still open at the end would keep it from exiting.
/// The file is opened while the mount is there: its number can be another
/// test's mount later, but the open file is this one's for good.
fn abort(mut connection: &std::fs::File) {
    let _ = connection.write_all(b"1");
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // A read that hangs for good would keep this process from exiting.
        self.gateway.hang_writes.store(false, Ordering::SeqCst);
        self.gateway.hang.store(false, Ordering::SeqCst);
        let _ = std::process::Command::new("fusermount3")
            .args(["-uz", self.dir.path().to_str().unwrap()])
            .output();
        abort(&self.connection);
    }
}

impl Mounted {
    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A file whose content the kernel holds: it answers without the daemon.
    fn cached_file(&self, name: &str) -> std::fs::File {
        std::fs::write(self.file(name), SECRET).unwrap();
        let mut f = std::fs::File::open(self.file(name)).unwrap();
        let mut got = Vec::new();
        f.read_to_end(&mut got).unwrap();
        assert_eq!(got, SECRET);
        let before = self.gateway.reads.load(Ordering::SeqCst);
        assert_eq!(content(&f).unwrap(), SECRET);
        assert_eq!(
            self.gateway.reads.load(Ordering::SeqCst),
            before,
            "the kernel did not cache the file, so this test shows nothing"
        );
        f
    }
}

fn content(f: &std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0; SECRET.len()];
    let n = f.read_at(&mut buf, 0)?;
    buf.truncate(n);
    Ok(buf)
}

/// Whether the kernel has the page of `map`, so that it would show it without
/// asking anybody. Touching the page would ask for it when it is gone, with
/// this process's memory map locked, and the mount is in this process: its
/// libfuse may need that lock to start the thread that would answer.
fn mapped(map: &Map) -> bool {
    let mut there = 0u8;
    // SAFETY: `map` is one page or less, so `there` has room for the answer.
    let rc = unsafe { libc::mincore(map.0, SECRET.len(), &raw mut there) };
    assert_eq!(rc, 0);
    there & 1 == 1
}

struct Map(*mut libc::c_void);

impl Map {
    fn of(f: &std::fs::File) -> Self {
        // SAFETY: a fresh read-only mapping of an open file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                SECRET.len(),
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        Self(p)
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        // SAFETY: mapped in `of` with this length.
        unsafe { libc::munmap(self.0, SECRET.len()) };
    }
}

/// `f`'s content gets refused within `limit`. A read that hangs is not a
/// refusal; it is left to its thread.
fn refused_within(limit: Duration, f: &std::fs::File) -> bool {
    let f = f.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while content(&f).is_ok() {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = tx.send(());
    });
    rx.recv_timeout(limit).is_ok()
}

/// Poll until `done`; the time it took, or `None` after `limit`.
fn wait(limit: Duration, mut done: impl FnMut() -> bool) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if done() {
            return Some(start.elapsed());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

/// Mount with a question every 100 ms and a disconnect limit of 1 s.
fn mounted() -> Option<Mounted> {
    mounted_with(HEALTHY)
}

fn mounted_with(key: u8) -> Option<Mounted> {
    // One mount at a time in this process. libfuse hands its mount helper a
    // socket through an environment variable, and the helper, a fork, holds
    // a copy of every open file for a moment: closing that copy would store
    // another test's unsent write.
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let alone = ALONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let compositions = CompositionStore::new();
    compositions.add_namespace(Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let ops = InMemoryGateway::new(
        compositions,
        kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
        kiseki_crypto::keys::SystemMasterKey::new([0x37; 32], KeyEpoch(1)),
    );
    let gateway = Arc::new(Server {
        inner: Embedded::new(Arc::new(ops), TENANT),
        key: AtomicU8::new(key),
        hang: AtomicBool::new(false),
        reads: AtomicU64::new(0),
        hang_writes: AtomicBool::new(false),
        fail_writes: AtomicBool::new(false),
        writes: AtomicU64::new(0),
        syncs: AtomicU64::new(0),
    });
    mount_of(&gateway, Some(alone))
}

/// A mount of `gateway`'s namespace. The caller has the lock on mounts.
fn mount_of(
    gateway: &Arc<Server>,
    alone: Option<std::sync::MutexGuard<'static, ()>>,
) -> Option<Mounted> {
    let gateway = Arc::clone(gateway);
    let dir = tempfile::tempdir().unwrap();
    let (failed_tx, failed) = std::sync::mpsc::channel();
    let (gw, at) = (Arc::clone(&gateway), dir.path().to_path_buf());
    let (ended_tx, ended) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let limits = CacheLimits {
            key_health_interval_ms: 100,
            max_disconnect_seconds: 1,
        };
        let fs = KisekiFuse::connected(Connection(gw), TENANT, NS);
        if let Err(e) = mount_with(fs, &at, true, limits) {
            let _ = failed_tx.send(e);
        }
        let _ = ended_tx.send(());
    });
    let dev = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    let outside = dev(dir.path().parent().unwrap());
    let up = wait(Duration::from_secs(10), || dev(dir.path()) != outside);
    if let Ok(e) = failed.try_recv() {
        assert!(
            std::env::var_os("KISEKI_REQUIRE_FUSE").is_none(),
            "cannot mount FUSE here, and KISEKI_REQUIRE_FUSE is set: {e}"
        );
        eprintln!("cannot mount FUSE here, skipped: {e}");
        return None;
    }
    assert!(up.is_some(), "no mount within 10s");
    // The number the kernel lists the mount's connection under is the minor
    // of its device.
    let connection = libc::minor(dev(dir.path()).unwrap());
    let connection = format!("/sys/fs/fuse/connections/{connection}/abort");
    let connection = std::fs::OpenOptions::new().write(true).open(connection);
    let connection = Arc::new(connection.unwrap());
    let here = Arc::downgrade(&connection);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(45));
        if let Some(connection) = here.upgrade() {
            eprintln!("45 s: a request hangs, the mount is aborted");
            abort(&connection);
        }
    });
    Some(Mounted {
        dir,
        gateway,
        connection,
        alone,
        ended,
    })
}

#[test]
fn a_destroyed_key_takes_the_cached_content_with_it() {
    let Some(m) = mounted() else { return };
    let f = m.cached_file("a");
    let map = Map::of(&f);
    assert!(mapped(&map));
    m.gateway.key.store(DESTROYED, Ordering::SeqCst);
    // A mapped page answers without the kernel asking the mount anything.
    assert!(
        wait(Duration::from_secs(5), || !mapped(&map)).is_some(),
        "the page is still mapped 5 s after the key was destroyed"
    );
    let took = wait(Duration::from_secs(5), || content(&f).is_err());
    assert!(
        took.is_some(),
        "the content is still readable 5 s after the key was destroyed"
    );
    assert!(std::fs::read(m.file("a")).is_err());
    // Final, whatever is said later.
    m.gateway.key.store(HEALTHY, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(500));
    assert!(content(&f).is_err(), "the content came back");
    assert!(std::fs::write(m.file("b"), SECRET).is_err());
}

#[test]
fn a_client_that_is_cut_off_drops_its_content_until_the_key_is_confirmed() {
    let Some(m) = mounted() else { return };
    let f = m.cached_file("a");
    let cut = Instant::now();
    m.gateway.key.store(NO_ANSWER, Ordering::SeqCst);
    while cut.elapsed() < Duration::from_millis(500) {
        assert_eq!(content(&f).unwrap(), SECRET, "dropped too soon (I-CC6)");
    }
    assert!(
        wait(Duration::from_secs(5), || content(&f).is_err()).is_some(),
        "the content outlived the disconnect limit"
    );
    m.gateway.key.store(HEALTHY, Ordering::SeqCst);
    assert!(
        wait(REOPENS, || content(&f).is_ok_and(|c| c == SECRET)).is_some(),
        "the file did not come back with the key"
    );
}

/// The network that hides the shred also leaves reads hanging. They hold
/// the mount's lock and the kernel's pages; the wipe does not wait for them.
#[test]
fn a_hanging_read_does_not_hold_up_the_wipe() {
    let Some(m) = mounted() else { return };
    let f = m.cached_file("a");
    std::fs::write(m.file("b"), SECRET).unwrap();
    m.gateway.hang.store(true, Ordering::SeqCst);
    let b = m.file("b");
    let before = m.gateway.reads.load(Ordering::SeqCst);
    let reader = std::thread::spawn(move || std::fs::read(b));
    assert!(wait(Duration::from_secs(5), || {
        m.gateway.reads.load(Ordering::SeqCst) > before
    })
    .is_some());
    m.gateway.key.store(NO_ANSWER, Ordering::SeqCst);
    let refused = refused_within(Duration::from_secs(5), &f);
    // Before a failure closes `f`: the close would wait for the hanging read.
    m.gateway.hang.store(false, Ordering::SeqCst);
    assert!(refused, "a hanging read held up the wipe");
    assert!(reader.join().unwrap().is_err());
}

/// Unsent writes are plaintext too. Dropping them is a loss, and is said.
#[test]
fn a_dropped_write_is_reported() {
    let Some(m) = mounted() else { return };
    // Watched through another file: closing any handle of `a` would store
    // the write.
    let other = m.cached_file("b");
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    f.write_all(SECRET).unwrap();
    m.gateway.key.store(NO_ANSWER, Ordering::SeqCst);
    assert!(wait(Duration::from_secs(5), || content(&other).is_err()).is_some());
    m.gateway.key.store(HEALTHY, Ordering::SeqCst);
    assert!(wait(REOPENS, || content(&other).is_ok()).is_some());
    // Another program opens and closes the file; the writer still hears.
    assert_eq!(std::fs::read(m.file("a")).unwrap(), b"");
    assert!(f.write_all(b"more").is_err(), "a write after a gap");
    assert!(f.sync_all().is_err(), "a lost write was reported as stored");
    // A new handle goes on from what is stored.
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    f.write_all(b"again").unwrap();
    f.sync_all().unwrap();
    assert_eq!(std::fs::read(m.file("a")).unwrap(), b"again");
}

/// The write is on its way when the client is cut off. Whether it arrived is
/// not known, so every handle that was open hears of it, not only the one
/// whose `fsync` failed.
#[test]
fn a_write_cut_off_on_its_way_is_reported_to_every_handle() {
    let Some(m) = mounted() else { return };
    let other = m.cached_file("b");
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    let second = std::fs::File::open(m.file("a")).unwrap();
    f.write_all(SECRET).unwrap();
    m.gateway.hang_writes.store(true, Ordering::SeqCst);
    let before = m.gateway.writes.load(Ordering::SeqCst);
    let syncing = std::thread::spawn(move || f.sync_all());
    let sent = wait(Duration::from_secs(5), || {
        m.gateway.writes.load(Ordering::SeqCst) > before
    });
    m.gateway.key.store(NO_ANSWER, Ordering::SeqCst);
    let refused = refused_within(Duration::from_secs(5), &other);
    m.gateway.hang_writes.store(false, Ordering::SeqCst);
    assert!(sent.is_some() && refused);
    assert!(syncing.join().unwrap().is_err());
    m.gateway.key.store(HEALTHY, Ordering::SeqCst);
    assert!(wait(REOPENS, || content(&other).is_ok()).is_some());
    assert!(
        second.sync_all().is_err(),
        "the second handle heard nothing"
    );
    assert_eq!(std::fs::metadata(m.file("a")).unwrap().len(), 0);
}

/// The same when the gateway refuses the write: the content is gone, so no
/// open handle may take it for stored, nor go on after the gap.
#[test]
fn a_refused_write_is_reported_to_every_handle() {
    let Some(m) = mounted() else { return };
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    let second = std::fs::File::open(m.file("a")).unwrap();
    f.write_all(SECRET).unwrap();
    m.gateway.fail_writes.store(true, Ordering::SeqCst);
    assert!(f.sync_all().is_err());
    m.gateway.fail_writes.store(false, Ordering::SeqCst);
    assert!(
        second.sync_all().is_err(),
        "the second handle heard nothing"
    );
    assert!(f.write_all(b"more").is_err(), "a write after a gap");
    assert_eq!(std::fs::metadata(m.file("a")).unwrap().len(), 0);
    std::fs::write(m.file("a"), SECRET).unwrap();
    assert_eq!(std::fs::read(m.file("a")).unwrap(), SECRET);
}

/// The bytes that were lost are in the kernel's pages still, and the file is
/// of the version that they were read from.
#[test]
fn a_lost_write_does_not_stay_in_the_kernels_pages() {
    let Some(m) = mounted() else { return };
    let path = m.file("a");
    std::fs::write(&path, b"old words").unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"old words");
    m.gateway.fail_writes.store(true, Ordering::SeqCst);
    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.write_all_at(b"NEW", 0).unwrap();
    assert!(f.sync_all().is_err());
    drop(f);
    m.gateway.fail_writes.store(false, Ordering::SeqCst);
    assert_eq!(std::fs::read(&path).unwrap(), b"old words");
}

/// `echo x >> log` twice at once: the second one opens the file while the
/// first one's bytes are on their way.
#[test]
fn an_append_during_a_flush_does_not_overwrite_it() {
    let Some(m) = mounted() else { return };
    let path = m.file("log");
    drop(std::fs::File::create(&path).unwrap());
    let append = |what: &'static [u8]| {
        let path = path.clone();
        std::thread::spawn(move || {
            let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
            f.write_all(what).unwrap();
            f.sync_all().unwrap();
        })
    };
    let before = m.gateway.writes.load(Ordering::SeqCst);
    m.gateway.hang_writes.store(true, Ordering::SeqCst);
    let first = append(b"AAAA");
    let sent = wait(Duration::from_secs(5), || {
        m.gateway.writes.load(Ordering::SeqCst) > before
    });
    let second = append(b"BBBB");
    std::thread::sleep(Duration::from_millis(300));
    m.gateway.hang_writes.store(false, Ordering::SeqCst);
    assert!(sent.is_some());
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"AAAABBBB");
}

/// A log that a program keeps open to append to, while another machine
/// appends, too.
#[test]
fn an_open_log_goes_on_behind_what_others_appended() {
    let Some(a) = mounted() else { return };
    let b = mount_of(&a.gateway, None).unwrap();
    let open = |m: &Mounted| {
        let mut how = std::fs::OpenOptions::new();
        how.append(true).create(true).open(m.file("log")).unwrap()
    };
    let (mut one, mut other) = (open(&a), open(&b));
    let mut expected = Vec::new();
    for round in 0..5 {
        for (f, who) in [(&mut one, "a"), (&mut other, "b")] {
            let line = format!("{who}{round} {}\n", "x".repeat(1500));
            f.write_all(line.as_bytes()).unwrap();
            f.sync_all().unwrap();
            expected.extend_from_slice(line.as_bytes());
        }
        for m in [&a, &b] {
            assert!(std::fs::read(m.file("log")).unwrap() == expected, "{round}");
        }
    }
}

/// The kernel may split such an append, and send the parts in any order.
#[test]
fn an_append_past_the_kernels_pages_is_refused() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let Some(m) = mounted() else { return };
    let mut how = std::fs::OpenOptions::new();
    how.append(true).create(true);
    drop(how.open(m.file("log")).unwrap());
    how.custom_flags(libc::O_DIRECT);
    for name in ["log", "new"] {
        let e = how.open(m.file(name)).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EINVAL));
    }
    assert!(std::fs::metadata(m.file("new")).is_err());
}

/// I-CC12: the kernel remembers that nothing has a name. The mount can only
/// tell it to drop one that it knows, so a name that is no text is an error
/// instead.
#[test]
fn a_name_in_another_encoding_is_not_remembered() {
    use std::os::unix::ffi::OsStrExt as _;
    let Some(m) = mounted() else { return };
    let name = std::ffi::OsStr::from_bytes(b"M\xfcller");
    let path = m.dir.path().join(name);
    for _ in 0..2 {
        let e = std::fs::metadata(&path).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EILSEQ));
    }
    assert!(std::fs::File::create(&path).is_err());
}

/// The tenant may have been shredded before the mount, while the gateway,
/// cut off from the keyserver, still holds its keys.
#[test]
fn nothing_is_served_before_the_key_is_confirmed() {
    let Some(m) = mounted_with(NO_ANSWER) else {
        return;
    };
    assert!(std::fs::write(m.file("a"), SECRET).is_err());
    m.gateway.key.store(HEALTHY, Ordering::SeqCst);
    assert!(wait(REOPENS, || std::fs::write(m.file("a"), SECRET).is_ok()).is_some());
    m.cached_file("b");
}

// What programs do to files every day, on the same mount.

/// `echo new > f`: the kernel says only that the file is opened to be
/// emptied, and leaves the emptying to the daemon.
#[test]
fn a_file_opened_to_be_emptied_keeps_nothing() {
    let Some(m) = mounted() else { return };
    let f = m.file("a");
    std::fs::write(&f, b"a long old content").unwrap();
    std::fs::write(&f, b"new").unwrap();
    assert_eq!(std::fs::read(&f).unwrap(), b"new");
    drop(std::fs::File::create(&f).unwrap());
    assert_eq!(std::fs::metadata(&f).unwrap().len(), 0);
    assert_eq!(std::fs::read(&f).unwrap(), b"");
}

/// A rename into another directory does not replace this one's file of that
/// name, and what the mount does not know to do is refused.
#[test]
fn a_rename_leaves_other_files_alone() {
    let Some(m) = mounted() else { return };
    let (a, b, dir) = (m.file("a"), m.file("b"), m.file("dir"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    std::fs::create_dir(&dir).unwrap();
    std::fs::rename(&a, dir.join("b")).unwrap();
    assert_eq!(std::fs::read(&b).unwrap(), b"b");
    assert_eq!(std::fs::read(dir.join("b")).unwrap(), b"a");
    std::fs::rename(dir.join("b"), &a).unwrap();
    let (from, to) = (path_of(&a), path_of(&b));
    for flag in [libc::RENAME_NOREPLACE, libc::RENAME_EXCHANGE] {
        // SAFETY: both paths are NUL-terminated and outlive the call.
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                flag,
            )
        };
        assert_eq!(rc, -1, "flag {flag}");
    }
    assert_eq!(std::fs::read(&a).unwrap(), b"a");
    assert_eq!(std::fs::read(&b).unwrap(), b"b");
    std::fs::rename(&a, &b).unwrap();
    assert_eq!(std::fs::read(&b).unwrap(), b"a");
    assert!(!a.exists());
}

fn path_of(path: &Path) -> std::ffi::CString {
    std::ffi::CString::new(path.to_str().unwrap()).unwrap()
}

/// The name that the kernel shows for an open file or directory. It ends in
/// " (deleted)" when the kernel has dropped the name.
fn kernel_name(f: &std::fs::File) -> String {
    let link = format!("/proc/self/fd/{}", f.as_raw_fd());
    let path = std::fs::read_link(link).unwrap();
    path.into_os_string().into_string().unwrap()
}

/// I-CC12: the names go as well, from the kernel too, whether the key is
/// destroyed or only not confirmed; and they come back with the key.
#[test]
fn a_wipe_takes_the_names_with_it() {
    for (state, comes_back) in [(DESTROYED, false), (NO_ANSWER, true)] {
        let Some(m) = mounted() else { return };
        std::fs::create_dir(m.file("patient-x")).unwrap();
        std::fs::write(m.file("patient-x/scan"), SECRET).unwrap();
        let dir = std::fs::File::open(m.file("patient-x")).unwrap();
        let file = std::fs::File::open(m.file("patient-x/scan")).unwrap();
        for f in [&dir, &file] {
            assert!(!kernel_name(f).ends_with(" (deleted)"));
        }
        m.gateway.key.store(state, Ordering::SeqCst);
        let dropped = || {
            let names = [&dir, &file].map(kernel_name);
            names.iter().all(|n| n.ends_with(" (deleted)"))
        };
        assert!(
            wait(Duration::from_secs(5), dropped).is_some(),
            "the kernel keeps the names"
        );
        assert!(std::fs::metadata(m.file("patient-x")).is_err());
        let listed = std::fs::read_dir(m.file(""));
        assert!(!listed.is_ok_and(|mut names| names.any(|n| n.is_ok())));
        if comes_back {
            m.gateway.key.store(HEALTHY, Ordering::SeqCst);
            let back = || std::fs::read(m.file("patient-x/scan")).is_ok_and(|c| c == SECRET);
            assert!(wait(REOPENS, back).is_some(), "the names do not come back");
        }
    }
}

// Two mounts of one namespace, as on two machines.

fn names_in(dir: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
    let mut names: Vec<_> = names.collect();
    names.sort();
    names
}

/// I-V3, ADR-013: what one mount has stored, the other one has when it opens
/// it; also where its kernel has the old content, size or name.
#[test]
fn a_mount_sees_what_another_one_stored() {
    let Some(a) = mounted() else { return };
    let Some(b) = mount_of(&a.gateway, None) else {
        return;
    };
    std::fs::create_dir(a.file("dir")).unwrap();
    std::fs::write(a.file("dir/f"), b"first").unwrap();
    assert_eq!(std::fs::read(b.file("dir/f")).unwrap(), b"first");
    // Of the same length, so only the open can tell.
    std::fs::write(a.file("dir/f"), b"other").unwrap();
    assert_eq!(std::fs::read(b.file("dir/f")).unwrap(), b"other");
    std::fs::write(a.file("dir/f"), b"a longer one").unwrap();
    assert_eq!(std::fs::metadata(b.file("dir/f")).unwrap().len(), 12);
    assert_eq!(std::fs::read(b.file("dir/f")).unwrap(), b"a longer one");

    std::fs::rename(b.file("dir/f"), b.file("g")).unwrap();
    assert!(!a.file("dir/f").exists());
    assert_eq!(std::fs::read(a.file("g")).unwrap(), b"a longer one");
    assert_eq!(names_in(&a.file("")), ["dir", "g"]);
    std::fs::remove_file(a.file("g")).unwrap();
    std::fs::remove_dir(a.file("dir")).unwrap();
    assert_eq!(names_in(&b.file("")), Vec::<String>::new());
    let one = |m: &Mounted| {
        std::fs::write(m.file("n"), b"").unwrap();
        std::fs::metadata(m.file("n")).unwrap().ino()
    };
    assert_eq!(one(&a), one(&b), "a file has one number everywhere");
}

/// Both mounts write into one file: each stores its own bytes, not the file
/// as it knew it.
#[test]
fn two_mounts_write_one_file() {
    let Some(a) = mounted() else { return };
    let Some(b) = mount_of(&a.gateway, None) else {
        return;
    };
    std::fs::write(a.file("f"), [b'.'; 8192]).unwrap();
    let open = |m: &Mounted| {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(m.file("f"));
        let f = f.unwrap();
        assert_eq!(f.metadata().unwrap().len(), 8192);
        f
    };
    let (on_a, on_b) = (open(&a), open(&b));
    on_a.write_all_at(b"A", 0).unwrap();
    on_b.write_all_at(b"B", 8191).unwrap();
    on_b.sync_all().unwrap();
    on_a.sync_all().unwrap();
    drop((on_a, on_b));
    for m in [&a, &b] {
        let now = std::fs::read(m.file("f")).unwrap();
        assert_eq!((now.len(), now[0], now[8191]), (8192, b'A', b'B'));
        assert!(now[1..8191].iter().all(|x| *x == b'.'));
    }
}

/// The files are the namespace's: they are there after the mount is gone.
#[test]
fn a_new_mount_has_the_old_ones_files() {
    let Some(a) = mounted() else { return };
    std::fs::create_dir(a.file("d")).unwrap();
    std::fs::write(a.file("d/f"), SECRET).unwrap();
    std::os::unix::fs::symlink("d/f", a.file("link")).unwrap();
    // The lock on mounts stays with `a`'s successor.
    let mut a = a;
    let alone = a.alone.take();
    let server = Arc::clone(&a.gateway);
    drop(a);
    let Some(c) = mount_of(&server, alone) else {
        return;
    };
    assert_eq!(std::fs::read(c.file("link")).unwrap(), SECRET);
    assert_eq!(names_in(&c.file("")), ["d", "link"]);
}

/// `fsync(2)` asks the server to have the file on disk.
#[test]
fn an_fsync_asks_the_server() {
    let Some(m) = mounted() else { return };
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    f.write_all(SECRET).unwrap();
    f.sync_all().unwrap();
    assert_eq!(m.gateway.syncs.load(Ordering::SeqCst), 1);
}

/// `ftruncate(2)`, both ways, with and without unsent writes.
#[test]
fn a_file_can_be_cut_and_extended() {
    let Some(m) = mounted() else { return };
    let mut f = std::fs::File::create(m.file("a")).unwrap();
    f.write_all(b"0123456789").unwrap();
    f.set_len(4).unwrap();
    f.sync_all().unwrap();
    assert_eq!(std::fs::read(m.file("a")).unwrap(), b"0123");
    f.set_len(6).unwrap();
    assert_eq!(std::fs::read(m.file("a")).unwrap(), b"0123\0\0");
}

/// More names than one answer to the kernel holds, in a directory within
/// another one; and a file taken away while they are read.
#[test]
fn a_large_directory_is_listed_whole() {
    let Some(m) = mounted() else { return };
    let dir = m.file("a/b");
    std::fs::create_dir_all(&dir).unwrap();
    let expected: Vec<_> = (0..400)
        .map(|n| format!("a-name-that-takes-room-{n:04}"))
        .collect();
    for name in &expected {
        std::fs::File::create(dir.join(name)).unwrap();
    }
    assert_eq!(names_in(&dir), expected);
    let mut entries = std::fs::read_dir(&dir).unwrap();
    let first = entries.next().unwrap().unwrap();
    std::fs::remove_file(first.path()).unwrap();
    let name = |e: std::fs::DirEntry| e.file_name().into_string().unwrap();
    let mut rest: Vec<_> = entries.map(|e| name(e.unwrap())).collect();
    rest.push(name(first));
    rest.sort();
    assert_eq!(rest, expected);
    assert_eq!(names_in(&dir).len(), 399);
}

type Reading = std::thread::JoinHandle<std::io::Result<Vec<u8>>>;

/// `n` reads of `file`, each of them a request of its own, that hang until the
/// server is let go. The kernel's cache takes no part.
fn hanging_reads(m: &Mounted, file: &Path, n: usize) -> Vec<Reading> {
    hanging(m, (0..n).map(|_| uncached(file)), content)
}

/// A `read` of each of `files` that hangs until the server is let go.
fn hanging(
    m: &Mounted,
    files: impl Iterator<Item = std::fs::File>,
    read: fn(&std::fs::File) -> std::io::Result<Vec<u8>>,
) -> Vec<Reading> {
    m.gateway.hang.store(true, Ordering::SeqCst);
    let before = m.gateway.reads.load(Ordering::SeqCst);
    let small = || std::thread::Builder::new().stack_size(128 * 1024);
    let reads = files.map(|f| small().spawn(move || read(&f)).unwrap());
    let reads: Vec<_> = reads.collect();
    let n = reads.len() as u64;
    let all = before + n;
    let asked = wait(Duration::from_secs(10), || {
        m.gateway.reads.load(Ordering::SeqCst) >= all
    });
    let got = m.gateway.reads.load(Ordering::SeqCst) - before;
    assert!(asked.is_some(), "only {got} of {n} reads got to the server");
    reads
}

fn uncached(file: &Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    let mut how = std::fs::OpenOptions::new();
    how.read(true).custom_flags(libc::O_DIRECT);
    how.open(file).unwrap()
}

/// I-FUSE-3: libfuse has ten threads. Reads that wait for the server take none.
#[test]
fn reads_that_hang_hold_up_nobody() {
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    let reads = hanging_reads(&m, &m.file("a"), 40);
    let (made, other) = (m.file("b"), Instant::now());
    std::fs::create_dir(&made).unwrap();
    assert!(std::fs::metadata(&made).unwrap().is_dir());
    assert!(other.elapsed() < Duration::from_secs(5));
    m.gateway.hang.store(false, Ordering::SeqCst);
    for read in reads {
        assert_eq!(read.join().unwrap().unwrap(), SECRET);
    }
}

/// Reads ahead into the kernel's cache are limited by the kernel, to 12 of the
/// whole mount if nobody says otherwise.
#[test]
fn cached_reads_that_hang_hold_up_no_other_file() {
    let Some(m) = mounted() else { return };
    let whole = vec![7; 256 * 1024];
    let files: Vec<PathBuf> = (0..40).map(|i| m.file(&format!("f{i}"))).collect();
    for file in &files {
        std::fs::write(file, &whole).unwrap();
    }
    let opened: Vec<_> = files.iter().map(std::fs::File::open).collect();
    let reads = hanging(&m, opened.into_iter().map(Result::unwrap), |f| {
        let mut got = vec![0; 256 * 1024];
        f.read_exact_at(&mut got, 0).map(|()| got)
    });
    m.gateway.hang.store(false, Ordering::SeqCst);
    for read in reads {
        assert!(read.join().unwrap().unwrap() == whole);
    }
}

/// A file is locked while its writes are sent. Who reads it waits for that,
/// and nobody else does.
#[test]
fn reads_behind_a_flush_hold_up_nobody() {
    let Some(m) = mounted() else { return };
    let mut written = std::fs::File::create(m.file("a")).unwrap();
    written.write_all(SECRET).unwrap();
    let before = m.gateway.writes.load(Ordering::SeqCst);
    m.gateway.hang_writes.store(true, Ordering::SeqCst);
    let flush = std::thread::spawn(move || written.sync_all());
    let sent = || m.gateway.writes.load(Ordering::SeqCst) > before;
    assert!(wait(Duration::from_secs(5), sent).is_some());
    let reads = (0..40).map(|_| {
        let file = uncached(&m.file("a"));
        std::thread::spawn(move || content(&file))
    });
    let reads: Vec<Reading> = reads.collect();
    std::thread::sleep(Duration::from_millis(500));
    assert!(reads.iter().all(|read| !read.is_finished()));
    let (tx, made) = std::sync::mpsc::channel();
    let dir = m.file("b");
    std::thread::spawn(move || tx.send(std::fs::create_dir(dir)));
    let made = made.recv_timeout(Duration::from_secs(5));
    m.gateway.hang_writes.store(false, Ordering::SeqCst);
    made.expect("the mount answers nothing else").unwrap();
    flush.join().unwrap().unwrap();
    for read in reads {
        assert_eq!(read.join().unwrap().unwrap(), SECRET);
    }
}

/// I-FUSE-7: no more than 1024 at a time, and each one that ends makes room.
#[test]
fn reads_beyond_the_limit_are_refused_until_others_end() {
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    let one_more = uncached(&m.file("a"));
    for _ in 0..2 {
        let reads = hanging_reads(&m, &m.file("a"), 1024);
        let refused = content(&one_more).unwrap_err();
        assert_eq!(refused.raw_os_error(), Some(libc::EIO));
        m.gateway.hang.store(false, Ordering::SeqCst);
        for read in reads {
            assert_eq!(read.join().unwrap().unwrap(), SECRET);
        }
        // The slot is given back just after the answer.
        let again = wait(Duration::from_secs(5), || content(&one_more).is_ok());
        assert!(again.is_some(), "the reads that ended still count");
    }
}

/// I-FUSE-4: whoever waits for a read that hangs can be stopped, also with a
/// signal that leaves a core dump.
#[test]
fn a_program_that_waits_for_a_read_can_be_stopped() {
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    // `dd` has its own way with Ctrl-C, not with these.
    for signal in [libc::SIGTERM, libc::SIGQUIT] {
        m.gateway.hang.store(true, Ordering::SeqCst);
        let before = m.gateway.reads.load(Ordering::SeqCst);
        let mut dd = std::process::Command::new("sh")
            .args([
                "-c",
                "ulimit -c 0; exec dd if=\"$0\" of=/dev/null iflag=direct",
            ])
            .arg(m.file("a"))
            .spawn()
            .unwrap();
        let asked = || m.gateway.reads.load(Ordering::SeqCst) > before;
        assert!(wait(Duration::from_secs(5), asked).is_some());
        let pid = libc::pid_t::try_from(dd.id()).unwrap();
        // SAFETY: a signal to a child that is not waited for yet.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let gone = wait(Duration::from_secs(5), || dd.try_wait().unwrap().is_some());
        m.gateway.hang.store(false, Ordering::SeqCst);
        let status = dd.wait().unwrap();
        assert!(gone.is_some(), "it still waits 5 s after signal {signal}");
        let ended_by = std::os::unix::process::ExitStatusExt::signal(&status);
        assert_eq!(ended_by, Some(signal));
    }
}

/// A signal that a program takes itself, such as a profiler's timer, does not
/// make its read fail.
#[test]
fn a_signal_that_a_program_takes_leaves_its_read_alone() {
    extern "C" fn taken(_: libc::c_int) {}
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    // SAFETY: a handler that does nothing, for a signal nobody else here uses.
    unsafe {
        let taken = taken as extern "C" fn(libc::c_int);
        libc::signal(libc::SIGUSR1, taken as libc::sighandler_t);
    }
    let read = hanging_reads(&m, &m.file("a"), 1).remove(0);
    let thread = std::os::unix::thread::JoinHandleExt::as_pthread_t(&read);
    // SAFETY: the thread is not joined yet.
    assert_eq!(unsafe { libc::pthread_kill(thread, libc::SIGUSR1) }, 0);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!read.is_finished(), "the read was given up");
    m.gateway.hang.store(false, Ordering::SeqCst);
    assert_eq!(read.join().unwrap().unwrap(), SECRET);
}

/// The answers point into what libfuse frees at the end of the mount, so it
/// ends the reads that hang first, and does not wait for the server.
#[test]
fn a_mount_ends_while_reads_hang() {
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    let reads = hanging_reads(&m, &m.file("a"), 40);
    abort(&m.connection);
    let ended = m.ended.recv_timeout(Duration::from_secs(5));
    assert!(ended.is_ok(), "the mount still runs 5 s after its end");
    for read in reads {
        assert!(read.join().unwrap().is_err());
    }
}

/// I-FUSE-3.1: a server that gives no answer for 30 s is an error.
#[test]
#[ignore = "slow: waits out the 30 s that a read may take"]
fn a_read_that_takes_too_long_fails() {
    let Some(m) = mounted() else { return };
    std::fs::write(m.file("a"), SECRET).unwrap();
    let begun = Instant::now();
    let read = hanging_reads(&m, &m.file("a"), 1).remove(0);
    let failed = read.join().unwrap().unwrap_err();
    assert_eq!(failed.raw_os_error(), Some(libc::EIO));
    let took = begun.elapsed().as_secs();
    assert!((28..40).contains(&took), "{took} s");
}
