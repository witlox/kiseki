//! ADR-031 §12 K10: a dataset is fetched before a job, and the job's mount goes on with what is on
//! the disk. With the client's own binary, a real mount and real servers.

use std::os::unix::fs::FileExt as _;
use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use super::client_cache::{below, has};
use super::client_mount::{certificate, mount_with, mount_with_env, on_mount};
use super::cluster_harness::{acquire_own, ClusterHarness};
use super::multi_node::cluster;
use super::multi_node_admin::find_kiseki_client;
use super::s3_keys::admin_with;
use crate::KisekiWorld;

const PATIENCE: Duration = Duration::from_secs(60);
const LEN: usize = 3 << 19;
/// Below the root of the bucket.
const FILES: [&str; 2] = ["dataset/first", "dataset/below/second"];

fn content(what: &str) -> Vec<u8> {
    let lines = (0..).flat_map(|line| format!("{what}, line {line:09}\n").into_bytes());
    lines.take(LEN).collect()
}

/// `kiseki-client stage` with these options, and what it takes to reach node 1.
async fn stage(w: &KisekiWorld, options: &[&str]) -> Output {
    let made = &w.compressing;
    let (dir, [ca, cert, key]) = certificate(w, made.tenant);
    let node = format!("kiseki://127.0.0.1:{}", cluster(w).node(1).ports.native_tcp);
    let mut client = std::process::Command::new(find_kiseki_client().expect("kiseki-client"));
    client
        .args(["stage", "--endpoint", &node, "--namespace", &made.plain])
        .args(["--ca", &ca, "--cert", &cert, "--key", &key, "--cache-dir"])
        .arg(w.cache_dirs[0].path())
        .args(options)
        .env("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000");
    let ended = on_mount(move || client.output()).await;
    // It reads the certificate again when it connects again.
    let _ = dir.keep();
    ended.expect("kiseki-client")
}

/// Whether the program that stages is still there.
fn attends(w: &KisekiWorld) -> bool {
    let dir = w.cache_dirs[0].path().to_str().expect("a path");
    let programs = std::fs::read_dir("/proc").expect("/proc").flatten();
    let mut lines =
        programs.filter_map(|program| std::fs::read(program.path().join("cmdline")).ok());
    lines.any(|line| has(&line, b"--in-background") && has(&line, dir.as_bytes()))
}

#[given("a 3-node mTLS kiseki cluster in which nothing may be staged")]
async fn given_cluster(w: &mut KisekiWorld) {
    let started = acquire_own("3-node staging", || {
        let certs = super::mtls_certs::MtlsCerts::generate(&[1, 2, 3]);
        let short = ("KISEKI_TENANT_KEY_TTL_SECS".to_owned(), "5".to_owned());
        ClusterHarness::start_mtls_with(3, Arc::new(certs), vec![short])
    });
    let cluster = started.await.expect("a cluster");
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given("a dataset of two files in the bucket without the tag, and a directory for the caches")]
async fn given_dataset(w: &mut KisekiWorld) {
    // The disk may be nearly full where this runs, and then nothing is kept.
    let dir = tempfile::tempdir_in("/dev/shm").or_else(|_| tempfile::tempdir());
    w.cache_dirs.push(dir.expect("a directory"));
    let made = w.compressing.clone();
    let writer = mount_with(w, 2, made.tenant, &made.plain, &[]).await;
    let root = writer.path();
    on_mount(move || {
        let deadline = Instant::now() + PATIENCE / 3;
        // The node may not have the rights of the bucket yet.
        while let Err(why) = std::fs::create_dir_all(root.join("dataset/below")) {
            assert!(Instant::now() < deadline, "{why}");
            std::thread::sleep(Duration::from_millis(250));
        }
        for name in FILES {
            std::fs::write(root.join(name), content(name)).expect("write");
        }
    })
    .await;
    w.client_mounts.push(writer);
}

#[then("kiseki-client refuses to stage it, and leaves nothing on the disk")]
async fn then_refused(w: &mut KisekiWorld) {
    let ended = stage(w, &["--dataset", "/dataset"]).await;
    let said = String::from_utf8_lossy(&ended.stderr);
    assert!(
        !ended.status.success() && said.contains("not allowed"),
        "I-CC9: {ended:?}"
    );
    assert!(below(w.cache_dirs[0].path()).is_empty());
}

#[when("the cluster's admin allows staging, and kiseki-client stages it in the background")]
async fn when_staged(w: &mut KisekiWorld) {
    let ops = cluster(w).mtls_certs().expect("TLS").mint_admin_cert("ops");
    let allow = ["cache", "set", "staging=on", "--cluster"];
    admin_with(w, &ops, 0, &allow).expect("cache set --cluster");
    let deadline = Instant::now() + PATIENCE;
    // The node hears of it a moment after the leader.
    let ended = loop {
        let ended = stage(w, &["--dataset", "/dataset", "--daemon"]).await;
        if ended.status.success() {
            break ended;
        }
        assert!(Instant::now() < deadline, "not staged: {ended:?}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    let id = String::from_utf8(ended.stdout).expect("an id");
    id.trim().clone_into(&mut w.staged_pool);
    assert!(attends(w));
}

#[then("both files are on the disk, where nobody can read them")]
async fn then_on_the_disk(w: &mut KisekiWorld) {
    let kept = below(w.cache_dirs[0].path());
    let bytes: usize = kept.iter().map(|(_, bytes)| bytes.len()).sum();
    assert!(bytes > FILES.len() * LEN, "I-CC11: {bytes} bytes");
    for (path, bytes) in &kept {
        assert!(!has(bytes, b", line "), "in clear in {}", path.display());
    }
    let status = stage(w, &["--status"]).await;
    let status = String::from_utf8_lossy(&status.stdout).into_owned();
    assert!(status.contains("/dataset  2 files  3.0 MiB"), "{status}");
}

#[when("the mount of a job is given what was staged")]
async fn when_given(w: &mut KisekiWorld) {
    let made = w.compressing.clone();
    let dir = w.cache_dirs[0].path().to_str().expect("a path").to_owned();
    let env = [("KISEKI_CACHE_POOL_ID", w.staged_pool.clone())];
    let options = ["--cache-dir", dir.as_str()];
    let mount = mount_with_env(w, 1, made.tenant, &made.plain, &options, &env).await;
    w.client_mounts.push(mount);
}

/// The files on the mount that wrote them (0), or on the job's (1).
fn files(w: &KisekiWorld, mount: usize) -> [PathBuf; 2] {
    let root = w.client_mounts[mount].path();
    FILES.map(|name| root.join(name))
}

#[then("the program that staged it ends")]
async fn then_ends(w: &mut KisekiWorld) {
    let deadline = Instant::now() + PATIENCE;
    while attends(w) {
        assert!(Instant::now() < deadline, "I-CC11: nobody took the pool");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[then("the mount shows both files while no node answers, though it has read neither before")]
async fn then_without_a_node(w: &mut KisekiWorld) {
    let paths = files(w, 1);
    let open = move || paths.map(|path| std::fs::File::open(path).expect("open"));
    let opened = on_mount(open).await;
    for node in 1..=3 {
        cluster(w).freeze(node);
    }
    let read = tokio::task::spawn_blocking(move || {
        opened.map(|file| {
            let mut read = vec![0; LEN];
            file.read_exact_at(&mut read, 0).map(|()| read)
        })
    });
    // Before the time is over after which the version has to be confirmed.
    let read = tokio::time::timeout(Duration::from_secs(4), read).await;
    for node in 1..=3 {
        cluster(w).thaw(node);
    }
    let read = read.expect("I-CC11: the client asked a server");
    for (name, read) in FILES.iter().zip(read.expect("no panic")) {
        assert!(read.expect("read") == content(name), "{name}");
    }
}

#[then("a file that was written anew since is shown as it is now")]
async fn then_new(w: &mut KisekiWorld) {
    let ([written, _], [read, _]) = (files(w, 0), files(w, 1));
    on_mount(move || std::fs::write(written, content("new")).expect("write")).await;
    let read = on_mount(move || std::fs::read(read)).await.expect("read");
    assert!(read == content("new"), "I-V3: a version that was replaced");
}

#[then("the mount refuses the files, and nothing of what was staged is left")]
async fn then_gone(w: &mut KisekiWorld) {
    let deadline = Instant::now() + PATIENCE;
    loop {
        let [_, second] = files(w, 1);
        let refused = on_mount(move || std::fs::read(second)).await.is_err();
        let left = below(w.cache_dirs[0].path()).len();
        if refused && left == 0 {
            break;
        }
        let late = Instant::now() >= deadline;
        assert!(!late, "I-CC12: refused: {refused}, files: {left}");
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}
