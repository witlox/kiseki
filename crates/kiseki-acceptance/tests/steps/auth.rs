#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for authentication.feature.
//! Auth scenarios exercise mTLS + cert validation. In the in-memory harness
//! these are setup/no-ops — real validation is at the transport layer
//! (kiseki-transport unit tests, TcpTlsTransport integration).

use crate::KisekiWorld;
use cucumber::{given, then, when};
use kiseki_transport::spiffe::SpiffeId;

#[given(regex = r#"^a Kiseki cluster with Cluster CA "(\S+)"$"#)]
async fn given_ca(_w: &mut KisekiWorld, _ca: String) {
    // Precondition: cluster has a CA configured. In-memory harness — no-op.
}

#[given(regex = r#"^a Kiseki cluster managed by cluster admin "(\S+)"$"#)]
async fn given_admin(_w: &mut KisekiWorld, _admin: String) {
    // Precondition: cluster is managed by a named admin. In-memory — no-op.
}

#[given(regex = r#"^tenant "(\S+)" managed by tenant admin "(\S+)"$"#)]
async fn given_tenant_admin(w: &mut KisekiWorld, t: String, _admin: String) {
    w.ensure_tenant(&t);
}

#[given(regex = r#"^tenant "(\S+)" with certificate "(\S+)" signed by "(\S+)"$"#)]
async fn given_tenant_cert(w: &mut KisekiWorld, t: String, _cert: String, _ca: String) {
    w.ensure_tenant(&t);
}

// === I-Auth1: revocation and failing closed (GH #339) ===
//
// Certificates come from `MtlsCerts`, which keeps its CA issuer so a
// client cert with a known serial and a CRL can be signed before boot.
// State: `w.cluster.name_index_state` carries the CRL path and the two
// client certs' PEMs; `w.cluster.cluster_guard` holds the cluster.

const AUTH1_REVOKED_SERIAL: u64 = 4242;
const AUTH1_VALID_SERIAL: u64 = 4243;

#[given("cluster mTLS material whose revocation list path does not exist")]
async fn given_mtls_missing_crl(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1]));
    let missing = certs
        .ca_path()
        .with_file_name("does-not-exist.crl.pem")
        .display()
        .to_string();
    w.cluster
        .name_index_state
        .insert("auth1-crl".into(), missing);
    w.auth1_certs = Some(certs);
}

#[when("a 1-node mTLS cluster starts with that revocation list")]
async fn when_mtls_cluster_starts_with_crl(w: &mut KisekiWorld) {
    let certs = w.auth1_certs.clone().expect("the Given must run first");
    let crl = w.cluster.name_index_state["auth1-crl"].clone();
    let started = crate::steps::cluster_harness::ClusterHarness::start_mtls_with(
        1,
        certs,
        vec![("KISEKI_CRL_PATH".to_owned(), crl)],
    )
    .await;
    match started {
        Ok(cluster) => {
            w.cluster
                .name_index_state
                .insert("auth1-start".into(), "started".into());
            drop(cluster);
        }
        Err(e) => {
            w.cluster.name_index_state.insert("auth1-start".into(), e);
        }
    }
}

#[then("the node refuses to start")]
async fn then_node_refuses_without_crl(w: &mut KisekiWorld) {
    let outcome = &w.cluster.name_index_state["auth1-start"];
    assert!(
        outcome != "started",
        "I-Auth1: a node whose CRL cannot be read started anyway (revocation unchecked)"
    );
}

/// The control: the same certificates without `KISEKI_CRL_PATH` boot, so
/// the refusal above is the CRL's doing. (The harness's error text names
/// the cause only when `KISEKI_HARNESS_LOG_DIR` is set, so it is not
/// asserted on.)
#[then("the same cluster starts once the revocation list setting is removed")]
async fn then_cluster_starts_without_crl(w: &mut KisekiWorld) {
    let certs = w.auth1_certs.clone().expect("the Given must run first");
    let started =
        crate::steps::cluster_harness::ClusterHarness::start_mtls_with(1, certs, Vec::new()).await;
    assert!(
        started.is_ok(),
        "the control boot without a CRL failed too, so the refusal proves nothing: {:?}",
        started.err()
    );
}

#[given(regex = r"^a 1-node mTLS cluster whose CRL revokes client certificate serial (\d+)$")]
async fn given_mtls_cluster_with_crl(w: &mut KisekiWorld, serial: u64) {
    assert_eq!(serial, AUTH1_REVOKED_SERIAL, "the steps mint this serial");
    let certs = std::sync::Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1]));
    let revoked = certs.mint_client_cert_with_serial("auth1-revoked", AUTH1_REVOKED_SERIAL);
    let valid = certs.mint_client_cert_with_serial("auth1-valid", AUTH1_VALID_SERIAL);
    let crl = certs.write_crl(&[AUTH1_REVOKED_SERIAL]);
    let cluster = crate::steps::cluster_harness::ClusterHarness::start_mtls_with(
        1,
        std::sync::Arc::clone(&certs),
        vec![("KISEKI_CRL_PATH".to_owned(), crl.display().to_string())],
    )
    .await
    .expect("start the 1-node mTLS cluster with a CRL");
    let st = &mut w.cluster.name_index_state;
    st.insert("auth1-revoked-cert".into(), revoked.cert_pem);
    st.insert("auth1-revoked-key".into(), revoked.key_pem);
    st.insert("auth1-valid-cert".into(), valid.cert_pem);
    st.insert("auth1-valid-key".into(), valid.key_pem);
    w.auth1_certs = Some(certs);
    let arc = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// One request to a TLS listener of node-1 with the given client cert.
/// `Ok(what answered)` if the server answered, `Err` if the TLS session
/// was refused at any point. Under TLS 1.3 the server rejects a client
/// cert after the client's handshake completes, so the refusal surfaces
/// on the first read, not at connect.
///
/// For S3 the request is an HTTP/1.1 GET. For the gRPC listeners it is
/// the HTTP/2 connection preface and an empty SETTINGS frame under ALPN
/// `h2`; a server that accepted the session answers with its own SETTINGS
/// frame. No RPC is needed: the question is only whether the TLS session
/// survives.
async fn auth1_probe(w: &KisekiWorld, listener: &str, which: &str) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let certs = w.auth1_certs.as_ref().expect("no certs");
    let st = &w.cluster.name_index_state;
    let ca = std::fs::read(certs.ca_path()).map_err(|e| e.to_string())?;
    let (mut config, _) = kiseki_transport::TlsConfig::client_config(
        &ca,
        st[&format!("auth1-{which}-cert")].as_bytes(),
        st[&format!("auth1-{which}-key")].as_bytes(),
    )
    .map_err(|e| format!("client config: {e}"))?;
    let guard = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let ports = &guard.node(1).ports;
    let (port, http2) = match listener {
        "S3" => (ports.s3_http, false),
        "data-path gRPC" => (ports.grpc_data, true),
        "advisory gRPC" => (ports.grpc_advisory, true),
        "advisory stream" | "native TCP-framed" => {
            let port = if listener == "advisory stream" {
                ports.advisory_stream
            } else {
                ports.native_tcp
            };
            return framed_probe(&config, port, listener == "advisory stream").await;
        }
        other => panic!("unknown listener {other}"),
    };
    if http2 {
        config.alpn_protocols = vec![b"h2".to_vec()];
    }
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
    let mut tls = connector
        .connect(name, tcp)
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    let timeout = std::time::Duration::from_secs(10);
    if http2 {
        let mut hello = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        hello.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        tls.write_all(&hello)
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut frame = [0u8; 9];
        tokio::time::timeout(timeout, tls.read_exact(&mut frame))
            .await
            .map_err(|_| "read timed out".to_owned())?
            .map_err(|e| format!("read: {e}"))?;
        return if frame[3] == 4 {
            Ok("HTTP/2 SETTINGS".to_owned())
        } else {
            Err(format!("first frame is not SETTINGS: {frame:?}"))
        };
    }
    tls.write_all(
        b"GET /default/__probe__ HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await
    .map_err(|e| format!("write: {e}"))?;
    let mut buf = Vec::new();
    let read = tokio::time::timeout(timeout, tls.read_to_end(&mut buf))
        .await
        .map_err(|_| "read timed out".to_owned())?;
    if let Err(e) = read {
        if buf.is_empty() {
            return Err(format!("read: {e}"));
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().next().unwrap_or("").to_owned();
    if line.starts_with("HTTP/1.1") {
        Ok(line)
    } else {
        Err(format!("no HTTP answer: {line:?}"))
    }
}

/// The two length-framed listeners. The advisory stream answers a
/// heartbeat with an ack frame, so an answer is the accepted case. The
/// native TCP-framed listener waits for the client's first frame, so an
/// open session after 2 s is the accepted case; a refused certificate
/// surfaces on the first read under TLS 1.3.
async fn framed_probe(
    config: &rustls::ClientConfig,
    port: u16,
    heartbeat: bool,
) -> Result<String, String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config.clone()));
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
    let mut tls = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        connector.connect(name, tcp),
    )
    .await
    .map_err(|_| "handshake timed out".to_owned())?
    .map_err(|e| format!("handshake: {e}"))?;
    if heartbeat {
        let hint = br#"{"type":"heartbeat"}"#;
        let len = u32::try_from(hint.len()).expect("small").to_be_bytes();
        tls.write_all(&len)
            .await
            .map_err(|e| format!("write: {e}"))?;
        tls.write_all(hint)
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut len = [0u8; 4];
        tokio::time::timeout(std::time::Duration::from_secs(5), tls.read_exact(&mut len))
            .await
            .map_err(|_| "read timed out".to_owned())?
            .map_err(|e| format!("read: {e}"))?;
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
        tls.read_exact(&mut body)
            .await
            .map_err(|e| format!("read: {e}"))?;
        return Ok(String::from_utf8_lossy(&body).into_owned());
    }
    let mut byte = [0u8; 1];
    match tokio::time::timeout(std::time::Duration::from_secs(2), tls.read(&mut byte)).await {
        Err(_) => Ok("session open".to_owned()),
        Ok(Ok(0)) => Err("closed by the server".to_owned()),
        Ok(Ok(_)) => Ok("server sent a frame".to_owned()),
        Ok(Err(e)) => Err(format!("read: {e}")),
    }
}

#[then(
    regex = r"^an? (S3|data-path gRPC|advisory gRPC|advisory stream|native TCP-framed) request over TLS with the revoked certificate is refused$"
)]
async fn then_revoked_cert_refused(w: &mut KisekiWorld, listener: String) {
    let r = auth1_probe(w, &listener, "revoked").await;
    assert!(
        r.is_err(),
        "I-Auth1: the {listener} listener answered a client whose certificate the CRL \
         revokes: {r:?}"
    );
}

#[then(
    regex = r"^an? (S3|data-path gRPC|advisory gRPC|advisory stream|native TCP-framed) request over TLS with an unrevoked certificate is answered$"
)]
async fn then_valid_cert_answered(w: &mut KisekiWorld, listener: String) {
    let r = auth1_probe(w, &listener, "valid").await;
    assert!(
        r.is_ok(),
        "the {listener} listener refused an unrevoked client certificate, so the refusal \
         above proves nothing about revocation: {r:?}"
    );
}

/// A fresh 3-node mTLS cluster. Forming it at all needs its nodes to
/// speak Raft to each other, so with Raft over mTLS this is also the check
/// that storage-node certificates pass the role verifier.
#[given("a 3-node mTLS cluster started for this scenario")]
async fn given_fresh_3_node_mtls(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1, 2, 3]));
    let cluster = crate::steps::cluster_harness::ClusterHarness::start_mtls_with(
        3,
        std::sync::Arc::clone(&certs),
        Vec::new(),
    )
    .await
    .expect("start the 3-node mTLS cluster");
    w.auth1_certs = Some(certs);
    let arc = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// Open a TLS session to node-1's Raft port with a freshly minted
/// certificate whose SAN is `san`, then wait for the server's verdict.
/// `Ok` if the session is still open after 2 s (the server accepted the
/// client and waits for a frame), `Err` if the handshake or the first read
/// failed. Under TLS 1.3 a refused client certificate surfaces on the
/// first read.
async fn raft_probe(w: &KisekiWorld, san: &str) -> Result<(), String> {
    use tokio::io::AsyncReadExt;
    let certs = w.auth1_certs.as_ref().expect("no certs");
    let minted = certs.mint_cert_with_raw_san("raft-probe", san);
    let ca = std::fs::read(certs.ca_path()).map_err(|e| e.to_string())?;
    let (config, _) = kiseki_transport::TlsConfig::client_config(
        &ca,
        minted.cert_pem.as_bytes(),
        minted.key_pem.as_bytes(),
    )
    .map_err(|e| format!("client config: {e}"))?;
    let guard = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let port = guard.node(1).ports.raft;
    let tcp = tokio::net::TcpStream::connect((guard.raft_host(1).as_str(), port))
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("server name");
    let mut tls = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        connector.connect(name, tcp),
    )
    .await
    .map_err(|_| "handshake timed out".to_owned())?
    .map_err(|e| format!("handshake: {e}"))?;
    let mut byte = [0u8; 1];
    match tokio::time::timeout(std::time::Duration::from_secs(2), tls.read(&mut byte)).await {
        Err(_) => Ok(()),
        Ok(Ok(0)) => Err("closed by the server".to_owned()),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(format!("read: {e}")),
    }
}

#[then("a Raft connection over TLS with a storage-node certificate is accepted")]
async fn then_raft_accepts_node_cert(w: &mut KisekiWorld) {
    let r = raft_probe(w, "spiffe://cluster/fabric/9").await;
    assert!(
        r.is_ok(),
        "I-Auth1: the Raft port did not accept a storage-node certificate over TLS \
         (plaintext Raft cannot): {r:?}"
    );
}

#[then("a Raft connection over TLS with a tenant certificate is refused")]
async fn then_raft_refuses_tenant_cert(w: &mut KisekiWorld) {
    let r = raft_probe(w, "spiffe://cluster/org/raft-probe").await;
    assert!(
        r.is_err(),
        "I-Auth1: the Raft port accepted a tenant certificate, so any tenant can speak Raft"
    );
}

// --- ADR-025 authorization and I-A6 tuning audit --------------------------

/// A `StorageAdminService` client on node-1's data-path port over mTLS,
/// presenting `cert`/`key`.
async fn storage_admin_tls(
    w: &KisekiWorld,
    cert: &str,
    key: &str,
) -> kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient<
    tonic::transport::Channel,
> {
    use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
    let certs = w.auth1_certs.as_ref().expect("no certs");
    let guard = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let port = guard.node(1).ports.grpc_data;
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(certs.ca_pem_text()))
        .identity(Identity::from_pem(cert, key))
        .domain_name("localhost");
    let ch = Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .expect("mTLS connect to the data-path port");
    kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient::new(ch)
}

#[given("a 1-node mTLS cluster started for this scenario")]
async fn given_fresh_1_node_mtls(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1]));
    let cluster = crate::steps::cluster_harness::ClusterHarness::start_mtls_with(
        1,
        std::sync::Arc::clone(&certs),
        Vec::new(),
    )
    .await
    .expect("start the 1-node mTLS cluster");
    w.auth1_certs = Some(certs);
    let arc = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

/// An mTLS channel to node-1's data port, presenting `cert`.
async fn data_port_tls(w: &KisekiWorld, cert: &str, key: &str) -> tonic::transport::Channel {
    let guard = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let port = guard.node(1).ports.grpc_data;
    tls_channel_to(w, port, cert, key).await
}

/// An mTLS channel to `port` on 127.0.0.1, presenting `cert`.
async fn tls_channel_to(
    w: &KisekiWorld,
    port: u16,
    cert: &str,
    key: &str,
) -> tonic::transport::Channel {
    use tonic::transport::{Certificate, Channel, ClientTlsConfig, Identity};
    let certs = w.auth1_certs.as_ref().expect("no certs");
    let tls = ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(certs.ca_pem_text()))
        .identity(Identity::from_pem(cert, key))
        .domain_name("localhost");
    Channel::from_shared(format!("https://127.0.0.1:{port}"))
        .unwrap()
        .tls_config(tls)
        .unwrap()
        .connect_timeout(std::time::Duration::from_secs(5))
        .connect()
        .await
        .expect("mTLS connect")
}

fn mgmt_port(w: &KisekiWorld) -> u16 {
    w.cluster
        .cluster_guard
        .as_ref()
        .expect("no cluster")
        .node(1)
        .ports
        .grpc_mgmt
}

#[given("a 1-node mTLS cluster with a separate management listener")]
async fn given_mtls_with_mgmt_listener(w: &mut KisekiWorld) {
    let certs = std::sync::Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1]));
    let cluster = crate::steps::cluster_harness::ClusterHarness::start_mtls_with(
        1,
        std::sync::Arc::clone(&certs),
        // The harness reserves the port with the node's others (review
        // F6: a bind-`:0`-then-drop pick races the cluster's own allocation).
        vec![("KISEKI_MGMT_ADDR".to_owned(), "per-node".to_owned())],
    )
    .await
    .expect("start the 1-node mTLS cluster with KISEKI_MGMT_ADDR");
    w.auth1_certs = Some(certs);
    let arc = std::sync::Arc::new(tokio::sync::Mutex::new(cluster));
    w.cluster.cluster_guard = Some(arc.lock_owned().await);
}

async fn admin_channel_to(w: &KisekiWorld, port: u16) -> tonic::transport::Channel {
    let admin = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_role_cert("ops-alice", "admin");
    tls_channel_to(w, port, &admin.cert_pem, &admin.key_pem).await
}

#[then("a cluster admin reads ClusterStatus on the management listener")]
async fn then_admin_status_on_mgmt(w: &mut KisekiWorld) {
    let ch = admin_channel_to(w, mgmt_port(w)).await;
    kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient::new(ch)
        .cluster_status(kiseki_proto::v1::ClusterStatusRequest {})
        .await
        .expect("D38b S1: StorageAdminService is served on KISEKI_MGMT_ADDR");
}

#[then("the data listener serves neither StorageAdminService nor KeyManagerService")]
async fn then_data_lacks_mgmt(w: &mut KisekiWorld) {
    let port = w
        .cluster
        .cluster_guard
        .as_ref()
        .expect("no cluster")
        .node(1)
        .ports
        .grpc_data;
    let ch = admin_channel_to(w, port).await;
    let status =
        kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient::new(ch.clone())
            .cluster_status(kiseki_proto::v1::ClusterStatusRequest {})
            .await;
    assert_eq!(
        status.as_ref().err().map(tonic::Status::code),
        Some(tonic::Code::Unimplemented),
        "StorageAdminService still on the data listener: {status:?}"
    );
    let health = kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient::new(ch)
        .health(kiseki_proto::v1::KeyManagerHealthRequest::default())
        .await;
    assert_eq!(
        health.as_ref().err().map(tonic::Status::code),
        Some(tonic::Code::Unimplemented),
        "KeyManagerService still on the data listener: {health:?}"
    );
}

#[then(
    "a tenant certificate is refused KeyManagerService RotateSystemKey on the management listener"
)]
async fn then_tenant_refused_key_on_mgmt(w: &mut KisekiWorld) {
    let tenant = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_kiseki_tenant_cert("00000000-0000-0000-0000-000000000001");
    let ch = tls_channel_to(w, mgmt_port(w), &tenant.cert_pem, &tenant.key_pem).await;
    let r = kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient::new(ch)
        .rotate_system_key(kiseki_proto::v1::RotateSystemKeyRequest::default())
        .await;
    assert!(
        denied(&r),
        "the key-service guard did not move with it: {r:?}"
    );
}

async fn tenant_data_channel(w: &KisekiWorld) -> tonic::transport::Channel {
    let tenant = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_kiseki_tenant_cert("00000000-0000-0000-0000-000000000001");
    data_port_tls(w, &tenant.cert_pem, &tenant.key_pem).await
}

#[then("a tenant certificate is refused LogService SetMaintenance as PERMISSION_DENIED")]
async fn then_tenant_refused_log_service(w: &mut KisekiWorld) {
    let mut c =
        kiseki_proto::v1::log_service_client::LogServiceClient::new(tenant_data_channel(w).await);
    let r = c
        .set_maintenance(kiseki_proto::v1::SetMaintenanceRequest::default())
        .await;
    assert!(
        denied(&r),
        "a tenant reached LogService.SetMaintenance: {r:?}"
    );
}

#[then("a tenant certificate is refused AdminService RestoreSnapshot as PERMISSION_DENIED")]
async fn then_tenant_refused_admin_service(w: &mut KisekiWorld) {
    let mut c = kiseki_proto::v1::admin_service_client::AdminServiceClient::new(
        tenant_data_channel(w).await,
    );
    let r = c
        .restore_snapshot(kiseki_proto::v1::RestoreSnapshotRequest::default())
        .await;
    assert!(
        denied(&r),
        "a tenant reached AdminService.RestoreSnapshot: {r:?}"
    );
}

#[then("a tenant certificate is refused KeyManagerService RotateSystemKey as PERMISSION_DENIED")]
async fn then_tenant_refused_key_service(w: &mut KisekiWorld) {
    let mut c = kiseki_proto::v1::key_manager_service_client::KeyManagerServiceClient::new(
        tenant_data_channel(w).await,
    );
    let r = c
        .rotate_system_key(kiseki_proto::v1::RotateSystemKeyRequest::default())
        .await;
    assert!(denied(&r), "a tenant rotated the node's system key: {r:?}");
}

#[then("a fabric node certificate is not refused LogService ReadDeltas")]
async fn then_fabric_reaches_log_service(w: &mut KisekiWorld) {
    let node = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_cert_with_raw_san("node-9", "spiffe://cluster/fabric/node-9");
    let mut c = kiseki_proto::v1::log_service_client::LogServiceClient::new(
        data_port_tls(w, &node.cert_pem, &node.key_pem).await,
    );
    let r = c
        .read_deltas(kiseki_proto::v1::ReadDeltasRequest::default())
        .await;
    assert!(!denied(&r), "the guard refused a fabric node: {r:?}");
}

#[then("a cluster admin certificate is not refused AdminService CreateSnapshot")]
async fn then_admin_reaches_admin_service(w: &mut KisekiWorld) {
    let admin = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_role_cert("ops-alice", "admin");
    let mut c = kiseki_proto::v1::admin_service_client::AdminServiceClient::new(
        data_port_tls(w, &admin.cert_pem, &admin.key_pem).await,
    );
    let r = c
        .create_snapshot(kiseki_proto::v1::CreateSnapshotRequest::default())
        .await;
    assert!(!denied(&r), "the guard refused a cluster admin: {r:?}");
}

#[then("SetTuningParams with a tenant certificate is refused as PERMISSION_DENIED")]
async fn then_tenant_cannot_tune(w: &mut KisekiWorld) {
    let tenant = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_kiseki_tenant_cert("00000000-0000-0000-0000-000000000001");
    let mut c = storage_admin_tls(w, &tenant.cert_pem, &tenant.key_pem).await;
    let mut p = kiseki_proto::v1::TuningParams::default();
    p.rebalance_rate_mb_s = 90;
    let r = c
        .set_tuning_params(kiseki_proto::v1::SetTuningParamsRequest { params: Some(p) })
        .await;
    assert_eq!(
        r.as_ref().map_err(tonic::Status::code).err(),
        Some(tonic::Code::PermissionDenied),
        "ADR-025 / I-T4: a tenant certificate reached StorageAdminService: {r:?}"
    );
}

/// A `StorageAdminService` client presenting a fresh certificate with
/// subject OU `ou` (D29f).
async fn storage_admin_as(
    w: &KisekiWorld,
    ou: &str,
) -> kiseki_proto::v1::storage_admin_service_client::StorageAdminServiceClient<
    tonic::transport::Channel,
> {
    let cert = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_role_cert(&format!("{ou}-1"), ou);
    storage_admin_tls(w, &cert.cert_pem, &cert.key_pem).await
}

fn tune_request() -> kiseki_proto::v1::SetTuningParamsRequest {
    let mut p = kiseki_proto::v1::TuningParams::default();
    p.rebalance_rate_mb_s = 90;
    kiseki_proto::v1::SetTuningParamsRequest { params: Some(p) }
}

fn scrub_request() -> kiseki_proto::v1::TriggerScrubRequest {
    kiseki_proto::v1::TriggerScrubRequest {
        pool_name: String::new(),
    }
}

fn denied<T: std::fmt::Debug>(r: &Result<tonic::Response<T>, tonic::Status>) -> bool {
    r.as_ref().err().map(tonic::Status::code) == Some(tonic::Code::PermissionDenied)
}

#[then("an sre-on-call certificate reads ClusterStatus")]
async fn then_on_call_reads_status(w: &mut KisekiWorld) {
    let mut c = storage_admin_as(w, "sre-on-call").await;
    c.cluster_status(kiseki_proto::v1::ClusterStatusRequest {})
        .await
        .expect("ADR-025 §H5: sre-on-call reads ClusterStatus");
}

#[then(
    "an sre-on-call certificate is refused SetTuningParams and TriggerScrub as PERMISSION_DENIED"
)]
async fn then_on_call_cannot_write(w: &mut KisekiWorld) {
    let mut c = storage_admin_as(w, "sre-on-call").await;
    let tune = c.set_tuning_params(tune_request()).await;
    assert!(denied(&tune), "sre-on-call set tuning: {tune:?}");
    let scrub = c.trigger_scrub(scrub_request()).await;
    assert!(denied(&scrub), "sre-on-call triggered a scrub: {scrub:?}");
}

#[then("an sre-incident-response certificate is not refused TriggerScrub")]
async fn then_incident_may_scrub(w: &mut KisekiWorld) {
    let mut c = storage_admin_as(w, "sre-incident-response").await;
    let scrub = c.trigger_scrub(scrub_request()).await;
    assert!(
        !denied(&scrub),
        "ADR-025 §H5: sre-incident-response was refused TriggerScrub: {scrub:?}"
    );
}

#[then("an sre-incident-response certificate is refused SetTuningParams as PERMISSION_DENIED")]
async fn then_incident_cannot_tune(w: &mut KisekiWorld) {
    let mut c = storage_admin_as(w, "sre-incident-response").await;
    let tune = c.set_tuning_params(tune_request()).await;
    assert!(denied(&tune), "sre-incident-response set tuning: {tune:?}");
}

#[when(regex = r#"^cluster admin "([^"]+)" raises rebalance_rate_mb_s by (\d+) over mTLS$"#)]
async fn when_admin_tunes(w: &mut KisekiWorld, cn: String, by: u32) {
    let admin = w
        .auth1_certs
        .as_ref()
        .expect("no certs")
        .mint_admin_cert(&cn);
    let mut c = storage_admin_tls(w, &admin.cert_pem, &admin.key_pem).await;
    let mut p = c
        .get_tuning_params(kiseki_proto::v1::GetTuningParamsRequest {})
        .await
        .expect("an admin certificate reads tuning")
        .into_inner();
    let old = p.rebalance_rate_mb_s;
    p.rebalance_rate_mb_s = old + by;
    c.set_tuning_params(kiseki_proto::v1::SetTuningParamsRequest { params: Some(p) })
        .await
        .expect("an admin certificate sets tuning");
    w.cluster.name_index_state.insert(
        "ia6-expected".into(),
        format!("SetTuningParams rebalance_rate_mb_s: {old} -> {}", old + by),
    );
}

#[then(regex = r#"^node-1's audit log records that change by "([^"]+)"$"#)]
async fn then_tuning_audited(w: &mut KisekiWorld, actor: String) {
    let expected = w.cluster.name_index_state["ia6-expected"].clone();
    let guard = w.cluster.cluster_guard.as_ref().expect("no cluster");
    let events = crate::steps::multi_node_admin::audit_events_on_node(guard.node(1)).await;
    // Since `b2a3a6bb` the change is recorded before it acts
    // (`: requested`) and again once it took effect (`: applied`). Both
    // must be present, in that order, with the admin as actor.
    let seq_of = |phase: &str| {
        let want = format!("{expected}: {phase}");
        events.iter().find_map(|e| {
            (e.get("description").and_then(serde_json::Value::as_str) == Some(want.as_str())
                && e.get("actor").and_then(serde_json::Value::as_str) == Some(actor.as_str()))
            .then(|| e.get("sequence").and_then(serde_json::Value::as_u64))
            .flatten()
        })
    };
    let (requested, applied) = (seq_of("requested"), seq_of("applied"));
    assert!(
        matches!((requested, applied), (Some(r), Some(a)) if r < a),
        "I-A6: expected `{expected}: requested` then `: applied` by `{actor}` on node-1 \
         (got {requested:?}, {applied:?}). Events: {events:?}"
    );
}
