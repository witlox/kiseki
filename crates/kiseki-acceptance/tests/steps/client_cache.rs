//! ADR-031 §12: what a mount keeps of what it reads, on the disk of its machine. With the client's
//! own binary, a real mount and real servers.

use std::os::fd::AsRawFd as _;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::client_mount::{mount_with, on_mount, shred};
use super::cluster_harness::{acquire_own, ClusterHarness};
use super::multi_node::cluster;
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const LEN: usize = 3 << 20;
const NAME: &str = "data";

/// Content of which no two lines are alike.
fn content(what: &str) -> Vec<u8> {
    let lines = (0..).flat_map(|line| format!("{what}, line {line:09}\n").into_bytes());
    lines.take(LEN).collect()
}

/// The file on the mount with the cache (0), on the one that may keep nothing (1), or on the other
/// one (2).
fn file(w: &KisekiWorld, mount: usize) -> PathBuf {
    w.client_mounts[mount].path().join(NAME)
}

/// Every file below it with what is in it.
pub(super) fn below(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_owned()];
    while let Some(dir) = dirs.pop() {
        // One can go while this looks.
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Ok(content) = std::fs::read(&path) {
                found.push((path, content));
            }
        }
    }
    found
}

pub(super) fn has(bytes: &[u8], word: &[u8]) -> bool {
    bytes.windows(word.len()).any(|w| w == word)
}

/// Has the kernel drop its pages of the file, so that a read asks the client.
fn drop_pages(file: &std::fs::File) {
    // SAFETY: the file is open.
    let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    assert_eq!(rc, 0);
}

fn shown(file: &std::fs::File) -> std::io::Result<Vec<u8>> {
    let mut read = vec![0; LEN];
    file.read_exact_at(&mut read, 0)?;
    Ok(read)
}

#[given("a 3-node mTLS kiseki cluster that holds tenant keys for 5 seconds")]
async fn given_cluster(w: &mut KisekiWorld) {
    let started = acquire_own("3-node short tenant keys", || {
        let certs = super::mtls_certs::MtlsCerts::generate(&[1, 2, 3]);
        let short = ("KISEKI_TENANT_KEY_TTL_SECS".to_owned(), "5".to_owned());
        ClusterHarness::start_mtls_with(3, Arc::new(certs), vec![short])
    });
    let cluster = started.await.expect("a cluster");
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given("a mount of each with a cache directory, and another one of the bucket without the tag")]
async fn given_mounts(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    for bucket in [&made.plain, &made.hipaa] {
        // The disk may be nearly full where this runs, and then nothing is kept.
        let dir = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir());
        let dir = dir.expect("a directory");
        let options = ["--cache-dir", dir.path().to_str().expect("a path")];
        let mount = mount_with(w, 1, made.tenant, bucket, &options).await;
        w.client_mounts.push(mount);
        w.cache_dirs.push(dir);
    }
    let other = mount_with(w, 2, made.tenant, &made.plain, &[]).await;
    w.client_mounts.push(other);
}

#[when("a program stores a file of 3 MiB in each bucket and reads it")]
async fn when_stored(w: &mut KisekiWorld) {
    for mount in [0, 1] {
        let path = file(w, mount);
        on_mount(move || {
            let deadline = Instant::now() + PATIENCE / 3;
            // The node may not have the rights of the bucket yet.
            while let Err(why) = std::fs::write(&path, content("old")) {
                assert!(Instant::now() < deadline, "{why}");
                std::thread::sleep(Duration::from_millis(250));
            }
            assert!(std::fs::read(&path).expect("read") == content("old"));
        })
        .await;
    }
}

#[then("the one without the tag is on the disk of its mount, where nobody can read it, and nothing of the other")]
async fn then_kept(w: &mut KisekiWorld) {
    let dir = w.cache_dirs[0].path().to_owned();
    let path = file(w, 0);
    let deadline = Instant::now() + PATIENCE;
    let kept = loop {
        let kept = below(&dir);
        if kept.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() > LEN {
            break kept;
        }
        assert!(Instant::now() < deadline, "I-CC1: {} files", kept.len());
        // The client may have heard only now that it may keep something.
        let path = path.clone();
        on_mount(move || {
            let file = std::fs::File::open(path).expect("open");
            drop_pages(&file);
            assert!(shown(&file).expect("read") == content("old"));
        })
        .await;
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    for (path, bytes) in &kept {
        assert!(!has(bytes, b"old, line"), "in clear in {}", path.display());
    }
    let of_the_other = below(w.cache_dirs[1].path());
    assert!(of_the_other.is_empty(), "I-CC9: {}", of_the_other.len());
}

#[then("its mount shows it once more while no node answers")]
async fn then_from_the_disk(w: &mut KisekiWorld) {
    let path = file(w, 0);
    let file = on_mount(move || {
        let file = std::fs::File::open(path).expect("open");
        // This open may be what drops the kernel's pages, and this read what fills the cache.
        drop_pages(&file);
        assert!(shown(&file).expect("read") == content("old"));
        file
    })
    .await;
    for node in 1..=3 {
        cluster(w).freeze(node);
    }
    let read = tokio::task::spawn_blocking(move || {
        drop_pages(&file);
        shown(&file)
    });
    // Before the time is over after which the version has to be confirmed.
    let read = tokio::time::timeout(Duration::from_secs(4), read).await;
    for node in 1..=3 {
        cluster(w).thaw(node);
    }
    let read = read.expect("I-CC1: the client asked a server");
    let read = read.expect("no panic").expect("read");
    assert!(read == content("old"));
}

#[when("the file is written anew on the other mount")]
async fn when_changed(w: &mut KisekiWorld) {
    let path = file(w, 2);
    on_mount(move || std::fs::write(path, content("new")).expect("write")).await;
}

#[then("its mount shows the new content at the next open")]
async fn then_new(w: &mut KisekiWorld) {
    let path = file(w, 0);
    let read = on_mount(move || std::fs::read(path)).await.expect("read");
    assert!(read == content("new"), "I-V3: a version that was replaced");
}

#[when("the tenant's keys are destroyed")]
async fn when_destroyed(w: &mut KisekiWorld) {
    shred(w, w.compressing.tenant).await;
}

#[then("its mount refuses the file, and nothing is left on the disk")]
async fn then_gone(w: &mut KisekiWorld) {
    let dir = w.cache_dirs[0].path().to_owned();
    let deadline = Instant::now() + PATIENCE;
    loop {
        let path = file(w, 0);
        let refused = on_mount(move || std::fs::read(path)).await.is_err();
        let left = below(&dir).len();
        if refused && left == 0 {
            break;
        }
        let late = Instant::now() >= deadline;
        assert!(!late, "I-CC12: refused: {refused}, files: {left}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
