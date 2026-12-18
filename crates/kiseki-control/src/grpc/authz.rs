//! Per-method authorization for `ControlService` gRPC (ADV-S3).
//!
//! Classifies each RPC method as tenant-scoped or admin-only.
//! Admin-only methods require the caller to have cluster admin role
//! (extracted from mTLS cert OU or SPIFFE SAN by the server runtime).

use tonic::{Request, Status};

/// Caller role extracted from mTLS certificate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CallerRole {
    /// Cluster administrator — can call all methods.
    ClusterAdmin,
    /// Tenant administrator — can call tenant-scoped methods only.
    TenantAdmin,
    /// Unknown / unauthenticated (plaintext dev mode).
    Unknown,
}

/// Methods that require cluster admin role.
const ADMIN_ONLY_METHODS: &[&str] = &[
    "set_maintenance_mode",
    "register_peer",
    "list_peers",
    "set_retention_hold",
    "release_retention_hold",
    "set_compliance_tags",
    "set_quota",
    "list_flavors",
    "match_flavor",
];

/// Check if a method name requires admin authorization.
#[must_use]
pub fn is_admin_only(method: &str) -> bool {
    ADMIN_ONLY_METHODS.contains(&method)
}

/// The caller's role as the *server* established it, put in the request
/// extensions by the server's interceptor (`kiseki-server`
/// `control_tls_interceptor`: from the mTLS certificate, ADR-025's admin
/// OU; `control_plaintext_interceptor`: the development profile without
/// TLS). A client cannot set request extensions, only metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuthenticatedRole(pub CallerRole);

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

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::metadata::MetadataValue;

    #[test]
    fn admin_only_methods_classified() {
        assert!(is_admin_only("set_maintenance_mode"));
        assert!(is_admin_only("register_peer"));
        assert!(!is_admin_only("create_organization"));
        assert!(!is_admin_only("create_project"));
    }

    fn with_role(role: CallerRole) -> Request<()> {
        let mut req = Request::new(());
        req.extensions_mut().insert(AuthenticatedRole(role));
        req
    }

    #[test]
    fn require_admin_rejects_tenant() {
        assert!(require_admin(&with_role(CallerRole::TenantAdmin)).is_err());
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
