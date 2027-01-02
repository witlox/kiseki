//! D38b S3b (review F2): the startup peer verdicts are wired into the real
//! binary. Each case spawns `kiseki-server` and expects it to stop before
//! joining anything, with the verdict's own message in its output. Checking
//! the message, not only the exit status, keeps another refusal (mlock under
//! production, D26c-i) from passing for this one.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run the server with `env`, and return its combined output once it exits.
/// Panics if it is still running after 60 s: the verdict did not stop it.
fn exits_with(env: &[(&str, &str)]) -> String {
    exits_with_limits(env, "")
}

/// [`exits_with`], with shell `ulimit` settings applied before the server
/// starts (e.g. `ulimit -l 0`).
fn exits_with_limits(env: &[(&str, &str)], ulimits: &str) -> String {
    exits_on(&data_dir(), env, ulimits)
}

fn data_dir() -> tempfile::TempDir {
    let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
    tempfile::tempdir_in(base).expect("tempdir")
}

fn exits_on(dir: &tempfile::TempDir, env: &[(&str, &str)], ulimits: &str) -> String {
    let log = dir.path().join("out.log");
    let out = std::fs::File::create(&log).expect("log");
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(format!("{ulimits}\nexec \"$0\""))
        .arg(env!("CARGO_BIN_EXE_kiseki-server"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("KISEKI_DATA_DIR", dir.path())
        .env("KISEKI_ADVISORY_ADDR", "127.0.0.1:0")
        .env("KISEKI_DATA_ADDR", "127.0.0.1:0")
        .env("KISEKI_METRICS_ADDR", "127.0.0.1:0")
        .env("KISEKI_NODE_ID", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out.try_clone().expect("dup")))
        .stderr(Stdio::from(out));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn kiseki-server");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(st) = child.try_wait().expect("wait") {
            break st;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            let mut s = String::new();
            let _ = std::fs::File::open(&log).and_then(|mut f| f.read_to_string(&mut s));
            panic!("kiseki-server still running after 60 s; output:\n{s}");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut s = String::new();
    std::fs::File::open(&log)
        .and_then(|mut f| f.read_to_string(&mut s))
        .expect("read log");
    assert!(!status.success(), "exited cleanly ({status}); output:\n{s}");
    s
}

/// A node whose chunks are named with the other hash than this start would take: the setting got
/// lost, or the programs are of the other build.
#[test]
fn a_node_does_not_start_with_another_hash_for_its_chunks() {
    let other = if kiseki_crypto::approved::FIPS {
        "blake3"
    } else {
        "sha256"
    };
    let dir = data_dir();
    std::fs::write(dir.path().join("chunk-names"), other).expect("record");
    let out = exits_on(&dir, &[("KISEKI_PROFILE", "dev")], "");
    assert!(out.contains("would be stored again"), "{out}");
}

/// D32a, D39c: under production, voters listed by IP stop the node.
#[test]
fn production_refuses_ip_listed_voters_at_startup() {
    let out = exits_with(&[
        ("KISEKI_PROFILE", "production"),
        ("KISEKI_RAFT_PEERS", "1=10.0.0.1:9300,2=10.0.0.2:9300"),
    ]);
    assert!(
        out.contains("D32a") && out.contains("refused under the production profile"),
        "stopped for another reason:\n{out}"
    );
}

/// A production node without TLS stops before it joins any group: a cluster's
/// leader would refuse every audit forward (D39a), and S3 could not tell who
/// asks, on a single node too (ADR-058 D3).
#[test]
fn production_refuses_to_serve_without_tls_at_startup() {
    let peers = "1=n1.example.org:9300,2=n2.example.org:9300";
    for more in [&[("KISEKI_RAFT_PEERS", peers)][..], &[]] {
        let out = exits_with(&[&[("KISEKI_PROFILE", "production")], more].concat());
        assert!(
            out.contains("needs TLS") && out.contains("D39a"),
            "{more:?}: stopped for another reason:\n{out}"
        );
        assert!(
            !out.contains("control-plane Raft group: up"),
            "{more:?}: it joined a group first:\n{out}"
        );
    }
}

/// S3a review F3: a malformed entry stops the node in every profile, where
/// it used to be dropped and the node started with a smaller voter set.
#[test]
fn a_malformed_peer_entry_stops_the_node_in_dev() {
    let out = exits_with(&[
        ("KISEKI_PROFILE", "dev"),
        ("KISEKI_RAFT_PEERS", "1=n1.example:9300,n2.example:9300"),
    ]);
    assert!(
        out.contains("invalid KISEKI_RAFT_PEERS entry"),
        "stopped for another reason:\n{out}"
    );
}

/// The same for the lists that stand beside it: an entry that was dropped left
/// one node out, and only its clients or its repairs would have noticed.
#[test]
fn a_malformed_entry_in_any_other_list_of_nodes_stops_the_node() {
    for name in [
        "KISEKI_MGMT_PEERS",
        "KISEKI_FABRIC_PEERS",
        "KISEKI_DS_PEERS",
    ] {
        let out = exits_with(&[
            ("KISEKI_PROFILE", "dev"),
            (name, "1=n1.example:9100,n2.example:9100"),
        ]);
        assert!(
            out.contains(&format!("invalid {name} entry")),
            "{name}: stopped for another reason:\n{out}"
        );
    }
}

/// A misspelt node id made a cluster of one node of it.
#[test]
fn a_node_id_that_cannot_be_read_stops_the_node() {
    let out = exits_with(&[("KISEKI_PROFILE", "dev"), ("KISEKI_NODE_ID", "node2")]);
    assert!(out.contains("invalid KISEKI_NODE_ID"), "{out}");
}

/// The switch that opens the admin routes to everybody is for development.
#[test]
fn production_refuses_open_admin_routes_at_startup() {
    let out = exits_with(&[
        ("KISEKI_PROFILE", "production"),
        ("KISEKI_ADMIN_AUTH_DISABLED", "true"),
    ]);
    assert!(
        out.contains("KISEKI_ADMIN_AUTH_DISABLED=true is refused"),
        "{out}"
    );
}

/// 2d-3c review F7: a node whose stored audit membership differs from its
/// configured peers says so at startup (it would refuse under production).
/// The data directory is seeded with a three-voter audit group; the node is
/// then started single-node in dev.
#[test]
fn a_changed_audit_membership_is_reported_at_startup() {
    let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
    let dir = tempfile::tempdir_in(base).expect("tempdir");
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        // It begins only when the others have answered.
        let free: Vec<_> = (0..3)
            .map(|_| std::net::TcpListener::bind("127.0.0.1:0").expect("a port"))
            .collect();
        let addrs = free
            .iter()
            .map(|l| l.local_addr().expect("an address").to_string());
        let three: std::collections::BTreeMap<u64, String> = (1..).zip(addrs).collect();
        drop(free);
        let mut stores = Vec::new();
        for (id, dir) in [(2, None), (3, None), (1, Some(dir.path()))] {
            let store = kiseki_audit::raft::OpenRaftAuditStore::new(id, &three, dir);
            let store = store.await.expect("seed the audit group");
            drop(store.spawn_rpc_server(three[&id].clone()));
            stores.push(store);
        }
        while stores[2].voters().len() < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    drop(rt);

    let log = dir.path().join("out.log");
    let out = std::fs::File::create(&log).expect("log");
    let mut child = Command::new(env!("CARGO_BIN_EXE_kiseki-server"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("KISEKI_DATA_DIR", dir.path())
        .env("KISEKI_ADVISORY_ADDR", "127.0.0.1:0")
        .env("KISEKI_DATA_ADDR", "127.0.0.1:0")
        .env("KISEKI_METRICS_ADDR", "127.0.0.1:0")
        .env("KISEKI_NODE_ID", "1")
        .env("KISEKI_PROFILE", "dev")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out.try_clone().expect("dup")))
        .stderr(Stdio::from(out))
        .spawn()
        .expect("spawn kiseki-server");
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut s = String::new();
    let found = loop {
        s.clear();
        let _ = std::fs::File::open(&log).and_then(|mut f| f.read_to_string(&mut s));
        if s.contains("differ from the configured") {
            break true;
        }
        if Instant::now() > deadline || child.try_wait().ok().flatten().is_some() {
            break false;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.kill();
    let _ = child.wait();
    assert!(found, "no membership warning; output:\n{s}");
}

/// D26c-i, `I-O3`: under production a node that cannot lock key memory
/// does not start. Run with `RLIMIT_MEMLOCK` at zero; the refusal must be
/// the lock verdict's own, not another one (review of PR #502: no test
/// covered this call site).
#[test]
fn production_refuses_to_start_when_key_memory_cannot_be_locked() {
    let out = exits_with_limits(
        &[("KISEKI_PROFILE", "production")],
        "ulimit -l 0 || exit 99",
    );
    assert!(
        out.contains("key material cannot be locked in memory"),
        "stopped for another reason:\n{out}"
    );
}
