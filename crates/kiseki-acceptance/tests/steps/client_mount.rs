//! I-CC12, I-CC6: a real `kiseki-client mount` on a real server. The content
//! a program has read sits in the kernel's page cache, which nothing on the
//! server can reach; only the client can drop it.

use std::io::Read as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use crate::KisekiWorld;

const CONTENT: &[u8] = b"cc12: what the tenant wrote on its mount";

/// A `kiseki-client mount` process and its mountpoint.
#[derive(Debug)]
pub struct ClientMount {
    process: std::process::Child,
    dir: tempfile::TempDir,
    connection: u64,
    /// The file the program keeps open after reading it.
    open: Option<std::fs::File>,
    /// That file, mapped. A `read` asks the client once a second whether the
    /// file changed; a mapped page is shown without asking anyone.
    map: Option<Map>,
}

#[derive(Debug, Clone, Copy)]
struct Map(usize);

impl Map {
    fn of(f: &std::fs::File) -> Self {
        // SAFETY: a fresh read-only mapping of an open file.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                CONTENT.len(),
                libc::PROT_READ,
                libc::MAP_SHARED,
                f.as_raw_fd(),
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED, "mmap on the mount");
        Self(p as usize)
    }

    /// Whether the mapping shows the content. `write(2)` answers `EFAULT`
    /// where a plain access would be a `SIGBUS`.
    fn shows(self) -> bool {
        let (mut rx, tx) = std::os::unix::net::UnixStream::pair().expect("pipe");
        // SAFETY: the kernel checks the address range itself.
        let n =
            unsafe { libc::write(tx.as_raw_fd(), self.0 as *const libc::c_void, CONTENT.len()) };
        drop(tx);
        let mut got = Vec::new();
        rx.read_to_end(&mut got).expect("pipe");
        n > 0 && got == CONTENT
    }
}

impl Drop for ClientMount {
    fn drop(&mut self) {
        // End what still waits for the client before anything here waits.
        let _ = std::fs::write(
            format!("/sys/fs/fuse/connections/{}/abort", self.connection),
            "1",
        );
        if let Some(m) = self.map.take() {
            // SAFETY: mapped in `Map::of` with this length.
            unsafe { libc::munmap(m.0 as *mut libc::c_void, CONTENT.len()) };
        }
        self.open = None;
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::process::Command::new("fusermount3")
            .args(["-uz"])
            .arg(self.dir.path())
            .output();
    }
}

fn mount(w: &KisekiWorld) -> &ClientMount {
    w.client_mount.as_ref().expect("no client mount")
}

/// Run `f` off the async workers: it waits for the mount.
async fn on_mount<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::time::timeout(Duration::from_secs(30), tokio::task::spawn_blocking(f))
        .await
        .expect("the mount did not answer within 30 s")
        .expect("mount I/O panicked")
}

/// What the open file still shows, from the start.
fn shown(f: &std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt as _;
    let mut buf = vec![0; CONTENT.len()];
    let n = f.read_at(&mut buf, 0)?;
    buf.truncate(n);
    Ok(buf)
}

fn device(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.dev())
}

#[given(
    regex = r"^a client mount that asks about the tenant's key every second and may be cut off for (\d+) seconds$"
)]
async fn given_client_mount(w: &mut KisekiWorld, disconnect: u64) {
    let client = super::multi_node_admin::find_kiseki_client().expect(
        "kiseki-client not found: `cargo build -p kiseki-client --features fuse,native \
         --bin kiseki-client`, or set KISEKI_CLIENT_BIN",
    );
    let endpoint = format!("kiseki://127.0.0.1:{}", w.server().ports.native_tcp);
    let dir = tempfile::tempdir().expect("mountpoint");
    let at = dir.path().to_path_buf();
    let log = tempfile::tempfile().expect("client log");
    let process = std::process::Command::new(client)
        .args(["mount", "--endpoint", &endpoint, "--mountpoint"])
        .arg(&at)
        .env("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000")
        .env("KISEKI_MAX_DISCONNECT_SECONDS", disconnect.to_string())
        .stdout(log.try_clone().expect("client log"))
        .stderr(log.try_clone().expect("client log"))
        .spawn()
        .expect("spawn kiseki-client mount");
    let mut m = ClientMount {
        process,
        dir,
        connection: u64::MAX,
        open: None,
        map: None,
    };
    let outside = device(at.parent().expect("parent"));
    let start = Instant::now();
    let dev = loop {
        let ended = m.process.try_wait().expect("client status");
        if ended.is_some() || start.elapsed() > Duration::from_secs(20) {
            use std::io::Seek as _;
            let mut log = log;
            let mut said = String::new();
            let _ = log.rewind();
            let _ = log.read_to_string(&mut said);
            panic!("the client did not mount (exit {ended:?}): {said}");
        }
        let p: PathBuf = at.clone();
        let dev = on_mount(move || device(&p)).await;
        if dev.is_some() && dev != outside {
            break dev.expect("checked");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // The kernel lists the connection under the minor of the mount's device.
    m.connection = u64::from(libc::minor(dev));
    w.client_mount = Some(m);
}

#[when("a program writes a file on the mount and reads it back")]
async fn when_program_writes(w: &mut KisekiWorld) {
    let path = mount(w).dir.path().join("cc12.txt");
    let (file, map) = on_mount(move || {
        std::fs::write(&path, CONTENT).expect("write on the mount");
        let mut f = std::fs::File::open(&path).expect("open on the mount");
        let mut got = Vec::new();
        f.read_to_end(&mut got).expect("read on the mount");
        assert_eq!(got, CONTENT);
        let map = Map::of(&f);
        assert!(map.shows());
        (f, map)
    })
    .await;
    let m = w.client_mount.as_mut().expect("mount");
    (m.open, m.map) = (Some(file), Some(map));
}

#[when("the storage node starts again")]
async fn when_node_starts(w: &mut KisekiWorld) {
    w.server
        .as_mut()
        .expect("server")
        .restart()
        .await
        .expect("restart kiseki-server");
}

#[then(regex = r"^within (\d+) seconds the mount shows the file's content again$")]
async fn then_shown_again(w: &mut KisekiWorld, secs: u64) {
    let start = Instant::now();
    loop {
        let f = open_file(w);
        let got = on_mount(move || shown(&f)).await;
        if got.as_ref().is_ok_and(|c| c == CONTENT) {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(secs),
            "the mount did not resume: {got:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[when("the storage node stops")]
async fn when_node_stops(w: &mut KisekiWorld) {
    w.server.as_mut().expect("server").stop();
}

/// The content is refused and no longer mapped; the time it took, or a
/// panic after `limit`.
async fn refused_within(w: &KisekiWorld, limit: Duration) -> Duration {
    let start = Instant::now();
    loop {
        let f = open_file(w);
        let map = mount(w).map.expect("no mapping");
        if on_mount(move || !map.shows() && shown(&f).is_err()).await {
            return start.elapsed();
        }
        assert!(
            start.elapsed() < limit,
            "I-CC12: the mount still shows the tenant's content after {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn open_file(w: &KisekiWorld) -> std::fs::File {
    let f = mount(w).open.as_ref().expect("no open file");
    f.try_clone().expect("dup")
}

#[then(regex = r"^within (\d+) seconds the mount refuses the file's content$")]
async fn then_refused(w: &mut KisekiWorld, secs: u64) {
    refused_within(w, Duration::from_secs(secs)).await;
}

#[then(
    regex = r"^the mount shows the file's content for (\d+) more seconds and refuses it within (\d+)$"
)]
async fn then_shown_then_refused(w: &mut KisekiWorld, kept: u64, limit: u64) {
    let took = refused_within(w, Duration::from_secs(limit)).await;
    assert!(
        took >= Duration::from_secs(kept),
        "I-CC6: the cache was dropped {took:?} after the cut"
    );
}

#[then("the file is gone from the mount")]
async fn then_file_gone(w: &mut KisekiWorld) {
    let dir = mount(w).dir.path().to_path_buf();
    let left = on_mount(move || {
        std::fs::read(dir.join("cc12.txt")).is_ok()
            || std::fs::read_dir(dir)
                .is_ok_and(|names| names.flatten().any(|n| n.file_name() == "cc12.txt"))
    })
    .await;
    assert!(!left, "I-CC12: the mount still names or serves the file");
}
