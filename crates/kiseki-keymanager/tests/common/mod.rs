//! Test PKI shared by the keyserver tests: a cluster CA and certificates
//! for 127.0.0.1 / localhost carrying a cluster role
//! (`spiffe://cluster/<role>/<id>`, `kiseki_transport::roles`).
#![allow(dead_code, clippy::unwrap_used)]

use kiseki_keymanager::KeyGroupTls;
use kiseki_transport::config::TlsConfig;
use kiseki_transport::roles::ROLE_KEYSERVER;
use rcgen::{CertificateParams, Issuer, KeyPair};

/// A test cluster CA: its PEM and the issuer that signs certificates.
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

/// A certificate for `id` valid for 127.0.0.1 and `localhost`, signed by
/// `signer`, carrying `spiffe://cluster/<role>/<id>` when `role` is set:
/// `(cert_pem, key_pem)`.
pub fn role_cert(signer: &TestCa, id: &str, role: Option<&str>) -> (String, String) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, id);
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    if let Some(role) = role {
        params.subject_alt_names.push(rcgen::SanType::URI(
            format!("spiffe://cluster/{role}/{id}").try_into().unwrap(),
        ));
    }
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

/// As [`role_cert`], with a fixed serial number, for revocation tests.
pub fn role_cert_with_serial(
    signer: &TestCa,
    id: &str,
    role: &str,
    serial: u64,
) -> (String, String) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params.serial_number = Some(rcgen::SerialNumber::from(serial));
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, id);
    params
        .subject_alt_names
        .push(rcgen::SanType::IpAddress("127.0.0.1".parse().unwrap()));
    params.subject_alt_names.push(rcgen::SanType::URI(
        format!("spiffe://cluster/{role}/{id}").try_into().unwrap(),
    ));
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

/// A CRL signed by `signer` revoking `serials`, as PEM.
pub fn crl_pem(signer: &TestCa, serials: &[u64]) -> String {
    let params = rcgen::CertificateRevocationListParams {
        this_update: rcgen::date_time_ymd(2026, 1, 1),
        next_update: rcgen::date_time_ymd(2099, 1, 1),
        crl_number: rcgen::SerialNumber::from(1u64),
        issuing_distribution_point: None,
        revoked_certs: serials
            .iter()
            .map(|s| rcgen::RevokedCertParams {
                serial_number: rcgen::SerialNumber::from(*s),
                revocation_time: rcgen::date_time_ymd(2026, 1, 2),
                reason_code: Some(rcgen::RevocationReason::KeyCompromise),
                invalidity_date: None,
            })
            .collect(),
        key_identifier_method: rcgen::KeyIdMethod::Sha256,
    };
    params.signed_by(&signer.issuer).unwrap().pem().unwrap()
}

/// A keyserver member's certificate.
pub fn member_cert(signer: &TestCa, id: &str) -> (String, String) {
    role_cert(signer, id, Some(ROLE_KEYSERVER))
}

/// Key-group mTLS from a given certificate, trusting `trust` as the
/// cluster CA and requiring the keyserver role on both ends, as
/// `kiseki-keyserver` does.
pub fn tls_from(trust: &TestCa, cert_pem: &str, key_pem: &str) -> KeyGroupTls {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let (ca, cert, key) = (
        trust.pem.as_bytes(),
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
    );
    let client =
        TlsConfig::client_config_requiring_server_role(ca, cert, key, ROLE_KEYSERVER).unwrap();
    let server =
        TlsConfig::server_config_requiring_client_role(ca, cert, key, None, ROLE_KEYSERVER)
            .unwrap();
    KeyGroupTls {
        client: std::sync::Arc::new(client),
        server: std::sync::Arc::new(server),
    }
}

/// mTLS for one key-group member with a keyserver certificate signed by
/// `signer`, trusting `trust`.
pub fn member_tls(signer: &TestCa, trust: &TestCa, id: &str) -> KeyGroupTls {
    let (cert, key) = member_cert(signer, id);
    tls_from(trust, &cert, &key)
}

/// D26a: a cluster admin's certificate (subject OU=admin, CN=`cn`).
pub fn admin_cert(signer: &TestCa, cn: &str) -> (String, String) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, cn);
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationalUnitName, "admin");
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}

/// D26a: a tenant admin's certificate, naming the tenant by I-NG21's
/// canonical SAN `spiffe://kiseki/tenant/<org>`, with `OU=tenant-admin`
/// (D26a-ii).
pub fn tenant_cert(signer: &TestCa, org: uuid::Uuid) -> (String, String) {
    tenant_cert_with(signer, org, Some("tenant-admin"))
}

/// D26a-ii: a workload certificate of the tenant: its SAN, no OU.
pub fn workload_cert(signer: &TestCa, org: uuid::Uuid) -> (String, String) {
    tenant_cert_with(signer, org, None)
}

fn tenant_cert_with(signer: &TestCa, org: uuid::Uuid, ou: Option<&str>) -> (String, String) {
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, format!("tenant-{org}"));
    if let Some(ou) = ou {
        params
            .distinguished_name
            .push(rcgen::DnType::OrganizationalUnitName, ou);
    }
    params.subject_alt_names.push(rcgen::SanType::URI(
        format!("spiffe://kiseki/tenant/{org}").try_into().unwrap(),
    ));
    let key = KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, &signer.issuer).unwrap();
    (cert.pem(), key.serialize_pem())
}
