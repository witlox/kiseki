//! Test PKI shared by the keyserver tests: a cluster CA and member
//! certificates for 127.0.0.1 / localhost.
#![allow(dead_code, clippy::unwrap_used)]

use kiseki_keymanager::KeyGroupTls;
use kiseki_transport::config::TlsConfig;
use rcgen::{CertificateParams, Issuer, KeyPair};

/// A test cluster CA: its PEM and the issuer that signs member certs.
pub struct TestCa {
    pub pem: String,
    issuer: Issuer<'static, KeyPair>,
}

pub fn test_ca(name: &str) -> TestCa {
    let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    let key = KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();
    TestCa {
        pem: cert.pem(),
        issuer: Issuer::new(params, key),
    }
}

/// A certificate for `cn` valid for 127.0.0.1 and `localhost`, signed by
/// `signer`: `(cert_pem, key_pem)`.
pub fn member_cert(signer: &TestCa, cn: &str) -> (String, String) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, cn);
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

/// mTLS for one key-group member: a certificate signed by `signer`,
/// trusting `trust` as the cluster CA.
pub fn member_tls(signer: &TestCa, trust: &TestCa, cn: &str) -> KeyGroupTls {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (cert_pem, key_pem) = member_cert(signer, cn);
    let (client, _) = TlsConfig::client_config(
        trust.pem.as_bytes(),
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
    )
    .unwrap();
    let server = TlsConfig::server_config(
        trust.pem.as_bytes(),
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
    )
    .unwrap();
    KeyGroupTls {
        client: std::sync::Arc::new(client),
        server: std::sync::Arc::new(server),
    }
}
