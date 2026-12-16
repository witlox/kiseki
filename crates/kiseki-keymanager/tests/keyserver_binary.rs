#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! GH #109 phase 2: the `kiseki-keyserver` binary, run as a process.
//!
//! - It serves `KeyManagerService` over mTLS, and only over mTLS: a
//!   client without a certificate is refused.
//! - It refuses to start without its TLS material.
//! - Restarted on the same data dir, it serves the same epochs.

use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient;
use kiseki_proto::v1::{CurrentEpochRequest, RotateSystemKeyRequest};
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};

mod common;
use common::{member_cert, test_ca, TestCa};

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

/// Write the CA and a member certificate into `dir`, returning the env
/// the binary needs.
fn tls_env(dir: &Path, ca: &TestCa) -> Vec<(String, String)> {
    let (cert, key) = member_cert(ca, "keyserver-1");
    for (name, body) in [("ca.pem", &ca.pem), ("ks.pem", &cert), ("ks.key", &key)] {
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

async fn mtls_client(ca: &TestCa, port: u16) -> KeyManagerServiceClient<Channel> {
    let (cert, key) = member_cert(ca, "storage-node-1");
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
            let mut c = KeyManagerServiceClient::new(ch);
            if c.current_epoch(CurrentEpochRequest {}).await.is_ok() {
                return c;
            }
        }
        assert!(
            Instant::now() < deadline,
            "keyserver did not serve over mTLS within 20s"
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyserver_serves_over_mtls_only_and_keeps_epochs_across_restart() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let ca = test_ca("kiseki test cluster CA");
    let env = tls_env(dir.path(), &ca);
    let data = dir.path().join("data");
    let port = free_port();

    {
        let _ks = spawn(&data, port, &env);
        let mut c = mtls_client(&ca, port).await;
        assert_eq!(current_epoch(&mut c).await, 1);
        c.rotate_system_key(RotateSystemKeyRequest {
            triggered_by: "keyserver_binary test".into(),
        })
        .await
        .unwrap();
        assert_eq!(current_epoch(&mut c).await, 2);

        // No client certificate: the handshake or the call must fail.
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
                .current_epoch(CurrentEpochRequest {})
                .await
                .is_err(),
        };
        assert!(refused, "a client without a certificate was served");

        // Plaintext gRPC: must fail as well.
        let plain = Channel::from_shared(format!("http://127.0.0.1:{port}"))
            .unwrap()
            .connect_timeout(Duration::from_secs(2));
        let refused = match plain.connect().await {
            Err(_) => true,
            Ok(ch) => KeyManagerServiceClient::new(ch)
                .current_epoch(CurrentEpochRequest {})
                .await
                .is_err(),
        };
        assert!(refused, "a plaintext client was served");
    }

    // Restart on the same data dir: epoch 2 is still current.
    let _ks = spawn(&data, port, &env);
    let mut c = mtls_client(&ca, port).await;
    assert_eq!(current_epoch(&mut c).await, 2, "epochs lost on restart");
}

#[test]
fn keyserver_refuses_to_start_without_tls_material() {
    let dir = tempfile::tempdir().unwrap();
    let mut ks = spawn(&dir.path().join("data"), free_port(), &[]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(s) = ks.0.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "keyserver kept running without TLS material"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "keyserver exited 0 without TLS material");
}
