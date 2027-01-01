//! Cluster roles carried in certificates (GH #109).
//!
//! Intra-cluster certificates name their role in a SPIFFE URI SAN,
//! `spiffe://cluster/<role>/<id>`: storage nodes are `fabric`
//! (`kiseki-chunk-cluster::auth`), tenants `org` (I-Auth3), members of
//! the system key manager's Raft group `keyserver` (ADR-007). A cluster CA
//! signature says only that a certificate belongs to the cluster; the role
//! says what it may do.
//!
//! [`RoleClientVerifier`] and [`RoleServerVerifier`] wrap rustls's
//! `WebPKI` verifiers and additionally require a role, so a handshake with
//! a certificate of the wrong role fails before any byte is exchanged.

use std::fmt::Write as _;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::prelude::FromDer;

use crate::spiffe::SpiffeId;

/// Storage nodes (`kiseki-server`).
pub const ROLE_FABRIC: &str = "fabric";
/// Members of the system key manager's Raft group (`kiseki-keyserver`).
pub const ROLE_KEYSERVER: &str = "keyserver";

/// The subject OU that makes a certificate a cluster admin's (ADR-025
/// §"Authorization model": `StorageAdminService` is "cluster admin only",
/// authenticated by an "mTLS cert with admin OU").
pub const OU_ADMIN: &str = "admin";

/// ADR-025 §H5's read-only SRE role (D29f: the OU is the role name).
pub const OU_SRE_ON_CALL: &str = "sre-on-call";
/// ADR-025 §H5's incident-response SRE role: on-call plus scrub and repair.
pub const OU_SRE_INCIDENT_RESPONSE: &str = "sre-incident-response";

/// D26a-ii (owner decision, 2026-12-19): the subject OU that makes a
/// tenant certificate its tenant admin's. A certificate with the tenant's
/// canonical SAN and no such OU is a workload's, with data access only.
pub const OU_TENANT_ADMIN: &str = "tenant-admin";

/// The subject OU of the program that fetches a tenant's audit records (ADR-009 §7; the
/// owner's decision, 2027-01-01). It reaches nothing else: no data, and nothing of an admin's.
pub const OU_AUDIT_RECEIVER: &str = "audit-receiver";

/// An administrative role a certificate's subject OU names (ADR-025 §H5).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdminRole {
    /// OU=admin: the whole `StorageAdminService`.
    ClusterAdmin,
    /// OU=sre-on-call: read-only.
    SreOnCall,
    /// OU=sre-incident-response: read-only plus scrub and repair.
    SreIncidentResponse,
}

impl AdminRole {
    /// The OU string that names the role.
    #[must_use]
    pub fn ou(self) -> &'static str {
        match self {
            Self::ClusterAdmin => OU_ADMIN,
            Self::SreOnCall => OU_SRE_ON_CALL,
            Self::SreIncidentResponse => OU_SRE_INCIDENT_RESPONSE,
        }
    }
}

/// The certificate's subject common name, for naming its holder in a
/// record. It carries no authority.
#[must_use]
pub fn subject_cn(cert_der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let cn = cert.subject().iter_common_name().next()?;
    cn.as_str().ok().map(str::to_owned)
}

/// The administrative role and identity (`"CN=<cn>"`) a certificate
/// carries, or `None`: when it names none of the three role OUs, names
/// more than one (no certificate holds two roles), is the receiver of a
/// tenant's audit records, or does not parse.
/// Matching is exact; there is no prefix matching (D29f).
#[must_use]
pub fn admin_role(cert_der: &[u8]) -> Option<(AdminRole, String)> {
    if may_be_receiver(cert_der)? {
        return None;
    }
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let subject = cert.subject();
    let mut roles = subject
        .iter_organizational_unit()
        .filter_map(|ou| match ou.as_str().ok()? {
            OU_ADMIN => Some(AdminRole::ClusterAdmin),
            OU_SRE_ON_CALL => Some(AdminRole::SreOnCall),
            OU_SRE_INCIDENT_RESPONSE => Some(AdminRole::SreIncidentResponse),
            _ => None,
        });
    let role = roles.next()?;
    if roles.next().is_some() {
        return None;
    }
    let cn = subject
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .unwrap_or("");
    Some((role, format!("CN={cn}")))
}

/// The cluster-admin identity a certificate carries: `Some("CN=<cn>")` if
/// [`admin_role`] names it a cluster admin, else `None` (including when
/// it also names an SRE role, or does not parse). The identity is what
/// admin actions are attributed to in the audit log (I-A6).
#[must_use]
pub fn admin_identity(cert_der: &[u8]) -> Option<String> {
    match admin_role(cert_der)? {
        (AdminRole::ClusterAdmin, id) => Some(id),
        _ => None,
    }
}

/// [`admin_identity`] of a person: the certificate has a common name and
/// no SPIFFE URI at all. One that also names a node, a keyserver or a
/// tenant is a machine's or a workload's, whatever its OU says, and one
/// without a name would leave a record of nobody. For what only a person
/// may start: a system key rotation, a break-glass shred.
#[must_use]
pub fn admin_person(cert_der: &[u8]) -> Option<String> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    // Err: two SAN extensions, so one could hide a URI.
    let san = cert.subject_alternative_name().ok()?;
    let spiffe = san.is_some_and(|san| {
        san.value.general_names.iter().any(|name| {
            matches!(name, GeneralName::URI(uri)
                if uri.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("spiffe:")))
        })
    });
    if spiffe || subject_cn(cert_der).is_none_or(|cn| cn.trim().is_empty()) {
        return None;
    }
    admin_identity(cert_der)
}

/// The trust domain intra-cluster role URIs use.
const CLUSTER_TRUST_DOMAIN: &str = "cluster";

/// The id of `role` named in `cert_der`'s SAN (`spiffe://cluster/<role>/<id>`),
/// or `None` if the certificate does not parse or carries no such URI.
#[must_use]
pub fn cluster_role_id(cert_der: &[u8], role: &str) -> Option<String> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let ext = cert
        .extensions()
        .iter()
        .find(|e| e.oid == x509_parser::oid_registry::OID_X509_EXT_SUBJECT_ALT_NAME)?;
    let ParsedExtension::SubjectAlternativeName(san) = ext.parsed_extension() else {
        return None;
    };
    san.general_names.iter().find_map(|name| match name {
        GeneralName::URI(uri) => role_uri_id(uri, role)?.ok(),
        _ => None,
    })
}

/// `Some(Ok(id))` for a well-formed `spiffe://cluster/<role>/<id>`,
/// `Some(Err(()))` for a URI naming `role` whose id is not acceptable for
/// it, `None` for any other URI.
fn role_uri_id(uri: &str, role: &str) -> Option<Result<String, ()>> {
    let id = SpiffeId::parse(uri)?;
    if id.trust_domain != CLUSTER_TRUST_DOMAIN || id.path.len() != 2 || id.path[0] != role {
        return None;
    }
    let name = id.path[1].clone();
    Some(if role != ROLE_FABRIC || is_node_name(&name) {
        Ok(name)
    } else {
        Err(())
    })
}

/// A node's identity is its host name (D32a, D38c-d): lower case, no
/// trailing root dot, RFC 1123 labels of 1–63 letters, digits or hyphens
/// that neither start nor end with a hyphen, at most 253 bytes. An IPv4
/// literal satisfies this too; whether a production cluster accepts one is
/// decided where the identity is bound to a voter (D32a: IP in dev and test
/// only). An upper-case name is refused, not folded: two spellings of one
/// host would otherwise be two identities.
#[must_use]
pub fn is_node_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Whether `cert_der` names `role` at all, in any SAN URI and with an
/// acceptable id or not. A certificate that does not parse, or has two SAN
/// extensions, counts as naming it: a caller that uses this to refuse a
/// certificate with a second role must fail closed.
#[must_use]
pub fn names_cluster_role(cert_der: &[u8], role: &str) -> bool {
    let Ok((_, cert)) = x509_parser::certificate::X509Certificate::from_der(cert_der) else {
        return true;
    };
    match cert.subject_alternative_name() {
        Err(_) => true,
        Ok(None) => false,
        Ok(Some(san)) => san.value.general_names.iter().any(|name| match name {
            GeneralName::URI(uri) => role_uri_id(uri, role).is_some(),
            _ => false,
        }),
    }
}

/// The id of `role` in `cert_der`'s SAN, but only when the certificate
/// carries **exactly one** `spiffe://cluster/<role>/<id>` URI.
///
/// [`cluster_role_id`] returns the first match, so a certificate naming
/// two fabric ids would be read as whichever is listed first. A caller
/// that binds an identity to an authority (D29a step 2c: a forwarded audit
/// record's origin node) must refuse that certificate instead.
#[must_use]
pub fn unique_cluster_role_id(cert_der: &[u8], role: &str) -> Option<String> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    // The unique accessor: a certificate with two SAN extensions is
    // refused, so a second one cannot hide another fabric URI (adversary
    // review of 2c-1, L1). webpki rejects such a certificate at the
    // handshake too; this holds for an unverified one as well.
    let san = cert.subject_alternative_name().ok()??.value;
    // A URI that names the role with an unacceptable id still counts: a
    // certificate carrying it beside a good one is ambiguous, not unique.
    let mut ids = san.general_names.iter().filter_map(|name| match name {
        GeneralName::URI(uri) => role_uri_id(uri, role),
        _ => None,
    });
    let first = ids.next()?.ok()?;
    ids.next().is_none().then_some(first)
}

/// The org id `segment` spells, if it is the one canonical spelling: the
/// lower-case hyphenated form `Uuid` prints. `Uuid::parse_str` alone also
/// takes upper case, braces, `urn:uuid:` and the unhyphenated form, so one
/// tenant had five SANs (#442 S2 review F4). `None` for the cluster's own tenant.
fn canonical_org_id(segment: &str) -> Option<uuid::Uuid> {
    uuid::Uuid::parse_str(segment)
        .ok()
        .filter(|u| u.hyphenated().to_string() == segment)
        // Nobody is the cluster itself.
        .filter(|u| *u != kiseki_common::ids::OrgId::CLUSTER.0)
}

/// The tenant a certificate speaks for (I-Auth3, I-NG21): the org id of
/// its one `spiffe://kiseki/tenant/<uuid>` URI SAN, or `None`.
///
/// `None` also when the certificate carries more than one such URI (the
/// verified `tenant_san_count_unique`), a path below the tenant (I-Auth3:
/// workloads are not encoded in it), an id that is not a UUID in its one
/// canonical spelling (lower-case, hyphenated), any of the
/// three administrative OUs (D26a-viii), or a `spiffe://cluster/<role>/…` role URI: an admin or a cluster
/// member never speaks for a tenant. Nor does the receiver of a tenant's audit records
/// ([`audit_receiver_identity`]), whatever other OU it has.
#[must_use]
pub fn tenant_identity(cert_der: &[u8]) -> Option<kiseki_common::ids::OrgId> {
    if may_be_receiver(cert_der)? {
        return None;
    }
    tenant_named(cert_der)
}

/// Whether the subject has [`OU_AUDIT_RECEIVER`], or one that somebody may have meant as that: in
/// other letters, or that cannot be read. Taken for a workload's, such a certificate would have
/// access to data.
fn may_be_receiver(cert_der: &[u8]) -> Option<bool> {
    let letters = |ou: &str| {
        let all = ou.chars().filter(char::is_ascii_alphanumeric);
        all.map(|c| c.to_ascii_lowercase()).collect::<String>()
    };
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let mut all = cert.subject().iter_organizational_unit();
    Some(all.any(|ou| {
        ou.as_str()
            .map_or(true, |ou| letters(ou) == letters(OU_AUDIT_RECEIVER))
    }))
}

/// Whether the subject has exactly this OU. `None`: the certificate cannot be read.
fn has_ou(cert_der: &[u8], ou: &str) -> Option<bool> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let mut all = cert.subject().iter_organizational_unit();
    Some(all.any(|one| one.as_str().is_ok_and(|v| v == ou)))
}

/// The tenant in the SAN, for [`tenant_identity`] and [`audit_receiver_identity`].
fn tenant_named(cert_der: &[u8]) -> Option<kiseki_common::ids::OrgId> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    // Any administrative OU, not only `admin` (D26a-viii): a tenant SAN
    // beside `OU=sre-on-call` passed both as a workload and as an SRE.
    // Checked per OU rather than through `admin_role`, which returns
    // `None` for two role OUs and would let that certificate through.
    if cert.subject().iter_organizational_unit().any(|ou| {
        ou.as_str()
            .is_ok_and(|v| [OU_ADMIN, OU_SRE_ON_CALL, OU_SRE_INCIDENT_RESPONSE].contains(&v))
    }) {
        return None;
    }
    let ext = cert
        .extensions()
        .iter()
        .find(|e| e.oid == x509_parser::oid_registry::OID_X509_EXT_SUBJECT_ALT_NAME)?;
    let ParsedExtension::SubjectAlternativeName(san) = ext.parsed_extension() else {
        return None;
    };
    let mut tenants = Vec::new();
    for name in &san.general_names {
        let GeneralName::URI(uri) = name else {
            continue;
        };
        if uri.starts_with("spiffe://cluster/") {
            return None;
        }
        if let Some(rest) = uri.strip_prefix(TENANT_SAN_PREFIX) {
            tenants.push(canonical_org_id(rest));
        }
    }
    let count = u32::try_from(tenants.len()).unwrap_or(u32::MAX);
    if !kiseki_common::spiffe_san_kernel::tenant_san_count_unique(count) {
        return None;
    }
    tenants.pop().flatten().map(kiseki_common::ids::OrgId)
}

/// Until when a certificate is valid, in milliseconds since 1970.
#[must_use]
pub fn valid_until_ms(cert_der: &[u8]) -> Option<u64> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let seconds = u64::try_from(cert.validity().not_after.timestamp()).ok()?;
    seconds.checked_mul(1000)
}

/// Whether a certificate has `address` among its names. `None`: it cannot be read.
#[must_use]
pub fn names_address(cert_der: &[u8], address: std::net::IpAddr) -> Option<bool> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    let octets = match address {
        std::net::IpAddr::V4(v4) => v4.octets().to_vec(),
        std::net::IpAddr::V6(v6) => v6.octets().to_vec(),
    };
    Some(cert.extensions().iter().any(|e| {
        matches!(e.parsed_extension(), ParsedExtension::SubjectAlternativeName(san)
            if san.general_names.iter().any(|n|
                matches!(n, GeneralName::IPAddress(named) if *named == octets)))
    }))
}

/// The tenant whose admin a certificate is (D26a-ii): [`tenant_identity`]
/// names a tenant and the subject carries `OU=tenant-admin` (exact
/// match) and a name (CN), by which this admin is told from another. `None` for a
/// workload certificate of the same tenant.
#[must_use]
pub fn tenant_admin_identity(cert_der: &[u8]) -> Option<kiseki_common::ids::OrgId> {
    // The native listener asks this for each request: a workload's certificate is
    // read once for it.
    if has_ou(cert_der, OU_TENANT_ADMIN)? && has_name(cert_der) {
        tenant_identity(cert_der)
    } else {
        None
    }
}

fn has_name(cert_der: &[u8]) -> bool {
    subject_cn(cert_der).is_some_and(|cn| !cn.is_empty())
}

/// The tenant whose audit records a certificate may fetch: it has the tenant's SAN, a name, and
/// of the OUs that say what somebody is this one alone.
#[must_use]
pub fn audit_receiver_identity(cert_der: &[u8]) -> Option<kiseki_common::ids::OrgId> {
    let admin = [
        OU_TENANT_ADMIN,
        OU_ADMIN,
        OU_SRE_ON_CALL,
        OU_SRE_INCIDENT_RESPONSE,
    ]
    .iter()
    .any(|ou| has_ou(cert_der, ou) != Some(false));
    let receiver = has_ou(cert_der, OU_AUDIT_RECEIVER)? && !admin;
    if receiver && has_name(cert_der) {
        tenant_named(cert_der)
    } else {
        None
    }
}

/// What a tenant's admin is called, in records and in lists of rights: with the tenant,
/// because two tenants may use one name. `None` as [`tenant_admin_identity`].
#[must_use]
pub fn tenant_admin_name(cert_der: &[u8]) -> Option<String> {
    name_within(cert_der, tenant_admin_identity(cert_der)?, "admin")
}

/// What the receiver of a tenant's audit records is called. `None` as [`audit_receiver_identity`].
#[must_use]
pub fn audit_receiver_name(cert_der: &[u8]) -> Option<String> {
    name_within(
        cert_der,
        audit_receiver_identity(cert_der)?,
        "audit receiver",
    )
}

fn name_within(cert_der: &[u8], tenant: kiseki_common::ids::OrgId, what: &str) -> Option<String> {
    let mut cn = subject_cn(cert_der)?;
    // The audit log refuses an actor over 256 bytes. Two long names may begin alike.
    if let Some((cut, _)) = cn.char_indices().nth(40) {
        let whole = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, cn.as_bytes());
        cn.truncate(cut);
        cn.push_str("… #");
        for byte in &whole.as_ref()[..12] {
            let _ = write!(cn, "{byte:02x}");
        }
    }
    Some(format!("tenant {} {what} CN={cn}", tenant.0))
}

/// I-NG21's canonical tenant SAN prefix.
const TENANT_SAN_PREFIX: &str = "spiffe://kiseki/tenant/";

/// I-T1 on a single-tenant surface (S3, NFS), which serves every request
/// as the bootstrap tenant until per-request authentication lands
/// (escalation 2026-12-15 row 1): whether a client certificate may
/// connect. A certificate that carries any tenant SAN must name exactly
/// `bootstrap`; otherwise another tenant's certificate would be served
/// the bootstrap tenant's data. A certificate naming no tenant (an
/// admin's, a cluster member's) is not refused here, but that of the receiver
/// of a tenant's audit records is.
#[must_use]
pub fn single_tenant_surface_admits(cert_der: &[u8], bootstrap: kiseki_common::ids::OrgId) -> bool {
    may_be_receiver(cert_der) == Some(false)
        && names_a_tenant(cert_der)
            .is_some_and(|names| !names || tenant_identity(cert_der) == Some(bootstrap))
}

/// ADR-058 D3: whether a client certificate may connect to S3, which serves
/// every tenant. One that names a tenant names exactly one, in the canonical
/// form. One that names none (an admin's, a cluster member's) may connect,
/// and is nobody there without a signature.
#[must_use]
pub fn every_tenant_surface_admits(cert_der: &[u8]) -> bool {
    may_be_receiver(cert_der) == Some(false)
        && names_a_tenant(cert_der)
            .is_some_and(|names| !names || tenant_identity(cert_der).is_some())
}

/// Whether a certificate has a tenant SAN, however it is formed. `None` if it
/// cannot be read.
fn names_a_tenant(cert_der: &[u8]) -> Option<bool> {
    let (_, cert) = x509_parser::certificate::X509Certificate::from_der(cert_der).ok()?;
    Some(cert.extensions().iter().any(|e| {
        matches!(e.parsed_extension(), ParsedExtension::SubjectAlternativeName(san)
            if san.general_names.iter().any(|n|
                matches!(n, GeneralName::URI(u) if u.starts_with(TENANT_SAN_PREFIX))))
    }))
}

/// Server side for a surface that tenants use: verifies a client certificate
/// against the cluster CA, then requires [`single_tenant_surface_admits`] or
/// [`every_tenant_surface_admits`].
#[derive(Debug)]
pub struct TenantClientVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    /// The only tenant that the surface serves, `None` if it serves all.
    only: Option<kiseki_common::ids::OrgId>,
}

impl TenantClientVerifier {
    /// Wrap `inner` (a `WebPKI` client verifier) to admit only `bootstrap`.
    #[must_use]
    pub fn new(inner: Arc<dyn ClientCertVerifier>, bootstrap: kiseki_common::ids::OrgId) -> Self {
        let only = Some(bootstrap);
        Self { inner, only }
    }

    /// Wrap `inner` to admit any one tenant.
    #[must_use]
    pub fn every(inner: Arc<dyn ClientCertVerifier>) -> Self {
        Self { inner, only: None }
    }
}

impl ClientCertVerifier for TenantClientVerifier {
    fn offer_client_auth(&self) -> bool {
        self.inner.offer_client_auth()
    }

    fn client_auth_mandatory(&self) -> bool {
        self.inner.client_auth_mandatory()
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let ok = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        let admitted = match self.only {
            Some(bootstrap) => single_tenant_surface_admits(end_entity, bootstrap),
            None => every_tenant_surface_admits(end_entity),
        };
        if admitted {
            Ok(ok)
        } else {
            Err(rustls::Error::General(
                "certificate names a tenant this surface does not serve".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn wrong_role(role: &str) -> rustls::Error {
    rustls::Error::General(format!("peer certificate does not carry the {role} role"))
}

/// Server side: verifies a client certificate against the cluster CA,
/// then requires `role`.
#[derive(Debug)]
pub struct RoleClientVerifier {
    inner: Arc<dyn ClientCertVerifier>,
    role: &'static str,
}

impl RoleClientVerifier {
    /// Wrap `inner` (a `WebPKI` client verifier) to also require `role`.
    #[must_use]
    pub fn new(inner: Arc<dyn ClientCertVerifier>, role: &'static str) -> Self {
        Self { inner, role }
    }
}

impl ClientCertVerifier for RoleClientVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        self.inner.root_hint_subjects()
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let ok = self
            .inner
            .verify_client_cert(end_entity, intermediates, now)?;
        cluster_role_id(end_entity, self.role)
            .map(|_| ok)
            .ok_or_else(|| wrong_role(self.role))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

/// Client side: verifies the server certificate against the cluster CA,
/// then requires `role`, so a client never talks to a peer of the wrong
/// role that answers at an expected address.
#[derive(Debug)]
pub struct RoleServerVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    role: &'static str,
}

impl RoleServerVerifier {
    /// Wrap `inner` (a `WebPKI` server verifier) to also require `role`.
    #[must_use]
    pub fn new(inner: Arc<dyn ServerCertVerifier>, role: &'static str) -> Self {
        Self { inner, role }
    }
}

impl ServerCertVerifier for RoleServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let ok = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        cluster_role_id(end_entity, self.role)
            .map(|_| ok)
            .ok_or_else(|| wrong_role(self.role))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cert_with_subject(cn: &str, ous: &[&str]) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, cn);
        for ou in ous {
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationalUnitName, *ou);
        }
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    /// ADR-059 D3: Linux checks a data server by its address.
    #[test]
    fn a_certificate_says_for_which_addresses_it_is() {
        let names = ["node-1".to_owned(), "10.0.0.7".into(), "::1".into()];
        let params = rcgen::CertificateParams::new(names).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let is_for = |ip: &str| names_address(cert.der(), ip.parse().unwrap());
        assert_eq!(is_for("10.0.0.7"), Some(true));
        assert_eq!(is_for("::1"), Some(true));
        assert_eq!(is_for("10.0.0.8"), Some(false));
        assert_eq!(names_address(b"none", [10, 0, 0, 7].into()), None);
    }

    /// ADR-025: only a certificate whose subject carries OU=admin is a
    /// cluster admin's. A tenant's OU (its id) and a role-less cert are not.
    #[test]
    fn only_the_admin_ou_names_a_cluster_admin() {
        assert_eq!(
            admin_identity(&cert_with_subject("ops-alice", &["admin"])).as_deref(),
            Some("CN=ops-alice")
        );
        assert_eq!(
            admin_identity(&cert_with_subject(
                "t",
                &["00000000-0000-0000-0000-000000000001"]
            )),
            None
        );
        assert_eq!(admin_identity(&cert_with_subject("x", &[])), None);
        assert_eq!(
            admin_identity(&cert_with_subject("x", &["Admin"])),
            None,
            "exact match"
        );
        assert_eq!(admin_identity(b"not a certificate"), None);
    }

    /// D29f: an SRE role OU names that role, exactly; an SRE is not a
    /// cluster admin.
    #[test]
    fn an_admin_who_is_no_machine_and_has_a_name() {
        let with = |cn: Option<&str>, ou: &str, uri: Option<&str>| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.distinguished_name = rcgen::DistinguishedName::new();
            if let Some(cn) = cn {
                params
                    .distinguished_name
                    .push(rcgen::DnType::CommonName, cn);
            }
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationalUnitName, ou);
            params
                .subject_alt_names
                .extend(uri.map(|u| rcgen::SanType::URI(u.try_into().unwrap())));
            let key = rcgen::KeyPair::generate().unwrap();
            admin_person(params.self_signed(&key).unwrap().der())
        };
        assert_eq!(with(Some("ann"), "admin", None).as_deref(), Some("CN=ann"));
        assert_eq!(with(Some("ann"), "sre-on-call", None), None);
        for uri in [
            "spiffe://cluster/fabric/node-1",
            "spiffe://cluster/keyserver/ks-1",
            "SPIFFE://kiseki/tenant/00000000-0000-0000-0000-000000000001",
        ] {
            assert_eq!(with(Some("ann"), "admin", Some(uri)), None, "{uri}");
        }
        for nobody in [None, Some(" ")] {
            assert_eq!(with(nobody, "admin", None), None, "{nobody:?}");
        }
    }

    #[test]
    fn exactly_one_role_ou_names_an_admin_role() {
        assert_eq!(
            admin_role(&cert_with_subject("sam", &["sre-on-call"])),
            Some((AdminRole::SreOnCall, "CN=sam".to_owned()))
        );
        assert_eq!(
            admin_role(&cert_with_subject("ira", &["sre-incident-response"])),
            Some((AdminRole::SreIncidentResponse, "CN=ira".to_owned()))
        );
        assert_eq!(
            admin_identity(&cert_with_subject("sam", &["sre-on-call"])),
            None
        );
        // Exact match only. (rcgen keeps one OU per subject, so a
        // certificate naming two roles cannot be minted here; admin_role
        // refuses one by construction.)
        for ou in ["sre", "sre-on-call-x", "SRE-ON-CALL", "sre-incident"] {
            assert_eq!(admin_role(&cert_with_subject("x", &[ou])), None, "{ou}");
        }
    }

    /// I-T1: a single-tenant surface admits the bootstrap tenant's
    /// certificate and one naming no tenant, and refuses one naming any
    /// other tenant, or several tenants.
    #[test]
    fn a_single_tenant_surface_refuses_another_tenants_certificate() {
        let boot = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
        let b = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001";
        let other = "spiffe://kiseki/tenant/6f1d9c3e-0b7a-4f6e-9a51-2c4d8e7f0a12";
        assert!(single_tenant_surface_admits(&cert_with_uris(&[b]), boot));
        assert!(single_tenant_surface_admits(&cert_with_uris(&[]), boot));
        assert!(!single_tenant_surface_admits(
            &cert_with_uris(&[other]),
            boot
        ));
        assert!(!single_tenant_surface_admits(
            &cert_with_uris(&[b, other]),
            boot
        ));
        // A tenant URI beside a cluster role URI names no tenant
        // (`tenant_identity` is None), yet carries one: refused.
        assert!(!single_tenant_surface_admits(
            &cert_with_uris(&[other, "spiffe://cluster/fabric/node-1"]),
            boot
        ));
        assert!(!single_tenant_surface_admits(
            &cert_with_uris(&["spiffe://kiseki/tenant/NOT-CANONICAL"]),
            boot
        ));
        assert!(!single_tenant_surface_admits(b"not a certificate", boot));
    }

    /// ADR-058 D3: S3 admits any one tenant's certificate and one that names
    /// none. One that names a tenant, but not clearly, is refused and does
    /// not pass for one without a tenant.
    #[test]
    fn a_surface_for_every_tenant_refuses_an_unclear_one() {
        let one = "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001";
        let other = "spiffe://kiseki/tenant/6f1d9c3e-0b7a-4f6e-9a51-2c4d8e7f0a12";
        let fabric = "spiffe://cluster/fabric/node-1";
        for uris in [&[one][..], &[other], &[], &[fabric]] {
            assert!(
                every_tenant_surface_admits(&cert_with_uris(uris)),
                "{uris:?}"
            );
        }
        let odd = "spiffe://kiseki/tenant/6F1D9C3E-0B7A-4F6E-9A51-2C4D8E7F0A12";
        for uris in [&[one, other][..], &[one, one], &[odd], &[other, fabric]] {
            assert!(
                !every_tenant_surface_admits(&cert_with_uris(uris)),
                "{uris:?}"
            );
        }
        assert!(!every_tenant_surface_admits(b"not a certificate"));
    }

    fn cert_with_uris(uris: &[&str]) -> Vec<u8> {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        for u in uris {
            params
                .subject_alt_names
                .push(rcgen::SanType::URI((*u).try_into().unwrap()));
        }
        let key = rcgen::KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().to_vec()
    }

    /// D29a step 2c: an identity bound to an authority must be unique. A
    /// certificate naming two fabric ids is refused, though the first-match
    /// reader would accept it.
    #[test]
    fn a_certificate_naming_two_fabric_ids_has_no_unique_one() {
        let one = cert_with_uris(&["spiffe://cluster/fabric/node-1"]);
        assert_eq!(
            unique_cluster_role_id(&one, ROLE_FABRIC).as_deref(),
            Some("node-1")
        );
        let two = cert_with_uris(&[
            "spiffe://cluster/fabric/node-1",
            "spiffe://cluster/fabric/node-2",
        ]);
        assert_eq!(
            cluster_role_id(&two, ROLE_FABRIC).as_deref(),
            Some("node-1"),
            "the first-match reader takes either"
        );
        assert_eq!(unique_cluster_role_id(&two, ROLE_FABRIC), None);
        // Another role alongside does not make the fabric id ambiguous.
        let mixed = cert_with_uris(&[
            "spiffe://cluster/fabric/node-3",
            "spiffe://cluster/admin/ops",
        ]);
        assert_eq!(
            unique_cluster_role_id(&mixed, ROLE_FABRIC).as_deref(),
            Some("node-3")
        );
        assert_eq!(
            unique_cluster_role_id(&cert_with_uris(&[]), ROLE_FABRIC),
            None
        );
    }

    /// D38c-d: a node is named by its lower-case host name. Upper case, a
    /// trailing root dot, an empty or over-long label, and a label edged
    /// with a hyphen are refused; a malformed fabric URI beside a good one
    /// leaves no unique id.
    #[test]
    fn a_fabric_id_must_be_a_lower_case_host_name() {
        for good in [
            "node-1",
            "kiseki-node1",
            "9",
            "n1.rack4.example.org",
            "10.0.0.7",
        ] {
            assert!(is_node_name(good), "{good}");
            let uri = format!("spiffe://cluster/fabric/{good}");
            assert_eq!(
                cluster_role_id(&cert_with_uris(&[&uri]), ROLE_FABRIC).as_deref(),
                Some(good)
            );
        }
        for bad in [
            "Node-1",
            "n1.example.org.",
            "-n1",
            "n1-",
            "n1..example",
            "n_1",
            &"a".repeat(64),
        ] {
            assert!(!is_node_name(bad), "{bad}");
            let uri = format!("spiffe://cluster/fabric/{bad}");
            assert_eq!(
                cluster_role_id(&cert_with_uris(&[&uri]), ROLE_FABRIC),
                None,
                "{bad}"
            );
        }
        // The 253-byte limit (review F1): 254 bytes of well-formed labels is
        // refused, 253 accepted. The earlier over-length case ended in `..b`
        // and was refused for its empty label, so the limit was unpinned.
        let at_limit = format!("{}b", "a.".repeat(126));
        assert_eq!(at_limit.len(), 253);
        assert!(is_node_name(&at_limit));
        let over = format!("{}bb", "a.".repeat(126));
        assert_eq!(over.len(), 254);
        assert!(!is_node_name(&over), "a 254-byte name passed");
        // The keyserver role keeps any SPIFFE-legal id.
        assert_eq!(
            cluster_role_id(
                &cert_with_uris(&["spiffe://cluster/keyserver/KS_1"]),
                ROLE_KEYSERVER
            )
            .as_deref(),
            Some("KS_1")
        );
        let mixed = cert_with_uris(&[
            "spiffe://cluster/fabric/node-1",
            "spiffe://cluster/fabric/Node-1",
        ]);
        assert_eq!(unique_cluster_role_id(&mixed, ROLE_FABRIC), None);
    }

    /// A second SAN extension cannot hide another fabric URI: a
    /// certificate carrying two is refused outright.
    #[test]
    fn a_second_san_extension_is_refused() {
        let uri = b"spiffe://cluster/fabric/node-2";
        let mut content = vec![0x30, u8::try_from(uri.len() + 2).unwrap(), 0x86];
        content.push(u8::try_from(uri.len()).unwrap());
        content.extend_from_slice(uri);
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names.push(rcgen::SanType::URI(
            "spiffe://cluster/fabric/node-1".try_into().unwrap(),
        ));
        params
            .custom_extensions
            .push(rcgen::CustomExtension::from_oid_content(
                &[2, 5, 29, 17],
                content,
            ));
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap().der().to_vec();
        assert_eq!(unique_cluster_role_id(&cert, ROLE_FABRIC), None);
    }

    /// D26a-viii: a tenant SAN under any administrative OU is no
    /// tenant's. `OU=sre-on-call` beside a tenant SAN passed both as that
    /// tenant's workload and as an SRE; two role OUs, which `admin_role`
    /// refuses, must not fall through to a tenant either.
    #[test]
    fn a_tenant_san_under_an_admin_ou_names_no_tenant() {
        let uri = "spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1";
        let cert = |ous: &[&str]| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            for ou in ous {
                params
                    .distinguished_name
                    .push(rcgen::DnType::OrganizationalUnitName, *ou);
            }
            params
                .subject_alt_names
                .push(rcgen::SanType::URI(uri.try_into().unwrap()));
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        };
        assert!(
            tenant_identity(&cert(&[])).is_some(),
            "a workload is the tenant's"
        );
        for ous in [
            &[OU_ADMIN][..],
            &[OU_SRE_ON_CALL],
            &[OU_SRE_INCIDENT_RESPONSE],
            &[OU_SRE_ON_CALL, OU_SRE_INCIDENT_RESPONSE],
        ] {
            assert_eq!(tenant_identity(&cert(ous)), None, "{ous:?}");
        }
    }

    /// D26a-ii: a tenant certificate is its admin's only with
    /// `OU=tenant-admin`; without it, the same tenant SAN is a workload.
    #[test]
    fn only_the_tenant_admin_ou_names_a_tenant_admin() {
        let id = "00000000-0000-0000-0000-0000000000a1";
        let uri = format!("spiffe://kiseki/tenant/{id}");
        let cert = |ous: &[&str]| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            for ou in ous {
                params
                    .distinguished_name
                    .push(rcgen::DnType::OrganizationalUnitName, *ou);
            }
            params
                .subject_alt_names
                .push(rcgen::SanType::URI(uri.as_str().try_into().unwrap()));
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        };
        let org = kiseki_common::ids::OrgId(uuid::Uuid::parse_str(id).unwrap());
        assert_eq!(tenant_admin_identity(&cert(&["tenant-admin"])), Some(org));
        assert_eq!(
            tenant_identity(&cert(&[])),
            Some(org),
            "a workload is the tenant's"
        );
        assert_eq!(tenant_admin_identity(&cert(&[])), None, "but not its admin");
        assert_eq!(
            tenant_admin_identity(&cert(&["Tenant-Admin"])),
            None,
            "exact match"
        );
        assert_eq!(tenant_admin_identity(&cert(&["admin"])), None);
        assert_eq!(
            tenant_admin_identity(&cert_with_subject("x", &["tenant-admin"])),
            None,
            "the OU without a tenant SAN names no tenant"
        );
    }

    /// `I-Auth6`: who fetches a tenant's audit records is no admin and no workload of it, and
    /// nobody is two of them. A surface that tenants use does not let it in.
    #[test]
    fn the_audit_receiver_is_nothing_else() {
        let org = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(0xa1));
        let uri = format!("spiffe://kiseki/tenant/{}", org.0);
        let cert = |cn: Option<&str>, ous: &[&str], uris: &[&str]| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.distinguished_name = rcgen::DistinguishedName::new();
            let subject = &mut params.distinguished_name;
            if let Some(cn) = cn {
                subject.push(rcgen::DnType::CommonName, cn);
            }
            for (n, ou) in ous.iter().enumerate() {
                // `rcgen` has each kind once; the second goes by its number.
                let kind = match n {
                    0 => rcgen::DnType::OrganizationalUnitName,
                    _ => rcgen::DnType::CustomDnType(vec![2, 5, 4, 11]),
                };
                subject.push(kind, *ou);
            }
            let uris = uris
                .iter()
                .map(|u| rcgen::SanType::URI((*u).try_into().unwrap()));
            params.subject_alt_names = uris.collect();
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        };
        let receiver = cert(Some("r"), &[OU_AUDIT_RECEIVER], &[&uri]);
        assert_eq!(audit_receiver_identity(&receiver), Some(org));
        let name = format!("tenant {} audit receiver CN=r", org.0);
        assert_eq!(audit_receiver_name(&receiver), Some(name));
        assert_eq!(tenant_identity(&receiver), None, "it has no data");
        assert_eq!(tenant_admin_identity(&receiver), None);
        assert_eq!(tenant_admin_name(&receiver), None);
        assert!(!every_tenant_surface_admits(&receiver));
        assert!(!single_tenant_surface_admits(&receiver, org));

        for other in [OU_TENANT_ADMIN, OU_ADMIN, OU_SRE_ON_CALL] {
            let both = cert(Some("r"), &[other, OU_AUDIT_RECEIVER], &[&uri]);
            assert_eq!(has_ou(&both, other), Some(true));
            assert_eq!(has_ou(&both, OU_AUDIT_RECEIVER), Some(true));
            assert_eq!(audit_receiver_identity(&both), None, "{other}");
            assert_eq!(tenant_identity(&both), None, "{other}");
            assert_eq!(tenant_admin_identity(&both), None, "{other}");
            assert_eq!(admin_role(&both), None, "{other}");
        }
        let node = "spiffe://cluster/fabric/node-1";
        for not_one in [
            cert(None, &[OU_AUDIT_RECEIVER], &[&uri]),
            cert(Some(""), &[OU_AUDIT_RECEIVER], &[&uri]),
            cert(Some("r"), &["Audit-Receiver"], &[&uri]),
            cert(Some("r"), &[], &[&uri]),
            cert(Some("r"), &[OU_AUDIT_RECEIVER], &[]),
            cert(Some("r"), &[OU_AUDIT_RECEIVER], &[&uri, &uri]),
            cert(Some("r"), &[OU_AUDIT_RECEIVER], &[&uri, node]),
        ] {
            assert_eq!(audit_receiver_identity(&not_one), None);
            assert_eq!(audit_receiver_name(&not_one), None);
        }
        // One that is not well written is not a workload's for that, and one without a tenant is
        // not let in as that of a node is.
        for ou in ["Audit-Receiver", "audit receiver", "AUDIT_RECEIVER"] {
            let written = cert(Some("r"), &[ou], &[&uri]);
            assert_eq!(tenant_identity(&written), None, "{ou}");
            assert!(!every_tenant_surface_admits(&written), "{ou}");
        }
        let nobodys = cert(Some("r"), &[OU_AUDIT_RECEIVER], &[]);
        assert!(!every_tenant_surface_admits(&nobodys));
        assert!(!single_tenant_surface_admits(&nobodys, org));
        let of = |ou| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            let subject = &mut params.distinguished_name;
            subject.push(rcgen::DnType::OrganizationalUnitName, ou);
            params.subject_alt_names = vec![rcgen::SanType::URI(uri.as_str().try_into().unwrap())];
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        };
        let text = rcgen::string::BmpString::try_from(OU_AUDIT_RECEIVER).unwrap();
        let unreadable = of(rcgen::DnValue::BmpString(text));
        assert_eq!(tenant_identity(&unreadable), None);
        assert_eq!(
            tenant_identity(&of(rcgen::DnValue::Utf8String("research".into()))),
            Some(org)
        );
    }

    /// I-Acc1: two admins of a tenant are two, however long their names are, and one
    /// without a name is nobody. The audit log takes the name.
    #[test]
    fn an_admin_is_told_from_every_other_one_by_the_name() {
        let named = |cn: Option<&str>| {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params.distinguished_name = rcgen::DistinguishedName::new();
            let subject = &mut params.distinguished_name;
            subject.push(rcgen::DnType::OrganizationalUnitName, "tenant-admin");
            if let Some(cn) = cn {
                subject.push(rcgen::DnType::CommonName, cn);
            }
            let uri = "spiffe://kiseki/tenant/00000000-0000-0000-0000-0000000000a1";
            params.subject_alt_names = vec![rcgen::SanType::URI(uri.try_into().unwrap())];
            let key = rcgen::KeyPair::generate().unwrap();
            let der = params.self_signed(&key).unwrap().der().to_vec();
            assert_eq!(
                tenant_admin_identity(&der).is_some(),
                cn.is_some_and(|cn| !cn.is_empty())
            );
            tenant_admin_name(&der)
        };
        let long = "é".repeat(63);
        let [one, two] = ["1", "2"].map(|end| named(Some(&format!("{long}{end}"))).unwrap());
        assert_ne!(one, two);
        assert!(one.len() <= 256, "{}", one.len());
        assert!(named(Some("carol")).unwrap().ends_with(" admin CN=carol"));
        assert_eq!(named(Some("")), None);
        assert_eq!(named(None), None);
    }

    /// D26a: only a single canonical tenant SAN names a tenant; an admin,
    /// a cluster member, two tenants or a workload path name none.
    #[test]
    fn only_one_canonical_tenant_san_names_a_tenant() {
        let id = "00000000-0000-0000-0000-0000000000a1";
        let want = Some(kiseki_common::ids::OrgId(
            uuid::Uuid::parse_str(id).unwrap(),
        ));
        assert_eq!(
            tenant_identity(&cert_with_uris(&[&format!("spiffe://kiseki/tenant/{id}")])),
            want
        );
        for uris in [
            vec![
                format!("spiffe://kiseki/tenant/{id}"),
                format!("spiffe://kiseki/tenant/{id}"),
            ],
            vec![format!("spiffe://kiseki/tenant/{id}/workload/w")],
            vec!["spiffe://kiseki/tenant/org-pharma".to_owned()],
            vec!["spiffe://kiseki/tenant/dev".to_owned()],
            // The cluster itself (`I-NG7`).
            vec![format!("spiffe://kiseki/tenant/{}", uuid::Uuid::max())],
            // One tenant, one spelling (#442 S2 review F4): `Uuid::parse_str`
            // also takes these, so each named the same tenant as `{id}`.
            vec![format!("spiffe://kiseki/tenant/{}", id.to_uppercase())],
            vec![format!("spiffe://kiseki/tenant/{{{id}}}")],
            vec![format!("spiffe://kiseki/tenant/urn:uuid:{id}")],
            vec![format!("spiffe://kiseki/tenant/{}", id.replace('-', ""))],
            vec![format!("spiffe://cluster/org/{id}")],
            vec![
                format!("spiffe://kiseki/tenant/{id}"),
                "spiffe://cluster/fabric/node-1".to_owned(),
            ],
            vec![],
        ] {
            let refs: Vec<&str> = uris.iter().map(String::as_str).collect();
            assert_eq!(
                tenant_identity(&cert_with_uris(&refs)),
                None,
                "accepted {uris:?}"
            );
        }
        assert_eq!(tenant_identity(&cert_with_subject("ops", &["admin"])), None);
        assert_eq!(tenant_identity(b"not a certificate"), None);
    }

    #[test]
    fn reads_only_the_named_cluster_role() {
        let ks = cert_with_uris(&["spiffe://cluster/keyserver/ks-1"]);
        assert_eq!(
            cluster_role_id(&ks, ROLE_KEYSERVER).as_deref(),
            Some("ks-1")
        );
        assert_eq!(cluster_role_id(&ks, ROLE_FABRIC), None);

        let node = cert_with_uris(&[
            "spiffe://cluster/org/00000000-0000-0000-0000-000000000001",
            "spiffe://cluster/fabric/node-7",
        ]);
        assert_eq!(
            cluster_role_id(&node, ROLE_FABRIC).as_deref(),
            Some("node-7")
        );
        assert_eq!(cluster_role_id(&node, ROLE_KEYSERVER), None);

        for bad in [
            "spiffe://cluster/keyserver/",
            "spiffe://cluster/keyserver",
            "spiffe://other/keyserver/ks-1",
            "spiffe://cluster/keyserver/ks-1/extra",
        ] {
            let c = cert_with_uris(&[bad]);
            assert_eq!(cluster_role_id(&c, ROLE_KEYSERVER), None, "accepted {bad}");
        }
        assert_eq!(cluster_role_id(b"not a certificate", ROLE_FABRIC), None);
    }
}
