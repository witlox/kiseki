//! ADR-059 D3, for NFS: a client's own certificate, with a pass in it that says who it is.
//!
//! No authority signs such a certificate. TLS shows that whoever connects has its private
//! key, and the pass, which the cluster sealed, says whose key that is. This module reads the
//! certificate; whether the pass counts is judged after the handshake.

use std::sync::Arc;

use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::prelude::FromDer;

use crate::roles::{
    OU_ADMIN, OU_AUDIT_RECEIVER, OU_SRE_INCIDENT_RESPONSE, OU_SRE_ON_CALL, OU_TENANT_ADMIN,
};

/// Whatever has a name that begins so is taken by its pass only.
const ANY_VERSION: &str = "kiseki:nfs:";
/// As long as an RSA key of 4096 bits, and more.
const MAX_KEY: usize = 1024;
/// Subjects that have an office somewhere in the cluster.
const OFFICES: [&str; 5] = [
    OU_ADMIN,
    OU_SRE_ON_CALL,
    OU_SRE_INCIDENT_RESPONSE,
    OU_TENANT_ADMIN,
    OU_AUDIT_RECEIVER,
];
/// What stands before the pass, as a URI among the alternative names of the certificate.
pub const NFS_PASS: &str = "kiseki:nfs:v1:";

/// The pass in a certificate, and the key that it has to be for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShownPass {
    /// As it was given out.
    pub pass: String,
    /// SHA-256 of the certificate's public key (`SubjectPublicKeyInfo`).
    pub key: [u8; 32],
}

/// The same hash of the key `public`, before there is a certificate.
#[must_use]
pub fn key_hash(public: &[u8]) -> [u8; 32] {
    let made = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, public);
    let mut hash = [0; 32];
    hash.copy_from_slice(made.as_ref());
    hash
}

/// [`key_hash`] of `public`, if it is a public key as a certificate has it, alone.
#[must_use]
pub fn public_key_hash(public: &[u8]) -> Option<[u8; 32]> {
    let (rest, _) = x509_parser::x509::SubjectPublicKeyInfo::from_der(public).ok()?;
    let alone = rest.is_empty() && public.len() <= MAX_KEY;
    alone.then(|| key_hash(public))
}

/// [`key_hash`] of the key of a certificate.
#[must_use]
pub fn certificate_key_hash(cert_der: &[u8]) -> Option<[u8; 32]> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    Some(key_hash(cert.public_key().raw))
}

/// The pass that a certificate shows. `Err`: it means to show one, and is not made as such a
/// certificate is, so nobody is to take it. `None`: it is another kind of certificate.
#[must_use]
pub fn shown_pass(cert_der: &[u8]) -> Option<Result<ShownPass, &'static str>> {
    let (rest, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let mut passes = Vec::new();
    let mut others = false;
    for extension in cert.extensions() {
        let ParsedExtension::SubjectAlternativeName(names) = extension.parsed_extension() else {
            continue;
        };
        for name in &names.general_names {
            match name {
                GeneralName::URI(uri) if uri.starts_with(ANY_VERSION) => passes.push(*uri),
                GeneralName::URI(uri) if uri.starts_with("spiffe:") => others = true,
                _ => {}
            }
        }
    }
    let [pass] = passes[..] else {
        return (!passes.is_empty()).then_some(Err("it has more than one pass"));
    };
    let mut offices = cert.subject().iter_organizational_unit();
    if others || offices.any(|ou| ou.as_str().map_or(true, |ou| OFFICES.contains(&ou))) {
        return Some(Err("it has a pass and another name or role"));
    }
    let Some(pass) = pass.strip_prefix(NFS_PASS) else {
        return Some(Err("its pass is of a version that is not known here"));
    };
    if !rest.is_empty() {
        return Some(Err("something follows it"));
    }
    Some(Ok(ShownPass {
        pass: pass.to_owned(),
        key: key_hash(cert.public_key().raw),
    }))
}

/// Which client certificates the NFS listeners take: one with a pass, or whichever `others`
/// takes.
#[derive(Debug)]
pub(crate) struct NfsClientVerifier {
    others: Arc<dyn ClientCertVerifier>,
}

impl NfsClientVerifier {
    pub(crate) fn new(others: Arc<dyn ClientCertVerifier>) -> Self {
        Self { others }
    }
}

impl ClientCertVerifier for NfsClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    /// None: a client may leave out a certificate that none of the authorities named here
    /// signed.
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        match shown_pass(end_entity) {
            // The handshake shows that the client has its key. The pass is judged next.
            Some(Ok(_)) => Ok(ClientCertVerified::assertion()),
            Some(Err(why)) => Err(rustls::Error::General(why.to_owned())),
            None => self
                .others
                .verify_client_cert(end_entity, intermediates, now),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.others.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.others.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.others.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn certificate(uris: &[&str], ou: Option<&str>) -> (Vec<u8>, [u8; 32]) {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        for uri in uris {
            let uri = rcgen::SanType::URI((*uri).try_into().unwrap());
            params.subject_alt_names.push(uri);
        }
        if let Some(ou) = ou {
            let name = &mut params.distinguished_name;
            name.push(rcgen::DnType::OrganizationalUnitName, ou);
        }
        let key = rcgen::KeyPair::generate().unwrap();
        let made = params.self_signed(&key).unwrap().der().to_vec();
        (
            made,
            key_hash(&rcgen::PublicKeyData::subject_public_key_info(&key)),
        )
    }

    #[test]
    fn a_certificate_shows_its_pass_and_its_key() {
        let (made, key) = certificate(&["https://example.org", "kiseki:nfs:v1:abc"], Some("hpc"));
        let pass = "abc".to_owned();
        assert_eq!(shown_pass(&made), Some(Ok(ShownPass { pass, key })));
        for other in [
            &[][..],
            &["spiffe://kiseki/tenant/x"],
            &["kiseki:s3:v1:abc"],
        ] {
            assert_eq!(shown_pass(&certificate(other, None).0), None, "{other:?}");
        }
        assert_eq!(shown_pass(b"no certificate"), None);
    }

    #[test]
    fn a_pass_stands_alone() {
        let one = "kiseki:nfs:v1:abc";
        let tenant = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001";
        let node = "spiffe://cluster/fabric/1";
        let wrong: [(&[&str], Option<&str>); 10] = [
            (&[one, one], None),
            (&[one, "kiseki:nfs:v2:abc"], None),
            (&["kiseki:nfs:v2:abc"], None),
            (&["kiseki:nfs:"], None),
            (&[one, tenant], None),
            (&[node, one], None),
            (&[one], Some("admin")),
            (&[one], Some("tenant-admin")),
            (&[one], Some("sre-on-call")),
            (&[one], Some("audit-receiver")),
        ];
        for (uris, ou) in wrong {
            let shown = shown_pass(&certificate(uris, ou).0);
            assert!(matches!(shown, Some(Err(_))), "{uris:?} {ou:?}");
        }
        let (mut made, _) = certificate(&[one], None);
        made.push(0);
        assert!(matches!(shown_pass(&made), Some(Err(_))));
    }
}
