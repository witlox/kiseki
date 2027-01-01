//! Whether the first message of a client proves of which tenant it is (`I-NG25`, ADR-056 L4,
//! steps 4 to 7).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use kiseki_common::ids::OrgId;
use kiseki_proto::attestation::CxiAttestationEnvelope;
use rustls::pki_types::{CertificateDer, UnixTime};
use rustls::server::danger::ClientCertVerifier;
use x509_parser::oid_registry::{OID_EC_P256, OID_KEY_TYPE_EC_PUBLIC_KEY};
use x509_parser::prelude::FromDer as _;

use crate::native::san_interceptor::{named_by, InterceptError};

/// The clock of who made it may be off by as much.
const CLOCKS_DIFFER: Duration = Duration::from_secs(30);

/// Why a message does not hold.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// No certificate of this cluster that is valid now.
    Chain,
    /// It names no tenant, or several. With the tag that the other listeners use.
    Certificate(&'static str),
    /// The message says another name than the certificate.
    Name,
    /// The ticket was given to another tenant.
    OthersTicket,
    Time,
    /// Not on P-256.
    Key,
    Signature,
}

impl Fault {
    /// For the audit log. `None`: whoever sent it has shown nothing of this cluster, and could
    /// fill the log.
    pub(crate) const fn on_record(&self) -> Option<&'static str> {
        match self {
            Self::Chain => None,
            Self::Certificate(tag) => Some(tag),
            Self::Name => Some("ATTESTATION_SAN_MISMATCH"),
            Self::OthersTicket => Some("TICKET_OF_ANOTHER_TENANT"),
            Self::Time => Some("ATTESTATION_TIME"),
            Self::Key => Some("ATTESTATION_KEY"),
            Self::Signature => Some("ATTESTATION_SIGNATURE"),
        }
    }

    pub(crate) const fn label(&self) -> &'static str {
        match self {
            Self::Chain => "chain",
            Self::Certificate(_) => "certificate",
            Self::Name => "name",
            Self::OthersTicket => "others_ticket",
            Self::Time => "time",
            Self::Key => "key",
            Self::Signature => "signature",
        }
    }
}

/// Until when the certificate is valid, if `sent` holds at `now` for a ticket of `tenant`.
pub(crate) fn check(
    verifier: &Arc<dyn ClientCertVerifier>,
    sent: &CxiAttestationEnvelope,
    tenant: OrgId,
    now: SystemTime,
) -> Result<u64, Fault> {
    let chain = sent.cert_chain_der.iter();
    let chain: Vec<_> = chain.map(|der| CertificateDer::from(&der[..])).collect();
    let (leaf, between) = chain.split_first().ok_or(Fault::Chain)?;
    let since = now.duration_since(UNIX_EPOCH).map_err(|_| Fault::Time)?;
    let valid = verifier.verify_client_cert(leaf, between, UnixTime::since_unix_epoch(since));
    valid.map_err(|_| Fault::Chain)?;
    let named = named_by(leaf);
    let (name, shown) = named.map_err(|e: InterceptError| Fault::Certificate(e.reason_tag()))?;
    if name.as_str() != sent.canonical_san {
        return Err(Fault::Name);
    }
    if uuid::Uuid::parse_str(name.tenant_id()) != Ok(tenant.0) {
        return Err(Fault::OthersTicket);
    }
    let made = Duration::from_millis(sent.issued_at_ms);
    if made.abs_diff(since) > CLOCKS_DIFFER {
        return Err(Fault::Time);
    }
    let (_, leaf) =
        x509_parser::certificate::X509Certificate::from_der(leaf).map_err(|_| Fault::Key)?;
    let key = leaf.public_key();
    let curve = key.algorithm.parameters.as_ref();
    let curve = curve.and_then(|of| of.as_oid().ok());
    if key.algorithm.algorithm != OID_KEY_TYPE_EC_PUBLIC_KEY || curve != Some(OID_EC_P256) {
        return Err(Fault::Key);
    }
    let signed =
        CxiAttestationEnvelope::signed(&sent.canonical_san, sent.issued_at_ms, &sent.nonce);
    UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &key.subject_public_key.data)
        .verify(&signed, &sent.signature)
        .map_err(|_| Fault::Signature)?;
    // One that does not say it is over.
    Ok(shown.valid_until_ms().unwrap_or(0))
}
