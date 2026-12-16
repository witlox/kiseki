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

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient;
use kiseki_proto::v1::{
    CurrentEpochRequest, FetchMasterKeyRequest, KeyEpoch, RotateSystemKeyRequest,
};
use kiseki_transport::roles::{ROLE_FABRIC, ROLE_KEYSERVER};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
use tonic::Code;

mod common;
use common::{member_cert, role_cert, test_ca, TestCa};

const BIN: &str = env!("CARGO_BIN_EXE_kiseki-keyserver");

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in extra {
        cmd.env(k, v);
    }
    Keyserver(cmd.spawn().unwrap())
}

/// An mTLS client presenting a certificate with `role` (or none).
async fn client(
    ca: &TestCa,
    port: u16,
    id: &str,
    role: Option<&str>,
) -> KeyManagerServiceClient<Channel> {
    let (cert, key) = role_cert(ca, id, role);
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(&ca.pem))
        .identity(Identity::from_pem(cert, key))
        .domain_name("localhost");
    let endpoint = Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_timeout(Duration::from_secs(2));
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(ch) = endpoint.connect().await {
            return KeyManagerServiceClient::new(ch);
        }
        assert!(
            Instant::now() < deadline,
            "keyserver did not accept an mTLS connection within 20s"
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

        // ...but cannot rotate.
        let err = node.rotate_system_key(rotate()).await.unwrap_err();
        assert_eq!(err.code(), Code::PermissionDenied, "a storage node rotated");

        // A keyserver can rotate, and cannot fetch.
        let mut ks = client(&ca, port, "ks-2", Some(ROLE_KEYSERVER)).await;
        ks.rotate_system_key(rotate()).await.unwrap();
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

#[test]
fn keyserver_refuses_to_start_without_tls_material() {
    let dir = tempfile::tempdir().unwrap();
    let ks = spawn(&dir.path().join("data"), free_port(), &[]);
    exits_nonzero(ks, "without TLS material");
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
