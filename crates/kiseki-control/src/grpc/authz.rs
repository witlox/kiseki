//! Per-method authorization for `ControlService` gRPC (ADV-S3).
//!
//! Classifies each RPC method as tenant-scoped or admin-only.
//! Admin-only methods require the caller to have cluster admin role
//! (extracted from mTLS cert OU or SPIFFE SAN by the server runtime).

use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Identity, Requester};
use tonic::{Request, Status};

/// Caller role extracted from mTLS certificate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallerRole {
    /// Cluster administrator — can call all methods.
    ClusterAdmin,
    /// A tenant's certificate: exactly one canonical
    /// `spiffe://kiseki/tenant/<uuid>` SAN (I-NG21). It may act on its own
    /// tenant only. It is the tenant admin's: the server makes no caller of
    /// this role from a workload's certificate (D26a-ii).
    Tenant(OrgId),
    /// The program that fetches this tenant's audit records (`OU=audit-receiver`, ADR-009 §7;
    /// `I-Auth6`). It may ask for what it needs for that, and for nothing else.
    AuditReceiver(OrgId),
    /// An SRE certificate (ADR-025 §H5, D29f). It reaches only
    /// `StorageAdminService`'s read RPCs, so every `ControlService`
    /// method refuses it.
    Sre,
    /// Unknown / unauthenticated (plaintext dev mode).
    Unknown,
}

/// The caller's role as the *server* established it, put in the request
/// extensions by the server's interceptor (`kiseki-server`
/// `control_tls_interceptor`: from the mTLS certificate, ADR-025's admin
/// OU; `control_plaintext_interceptor`: the development profile without
/// TLS). A client cannot set request extensions, only metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthenticatedRole(pub CallerRole);

/// The cluster admin's identity (`CN=<cn>`) as the server read it from the
/// certificate, put in the request extensions beside [`AuthenticatedRole`].
/// Absent without TLS, where there is no certificate to read.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthenticatedIdentity(pub String);

/// The caller's role, read only from [`AuthenticatedRole`].
///
/// Before 2026-12-18 this read a client-supplied `x-kiseki-role` header,
/// which nothing in the server set, and treated a missing header as
/// cluster admin, so every caller was a cluster admin. A request without
/// a server-established role is now `Unknown`, which admin-only methods
/// refuse.
pub fn extract_role<T>(req: &Request<T>) -> CallerRole {
    req.extensions()
        .get::<AuthenticatedRole>()
        .map_or(CallerRole::Unknown, |r| r.0)
}

/// Require admin role or return `PERMISSION_DENIED`.
pub fn require_admin<T>(req: &Request<T>) -> Result<(), Status> {
    let role = extract_role(req);
    if role == CallerRole::ClusterAdmin {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "this operation requires cluster admin role",
        ))
    }
}

/// Require the cluster admin or any tenant, or return `PERMISSION_DENIED`:
/// for tenant-admin reads that name no org (the flavor catalog,
/// `api-contracts.md`).
pub fn require_admin_or_any_tenant<T>(req: &Request<T>) -> Result<(), Status> {
    match extract_role(req) {
        CallerRole::ClusterAdmin | CallerRole::Tenant(_) => Ok(()),
        _ => Err(Status::permission_denied(
            "this operation requires cluster admin or a tenant certificate",
        )),
    }
}

/// Require the cluster admin, or the tenant `org` names, or return
/// `PERMISSION_DENIED`. `org` is the request's org id as text; one that is
/// not a UUID names no tenant.
pub fn require_admin_or_tenant<T>(req: &Request<T>, org: &str) -> Result<(), Status> {
    match extract_role(req) {
        CallerRole::ClusterAdmin => Ok(()),
        CallerRole::Tenant(t) if names_tenant(org, t) => Ok(()),
        _ => Err(Status::permission_denied(
            "this operation requires cluster admin or the tenant's own certificate",
        )),
    }
}

/// The tenant whose admin asks, or `PERMISSION_DENIED`: for what a tenant
/// does for itself and the cluster admin may not do in its place (I-T4). The
/// request does not say which tenant.
pub fn require_tenant_admin<T>(req: &Request<T>) -> Result<OrgId, Status> {
    match extract_role(req) {
        CallerRole::Tenant(t) => Ok(t),
        _ => Err(Status::permission_denied(
            "this operation requires a tenant admin's certificate \
             (its tenant SAN and OU=tenant-admin; I-T4, I-Auth6)",
        )),
    }
}

/// The tenant whose audit records the caller may fetch: its receiver's certificate, or its admin's.
pub fn require_receiver<T>(req: &Request<T>) -> Result<OrgId, Status> {
    match extract_role(req) {
        CallerRole::Tenant(t) | CallerRole::AuditReceiver(t) => Ok(t),
        _ => Err(Status::permission_denied(
            "this operation requires the certificate of a tenant's audit receiver or of its admin \
             (its tenant SAN and OU=audit-receiver or OU=tenant-admin; I-T4, I-Auth6)",
        )),
    }
}

/// The same admin as whoever asks for something in the tenant's data: by office, under
/// the name in the certificate (ADR-059 D3).
///
/// # Errors
/// As [`require_tenant_admin`].
#[allow(clippy::result_large_err)]
pub fn tenant_admin<T>(req: &Request<T>) -> Result<Requester, Status> {
    let tenant = require_tenant_admin(req)?;
    let identity = Identity {
        issuer: "certificate".to_owned(),
        subject: super::control_service::control_actor(req),
        groups: Vec::new().into(),
    };
    Ok(Requester::tenant_admin(tenant, identity))
}

/// Require the tenant `org` names, and not the cluster admin: I-T4, the
/// cluster admin's access to a tenant needs that tenant's approval, so
/// the cluster admin cannot grant it to itself.
pub fn require_tenant<T>(req: &Request<T>, org: &str) -> Result<(), Status> {
    check_tenant(extract_role(req), org)
}

/// [`require_tenant`] for a role already read from the request.
pub fn check_tenant(role: CallerRole, org: &str) -> Result<(), Status> {
    match role {
        CallerRole::Tenant(t) if names_tenant(org, t) => Ok(()),
        _ => Err(Status::permission_denied(
            "this operation requires the tenant's own certificate (I-T4)",
        )),
    }
}

fn names_tenant(org: &str, tenant: OrgId) -> bool {
    uuid::Uuid::parse_str(org).is_ok_and(|u| u == tenant.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::metadata::MetadataValue;

    fn with_role(role: CallerRole) -> Request<()> {
        let mut req = Request::new(());
        req.extensions_mut().insert(AuthenticatedRole(role));
        req
    }

    #[test]
    fn require_admin_rejects_tenant() {
        let t = OrgId(uuid::Uuid::from_u128(7));
        assert!(require_admin(&with_role(CallerRole::Tenant(t))).is_err());
        assert!(require_admin(&with_role(CallerRole::Sre)).is_err());
    }

    /// A tenant acts on its own org only. The cluster admin may provision,
    /// but cannot approve its own access (I-T4). An SRE or an
    /// unauthenticated caller does neither.
    #[test]
    fn tenant_methods_admit_only_their_tenant() {
        let a = OrgId(uuid::Uuid::from_u128(1));
        let b = OrgId(uuid::Uuid::from_u128(2));
        let a_text = a.0.to_string();
        let tenant_a = with_role(CallerRole::Tenant(a));
        let tenant_b = with_role(CallerRole::Tenant(b));
        let admin = with_role(CallerRole::ClusterAdmin);
        let sre = with_role(CallerRole::Sre);
        let nobody = with_role(CallerRole::Unknown);

        assert!(require_admin_or_tenant(&tenant_a, &a_text).is_ok());
        assert!(require_admin_or_tenant(&admin, &a_text).is_ok());
        assert!(require_admin_or_tenant(&tenant_b, &a_text).is_err());
        assert!(require_admin_or_tenant(&sre, &a_text).is_err());
        assert!(require_admin_or_tenant(&nobody, &a_text).is_err());
        assert!(require_admin_or_tenant(&tenant_a, "not-a-uuid").is_err());

        assert!(require_tenant(&tenant_a, &a_text).is_ok());
        assert!(
            require_tenant(&admin, &a_text).is_err(),
            "admin approved itself"
        );
        assert!(require_tenant(&tenant_b, &a_text).is_err());
        assert!(require_tenant(&sre, &a_text).is_err());
    }

    #[test]
    fn require_admin_accepts_cluster_admin() {
        assert!(require_admin(&with_role(CallerRole::ClusterAdmin)).is_ok());
    }

    /// The client-set header no longer grants anything, and a request
    /// with no server-established role is not an admin.
    #[test]
    fn a_role_header_or_no_role_is_not_an_admin() {
        let mut req = Request::new(());
        req.metadata_mut()
            .insert("x-kiseki-role", MetadataValue::from_static("cluster-admin"));
        assert_eq!(extract_role(&req), CallerRole::Unknown);
        assert!(require_admin(&req).is_err(), "a header claim made an admin");
        assert!(
            require_admin(&Request::new(())).is_err(),
            "no role made an admin"
        );
    }
}
