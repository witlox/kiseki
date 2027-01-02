#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! GH #109 phases 2 and 3: the `kiseki-keyserver` binary, run as a
//! process.
//!
//! - It serves `KeyManagerService` over mTLS only: a client without a
//!   certificate, and a plaintext client, are refused.
//! - It delivers the master key only to storage nodes (`fabric` role),
//!   rotates only for keyservers, and refuses tenants and role-less
//!   certificates (ADR-007 amendment 2026-12-16).
//! - It refuses to start without TLS material, or with a certificate that
//!   does not name it a keyserver.
//! - Restarted on the same data dir, it delivers the same key bytes.

use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kiseki_keymanager::keyserver_client::{fetch_current_master_key, KeyserverClientConfig};
use kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient;
use kiseki_proto::v1::{
    CurrentEpochRequest, FetchMasterKeyRequest, KeyEpoch, RotateSystemKeyRequest,
};
use kiseki_transport::roles::{ROLE_FABRIC, ROLE_KEYSERVER};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tonic::Code;

mod common;
use common::{crl_pem, member_cert, role_cert, role_cert_with_serial, test_ca, TestCa};

const BIN: &str = env!("CARGO_BIN_EXE_kiseki-keyserver");

/// A port that is free now and that the kernel will not hand to anyone
/// else before the keyserver binds it.
///
/// `bind(0)` draws from the ephemeral range (Linux: 32768-60999), the
/// same range outbound connections take their source ports from. Under a
/// loaded Tier 1 run another connection took a released port in the
/// second before the keyserver bound it (2026-12-20: "bind
/// 127.0.0.1:41051: Address already in use", the keyserver exited 1 and
/// the test timed out at 60 s). A port below the range is never chosen by
/// the kernel, so only another test choosing the same number could take
/// it. nextest runs each test as a process, and those that run beside each
/// other begin in different blocks. (Until 2026-12-26 they jumped about in
/// the whole range, and could meet: port 24915 was taken when the keyserver
/// bound it.) Ports already bound are skipped.
fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU32, Ordering};
    const LOW: u32 = 20_000;
    const SPAN: u32 = 12_000; // 20000..32000, below 32768
    const BLOCK: u32 = 16;
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let first = std::process::id() % (SPAN / BLOCK) * BLOCK;
    for _ in 0..SPAN {
        let port = LOW + (first + NEXT.fetch_add(1, Ordering::Relaxed)) % SPAN;
        let port = u16::try_from(port).expect("below 32768");
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port in {LOW}..{}", LOW + SPAN);
}

/// Kill the child on drop so a failed assertion leaves no process.
struct Keyserver(Child);

impl Drop for Keyserver {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Write the CA and the keyserver's certificate into `dir`, returning
/// the env the binary needs.
fn tls_env(dir: &Path, ca: &TestCa, cert: &str, key: &str) -> Vec<(String, String)> {
    for (name, body) in [
        ("ca.pem", ca.pem.as_str()),
        ("ks.pem", cert),
        ("ks.key", key),
    ] {
        std::fs::write(dir.join(name), body).unwrap();
    }
    vec![
        (
            "KISEKI_CA_PATH".into(),
            dir.join("ca.pem").display().to_string(),
        ),
        (
            "KISEKI_CERT_PATH".into(),
            dir.join("ks.pem").display().to_string(),
        ),
        (
            "KISEKI_KEY_PATH".into(),
            dir.join("ks.key").display().to_string(),
        ),
    ]
}

fn spawn(data_dir: &Path, grpc_port: u16, extra: &[(String, String)]) -> Keyserver {
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .env("KISEKI_KEYSERVER_NODE_ID", "1")
        .env(
            "KISEKI_KEYSERVER_GRPC_ADDR",
            format!("127.0.0.1:{grpc_port}"),
        )
        .env("KISEKI_DATA_DIR", data_dir)
        .env("RUST_LOG", "warn")
        // Test keyservers run the test profile; a test that needs
        // production passes `KISEKI_PROFILE` in `extra`, which wins.
        .env("KISEKI_PROFILE", "test");
    // stdout and stderr go to one file beside the data dir, so a
    // keyserver that dies before it listens can say why (see `diagnose`).
    // Both: `tracing_subscriber::fmt()` writes to stdout, so the binary's
    // "refusing to start" / "stopped" errors never reached stderr. The
    // 2026-12-19 occurrence found the process gone with stderr empty.
    std::fs::create_dir_all(data_dir).unwrap();
    let stderr_path = data_dir.with_extension("stderr");
    let out = std::fs::File::create(&stderr_path).unwrap();
    cmd.stdout(Stdio::from(out.try_clone().unwrap()));
    cmd.stderr(out);
    for (k, v) in extra {
        cmd.env(k, v);
    }
    let child = cmd.spawn().unwrap();
    SPAWNED
        .lock()
        .unwrap()
        .insert(grpc_port, (child.id(), stderr_path));
    Keyserver(child)
}

/// Port → (pid, stderr file) of every keyserver this binary spawned.
static SPAWNED: std::sync::Mutex<std::collections::BTreeMap<u16, (u32, std::path::PathBuf)>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Whether the keyserver on `port` is still running, and what it wrote
/// to stderr. Before 2026-12-19 a keyserver that never listened left only
/// "did not accept an mTLS connection within 60s".
fn diagnose(port: u16) -> String {
    let Some((pid, path)) = SPAWNED.lock().unwrap().get(&port).cloned() else {
        return format!("no keyserver was spawned on port {port}");
    };
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    let alive = !stat.is_empty() && !stat.contains(") Z ") && !stat.contains(") X ");
    // An unreaped child stays a zombie until `Keyserver` drops; field 52
    // of its stat is the wait status (proc(5)): exit code << 8, or the
    // signal in the low bits.
    let wait_status = stat
        .rsplit(") ")
        .next()
        .and_then(|rest| rest.split_whitespace().nth(49))
        .and_then(|f| f.parse::<i32>().ok());
    let how = match (alive, wait_status) {
        (true, _) => "running".to_owned(),
        (false, Some(w)) if w.trailing_zeros() >= 7 => {
            format!("gone, exit code {}", (w >> 8) & 0xff)
        }
        (false, Some(w)) => format!("gone, killed by signal {}", w & 0x7f),
        (false, None) => "gone".to_owned(),
    };
    let output = std::fs::read_to_string(&path).unwrap_or_default();
    format!("keyserver pid {pid} on port {port} is {how}; output:\n{output}")
}

/// An mTLS client presenting a certificate with `role` (or none).
async fn client(
    ca: &TestCa,
    port: u16,
    id: &str,
    role: Option<&str>,
) -> KeyManagerServiceClient<Channel> {
    client_as(ca, port, role_cert(ca, id, role)).await
}

/// A cluster admin's client (`OU=admin`, no cluster role).
async fn admin_client(ca: &TestCa, port: u16) -> KeyManagerServiceClient<Channel> {
    client_as(ca, port, common::admin_cert(ca, "ops")).await
}

async fn client_as(
    ca: &TestCa,
    port: u16,
    (cert, key): (String, String),
) -> KeyManagerServiceClient<Channel> {
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(&ca.pem))
        .identity(Identity::from_pem(cert, key))
        .domain_name("localhost");
    let endpoint = Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_timeout(Duration::from_secs(2));
    // 60 s: a three-keyserver start under the full Tier 1 load once took
    // over 20 s; alone it takes under 1 s (2026-12-19).
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(ch) = endpoint.connect().await {
            return KeyManagerServiceClient::new(ch);
        }
        assert!(
            Instant::now() < deadline,
            "keyserver did not accept an mTLS connection within 60s: {}",
            diagnose(port)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A storage-node client, once the keyserver answers `CurrentEpoch`.
async fn node_client(ca: &TestCa, port: u16) -> KeyManagerServiceClient<Channel> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let mut c = client(ca, port, "node-1", Some(ROLE_FABRIC)).await;
        if c.current_epoch(CurrentEpochRequest {}).await.is_ok() {
            return c;
        }
        assert!(
            Instant::now() < deadline,
            "keyserver did not serve a storage node within 20s"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn current_epoch(c: &mut KeyManagerServiceClient<Channel>) -> u64 {
    c.current_epoch(CurrentEpochRequest {})
        .await
        .unwrap()
        .into_inner()
        .current
        .unwrap()
        .value
}

fn fetch(epoch: u64) -> FetchMasterKeyRequest {
    FetchMasterKeyRequest {
        epoch: Some(KeyEpoch { value: epoch }),
    }
}

fn rotate() -> RotateSystemKeyRequest {
    RotateSystemKeyRequest {
        triggered_by: "keyserver_binary test".into(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyserver_delivers_keys_to_storage_nodes_only_over_mtls() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let data = dir.path().join("data");
    let port = free_port();

    let key1 = {
        let _ks = spawn(&data, port, &env);
        let mut node = node_client(&ca, port).await;
        assert_eq!(current_epoch(&mut node).await, 1);

        // A storage node receives the epoch key.
        let k1 = node.fetch_master_key(fetch(1)).await.unwrap().into_inner();
        assert_eq!(k1.key_material.len(), 32, "no key material delivered");
        assert_eq!(k1.epoch.unwrap().value, 1);

        // A machine does not rotate, not even another keyserver (D26a): a
        // cluster admin does, and says why.
        let err = node.rotate_system_key(rotate()).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "a storage node rotated");
        let mut ks = client(&ca, port, "ks-2", Some(ROLE_KEYSERVER)).await;
        let err = ks.rotate_system_key(rotate()).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "a keyserver rotated");
        let mut admin = admin_client(&ca, port).await;
        let unexplained = RotateSystemKeyRequest {
            triggered_by: " ".into(),
        };
        let err = admin.rotate_system_key(unexplained).await.unwrap_err();
        assert_eq!(
            err.code(),
            Code::InvalidArgument,
            "rotated without a reason"
        );
        assert_eq!(current_epoch(&mut node).await, 1);
        let answer = admin.rotate_system_key(rotate()).await.unwrap();
        assert_eq!(answer.into_inner().new_epoch.unwrap().value, 2);
        let err = admin.fetch_master_key(fetch(1)).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "an admin fetched");
        let err = ks.fetch_master_key(fetch(1)).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "a keyserver fetched");
        assert_eq!(current_epoch(&mut node).await, 2);
        let k2 = node.fetch_master_key(fetch(2)).await.unwrap().into_inner();
        assert_ne!(k2.key_material, k1.key_material, "rotation reused the key");

        // A tenant certificate and a role-less one get nothing.
        for (id, role) in [
            ("00000000-0000-0000-0000-000000000001", Some("org")),
            ("anon-1", None),
        ] {
            let mut c = client(&ca, port, id, role).await;
            let err = c.fetch_master_key(fetch(1)).await.unwrap_err();
            assert_eq!(
                err.code(),
                Code::PermissionDenied,
                "a {role:?} certificate fetched the key"
            );
        }

        // No client certificate at all: the handshake or the call fails.
        let no_cert = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&ca.pem))
            .domain_name("localhost");
        let anon = Channel::from_shared(format!("https://127.0.0.1:{port}"))
            .unwrap()
            .tls_config(no_cert)
            .unwrap()
            .connect_timeout(Duration::from_secs(2));
        let refused = match anon.connect().await {
            Err(_) => true,
            Ok(ch) => KeyManagerServiceClient::new(ch)
                .fetch_master_key(fetch(1))
                .await
                .is_err(),
        };
        assert!(refused, "a client without a certificate was served");

        // Plaintext gRPC fails as well.
        let plain = Channel::from_shared(format!("http://127.0.0.1:{port}"))
            .unwrap()
            .connect_timeout(Duration::from_secs(2));
        let refused = match plain.connect().await {
            Err(_) => true,
            Ok(ch) => KeyManagerServiceClient::new(ch)
                .fetch_master_key(fetch(1))
                .await
                .is_err(),
        };
        assert!(refused, "a plaintext client was served");
        k1.key_material
    };

    // Restart on the same data dir: epoch 2 is current and epoch 1's
    // key is byte-identical.
    let _ks = spawn(&data, port, &env);
    let mut node = node_client(&ca, port).await;
    assert_eq!(current_epoch(&mut node).await, 2, "epochs lost on restart");
    let again = node.fetch_master_key(fetch(1)).await.unwrap().into_inner();
    assert_eq!(again.key_material, key1, "epoch 1's key changed on restart");
}

/// I-Auth1 (GH #339): the keyserver's gRPC listener, which delivers the
/// master key, checks `KISEKI_CRL_PATH`. Before, tonic's own TLS config
/// took no CRL, so the CRL reached the key-group Raft listener only and a
/// revoked storage-node certificate could still fetch the key.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyserver_grpc_refuses_a_storage_node_certificate_its_crl_revokes() {
    const REVOKED: u64 = 4242;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    let crl = dir.path().join("revoked.crl.pem");
    std::fs::write(&crl, crl_pem(&ca, &[REVOKED])).unwrap();
    env.push(("KISEKI_CRL_PATH".into(), crl.display().to_string()));
    let port = free_port();
    let _ks = spawn(&dir.path().join("data"), port, &env);

    // The unrevoked storage node is served, so the listener is up and
    // the refusal below is about revocation.
    let mut node = node_client(&ca, port).await;
    let k = node.fetch_master_key(fetch(1)).await.unwrap().into_inner();
    assert_eq!(k.key_material.len(), 32, "no key material delivered");

    let (rcert, rkey) = role_cert_with_serial(&ca, "node-2", ROLE_FABRIC, REVOKED);
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(&ca.pem))
        .identity(Identity::from_pem(rcert, rkey))
        .domain_name("localhost");
    let endpoint = Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_timeout(Duration::from_secs(2))
        .timeout(Duration::from_secs(5));
    for attempt in 0..3 {
        if let Ok(ch) = endpoint.connect().await {
            let r = KeyManagerServiceClient::new(ch)
                .fetch_master_key(fetch(1))
                .await;
            assert!(
                r.is_err(),
                "I-Auth1: attempt {attempt}: the keyserver delivered the master key to a \
                 certificate its CRL revokes"
            );
        }
    }
}

fn exits_nonzero(mut ks: Keyserver, why: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = ks.0.try_wait().unwrap() {
            break s;
        }
        assert!(Instant::now() < deadline, "keyserver kept running {why}");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "keyserver exited 0 {why}");
}

/// What the keyserver on `data` wrote before it exited.
fn output_of(data: &Path) -> String {
    std::fs::read_to_string(data.with_extension("stderr")).unwrap_or_default()
}

/// A storage node's management address that serves nothing: enough for
/// the production profile to accept the configuration.
fn audit_addr() -> (String, String) {
    (
        "KISEKI_KEYSERVER_AUDIT_ADDRS".into(),
        format!("localhost:{}", free_port()),
    )
}

/// I-A7: a keyserver that cannot record a key operation does not perform
/// it. The audit address here is a storage node's port that does not serve
/// the admin service, so no record can commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_key_is_rotated_or_shredded_when_it_cannot_be_recorded() {
    use common::{admin_cert, tenant_cert};
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    use kiseki_proto::v1::{
        OrgId as ProtoOrgId, ProposeTenantShredRequest, ShredTenantKeysRequest,
    };

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");

    // A storage node by certificate, serving some other gRPC service.
    let (cert, key) = role_cert(&ca, "node-1", Some(ROLE_FABRIC));
    let audit_port = free_port();
    let other = std::sync::Arc::new(
        kiseki_keymanager::OpenRaftKeyStore::new(1, &std::collections::BTreeMap::new(), None, None)
            .await
            .unwrap(),
    );
    let node = tonic::transport::Server::builder()
        .tls_config(
            tonic::transport::ServerTlsConfig::new()
                .identity(Identity::from_pem(&cert, &key))
                .client_ca_root(Certificate::from_pem(&ca.pem)),
        )
        .unwrap()
        .add_service(
            kiseki_proto::v1::key_manager_service_server::KeyManagerServiceServer::new(
                kiseki_keymanager::grpc::KeyManagerGrpc::new(other),
            ),
        )
        .serve(format!("127.0.0.1:{audit_port}").parse().unwrap());
    let node = tokio::spawn(node);

    let (cert, key) = member_cert(&ca, "ks-1");
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    env.push((
        "KISEKI_KEYSERVER_AUDIT_ADDRS".into(),
        format!("localhost:{audit_port}"),
    ));
    let port = free_port();
    let _ks = spawn(&dir.path().join("data"), port, &env);
    let mut storage = node_client(&ca, port).await;

    // Handing out keys needs no record, so a storage node can still boot.
    let tenant = uuid::Uuid::from_u128(0xa7);
    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let ensure = || ensure_tenant_keys(&cfg, kiseki_common::ids::OrgId(tenant));
    let before = *ensure().await.unwrap().current_kek();

    let mut ops = admin_client(&ca, port).await;
    let err = ops.rotate_system_key(rotate()).await.unwrap_err();
    assert_eq!(err.code(), Code::Unavailable, "{err:?}");
    assert!(err.message().contains("was not attempted"), "{err:?}");
    assert_eq!(current_epoch(&mut storage).await, 1, "rotated unrecorded");
    let retire = kiseki_proto::v1::RetireSystemKeysRequest {
        up_to: 0,
        reason: "lost".into(),
    };
    let err = ops.retire_system_keys(retire).await.unwrap_err();
    assert!(err.message().contains("was not attempted"), "{err:?}");

    let id = || {
        Some(ProtoOrgId {
            value: tenant.to_string(),
        })
    };
    let mut admin = tenant_store_client(&ca, port, tenant_cert(&ca, tenant)).await;
    let err = admin
        .shred_tenant_keys(ShredTenantKeysRequest {
            tenant_id: id(),
            force_without_hold_check: true,
            reason: "closed".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unavailable, "{err:?}");
    assert_eq!(
        *ensure().await.expect("shredded unrecorded").current_kek(),
        before
    );

    let err = admin
        .rotate_tenant_key(kiseki_proto::v1::RotateTenantKeyRequest {
            tenant_id: id(),
            reason: "quarterly".into(),
        })
        .await
        .unwrap_err();
    assert!(err.message().contains("was not attempted"), "{err:?}");
    assert_eq!(ensure().await.unwrap().current_epoch(), 1);

    let mut alice = tenant_store_client(&ca, port, admin_cert(&ca, "alice")).await;
    let err = alice
        .propose_tenant_shred(ProposeTenantShredRequest {
            tenant_id: id(),
            reason: "incident 7".into(),
            force_without_hold_check: false,
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::Unavailable, "{err:?}");
    node.abort();
}

/// I-A7: a storage node's own handler never rotates. It would mint an
/// epoch the key group does not have, recorded nowhere.
#[tokio::test]
async fn a_storage_nodes_handler_does_not_rotate_the_system_key() {
    use kiseki_keymanager::KeyManagerOps;
    use kiseki_proto::v1::key_manager_service_server::KeyManagerService;
    let store = std::sync::Arc::new(
        kiseki_keymanager::OpenRaftKeyStore::new(1, &std::collections::BTreeMap::new(), None, None)
            .await
            .unwrap(),
    );
    let before = store.current_epoch().await.unwrap();
    let err = kiseki_keymanager::grpc::KeyManagerGrpc::new(std::sync::Arc::clone(&store))
        .rotate_system_key(tonic::Request::new(rotate()))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(store.current_epoch().await.unwrap(), before);
}

/// ADR-057 §3: a production keyserver with nowhere to record key
/// operations refuses to start, and says which setting is missing.
#[test]
fn a_production_keyserver_without_an_audit_address_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    env.push(("KISEKI_PROFILE".into(), "production".into()));
    let data = dir.path().join("data");
    exits_nonzero(spawn(&data, free_port(), &env), "with no audit address");
    let out = output_of(&data);
    assert!(out.contains("KISEKI_KEYSERVER_AUDIT_ADDRS"), "{out}");
}

/// A member of a group of three whose Raft address is taken stops, and says
/// which address it is.
#[test]
fn a_keyserver_that_cannot_listen_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap().to_string();
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    let [two, three] = [free_port(), free_port()];
    let peers = format!("1={addr},2=127.0.0.1:{two},3=127.0.0.1:{three}");
    env.push(("KISEKI_KEYSERVER_PEERS".into(), peers));
    let data = dir.path().join("data");
    exits_nonzero(spawn(&data, free_port(), &env), "with its address taken");
    let out = output_of(&data);
    assert!(out.contains(&addr), "{out}");
}

#[test]
fn keyserver_refuses_to_start_without_tls_material() {
    let dir = tempfile::tempdir().unwrap();
    let ks = spawn(&dir.path().join("data"), free_port(), &[]);
    exits_nonzero(ks, "without TLS material");
}

/// D26a-iv (owner decision, 2026-12-19): under the production profile a
/// break-glass window below 24 h stops the keyserver; the same window runs
/// under the test profile (every other test here).
#[test]
fn keyserver_refuses_a_short_shred_window_under_production() {
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    env.push(("KISEKI_KEYSERVER_SHRED_WINDOW_SECS".into(), "3".into()));
    env.push(("KISEKI_PROFILE".into(), "production".into()));
    env.push(audit_addr());
    let data = dir.path().join("data");
    let ks = spawn(&data, free_port(), &env);
    exits_nonzero(ks, "with a 3 s window under the production profile");
    let out = output_of(&data);
    assert!(out.contains("KISEKI_KEYSERVER_SHRED_WINDOW_SECS"), "{out}");
}

/// D26c-ii (owner decision, 2026-12-19: the profile is per cluster): a key
/// group records its first leader's profile, and a member restarted under
/// another profile does not serve.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyserver_refuses_to_serve_a_key_group_of_another_profile() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let data = dir.path().join("data");
    {
        let port = free_port();
        let _ks = spawn(&data, port, &env);
        let _ = node_client(&ca, port).await;
    }
    // The same member, its group recorded as `test`, restarted as
    // production (default 24 h window, so only the profile differs).
    let mut prod = env.clone();
    prod.push(("KISEKI_PROFILE".into(), "production".into()));
    prod.push(audit_addr());
    let ks = spawn(&data, free_port(), &prod);
    exits_nonzero(ks, "under production in a key group recorded as test");
    let out = output_of(&data);
    assert!(out.contains("its key group's profile is test"), "{out}");
    // Under its group's profile it serves again, and tells storage nodes
    // the group's profile so they can refuse a key group of another.
    let port = free_port();
    let _ks = spawn(&data, port, &env);
    let mut node = node_client(&ca, port).await;
    let reported = node
        .current_epoch(CurrentEpochRequest {})
        .await
        .unwrap()
        .into_inner()
        .profile;
    assert_eq!(
        reported, "test",
        "CurrentEpoch does not report the key group's profile"
    );
}

#[test]
fn keyserver_refuses_a_certificate_without_the_keyserver_role() {
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = role_cert(&ca, "node-1", Some(ROLE_FABRIC));
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let ks = spawn(&dir.path().join("data"), free_port(), &env);
    exits_nonzero(ks, "with a storage-node certificate");
}

fn client_cfg(
    dir: &Path,
    ca: &TestCa,
    port: u16,
    id: &str,
    role: Option<&str>,
) -> KeyserverClientConfig {
    let (cert, key) = role_cert(ca, id, role);
    let (c, k) = (dir.join(format!("{id}.pem")), dir.join(format!("{id}.key")));
    std::fs::write(&c, cert).unwrap();
    std::fs::write(&k, key).unwrap();
    std::fs::write(dir.join("client-ca.pem"), &ca.pem).unwrap();
    KeyserverClientConfig {
        addrs: vec![format!("127.0.0.1:{port}")],
        ca_path: dir.join("client-ca.pem"),
        cert_path: c,
        key_path: k,
    }
}

/// The storage-node client gets the key the keyserver delivers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_client_fetches_the_current_key() {
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let port = free_port();
    let _ks = spawn(&dir.path().join("data"), port, &env);
    let mut node = node_client(&ca, port).await;
    let expected = node.fetch_master_key(fetch(1)).await.unwrap().into_inner();

    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let got = fetch_current_master_key(&cfg).await.unwrap();
    assert_eq!(got.epoch.0, 1);
    assert_eq!(got.material().as_slice(), expected.key_material.as_slice());
}

/// A keyserver in this process, with a group of its own that has `rotations` behind it.
async fn keyserver_after(ca: &TestCa, rotations: usize) -> u16 {
    use kiseki_keymanager::KeyManagerOps as _;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let alone = std::collections::BTreeMap::new();
    let store = kiseki_keymanager::OpenRaftKeyStore::new(1, &alone, None, None);
    let store = std::sync::Arc::new(store.await.unwrap());
    for _ in 0..rotations {
        store.rotate().await.unwrap();
    }
    let (cert, key) = member_cert(ca, "ks-1");
    let port = free_port();
    let tls = tonic::transport::ServerTlsConfig::new()
        .identity(Identity::from_pem(&cert, &key))
        .client_ca_root(Certificate::from_pem(&ca.pem));
    let audit = std::sync::Arc::new(kiseki_keymanager::key_audit::LogOnlyKeyAudit);
    let grpc = kiseki_keymanager::grpc::KeyManagerGrpc::delivering(store, audit);
    let server = tonic::transport::Server::builder()
        .tls_config(tls)
        .unwrap()
        .add_service(
            kiseki_proto::v1::key_manager_service_server::KeyManagerServiceServer::new(grpc),
        )
        .serve(format!("127.0.0.1:{port}").parse().unwrap());
    tokio::spawn(server);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    port
}

/// I-K6: the first keyserver that answers may be behind the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_takes_the_newest_answer_of_the_keyservers() {
    use kiseki_keymanager::keyserver_client::fetch_master_key_epochs;
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (behind, newest) = (keyserver_after(&ca, 0).await, keyserver_after(&ca, 2).await);
    let mut cfg = client_cfg(dir.path(), &ca, behind, "node-9", Some(ROLE_FABRIC));
    let down = free_port();
    cfg.addrs
        .extend([newest, down].map(|p| format!("127.0.0.1:{p}")));
    let got = fetch_master_key_epochs(&cfg, &[]).await.unwrap();
    assert_eq!(got.current.0, 3);
    assert_eq!(got.fetched.len(), 3, "its keys come with it");
    let check = |k| kiseki_crypto::hkdf::master_key_check(k).unwrap().to_vec();
    let of_keys: Vec<_> = got.fetched.iter().map(|k| (k.epoch, check(k))).collect();
    assert_eq!(got.checks, of_keys, "and which keys they are (I-K6)");
    // One is enough.
    cfg.addrs.remove(1);
    let got = fetch_master_key_epochs(&cfg, &[]).await.unwrap();
    assert_eq!(got.current.0, 1);
}

/// ADR-003 Rev 3: a cluster admin asks that the old epochs are retired, and the
/// storage nodes hear of it with their next question, until it is cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_hears_which_epochs_are_being_retired() {
    use kiseki_keymanager::keyserver_client::{
        fetch_master_key_epochs, report_retirement, Retiring,
    };
    use kiseki_proto::v1::{
        CancelRetirementRequest, CurrentEpochRequest, ReportRetirementRequest,
        RetireSystemKeysRequest,
    };
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let port = keyserver_after(&ca, 2).await;
    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let heard = || async { fetch_master_key_epochs(&cfg, &[]).await.unwrap().retiring };
    assert_eq!(heard().await, None);

    let up_to = |up_to, reason: &str| RetireSystemKeysRequest {
        up_to,
        reason: reason.into(),
    };
    let mut node = node_client(&ca, port).await;
    let err = node.retire_system_keys(up_to(2, "lost")).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
    let mut admin = admin_client(&ca, port).await;
    let err = admin.retire_system_keys(up_to(2, " ")).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    let err = admin
        .retire_system_keys(up_to(3, "lost"))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{err:?}");
    assert_eq!(heard().await, None);

    let answer = admin.retire_system_keys(up_to(2, "lost")).await.unwrap();
    let id = answer.into_inner().retirement.unwrap().id;
    let retiring = Retiring {
        id: uuid::Uuid::from_slice(&id).unwrap(),
        up_to: kiseki_common::tenancy::KeyEpoch(2),
    };
    assert_eq!(heard().await, Some(retiring));

    // What the storage nodes have is theirs to say, and whoever asks is told.
    let mut asks = node_client(&ca, port).await;
    let mut shown = async || {
        let answer = asks.current_epoch(CurrentEpochRequest {}).await.unwrap();
        let shown = answer.into_inner().retirement.unwrap();
        let quiet = shown.quiet_since_ms > 0 && shown.quiet_last_ms > 0;
        (quiet, shown.through)
    };
    let said = ReportRetirementRequest {
        id: id.clone(),
        has_nothing: true,
    };
    let err = admin.report_retirement(said).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
    assert_eq!(shown().await, (false, false));
    report_retirement(&cfg, retiring.id, true).await.unwrap();
    // Seven days are not over.
    assert_eq!(shown().await, (true, false));
    report_retirement(&cfg, retiring.id, false).await.unwrap();
    assert_eq!(shown().await, (false, false));
    let another = report_retirement(&cfg, uuid::Uuid::from_u128(1), true).await;
    assert!(another.unwrap_err().contains("no retirement"));

    let cancel = CancelRetirementRequest {
        id,
        reason: "it was found".into(),
    };
    let err = node.cancel_retirement(cancel.clone()).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "{err:?}");
    assert_eq!(heard().await, Some(retiring));
    admin.cancel_retirement(cancel).await.unwrap();
    assert_eq!(heard().await, None);
}

/// A server whose certificate is a storage node's, not a keyserver's, is
/// refused even though the cluster CA signed it and it serves keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn node_client_refuses_a_server_that_is_not_a_keyserver() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let impostor = std::sync::Arc::new(
        kiseki_keymanager::OpenRaftKeyStore::new(1, &std::collections::BTreeMap::new(), None, None)
            .await
            .unwrap(),
    );
    let (cert, key) = role_cert(&ca, "node-2", Some(ROLE_FABRIC));
    let port = free_port();
    let tls = tonic::transport::ServerTlsConfig::new()
        .identity(Identity::from_pem(&cert, &key))
        .client_ca_root(Certificate::from_pem(&ca.pem));
    let server = tonic::transport::Server::builder()
        .tls_config(tls)
        .unwrap()
        .add_service(
            kiseki_proto::v1::key_manager_service_server::KeyManagerServiceServer::new(
                kiseki_keymanager::grpc::KeyManagerGrpc::delivering(
                    impostor,
                    std::sync::Arc::new(kiseki_keymanager::key_audit::LogOnlyKeyAudit),
                ),
            ),
        )
        .serve(format!("127.0.0.1:{port}").parse().unwrap());
    let handle = tokio::spawn(server);
    tokio::time::sleep(Duration::from_millis(300)).await;

    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let r = fetch_current_master_key(&cfg).await;
    handle.abort();
    assert!(r.is_err(), "the client accepted a key from a non-keyserver");
}

/// GH #332 phase 1: the keyserver delivers a tenant's Internal-mode keys
/// to storage nodes only, creates them once, and keeps them across a
/// restart; the node client assembles them and unwraps the root.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyserver_delivers_tenant_keys_to_storage_nodes_only() {
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    use kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient;
    use kiseki_proto::v1::{OrgId as ProtoOrgId, ShredTenantKeysRequest, TenantKeysRequest};

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let data = dir.path().join("data");
    let port = free_port();
    let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(0xabc));
    let req = || TenantKeysRequest {
        tenant_id: Some(ProtoOrgId {
            value: tenant.0.to_string(),
        }),
    };
    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));

    let (kek, root) = {
        let _ks = spawn(&data, port, &env);
        let _ = node_client(&ca, port).await; // up and serving
        let first = ensure_tenant_keys(&cfg, tenant).await.unwrap();
        let again = ensure_tenant_keys(&cfg, tenant).await.unwrap();
        assert_eq!(first.current_kek(), again.current_kek(), "ensure re-keyed");
        let root = *first.unwrap_root().unwrap();

        // Tenants, keyservers and role-less certificates get nothing.
        for (id, role) in [
            ("00000000-0000-0000-0000-000000000abc", Some("org")),
            ("ks-2", Some(ROLE_KEYSERVER)),
            ("anon-1", None),
        ] {
            let (c, k) = role_cert(&ca, id, role);
            let tls = ClientTlsConfig::new()
                .ca_certificate(Certificate::from_pem(&ca.pem))
                .identity(Identity::from_pem(c, k))
                .domain_name("localhost");
            let ch = Channel::from_shared(format!("https://127.0.0.1:{port}"))
                .unwrap()
                .tls_config(tls)
                .unwrap()
                .connect()
                .await
                .unwrap();
            let mut c = TenantKeyStoreServiceClient::new(ch);
            let shred = ShredTenantKeysRequest {
                tenant_id: req().tenant_id,
                ..Default::default()
            };
            for (rpc, err) in [
                ("fetch", c.fetch_tenant_keys(req()).await.unwrap_err()),
                ("ensure", c.ensure_tenant_keys(req()).await.unwrap_err()),
                ("shred", c.shred_tenant_keys(shred).await.unwrap_err()),
            ] {
                assert_eq!(
                    err.code(),
                    Code::PermissionDenied,
                    "a {role:?} certificate could {rpc} tenant keys"
                );
            }
        }
        (*first.current_kek(), root)
    };

    // Restart: the same KEK and root come back.
    let _ks = spawn(&data, port, &env);
    let _ = node_client(&ca, port).await;
    let back = ensure_tenant_keys(&cfg, tenant).await.unwrap();
    assert_eq!(*back.current_kek(), kek, "tenant KEK changed on restart");
    assert_eq!(
        *back.unwrap_root().unwrap(),
        root,
        "tenant root changed on restart"
    );
}

/// A keyserver of which one group has stopped destroys nothing any more and would answer from its
/// last state. So it ends. It also writes no core file, lets nobody else read its memory, and says
/// when it has its votes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keyserver_ends_when_one_of_its_groups_has_stopped() {
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    for (group, name) in [("keymanager", "system"), ("tenantkeys", "tenant")] {
        let dir = tempfile::tempdir().unwrap();
        let ca = test_ca("kiseki test cluster CA");
        let (cert, key) = member_cert(&ca, "ks-1");
        let mut env = tls_env(dir.path(), &ca, &cert, &key);
        env.push(("RUST_LOG".into(), "info".into()));
        let (data, port) = (dir.path().join("data"), free_port());
        let ks = spawn(&data, port, &env);
        let _ = node_client(&ca, port).await; // up and serving
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", ks.0.id())).unwrap();
        let core = limits.lines().find(|l| l.starts_with("Max core file size"));
        let core: Vec<&str> = core.unwrap().split_whitespace().collect();
        assert_eq!(core[4..6], ["0", "0"], "{core:?}");
        // Root may read every process.
        if std::fs::metadata("/proc/self").unwrap().uid() != 0 {
            let memory = std::fs::File::open(format!("/proc/{}/mem", ks.0.id()));
            let refused = memory.expect_err("its keys are in there (I-O7)");
            assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while !output_of(&data).contains("has a vote in both key groups") {
            assert!(Instant::now() < deadline, "{}", output_of(&data));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // A new secret has no place for its slot.
        let slots = data.join(format!("raft/{group}.slots"));
        std::fs::remove_dir_all(&slots).unwrap();
        std::fs::write(&slots, "").unwrap();
        let failed = if group == "keymanager" {
            let mut admin = admin_client(&ca, port).await;
            admin.rotate_system_key(rotate()).await.is_err()
        } else {
            let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
            let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(0xabc));
            ensure_tenant_keys(&cfg, tenant).await.is_err()
        };
        assert!(failed, "{group}");
        exits_nonzero(ks, "without one of its groups");
        let said = output_of(&data);
        let why = format!("the {name} key group has stopped");
        assert!(said.contains(&why), "{said}");
    }
}

/// Three keyserver processes run both groups on one Raft port each: they
/// agree on the system key, and a tenant's keys come from the leader and
/// outlive it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_keyservers_share_one_raft_port_for_both_groups() {
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let raft: Vec<u16> = (0..3).map(|_| free_port()).collect();
    let grpc: Vec<u16> = (0..3).map(|_| free_port()).collect();
    let peers = (1..=3)
        .map(|i| format!("{i}=127.0.0.1:{}", raft[i - 1]))
        .collect::<Vec<_>>()
        .join(",");
    let mut procs = Vec::new();
    for i in 1..=3usize {
        let d = dir.path().join(format!("ks{i}"));
        std::fs::create_dir_all(&d).unwrap();
        let (cert, key) = member_cert(&ca, &format!("ks-{i}"));
        let mut env = tls_env(&d, &ca, &cert, &key);
        env.push(("KISEKI_KEYSERVER_PEERS".into(), peers.clone()));
        env.push(("KISEKI_KEYSERVER_NODE_ID".into(), i.to_string()));
        procs.push(spawn(&d.join("data"), grpc[i - 1], &env));
    }

    // Another member may not have heard yet that a key is destroyed.
    let (system_key, refused) = first_key(&ca, &grpc).await;
    assert_eq!(refused, [kiseki_keymanager::grpc::NOT_LEADER; 2]);

    let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(0xdef));
    let all = KeyserverClientConfig {
        addrs: grpc.iter().map(|p| format!("127.0.0.1:{p}")).collect(),
        ..client_cfg(dir.path(), &ca, grpc[0], "node-9", Some(ROLE_FABRIC))
    };
    // Only the leader answers: a follower cannot tell that the tenant was
    // shredded a moment ago (I-K15, I-CC12).
    let served_by = async |among: &[u16]| {
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let mut served = Vec::new();
                for port in among {
                    let one = KeyserverClientConfig {
                        addrs: vec![format!("127.0.0.1:{port}")],
                        ..all.clone()
                    };
                    if let Ok(k) = ensure_tenant_keys(&one, tenant).await {
                        served.push((*port, k));
                    }
                }
                if !served.is_empty() {
                    return served;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("no keyserver served the tenant within 20s")
    };
    let mut first = served_by(&grpc).await;
    let (leader, created) = first.pop().unwrap();
    assert!(first.is_empty(), "a follower answered too");

    // An operator asks them in turn: exactly one rotates, and the others
    // say that they do not lead, which is what lets the operator go on.
    let mut rotated = 0;
    for port in &grpc {
        match admin_client(&ca, *port)
            .await
            .rotate_system_key(rotate())
            .await
        {
            Ok(_) => rotated += 1,
            Err(e) => assert_eq!(e.message(), kiseki_keymanager::grpc::NOT_LEADER),
        }
    }
    assert_eq!(rotated, 1, "one of three keyservers leads");

    // The keys are the group's: with the leader gone, another member serves
    // the same ones.
    procs.remove(grpc.iter().position(|p| *p == leader).unwrap());
    let rest: Vec<u16> = grpc.iter().copied().filter(|p| *p != leader).collect();
    let mut then = served_by(&rest).await;
    let (_, again) = then.pop().unwrap();
    assert!(then.is_empty(), "a follower answered too");
    assert_eq!(again.current_kek(), created.current_kek());
    assert_eq!(
        *again.unwrap_root().unwrap(),
        *created.unwrap_root().unwrap()
    );

    // I-K6: what the current epoch is, one member says for the group, and
    // only while it has a majority of it. A member alone may be behind.
    // The one that went may have led this group too.
    let deadline = Instant::now() + Duration::from_secs(20);
    let said = loop {
        let said = epochs_said(&ca, &rest).await;
        if !said.is_empty() || Instant::now() > deadline {
            break said;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(said, vec![2]);
    let (again, _) = first_key(&ca, &rest).await;
    assert_eq!(again, system_key, "keyservers disagree on the system key");
    procs.pop();
    assert_eq!(epochs_said(&ca, &rest[..1]).await, Vec::<u64>::new());
    drop(procs);
}

/// The system key's first epoch once one of these gives it out, and what the others say.
async fn first_key(ca: &TestCa, among: &[u16]) -> (Vec<u8>, Vec<String>) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (mut keys, mut refused) = (Vec::new(), Vec::new());
        for port in among {
            let mut node = client(ca, *port, "node-1", Some(ROLE_FABRIC)).await;
            match node.fetch_master_key(fetch(1)).await {
                Ok(k) => keys.push(k.into_inner().key_material),
                Err(e) => refused.push(e.message().to_owned()),
            }
        }
        if let [key] = &keys[..] {
            return (key.clone(), refused);
        }
        assert!(
            Instant::now() < deadline,
            "{} keys, {refused:?}",
            keys.len()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// What those say that say which epoch is current.
async fn epochs_said(ca: &TestCa, among: &[u16]) -> Vec<u64> {
    let mut said = Vec::new();
    for port in among {
        let mut c = client(ca, *port, "node-1", Some(ROLE_FABRIC)).await;
        if let Ok(r) = c.current_epoch(CurrentEpochRequest {}).await {
            said.push(r.into_inner().current.unwrap().value);
        }
    }
    said
}

/// A `TenantKeyStoreService` client presenting `(cert, key)`.
async fn tenant_store_client(
    ca: &TestCa,
    port: u16,
    (cert, key): (String, String),
) -> kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient<Channel> {
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(&ca.pem))
        .identity(Identity::from_pem(cert, key))
        .domain_name("localhost");
    let ch = Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect()
        .await
        .unwrap();
    kiseki_proto::v1::tenant_key_store_service_client::TenantKeyStoreServiceClient::new(ch)
}

/// Expect a D26a step refused with `FAILED_PRECONDITION`.
fn refused<T>(r: Result<tonic::Response<T>, tonic::Status>, why: &str) {
    let err = r.map(|_| ()).unwrap_err();
    assert_eq!(err.code(), Code::FailedPrecondition, "{why}: {err:?}");
}

/// D26a, end to end against the binary:
/// - no storage node, admin or other tenant may `ShredTenantKeys`; the
///   tenant may shred itself;
/// - a cluster admin's break-glass shred runs at once when the tenant
///   acknowledges it;
/// - without an answer it needs a second admin (not the proposer) and the
///   objection window, and is then a force override;
/// - an objection stops it for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(
    clippy::too_many_lines,
    reason = "one end-to-end walk through every D26a path on one keyserver process"
)]
async fn break_glass_shred_needs_the_tenant_or_a_second_admin_and_the_window() {
    use common::{admin_cert, tenant_cert, workload_cert};
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    use kiseki_proto::v1::{
        OrgId as ProtoOrgId, ProposeTenantShredRequest, RespondTenantShredRequest,
        ShredTenantKeysRequest, TenantShredRequestRef,
    };

    // Longer than the steps inside it take on a busy machine.
    const WINDOW_SECS: u64 = 8;
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let mut env = tls_env(dir.path(), &ca, &cert, &key);
    env.push((
        "KISEKI_KEYSERVER_SHRED_WINDOW_SECS".into(),
        WINDOW_SECS.to_string(),
    ));
    let port = free_port();
    let _ks = spawn(&dir.path().join("data"), port, &env);
    let _ = node_client(&ca, port).await;
    let node = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));

    let [t_a, t_b, t_c, t_d] = [0xa1_u128, 0xb2, 0xc3, 0xd4].map(uuid::Uuid::from_u128);
    for t in [t_a, t_b, t_c, t_d] {
        ensure_tenant_keys(&node, kiseki_common::ids::OrgId(t))
            .await
            .unwrap();
    }
    let org = |t: uuid::Uuid| {
        Some(ProtoOrgId {
            value: t.to_string(),
        })
    };
    // ADR-010 §3: this keyserver has no storage node to ask what has to be
    // retained, so a shred takes the override, said by everybody who agrees.
    let keys_req = |t| ShredTenantKeysRequest {
        tenant_id: org(t),
        force_without_hold_check: true,
        reason: "closed".into(),
    };
    let propose = |t, reason: &str| ProposeTenantShredRequest {
        tenant_id: org(t),
        reason: reason.into(),
        force_without_hold_check: true,
    };
    let rf = |id| TenantShredRequestRef {
        request_id: id,
        force_without_hold_check: true,
    };
    let respond = |id, acknowledge| RespondTenantShredRequest {
        request_id: id,
        acknowledge,
        force_without_hold_check: true,
    };
    let gone = |t: uuid::Uuid| {
        let node = node.clone();
        async move {
            matches!(
                ensure_tenant_keys(&node, kiseki_common::ids::OrgId(t)).await,
                Err(kiseki_keymanager::error::KeyManagerError::TenantShredded)
            )
        }
    };

    let mut alice = tenant_store_client(&ca, port, admin_cert(&ca, "alice")).await;
    let mut bob = tenant_store_client(&ca, port, admin_cert(&ca, "bob")).await;
    let mut ten_a = tenant_store_client(&ca, port, tenant_cert(&ca, t_a)).await;
    let mut ten_b = tenant_store_client(&ca, port, tenant_cert(&ca, t_b)).await;
    let mut ten_c = tenant_store_client(&ca, port, tenant_cert(&ca, t_c)).await;
    let mut ten_d = tenant_store_client(&ca, port, tenant_cert(&ca, t_d)).await;
    // D26a-ii: tenant A's workload, not its admin.
    let mut work_a = tenant_store_client(&ca, port, workload_cert(&ca, t_a)).await;
    let mut fabric =
        tenant_store_client(&ca, port, role_cert(&ca, "node-1", Some(ROLE_FABRIC))).await;

    // ShredTenantKeys: only the tenant itself.
    for (who, cl) in [
        ("a storage node", &mut fabric),
        ("a cluster admin", &mut alice),
        ("another tenant", &mut ten_b),
    ] {
        let err = cl.shred_tenant_keys(keys_req(t_a)).await.unwrap_err();
        assert_eq!(
            err.code(),
            Code::PermissionDenied,
            "{who} shredded tenant a"
        );
    }
    assert!(!gone(t_a).await);
    let mut plain = keys_req(t_d);
    plain.force_without_hold_check = false;
    refused(
        ten_d.shred_tenant_keys(plain).await,
        "shredded though nobody said what has to be retained",
    );
    let mut silent = keys_req(t_d);
    silent.reason = " ".into();
    let err = ten_d.shred_tenant_keys(silent).await.unwrap_err();
    assert_eq!(
        err.code(),
        Code::InvalidArgument,
        "an override for no reason"
    );
    assert!(!gone(t_d).await);
    ten_d.shred_tenant_keys(keys_req(t_d)).await.unwrap();
    assert!(gone(t_d).await, "the tenant could not shred itself");

    // Break-glass steps refuse the wrong certificates and a blank reason.
    for cl in [&mut fabric, &mut ten_a] {
        let err = cl
            .propose_tenant_shred(propose(t_a, "x"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied);
    }
    let err = alice
        .propose_tenant_shred(propose(t_a, "  "))
        .await
        .unwrap_err();
    assert_eq!(
        err.code(),
        Code::InvalidArgument,
        "a blank reason was accepted"
    );

    // Unanswered: a second admin and the window, then a force override.
    let proposal = alice
        .propose_tenant_shred(propose(t_a, "court order 17"))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(proposal.window_seconds, WINDOW_SECS);
    let id = proposal.request_id;
    refused(
        alice.execute_tenant_shred(rf(id)).await,
        "ran without approval",
    );
    refused(
        alice.approve_tenant_shred(rf(id)).await,
        "the proposer approved",
    );
    refused(
        ten_b.respond_tenant_shred(respond(id, true)).await,
        "another tenant acknowledged",
    );
    // D26a-ii: the tenant's workload may neither answer nor shred.
    let err = work_a
        .respond_tenant_shred(respond(id, true))
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "workload acknowledged");
    let err = work_a.shred_tenant_keys(keys_req(t_a)).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied, "workload shredded");
    let err = fabric.approve_tenant_shred(rf(id)).await.unwrap_err();
    assert_eq!(err.code(), Code::PermissionDenied);
    let mut unaware = rf(id);
    unaware.force_without_hold_check = false;
    refused(
        bob.approve_tenant_shred(unaware).await,
        "approved an override that the approver did not name",
    );
    bob.approve_tenant_shred(rf(id)).await.unwrap();
    refused(
        bob.execute_tenant_shred(rf(id)).await,
        "ran inside the window",
    );
    assert!(!gone(t_a).await);
    tokio::time::sleep(Duration::from_millis(WINDOW_SECS * 1000 + 300)).await;
    let ran = bob.execute_tenant_shred(rf(id)).await.unwrap().into_inner();
    assert!(!ran.acknowledged, "an unanswered shred is a force override");
    assert!(gone(t_a).await, "tenant a was not shredded");

    // An objection is final, even approved and past the window.
    let id = alice
        .propose_tenant_shred(propose(t_b, "suspected compromise"))
        .await
        .unwrap()
        .into_inner()
        .request_id;
    ten_b
        .respond_tenant_shred(respond(id, false))
        .await
        .unwrap();
    refused(
        ten_b.respond_tenant_shred(respond(id, true)).await,
        "an objection was turned into an acknowledgement",
    );
    bob.approve_tenant_shred(rf(id))
        .await
        .map(|_| ())
        .unwrap_err();
    tokio::time::sleep(Duration::from_millis(WINDOW_SECS * 1000 + 300)).await;
    refused(
        alice.execute_tenant_shred(rf(id)).await,
        "ran over an objection",
    );
    assert!(!gone(t_b).await, "tenant b was shredded over its objection");

    // Without the override it does not run, acknowledged or not, and only the
    // proposal can ask for it.
    let mut plain = propose(t_c, "offboarding");
    plain.force_without_hold_check = false;
    let id = alice.propose_tenant_shred(plain).await.unwrap();
    let id = id.into_inner().request_id;
    refused(
        ten_c.respond_tenant_shred(respond(id, true)).await,
        "an acknowledgement added the override",
    );
    let mut agreed = respond(id, true);
    agreed.force_without_hold_check = false;
    ten_c.respond_tenant_shred(agreed).await.unwrap();
    refused(
        alice.execute_tenant_shred(rf(id)).await,
        "ran though nobody said what has to be retained",
    );
    assert!(!gone(t_c).await);

    // Acknowledged: runs at once, no second admin.
    let id = alice
        .propose_tenant_shred(propose(t_c, "offboarding"))
        .await
        .unwrap()
        .into_inner()
        .request_id;
    ten_c.respond_tenant_shred(respond(id, true)).await.unwrap();
    let ran = alice
        .execute_tenant_shred(rf(id))
        .await
        .unwrap()
        .into_inner();
    assert!(ran.acknowledged);
    assert!(gone(t_c).await, "tenant c was not shredded");
}

/// ADR-028 "As built", P2 to P4: who may take which step towards a key of a tenant's own, and what
/// a storage node gets then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[allow(clippy::too_many_lines)] // each step, and who may not take it
async fn only_the_tenants_admin_decides_on_a_key_of_its_own() {
    use common::{admin_cert, tenant_cert, workload_cert};
    use kiseki_crypto::chunk_id::digest_of;
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    use kiseki_keymanager::own_key::Config;
    use kiseki_proto::v1 as pb;

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let port = free_port();
    let _ks = spawn(
        &dir.path().join("data"),
        port,
        &tls_env(dir.path(), &ca, &cert, &key),
    );
    let _ = node_client(&ca, port).await;
    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let (own, other) = (uuid::Uuid::from_u128(0xa1), uuid::Uuid::from_u128(0xb2));
    let org = |t: uuid::Uuid| {
        Some(pb::OrgId {
            value: t.to_string(),
        })
    };
    let store = |cert| tenant_store_client(&ca, port, cert);
    let mut admin = store(tenant_cert(&ca, own)).await;
    let mut others_admin = store(tenant_cert(&ca, other)).await;
    let mut workload = store(workload_cert(&ca, own)).await;
    let mut cluster = store(admin_cert(&ca, "alice")).await;
    let mut node = store(role_cert(&ca, "node-1", Some(ROLE_FABRIC))).await;
    let mut keyserver = store(member_cert(&ca, "ks-2")).await;
    let denied = |r: Result<(), tonic::Status>, who: &str| {
        let err = r.expect_err(who);
        assert_eq!(err.code(), Code::PermissionDenied, "{who}: {err:?}");
    };

    let mark = |own_key| pb::MarkOwnKeyRequest {
        tenant_id: org(own),
        own: own_key,
    };
    for (c, who) in [
        (&mut others_admin, "another tenant's admin"),
        (&mut workload, "a workload"),
        (&mut node, "a node"),
        (&mut keyserver, "a keyserver"),
    ] {
        denied(c.mark_own_key(mark(true)).await.map(drop), who);
    }
    cluster.mark_own_key(mark(true)).await.unwrap();
    let back = cluster.mark_own_key(mark(false)).await.map(drop);
    denied(back, "a cluster admin takes it back");
    admin.mark_own_key(mark(false)).await.unwrap();
    admin.mark_own_key(mark(true)).await.unwrap();
    // Not the answer that stands for a shred, upon which mounts drop what they have.
    let tenant = kiseki_common::ids::OrgId(own);
    let missing = ensure_tenant_keys(&cfg, tenant).await.unwrap_err();
    assert!(
        matches!(missing, kiseki_keymanager::KeyManagerError::Unavailable),
        "{missing}"
    );

    let text = str::to_owned;
    let config = Config {
        address: text("https://vault"),
        login: text("cert"),
        role: text("kiseki"),
        mount: text("transit"),
        key: text("a"),
        ..Config::default()
    };
    let propose = |config: &Config| pb::ProposeOwnKeyRequest {
        config: Some(config.into()),
        secret_hash: digest_of(&[5; 32]).to_vec(),
    };
    for (c, who) in [
        (&mut workload, "a workload"),
        (&mut cluster, "a cluster admin"),
        (&mut node, "a node"),
    ] {
        denied(c.propose_own_key(propose(&config)).await.map(drop), who);
    }
    let bad = Config {
        mount: text("../sys"),
        ..config.clone()
    };
    let err = admin.propose_own_key(propose(&bad)).await.unwrap_err();
    assert_eq!(err.code(), Code::InvalidArgument, "{err:?}");
    let id = admin.propose_own_key(propose(&config)).await.unwrap();
    let id = id.into_inner().id;

    let fill = |secret: u8| pb::FillOwnKeyRequest {
        tenant_id: org(own),
        id: id.clone(),
        secret: vec![secret; 32],
        wrapped_share: b"vault:v1:x".to_vec(),
        check: vec![3; 32],
    };
    for (c, who) in [
        (&mut admin, "the tenant's admin"),
        (&mut keyserver, "a keyserver"),
    ] {
        denied(c.fill_own_key(fill(5)).await.map(drop), who);
    }
    refused(
        node.fill_own_key(fill(6)).await,
        "a node that was not asked",
    );
    node.fill_own_key(fill(5)).await.unwrap();

    let ask = || pb::TenantKeysRequest {
        tenant_id: org(own),
    };
    for (c, who) in [
        (&mut others_admin, "another tenant's admin"),
        (&mut workload, "a workload"),
        (&mut cluster, "a cluster admin"),
    ] {
        denied(c.get_own_key(ask()).await.map(drop), who);
    }
    let to_node = node.get_own_key(ask()).await.unwrap().into_inner();
    let proposal = to_node.proposal.unwrap();
    assert_eq!(
        (proposal.filled_by.as_str(), &proposal.wrapped_share[..]),
        ("node-1", &b"vault:v1:x"[..])
    );
    let to_admin = admin.get_own_key(ask()).await.unwrap().into_inner();
    let proposal = to_admin.proposal.unwrap();
    assert_eq!(
        (proposal.filled_by.as_str(), &proposal.wrapped_share[..]),
        ("node-1", &b""[..])
    );

    let adopt = |digest: [u8; 32]| pb::AdoptOwnKeyRequest {
        id: id.clone(),
        digest: digest.to_vec(),
    };
    for (c, who) in [
        (&mut node, "a node"),
        (&mut cluster, "a cluster admin"),
        (&mut workload, "a workload"),
    ] {
        denied(c.adopt_own_key(adopt(config.digest())).await.map(drop), who);
    }
    refused(
        others_admin.adopt_own_key(adopt(config.digest())).await,
        "it is no proposal of that tenant",
    );
    refused(
        admin.adopt_own_key(adopt([0; 32])).await,
        "another configuration",
    );
    admin.adopt_own_key(adopt(config.digest())).await.unwrap();

    let halves = ensure_tenant_keys(&cfg, tenant).await.unwrap();
    let in_force = halves.own().expect("they are only halves");
    assert_eq!(in_force.config, config);
    assert_eq!(in_force.share.wrapped, b"vault:v1:x");
    // An older node reads no key out of it.
    let raw = node.ensure_tenant_keys(ask()).await.unwrap().into_inner();
    assert!(raw.keks.is_empty() && raw.wrapped_root.is_empty());
    let drop_it = pb::DropOwnKeyRequest { id };
    denied(
        cluster.drop_own_key(drop_it.clone()).await.map(drop),
        "a cluster admin",
    );
    refused(admin.drop_own_key(drop_it).await, "it is in force");
}

/// A tenant's admin rotates the key of its own tenant. Nobody else does, a cluster admin neither
/// (I-T4), and nobody else is told what epochs there are. What the storage nodes get has the earlier
/// keys too, also after the keyserver began anew (I-K6).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tenants_key_is_rotated_by_its_own_admin_only() {
    use common::{admin_cert, tenant_cert, workload_cert};
    use kiseki_keymanager::keyserver_client::ensure_tenant_keys;
    use kiseki_proto::v1::{OrgId as ProtoOrgId, RotateTenantKeyRequest, TenantKeysRequest};

    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let (cert, key) = member_cert(&ca, "ks-1");
    let env = tls_env(dir.path(), &ca, &cert, &key);
    let (data, port) = (dir.path().join("data"), free_port());
    let (own, other) = (uuid::Uuid::from_u128(0xa1), uuid::Uuid::from_u128(0xa2));
    let cfg = client_cfg(dir.path(), &ca, port, "node-9", Some(ROLE_FABRIC));
    let keys = || ensure_tenant_keys(&cfg, kiseki_common::ids::OrgId(own));
    let id = |tenant: uuid::Uuid| {
        Some(ProtoOrgId {
            value: tenant.to_string(),
        })
    };
    let rotate = |reason: &str| RotateTenantKeyRequest {
        tenant_id: id(own),
        reason: reason.into(),
    };
    let of_own = || TenantKeysRequest { tenant_id: id(own) };

    let first = {
        let _ks = spawn(&data, port, &env);
        let _ = node_client(&ca, port).await;
        let first = keys().await.unwrap();
        let may_not = [
            ("a cluster admin", admin_cert(&ca, "ops")),
            ("a workload", workload_cert(&ca, own)),
            ("another tenant's admin", tenant_cert(&ca, other)),
            (
                "a storage node",
                role_cert(&ca, "node-1", Some(ROLE_FABRIC)),
            ),
            ("a keyserver", role_cert(&ca, "ks-2", Some(ROLE_KEYSERVER))),
            ("nobody in particular", role_cert(&ca, "anon", None)),
        ];
        for (who, cert) in may_not {
            let mut client = tenant_store_client(&ca, port, cert).await;
            let refused = client.rotate_tenant_key(rotate("r")).await.unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied, "{who}: {refused:?}");
            let refused = client.get_tenant_key_epochs(of_own()).await.unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied, "{who}: {refused:?}");
        }
        let mut admin = tenant_store_client(&ca, port, tenant_cert(&ca, own)).await;
        let refused = admin.rotate_tenant_key(rotate(" ")).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{refused:?}");
        for epoch in [2, 3] {
            let done = admin.rotate_tenant_key(rotate("quarterly")).await;
            assert_eq!(done.unwrap().into_inner().new_epoch, epoch);
            let told = admin.get_tenant_key_epochs(of_own()).await.unwrap();
            let all: Vec<u64> = (1..=epoch).collect();
            assert_eq!(told.into_inner().epochs, all);
        }
        first
    };

    let _ks = spawn(&data, port, &env);
    let _ = node_client(&ca, port).await;
    let now = keys().await.unwrap();
    assert_eq!(now.current_epoch(), 3);
    assert_ne!(now.current_kek(), first.current_kek());
    let kept = now.kek(1).expect("what opens the data of before");
    assert_eq!(kept, first.current_kek());
    // Names, chunk ids and credentials come from it.
    assert_eq!(*now.unwrap_root().unwrap(), *first.unwrap_root().unwrap());
}
