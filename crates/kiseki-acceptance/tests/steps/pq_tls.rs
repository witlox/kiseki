#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for the post-quantum fabric key-exchange
//! scenarios in `authentication.feature` (assumption A-R2,
//! RFC 8446 §4.2.8).
//!
//! These steps drive a **real TLS 1.3 handshake** between the
//! production `TlsConfig::client_config` and `TlsConfig::server_config`
//! builders over a loopback TCP socket, then assert on the
//! key-exchange group rustls reports *after* the handshake completed,
//! plus application bytes echoed over the resulting session.
//!
//! Why this is depth and not a config assertion: a stub that merely
//! returned a hardcoded group name would not produce a session that
//! round-trips bytes, and would not have both peers independently
//! agree on the same group. The group name is an observable property
//! of a completed cryptographic exchange.
//!
//! Why it matters: `prefer-post-quantum` is a rustls *default*
//! feature, so `default-features = false` silently drops it. That does
//! not remove X25519MLKEM768 — it demotes it to last in
//! `DEFAULT_KX_GROUPS`. Because the rustls server picks the first
//! group the *client* offered that it also supports, and both ends of
//! the kiseki fabric are kiseki, the whole cluster would quietly fall
//! back to classical X25519 with the ML-KEM code linked in but never
//! exercised. Key exchange is the one layer where the quantum threat
//! is already live, via harvest-now-decrypt-later: traffic recorded
//! today is decryptable once the hardware exists.

use std::sync::Arc;

use crate::KisekiWorld;
use cucumber::{given, then, when};
use kiseki_transport::config::TlsConfig;
use rcgen::{CertificateParams, Issuer, KeyPair};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const LOCALHOST: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// Generate a self-signed CA plus a node cert signed by it. Mirrors
/// the layout in `steps::mtls_certs` (ECDSA P-256, SAN `127.0.0.1`)
/// but stays in memory — these scenarios never touch disk.
fn generate_fabric_material() -> (String, (String, String), (String, String)) {
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).expect("ca params");
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Kiseki PQ Fabric Test CA");
    let ca_key = KeyPair::generate().expect("ca key");
    let ca_cert = ca_params.self_signed(&ca_key).expect("ca self-sign");
    let ca_pem = ca_cert.pem();
    let issuer = Issuer::new(ca_params, ca_key);

    let node = |cn: &str| {
        let mut params = CertificateParams::new(Vec::<String>::new()).expect("node params");
        params.is_ca = rcgen::IsCa::NoCa;
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        params
            .distinguished_name
            .push(rcgen::DnType::OrganizationalUnitName, "fabric");
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(LOCALHOST));
        let key = KeyPair::generate().expect("node key");
        let cert = params.signed_by(&key, &issuer).expect("node sign");
        (cert.pem(), key.serialize_pem())
    };

    let server = node("fabric-node-a");
    let client = node("fabric-node-b");
    (ca_pem, server, client)
}

#[given("two Kiseki fabric nodes with mTLS material from the Cluster CA")]
async fn given_fabric_material(w: &mut KisekiWorld) {
    // Reset so a re-run inside the same scenario cannot inherit a
    // stale verdict from an earlier handshake.
    w.pq_tls = crate::world::pq_tls::PqTlsState::new();
}

#[when("a fabric mTLS handshake completes between the two nodes")]
async fn when_fabric_handshake(w: &mut KisekiWorld) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

    let (ca_pem, (server_cert, server_key), (client_cert, client_key)) = generate_fabric_material();

    // Server: the production config (TLS 1.3-only, client cert required).
    let server_config = TlsConfig::server_config(
        ca_pem.as_bytes(),
        server_cert.as_bytes(),
        server_key.as_bytes(),
    )
    .expect("production server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_config));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");

    // The server independently reports the group it negotiated and
    // echoes the payload, so neither claim rests on the client alone.
    let (tx, rx) = tokio::sync::oneshot::channel::<Option<rustls::NamedGroup>>();
    tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            let _ = tx.send(None);
            return;
        };
        match acceptor.accept(tcp).await {
            Ok(mut tls) => {
                let group = {
                    let (_, conn) = tls.get_ref();
                    conn.negotiated_key_exchange_group()
                        .map(rustls::crypto::SupportedKxGroup::name)
                };
                let mut buf = vec![0u8; 64];
                if let Ok(n) = tls.read(&mut buf).await {
                    let _ = tls.write_all(&buf[..n]).await;
                    let _ = tls.shutdown().await;
                }
                let _ = tx.send(group);
            }
            Err(_) => {
                let _ = tx.send(None);
            }
        }
    });

    // Client: the production config.
    let (client_config, _ca_certs) = TlsConfig::client_config(
        ca_pem.as_bytes(),
        client_cert.as_bytes(),
        client_key.as_bytes(),
    )
    .expect("production client config");

    w.pq_tls.offered_groups = client_config
        .crypto_provider()
        .kx_groups
        .iter()
        .map(|kx| kx.name())
        .collect();

    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let tcp = TcpStream::connect(addr).await.expect("tcp connect");
    let mut tls = connector
        .connect(
            rustls::pki_types::ServerName::IpAddress(LOCALHOST.into()),
            tcp,
        )
        .await
        .expect("client handshake");

    w.pq_tls.client_group = {
        let (_, conn) = tls.get_ref();
        conn.negotiated_key_exchange_group()
            .map(rustls::crypto::SupportedKxGroup::name)
    };

    // Round-trip application bytes over the established session.
    tls.write_all(b"kiseki fabric pq probe")
        .await
        .expect("write");
    tls.flush().await.expect("flush");
    let mut echoed = vec![0u8; 64];
    let n = tls.read(&mut echoed).await.expect("read echo");
    echoed.truncate(n);
    w.pq_tls.echoed = Some(echoed);

    // Timeout here is TEST INFRA FAILURE, not a pass — a server task
    // that never reported must not let the Then steps succeed.
    w.pq_tls.server_group = tokio::time::timeout(std::time::Duration::from_secs(10), rx)
        .await
        .expect("server task did not report a key-exchange group within 10 s — test infra stalled, NOT a pass")
        .expect("server task dropped the channel — test infra failure");
}

#[then(regex = r#"^the negotiated key-exchange group is "(\S+)"$"#)]
async fn then_negotiated_group(w: &mut KisekiWorld, expected: String) {
    let actual = w
        .pq_tls
        .client_group
        .expect("no handshake has been driven — the When step did not run");
    assert_eq!(
        format!("{actual:?}"),
        expected,
        "A-R2 / RFC 8446 §4.2.8: fabric MUST negotiate hybrid post-quantum \
         key exchange, got {actual:?}. Classical ECDHE here means fabric \
         traffic recorded today is retroactively decryptable once a quantum \
         computer exists. Offered groups were {:?} — if the hybrid group is \
         present but not first, the rustls `prefer-post-quantum` feature has \
         been dropped by a `default-features = false` manifest edit.",
        w.pq_tls.offered_groups
    );
}

#[then("both peers report the same negotiated key-exchange group")]
async fn then_peers_agree(w: &mut KisekiWorld) {
    let client = w.pq_tls.client_group;
    let server = w.pq_tls.server_group;
    assert!(
        server.is_some(),
        "server never reported a negotiated group — handshake did not complete server-side"
    );
    assert_eq!(
        client, server,
        "client negotiated {client:?} but server reported {server:?} — \
         the two peers must agree on one group"
    );
}

#[then(regex = r#"^the hybrid group is offered first in the client's preference order$"#)]
async fn then_hybrid_offered_first(w: &mut KisekiWorld) {
    let groups = &w.pq_tls.offered_groups;
    assert!(
        !groups.is_empty(),
        "no offered groups captured — the When step did not run"
    );
    assert_eq!(
        groups.first().copied(),
        Some(rustls::NamedGroup::X25519MLKEM768),
        "X25519MLKEM768 MUST be first in the offered order. The rustls server \
         picks the first client-offered group it supports, so a demoted hybrid \
         group means every kiseki-to-kiseki handshake settles on classical \
         ECDHE. Got {groups:?}"
    );
}

#[then(regex = r#"^the session carries application bytes end to end$"#)]
async fn then_session_carries_bytes(w: &mut KisekiWorld) {
    let echoed = w
        .pq_tls
        .echoed
        .as_deref()
        .expect("no application bytes round-tripped — the When step did not run");
    assert_eq!(
        echoed, b"kiseki fabric pq probe",
        "the negotiated session MUST carry application data; a handshake that \
         reports a group but cannot move bytes is not a working data path"
    );
}
