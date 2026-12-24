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
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{
    GatewayOps, ReadRequest, ReadResponse, TenantKeyState, WriteRequest, WriteResponse,
};

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(0xcc12));
const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(0xcc13));
const SECRET: &[u8] = b"the tenant's own words";

const HEALTHY: u8 = 0;
const DESTROYED: u8 = 1;
const NO_ANSWER: u8 = 2;

/// A gateway whose word about the key, and whose readiness to answer
/// reads, the test controls. It keeps serving reads after a "destroyed":
/// what the client still shows is then the client's own doing.
struct Gateway {
    inner: InMemoryGateway,
    key: AtomicU8,
    hang: AtomicBool,
    reads: AtomicU64,
    hang_writes: AtomicBool,
    fail_writes: AtomicBool,
    writes: AtomicU64,
}

#[async_trait::async_trait]
impl GatewayOps for Gateway {
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        while self.hang.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.inner.read(req).await
    }
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        while self.hang_writes.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if self.fail_writes.load(Ordering::SeqCst) {
            return Err(GatewayError::ServiceUnavailable("no quorum".into()));
        }
        self.inner.write(req).await
    }
    async fn delete(
        &self,
        tenant: OrgId,
        ns: NamespaceId,
        id: CompositionId,
    ) -> Result<(), GatewayError> {
        self.inner.delete(tenant, ns, id).await
    }
    async fn tenant_key_state(&self, _: OrgId) -> Result<TenantKeyState, GatewayError> {
        match self.key.load(Ordering::SeqCst) {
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
    gateway: Arc<Gateway>,
    connection: u64,
    _alone: std::sync::MutexGuard<'static, ()>,
}

/// End every request to the mount with an error. The daemon lives in this
/// process, so a request still open at the end would keep it from exiting.
fn abort(connection: u64) {
    let _ = std::fs::write(format!("/sys/fs/fuse/connections/{connection}/abort"), "1");
}

impl Drop for Mounted {
    fn drop(&mut self) {
        // A read that hangs for good would keep this process from exiting.
        self.gateway.hang_writes.store(false, Ordering::SeqCst);
        self.gateway.hang.store(false, Ordering::SeqCst);
        let _ = std::process::Command::new("fusermount3")
            .args(["-uz", self.dir.path().to_str().unwrap()])
            .output();
        abort(self.connection);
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

/// Whether the kernel still shows the secret through `map`, asking nobody.
/// `write(2)` answers `EFAULT` where a plain access would be a `SIGBUS`.
fn mapped(map: &Map) -> bool {
    let (mut rx, tx) = std::os::unix::net::UnixStream::pair().unwrap();
    // SAFETY: the kernel checks the address range itself.
    let n = unsafe { libc::write(tx.as_raw_fd(), map.0, SECRET.len()) };
    drop(tx);
    let mut got = Vec::new();
    rx.read_to_end(&mut got).unwrap();
    n > 0 && got == SECRET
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
fn wait(limit: Duration, done: impl Fn() -> bool) -> Option<Duration> {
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
    let gateway = Arc::new(Gateway {
        inner: InMemoryGateway::new(
            compositions,
            kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
            kiseki_crypto::keys::SystemMasterKey::new([0x37; 32], KeyEpoch(1)),
        ),
        key: AtomicU8::new(key),
        hang: AtomicBool::new(false),
        reads: AtomicU64::new(0),
        hang_writes: AtomicBool::new(false),
        fail_writes: AtomicBool::new(false),
        writes: AtomicU64::new(0),
    });
    let dir = tempfile::tempdir().unwrap();
    let (failed_tx, failed) = std::sync::mpsc::channel();
    let (gw, at) = (Arc::clone(&gateway), dir.path().to_path_buf());
    std::thread::spawn(move || {
        let limits = CacheLimits {
            key_health_interval_ms: 100,
            max_disconnect_seconds: 1,
        };
        if let Err(e) = mount_with(KisekiFuse::new(gw, TENANT, NS), &at, true, limits) {
            let _ = failed_tx.send(e);
        }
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
    let connection = u64::from(libc::minor(dev(dir.path()).unwrap()));
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(30));
        abort(connection);
    });
    Some(Mounted {
        dir,
        gateway,
        connection,
        _alone: alone,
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
        wait(Duration::from_secs(5), || content(&f)
            .is_ok_and(|c| c == SECRET))
        .is_some(),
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
    assert!(wait(Duration::from_secs(5), || content(&other).is_ok()).is_some());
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
    assert!(wait(Duration::from_secs(5), || content(&other).is_ok()).is_some());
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
    std::thread::sleep(Duration::from_millis(1100)); // the kernel's attributes expire
    assert_eq!(std::fs::metadata(m.file("a")).unwrap().len(), 0);
    std::fs::write(m.file("a"), SECRET).unwrap();
    assert_eq!(std::fs::read(m.file("a")).unwrap(), SECRET);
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
    assert!(wait(Duration::from_secs(5), || std::fs::write(
        m.file("a"),
        SECRET
    )
    .is_ok())
    .is_some());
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

/// The mount has files in its root directory only. A rename into another
/// directory is refused; it does not replace the root's file of that name.
#[test]
fn a_rename_leaves_other_files_alone() {
    let Some(m) = mounted() else { return };
    let (a, b, dir) = (m.file("a"), m.file("b"), m.file("dir"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    std::fs::create_dir(&dir).unwrap();
    assert!(std::fs::rename(&a, dir.join("b")).is_err());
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
