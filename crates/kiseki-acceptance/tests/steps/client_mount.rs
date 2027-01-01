//! I-CC12, I-CC6: a real `kiseki-client mount` on a real server. The content
//! a program has read sits in the kernel's page cache, which nothing on the
//! server can reach; only the client can drop it.

use std::io::{Read as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cucumber::{given, then, when};

use crate::KisekiWorld;

pub(super) const CONTENT: &[u8] = b"cc12: what the tenant wrote on its mount";
const NAME: &str = "cc12-what-the-tenant-called-it.txt";

/// A `kiseki-client mount` process and its mountpoint.
#[derive(Debug)]
pub struct ClientMount {
    pub(super) process: std::process::Child,
    dir: tempfile::TempDir,
    connection: u64,
    /// The file the program keeps open after reading it.
    open: Option<std::fs::File>,
    /// That file, mapped: a mapped page is shown without asking anyone.
    map: Option<Map>,
    /// The program that has a file open there with bytes that it has not synced.
    unsent: Option<std::process::Child>,
    /// The client's certificate and key. It reads them at each connection.
    certs: Option<tempfile::TempDir>,
    /// What the client prints.
    log: std::fs::File,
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
        if let Some(program) = &mut self.unsent {
            let _ = program.kill();
            let _ = program.wait();
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
        let _ = std::process::Command::new("fusermount3")
            .args(["-uz"])
            .arg(self.dir.path())
            .output();
    }
}

impl ClientMount {
    /// What the client has printed until now.
    pub(super) fn said(&self) -> String {
        use std::os::unix::fs::FileExt as _;
        let length = self.log.metadata().expect("client log").len();
        let mut said = vec![0; usize::try_from(length).expect("a length")];
        // Not from where the client writes.
        let read = self.log.read_at(&mut said, 0).expect("client log");
        String::from_utf8_lossy(&said[..read]).into_owned()
    }

    pub(super) fn path(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }
}

fn mount(w: &KisekiWorld) -> &ClientMount {
    w.client_mounts.first().expect("no client mount")
}

/// Run `f` off the async workers: it waits for the mount.
pub(super) async fn on_mount<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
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

/// Start `kiseki-client mount` on a node's native port and wait for it.
async fn start_mount(native_port: u16, env: &[(&str, String)]) -> ClientMount {
    try_mount(native_port, &[], env)
        .await
        .unwrap_or_else(|why| panic!("the client did not mount: {why}"))
}

/// As [`start_mount`]; if the client ends instead, what it said.
async fn try_mount(
    native_port: u16,
    options: &[&str],
    env: &[(&str, String)],
) -> Result<ClientMount, String> {
    let client = super::multi_node_admin::find_kiseki_client().expect(
        "kiseki-client not found: `cargo build -p kiseki-client --features fuse,native \
         --bin kiseki-client`, or set KISEKI_CLIENT_BIN",
    );
    let endpoint = format!("kiseki://127.0.0.1:{native_port}");
    let dir = tempfile::tempdir().expect("mountpoint");
    let at = dir.path().to_path_buf();
    let log = tempfile::tempfile().expect("client log");
    let process = std::process::Command::new(client)
        .args(["mount", "--endpoint", &endpoint, "--mountpoint"])
        .arg(&at)
        .args(options)
        .envs(env.iter().map(|(k, v)| (k, v)))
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
        unsent: None,
        certs: None,
        log,
    };
    let outside = device(at.parent().expect("parent"));
    let start = Instant::now();
    let dev = loop {
        let ended = m.process.try_wait().expect("client status");
        if ended.is_some() || start.elapsed() > Duration::from_secs(20) {
            return Err(format!("exit {ended:?}: {}", m.said()));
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
    Ok(m)
}

/// The node with TLS: a scenario's own, or the one that the scenarios of the
/// native gateway share.
fn tls_cluster(w: &KisekiWorld) -> &super::cluster_harness::ClusterHarness {
    let guard = w.cluster.cluster_guard.as_ref();
    let guard = guard.or(w.native.cluster_guard.as_ref());
    guard.expect("no cluster")
}

/// `tenant`'s certificate and key, in files of their own. The paths are the
/// CA's, the certificate's and the key's.
pub(super) fn certificate(w: &KisekiWorld, tenant: uuid::Uuid) -> (tempfile::TempDir, [String; 3]) {
    let certs = tls_cluster(w).mtls_certs().expect("a cluster that has TLS");
    let cert = certs.mint_kiseki_tenant_cert(&tenant.to_string());
    let dir = tempfile::tempdir().expect("certificate directory");
    let (cert_file, key_file) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert_file, cert.cert_pem).expect("certificate");
    std::fs::write(&key_file, cert.key_pem).expect("key");
    let paths = [certs.ca_path(), &cert_file, &key_file].map(|p| p.display().to_string());
    (dir, paths)
}

fn native_port(w: &KisekiWorld) -> u16 {
    tls_cluster(w).node(1).ports.native_tcp
}

/// Mount node 1 as `tenant`, with a certificate for it.
async fn mount_as(w: &KisekiWorld, tenant: uuid::Uuid) -> ClientMount {
    mount_bucket(w, 1, tenant, "default").await
}

/// Mount `bucket` from node `node` as `tenant`, with a certificate for it.
pub(super) async fn mount_bucket(
    w: &KisekiWorld,
    node: u64,
    tenant: uuid::Uuid,
    bucket: &str,
) -> ClientMount {
    let mounted = mount_showing(w, node, tenant, bucket, None).await;
    mounted.unwrap_or_else(|why| panic!("no mount over TLS: {why}"))
}

/// As [`mount_bucket`], with more options.
pub(super) async fn mount_with(
    w: &KisekiWorld,
    node: u64,
    tenant: uuid::Uuid,
    bucket: &str,
    options: &[&str],
) -> ClientMount {
    mount_with_env(w, node, tenant, bucket, options, &[]).await
}

/// As [`mount_with`], with more in its environment.
pub(super) async fn mount_with_env(
    w: &KisekiWorld,
    node: u64,
    tenant: uuid::Uuid,
    bucket: &str,
    options: &[&str],
    env: &[(&str, String)],
) -> ClientMount {
    let (dir, [ca, cert, key]) = certificate(w, tenant);
    let args = ["--ca", &ca, "--cert", &cert, "--key", &key];
    let args = [&args[..], &["--namespace", bucket], options].concat();
    let port = tls_cluster(w).node(node).ports.native_tcp;
    let mut all = vec![("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000".to_owned())];
    all.extend_from_slice(env);
    let mounted = try_mount(port, &args, &all).await;
    let mut mount = mounted.unwrap_or_else(|why| panic!("no mount of {bucket}: {why}"));
    mount.certs = Some(dir);
    mount
}

/// As [`mount_bucket`], and as whom the token in that file names; if the client ends
/// instead, what it said.
pub(super) async fn mount_showing(
    w: &KisekiWorld,
    node: u64,
    tenant: uuid::Uuid,
    bucket: &str,
    token: Option<&Path>,
) -> Result<ClientMount, String> {
    let (dir, [ca, cert, key]) = certificate(w, tenant);
    let args = ["--ca", &ca, "--cert", &cert, "--key", &key];
    let mut args = [&args[..], &["--namespace", bucket]].concat();
    if let Some(token) = token {
        args.extend(["--token-file", token.to_str().expect("a path")]);
    }
    let port = tls_cluster(w).node(node).ports.native_tcp;
    let env = [("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000".to_owned())];
    let mut mount = try_mount(port, &args, &env).await?;
    mount.certs = Some(dir);
    Ok(mount)
}

pub(super) const OWNER: uuid::Uuid = uuid::Uuid::from_u128(1);

#[given("a client mount with the certificate of the tenant that owns the bucket")]
async fn given_mount_over_tls(w: &mut KisekiWorld) {
    w.client_mounts = vec![mount_as(w, OWNER).await];
}

#[then("a client without a certificate cannot mount")]
async fn then_no_mount_in_the_clear(w: &mut KisekiWorld) {
    let mounted = try_mount(native_port(w), &[], &[]).await;
    let why = mounted
        .err()
        .expect("I-Auth1: mounted without a certificate");
    assert!(why.contains("native connect failed"), "{why}");
}

/// The server knows the client as that other tenant, and answers that there
/// is no such bucket. A mount as the owner would be told something else: the
/// certificate is not the owner's.
#[then("a client mount with another tenant's certificate finds no such bucket")]
async fn then_nothing_for_another_tenant(w: &mut KisekiWorld) {
    let m = mount_as(w, uuid::Uuid::from_u128(0xb0b)).await;
    let dir = m.dir.path().to_path_buf();
    let (names, read, made) = on_mount(move || {
        // The C library takes "no such directory" for the end of a listing.
        let names = std::fs::read_dir(&dir).map(|names| names.map(|n| n.is_ok()).collect());
        let read = std::fs::read(dir.join(NAME)).map(|_| ());
        let made = std::fs::File::create(dir.join("theirs")).map(|_| ());
        (names, read, made)
    })
    .await;
    let names: Vec<bool> = names.expect("the mount's root can be opened");
    assert!(
        names.is_empty(),
        "I-T1: listed for another tenant: {names:?}"
    );
    for told in [read, made] {
        let kind = told.as_ref().map_err(std::io::Error::kind);
        assert_eq!(kind, Err(std::io::ErrorKind::NotFound), "I-T1: {told:?}");
    }
}

#[given("a storage node with TLS that holds tenant keys for 5 seconds and caches no plaintext")]
async fn given_tls_node(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(super::mtls_certs::MtlsCerts::generate(&[1]));
    let env = [
        ("KISEKI_TENANT_KEY_TTL_SECS", "5"),
        ("KISEKI_DECRYPT_CACHE_TTL_MS", "0"),
    ];
    let env = env.map(|(k, v)| (k.to_owned(), v.to_owned())).to_vec();
    let cluster = super::cluster_harness::ClusterHarness::start_mtls_with(1, certs, env)
        .await
        .expect("start a node with TLS");
    let cluster = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(cluster.lock_owned().await);
}

#[given(
    regex = r"^a client mount over TLS that asks about the tenant's key every second and may be cut off for (\d+) seconds$"
)]
async fn given_client_mount_over_tls(w: &mut KisekiWorld, disconnect: u64) {
    let (dir, [ca, cert, key]) = certificate(w, OWNER);
    let env = [
        ("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000".to_owned()),
        ("KISEKI_MAX_DISCONNECT_SECONDS", disconnect.to_string()),
        ("KISEKI_CA_PATH", ca),
        ("KISEKI_CERT_PATH", cert),
        ("KISEKI_KEY_PATH", key),
    ];
    let mut mount = try_mount(native_port(w), &[], &env)
        .await
        .unwrap_or_else(|why| panic!("no mount over TLS: {why}"));
    mount.certs = Some(dir);
    w.client_mounts = vec![mount];
}

#[when("the tenant's keys are shredded at the cluster's keyserver")]
async fn when_shredded_at_the_cluster(w: &mut KisekiWorld) {
    shred(w, OWNER).await;
}

pub(super) async fn shred(w: &KisekiWorld, tenant: uuid::Uuid) {
    let keyserver = tls_cluster(w).keyserver();
    let shredded = keyserver.shred_tenant_keys(kiseki_common::ids::OrgId(tenant));
    shredded.await.expect("ShredTenantKeys");
}

#[given(
    regex = r"^a client mount that asks about the tenant's key every second and may be cut off for (\d+) seconds$"
)]
async fn given_client_mount(w: &mut KisekiWorld, disconnect: u64) {
    let env = [
        ("KISEKI_KEY_HEALTH_INTERVAL_MS", "1000".to_owned()),
        ("KISEKI_MAX_DISCONNECT_SECONDS", disconnect.to_string()),
    ];
    let port = w.server().ports.native_tcp;
    w.client_mounts = vec![start_mount(port, &env).await];
}

#[given("a client mount on the leader and another one on a follower")]
async fn given_two_mounts(w: &mut KisekiWorld) {
    let cluster = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let leader = cluster.leader_id().await.expect("no leader");
    let follower = (1..=3).find(|id| *id != leader).expect("no follower");
    let port = |id| cluster.node(id).ports.native_tcp;
    let (one, other) = (port(leader), port(follower));
    w.client_mounts = vec![start_mount(one, &[]).await, start_mount(other, &[]).await];
}

#[then(
    regex = r"^each of (\d+) contents of one file, stored in turn on the two mounts, is what the other one reads next$"
)]
async fn then_stored_is_read(w: &mut KisekiWorld, rounds: usize) {
    let dirs: Vec<PathBuf> = w
        .client_mounts
        .iter()
        .map(|m| m.dir.path().into())
        .collect();
    // No directory: the scenarios after this one share the cluster, and in a
    // bucket that ever had one a new name has to wait for the leader, which
    // some of them hold.
    let own = format!("two-mounts-{}-", uuid::Uuid::new_v4());
    on_mount(move || {
        let at = |mount: usize, name: &str| dirs[mount % 2].join(format!("{own}{name}"));
        for round in 0..rounds {
            // Of one length, and the reader's kernel has the one before: only
            // what the server says at the open tells them apart.
            let content = format!(
                "round {round:06} of {}",
                "x".repeat(round % 2 * 9000 + 9000)
            );
            let content = &content.as_bytes()[..9000];
            // In place, so that it stays one file.
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .open(at(round, "f"))
                .expect("open to write");
            std::io::Write::write_all(&mut f, content).expect("write");
            drop(f);
            let got = std::fs::read(at(round + 1, "f")).expect("read on the other mount");
            assert!(got == content, "I-V3: round {round} is not what is read");
            let again = std::fs::read(at(round, "f")).expect("read on the same mount");
            assert!(again == content, "I-V3: round {round}, its own writer");
        }
        std::fs::rename(at(1, "f"), at(1, "g")).expect("rename");
        assert!(!at(0, "f").exists(), "the old name is still there");
        assert!(at(0, "g").exists(), "the new name is not there");
        std::fs::remove_file(at(0, "g")).expect("remove");
        let left = std::fs::read_dir(&dirs[1]).expect("list");
        let names = left.map(|e| e.expect("list").file_name().into_string().expect("name"));
        let left: Vec<_> = names.filter(|n| n.starts_with(&own)).collect();
        assert!(left.is_empty(), "a removed file is still listed: {left:?}");
    })
    .await;
}

#[when("a program writes a file on the mount and reads it back")]
async fn when_program_writes(w: &mut KisekiWorld) {
    let path = mount(w).dir.path().join(NAME);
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
    let m = w.client_mounts.first_mut().expect("mount");
    (m.open, m.map) = (Some(file), Some(map));
}

#[when("it has written to another file that it has not synced")]
pub(super) async fn when_program_writes_on(w: &mut KisekiWorld) {
    let path = mount(w).dir.path().join("unsent");
    let program = on_mount(move || {
        // Not this process: each one that a step starts, of any scenario, has a copy of
        // its open files, and as it closes them the kernel has the client send what is
        // not sent. This program closes nothing until it is ended.
        let mut program = std::process::Command::new("sh")
            .args(["-c", "exec cat > \"$0\""])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("start a program");
        let input = program.stdin.as_mut().expect("its input");
        input.write_all(CONTENT).expect("write to the program");
        let start = Instant::now();
        while std::fs::metadata(&path).map_or(0, |m| m.len()) < CONTENT.len() as u64 {
            let waited = start.elapsed();
            assert!(waited < Duration::from_secs(30), "it writes nothing");
            std::thread::sleep(Duration::from_millis(50));
        }
        program
    })
    .await;
    w.client_mounts.first_mut().expect("mount").unsent = Some(program);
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
        std::fs::read(dir.join(NAME)).is_ok()
            || std::fs::read_dir(dir)
                .is_ok_and(|names| names.flatten().any(|n| n.file_name() == NAME))
    })
    .await;
    assert!(!left, "I-CC12: the mount still names or serves the file");
}

/// How often `process`, a child of this one, has each of `words` in the memory
/// that it can write to.
pub(super) fn in_memory(process: u32, words: [&[u8]; 2]) -> [usize; 2] {
    use std::os::unix::fs::FileExt as _;
    let maps = std::fs::read_to_string(format!("/proc/{process}/maps")).expect("client's maps");
    let memory = std::fs::File::open(format!("/proc/{process}/mem")).expect("client's memory");
    let (mut found, mut read) = ([0; 2], 0);
    for line in maps.lines() {
        let mut fields = line.split(' ');
        let (range, access) = (fields.next(), fields.next());
        let Some((from, to)) = range.and_then(|r| r.split_once('-')) else {
            continue;
        };
        if !access.is_some_and(|a| a.starts_with("rw")) {
            continue;
        }
        let address = |hex| u64::from_str_radix(hex, 16).expect("address");
        let (mut at, to) = (address(from), address(to));
        // In parts that overlap by a word. Untouched memory reads as zeros.
        let mut part = vec![0; 1 << 20];
        let mut guards = 0;
        while at < to {
            let len = usize::try_from(to - at).map_or(part.len(), |l| l.min(part.len()));
            let n = memory.read_at(&mut part[..len], at).unwrap_or(0);
            if n == 0 {
                // The guard page of a thread's stack, or freed since. More than
                // that would be memory that was not searched.
                at += 4096;
                guards += 1;
                if guards > 16 {
                    let now = std::fs::read_to_string(format!("/proc/{process}/maps"));
                    let now = now.expect("client's maps");
                    assert!(!now.lines().any(|l| l == line), "cannot be read: {line}");
                    break;
                }
                continue;
            }
            read += n;
            for (found, word) in found.iter_mut().zip(words) {
                *found += part[..n].windows(word.len()).filter(|w| w == &word).count();
            }
            // A word at the end of this part is found with the next one.
            at += n as u64;
            if n == len && at < to {
                at -= 64;
            }
        }
    }
    assert!(read > 1 << 20, "the client's memory cannot be read");
    found
}

/// The client's own memory, not what it answers: a buffer that was freed
/// without being overwritten still has what was in it.
#[then("the client's memory has neither the file's name nor its content")]
async fn then_not_in_memory(w: &mut KisekiWorld) {
    let client = mount(w).process.id();
    let start = Instant::now();
    loop {
        let found = on_mount(move || in_memory(client, [NAME.as_bytes(), CONTENT])).await;
        if found == [0, 0] {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "I-CC12: the client has the file's name {} times and its content {} times",
            found[0],
            found[1]
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[then("the client's memory has the file's name and the unsynced content")]
async fn then_in_memory(w: &mut KisekiWorld) {
    let client = mount(w).process.id();
    let found = on_mount(move || in_memory(client, [NAME.as_bytes(), CONTENT])).await;
    assert!(
        found.iter().all(|n| *n > 0),
        "the search does not find what must be there: {found:?}"
    );
}

#[then("the kernel has dropped the file's name")]
async fn then_name_dropped(w: &mut KisekiWorld) {
    let f = open_file(w);
    let start = Instant::now();
    loop {
        let link = format!("/proc/self/fd/{}", f.as_raw_fd());
        let shown = std::fs::read_link(link).expect("the open file's name");
        if shown.to_string_lossy().ends_with(" (deleted)") {
            return;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "I-CC12: the kernel still has the file under its name"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
