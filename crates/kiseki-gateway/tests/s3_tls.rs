#![allow(clippy::unwrap_used, clippy::expect_used)]
//! ADR-058 D3 over the real TLS listener: what each client certificate gets
//! from S3, and what a connection without one gets.

use std::net::SocketAddr;
use std::sync::Arc;

use kiseki_chunk::store::ChunkStore;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::s3::S3Gateway;
use kiseki_gateway::s3_auth::AccessKeyStore;
use kiseki_gateway::s3_identity::S3Access;
use kiseki_gateway::s3_server::{run_s3_server, s3_router_with_peers};
use kiseki_transport::TlsConfig;
use rcgen::{CertificateParams, DnType, Issuer, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const A: &str = "spiffe://kiseki/tenant/00000000-0000-0000-0000-00000000000a";
const B: &str = "spiffe://kiseki/tenant/00000000-0000-0000-0000-00000000000b";
const B_ODD: &str = "spiffe://kiseki/tenant/00000000-0000-0000-0000-00000000000B";
const NODE: &str = "spiffe://cluster/fabric/node-1";
const KEYSERVER: &str = "spiffe://cluster/keyserver/ks-1";

struct Ca {
    der: CertificateDer<'static>,
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

struct Cert {
    der: CertificateDer<'static>,
    pem: String,
    key: KeyPair,
}

impl Ca {
    fn new() -> Self {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let key = KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let (der, pem) = (cert.der().clone(), cert.pem());
        let issuer = Issuer::new(params, key);
        Self { der, pem, issuer }
    }

    fn cert(&self, serial: u64, ou: Option<&str>, uris: &[&str]) -> Cert {
        let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        params.serial_number = Some(serial.into());
        params.distinguished_name.push(DnType::CommonName, "test");
        if let Some(ou) = ou {
            let unit = DnType::OrganizationalUnitName;
            params.distinguished_name.push(unit, ou);
        }
        for uri in uris {
            let name = SanType::URI((*uri).try_into().unwrap());
            params.subject_alt_names.push(name);
        }
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        let (der, pem) = (cert.der().clone(), cert.pem());
        Cert { der, pem, key }
    }

    /// A list that revokes the certificate with this `serial`.
    fn revoking(&self, serial: u64) -> String {
        let revoked = rcgen::RevokedCertParams {
            serial_number: serial.into(),
            revocation_time: rcgen::date_time_ymd(2026, 1, 1),
            reason_code: None,
            invalidity_date: None,
        };
        let list = rcgen::CertificateRevocationListParams {
            this_update: rcgen::date_time_ymd(2026, 1, 1),
            next_update: rcgen::date_time_ymd(2099, 1, 1),
            crl_number: 1_u64.into(),
            issuing_distribution_point: None,
            revoked_certs: vec![revoked],
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        };
        list.signed_by(&self.issuer).unwrap().pem().unwrap()
    }
}

/// An S3 server with the TLS configuration of a node, that has no access keys.
async fn server(ca: &Ca, crl: Option<&str>) -> SocketAddr {
    let own = ca.cert(1, None, &[NODE]);
    let tls = TlsConfig::server_config_with_optional_tenant(
        ca.pem.as_bytes(),
        own.pem.as_bytes(),
        own.key.serialize_pem().as_bytes(),
        crl.map(str::as_bytes),
    );
    let gateway = InMemoryGateway::new(
        CompositionStore::new(),
        kiseki_chunk::arc_async(ChunkStore::new()),
        SystemMasterKey::new([0; 32], KeyEpoch(1)),
    );
    let router = s3_router_with_peers(
        S3Gateway::new(Arc::new(gateway)),
        S3Access::Judged(Arc::new(AccessKeyStore::new())),
        None,
        None,
        None,
        std::collections::HashMap::new(),
        None,
    );
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    tokio::spawn(run_s3_server(addr, router, Some(Arc::new(tls.unwrap()))));
    for _ in 0..200 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return addr;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the server does not listen");
}

type Connection = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

async fn connect(
    (addr, ca): (SocketAddr, &Ca),
    cert: Option<&Cert>,
) -> Result<Connection, std::io::Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der.clone()).unwrap();
    let config = rustls::ClientConfig::builder().with_root_certificates(roots);
    let config = match cert {
        None => config.with_no_client_auth(),
        Some(cert) => {
            let key = PrivateKeyDer::try_from(cert.key.serialize_der()).unwrap();
            let chain = vec![cert.der.clone()];
            config.with_client_auth_cert(chain, key).unwrap()
        }
    };
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    let name = ServerName::try_from("localhost").unwrap();
    connector.connect(name, tcp).await
}

/// The status of `method uri` over a connection of its own, or why there was
/// none.
async fn ask(
    at: (SocketAddr, &Ca),
    cert: Option<&Cert>,
    method: &str,
    uri: &str,
) -> Result<u16, std::io::Error> {
    let mut tls = connect(at, cert).await?;
    let head = format!(
        "{method} {uri} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\
         Connection: close\r\n\r\n"
    );
    // In TLS 1.3 the client learns only here that its certificate was refused.
    tls.write_all(head.as_bytes()).await?;
    let mut answer = vec![0; 12];
    tls.read_exact(&mut answer).await?;
    let answer = String::from_utf8(answer).unwrap();
    Ok(answer.strip_prefix("HTTP/1.1 ").unwrap().parse().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_certificate_is_optional_and_says_whose_the_request_is() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = Ca::new();
    let addr = server(&ca, None).await;
    let at = (addr, &ca);
    let a = ca.cert(2, None, &[A]);
    let b = ca.cert(3, Some("tenant-admin"), &[B]);
    assert_eq!(ask(at, Some(&a), "PUT", "/one").await.unwrap(), 200);
    assert_eq!(ask(at, Some(&a), "HEAD", "/one").await.unwrap(), 200);
    assert_eq!(ask(at, Some(&b), "HEAD", "/one").await.unwrap(), 404);
    assert_eq!(ask(at, Some(&b), "PUT", "/one").await.unwrap(), 409);

    // Nobody without a signature: they connect, and are told so.
    for (ou, uris) in [
        (None, &[][..]),
        (None, &[NODE]),
        (None, &[KEYSERVER]),
        (Some("admin"), &[]),
        (Some("sre-on-call"), &[]),
    ] {
        let cert = ca.cert(4, ou, uris);
        let told = ask(at, Some(&cert), "HEAD", "/one").await.unwrap();
        assert_eq!(told, 403, "{ou:?} {uris:?}");
    }
    assert_eq!(ask(at, None, "HEAD", "/one").await.unwrap(), 403);

    // A tenant that is not clear, and a certificate of somebody else's CA.
    for (ou, uris) in [
        (None, &[A, B][..]),
        (None, &[B_ODD]),
        (None, &[A, NODE]),
        (Some("admin"), &[A]),
    ] {
        let cert = ca.cert(5, ou, uris);
        let told = ask(at, Some(&cert), "HEAD", "/one").await;
        assert!(told.is_err(), "{ou:?} {uris:?}: {told:?}");
    }
    let stranger = Ca::new().cert(6, None, &[A]);
    assert!(ask(at, Some(&stranger), "HEAD", "/one").await.is_err());
}

/// Whose a request is, each request says: a refused one leaves nothing behind
/// on its connection, and one that is served does not serve the next.
#[tokio::test(flavor = "multi_thread")]
async fn every_request_of_a_connection_is_judged() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = Ca::new();
    let addr = server(&ca, None).await;
    let a = ca.cert(2, None, &[A]);
    let signature = "Authorization: AWS4-HMAC-SHA256 Credential=KEY/20260101/x/s3/aws4_request, \
                     SignedHeaders=host, Signature=00\r\n";
    for (cert, wanted) in [(Some(&a), [200, 400, 200]), (None, [403, 400, 403])] {
        let mut tls = connect((addr, &ca), cert).await.unwrap();
        for (extra, wanted) in ["", signature, ""].into_iter().zip(wanted) {
            let head = format!("GET / HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n");
            tls.write_all(head.as_bytes()).await.unwrap();
            let mut answer = Vec::new();
            while !answer.windows(4).any(|w| w == b"\r\n\r\n") {
                assert_ne!(tls.read_buf(&mut answer).await.unwrap(), 0);
            }
            let text = String::from_utf8(answer.clone()).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "));
            let mut rest = vec![0; length.unwrap().parse::<usize>().unwrap() - body.len()];
            tls.read_exact(&mut rest).await.unwrap();
            assert!(head.starts_with(&format!("HTTP/1.1 {wanted}")), "{head}");
        }
    }
}

/// Anybody can connect, so a client that says nothing is not waited for.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "slow: waits for the 30 s that a request may take to arrive"]
async fn a_client_that_says_nothing_is_dropped() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = Ca::new();
    let addr = server(&ca, None).await;
    let mut silent = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut greeted = connect((addr, &ca), None).await.unwrap();
    greeted.write_all(b"GET / HTTP/1.1\r\nHost:").await.unwrap();
    let within = |seconds| std::time::Duration::from_secs(seconds);
    let (mut one, mut other) = ([0; 1], Vec::new());
    let (handshake, head) = tokio::join!(
        tokio::time::timeout(within(15), silent.read(&mut one)),
        tokio::time::timeout(within(40), greeted.read_to_end(&mut other)),
    );
    assert!(matches!(handshake, Ok(Ok(0) | Err(_))), "{handshake:?}");
    assert!(head.is_ok(), "still connected");
}

/// One that was revoked does not pass for none.
#[tokio::test(flavor = "multi_thread")]
async fn a_revoked_certificate_does_not_connect() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca = Ca::new();
    let addr = server(&ca, Some(&ca.revoking(7))).await;
    let revoked = ca.cert(7, None, &[A]);
    let valid = ca.cert(8, None, &[A]);
    assert_eq!(
        ask((addr, &ca), Some(&valid), "GET", "/").await.unwrap(),
        200
    );
    assert!(ask((addr, &ca), Some(&revoked), "GET", "/").await.is_err());
    assert_eq!(ask((addr, &ca), None, "GET", "/").await.unwrap(), 403);
}
