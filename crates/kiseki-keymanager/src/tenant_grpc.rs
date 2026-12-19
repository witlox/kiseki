//! `TenantKeyStoreService` (GH #332): the keyserver's delivery of
//! Internal-mode tenant keys to storage nodes.
//!
//! Served only by `kiseki-keyserver`, only over TLS that requires a
//! client certificate. Key delivery (`Ensure`, `Fetch`) requires a
//! `fabric` (storage node) certificate. Crypto-shred (D26a) never admits
//! one: `ShredTenantKeys` admits only the tenant's own certificate, and a
//! cluster admin shreds only through the break-glass RPCs
//! ([`crate::break_glass`]). Every other certificate gets
//! `PERMISSION_DENIED`.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_proto::v1::tenant_key_store_service_server::TenantKeyStoreService;
use kiseki_proto::v1::{
    ExecuteTenantShredResponse, ProposeTenantShredRequest, ProposeTenantShredResponse,
    RespondTenantShredRequest, ShredTenantKeysResponse, TenantKek, TenantKeysRequest,
    TenantKeysResponse, TenantShredRequestRef, TenantShredStepResponse,
};
use kiseki_transport::roles::ROLE_FABRIC;
use tonic::{Request, Response, Status};

use crate::break_glass::TenantResponse;
use crate::error::KeyManagerError;
use crate::tenant_keys::{TenantKeyGroup, TenantKeys};

/// D26a's default objection window: 24 hours.
pub const DEFAULT_SHRED_WINDOW: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// gRPC handler over one member of the tenant key group.
pub struct TenantKeyStoreGrpc {
    group: Arc<TenantKeyGroup>,
    shred_window: std::time::Duration,
}

impl TenantKeyStoreGrpc {
    /// Serve `group`, with D26a's default 24 h objection window. Must be
    /// served with TLS that requires a client certificate.
    #[must_use]
    pub fn new(group: Arc<TenantKeyGroup>) -> Self {
        Self {
            group,
            shred_window: DEFAULT_SHRED_WINDOW,
        }
    }

    /// The objection window fixed on each new break-glass request.
    #[must_use]
    pub fn with_shred_window(mut self, window: std::time::Duration) -> Self {
        self.shred_window = window;
        self
    }
}

fn leaf_cert<R>(request: &Request<R>) -> Result<Vec<u8>, Status> {
    request
        .peer_certs()
        .and_then(|c| c.first().map(|l| l.as_ref().to_vec()))
        .ok_or_else(|| Status::unauthenticated("a client certificate is required"))
}

/// D26a: a cluster admin's identity (`CN=…`), else `PERMISSION_DENIED`.
fn require_admin<R>(request: &Request<R>) -> Result<String, Status> {
    kiseki_transport::roles::admin_identity(&leaf_cert(request)?).ok_or_else(|| {
        Status::permission_denied(
            "break-glass shred steps need a cluster admin certificate (OU=admin)",
        )
    })
}

/// D26a-ii: the tenant whose admin the caller's certificate is, else
/// `PERMISSION_DENIED`. A workload certificate of the tenant (its SAN
/// without `OU=tenant-admin`) does not qualify.
fn require_tenant_admin<R>(request: &Request<R>) -> Result<OrgId, Status> {
    kiseki_transport::roles::tenant_admin_identity(&leaf_cert(request)?).ok_or_else(|| {
        Status::permission_denied(
            "this step needs the tenant admin's certificate (one spiffe://kiseki/tenant/<uuid> \
             SAN and OU=tenant-admin); a workload certificate may not",
        )
    })
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A crypto-shred audit record (I-A7: key destruction is a security event).
/// The keyserver has no audit-log sink yet (D29c), so the record is a
/// structured event on the `kiseki_audit` target.
fn audit(event: &str, tenant: Option<OrgId>, actor: &str, detail: &str) {
    tracing::warn!(
        target: "kiseki_audit",
        event,
        tenant = tenant.map(|t| t.0.to_string()).unwrap_or_default(),
        actor,
        detail,
        "crypto-shred audit"
    );
}

fn require_fabric<R>(request: &Request<R>) -> Result<(), Status> {
    let leaf = request
        .peer_certs()
        .and_then(|c| c.first().cloned())
        .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
    if kiseki_transport::roles::cluster_role_id(leaf.as_ref(), ROLE_FABRIC).is_some() {
        Ok(())
    } else {
        Err(Status::permission_denied(
            "tenant keys are delivered to storage-node (fabric) certificates only",
        ))
    }
}

fn tenant_of(req: &TenantKeysRequest) -> Result<OrgId, Status> {
    let raw = req
        .tenant_id
        .as_ref()
        .map(|t| t.value.as_str())
        .ok_or_else(|| Status::invalid_argument("tenant_id is required"))?;
    uuid::Uuid::parse_str(raw)
        .map(OrgId)
        .map_err(|_| Status::invalid_argument("tenant_id is not a UUID"))
}

fn to_status(e: &KeyManagerError) -> Status {
    match e {
        KeyManagerError::TenantNotFound => Status::not_found(e.to_string()),
        KeyManagerError::TenantShredded | KeyManagerError::ShredRefused(_) => {
            Status::failed_precondition(e.to_string())
        }
        KeyManagerError::Unavailable => Status::unavailable(e.to_string()),
        _ => Status::internal(e.to_string()),
    }
}

fn to_response(keys: &TenantKeys) -> TenantKeysResponse {
    TenantKeysResponse {
        keks: keys
            .keks()
            .map(|(epoch, k)| TenantKek {
                epoch,
                key_material: k.to_vec(),
            })
            .collect(),
        wrapped_root: keys.wrapped_root().to_vec(),
    }
}

#[tonic::async_trait]
impl TenantKeyStoreService for TenantKeyStoreGrpc {
    async fn ensure_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<TenantKeysResponse>, Status> {
        require_fabric(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        let keys = self.group.ensure(tenant).await.map_err(|e| to_status(&e))?;
        Ok(Response::new(to_response(&keys)))
    }

    async fn fetch_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<TenantKeysResponse>, Status> {
        require_fabric(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        let keys = self.group.fetch(tenant).await.map_err(|e| to_status(&e))?;
        Ok(Response::new(to_response(&keys)))
    }

    async fn shred_tenant_keys(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<Response<ShredTenantKeysResponse>, Status> {
        // D26a: the tenant shreds itself, through its admin (D26a-ii). A
        // storage node, a cluster admin, another tenant or the tenant's own
        // workload may not; a cluster admin uses the break-glass RPCs.
        let caller = require_tenant_admin(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        if caller != tenant {
            return Err(Status::permission_denied(
                "a tenant certificate may shred only its own tenant",
            ));
        }
        self.group.shred(tenant).await.map_err(|e| to_status(&e))?;
        audit(
            "crypto_shred",
            Some(tenant),
            "tenant",
            "tenant-initiated shred",
        );
        Ok(Response::new(ShredTenantKeysResponse {}))
    }

    async fn propose_tenant_shred(
        &self,
        request: Request<ProposeTenantShredRequest>,
    ) -> Result<Response<ProposeTenantShredResponse>, Status> {
        let admin = require_admin(&request)?;
        let req = request.get_ref();
        let tenant = tenant_of(&TenantKeysRequest {
            tenant_id: req.tenant_id.clone(),
        })?;
        if req.reason.trim().is_empty() {
            return Err(Status::invalid_argument(
                "a break-glass shred needs a reason",
            ));
        }
        let window_ms = u64::try_from(self.shred_window.as_millis()).unwrap_or(u64::MAX);
        let id = self
            .group
            .propose_shred(
                tenant,
                req.reason.clone(),
                admin.clone(),
                now_ms(),
                window_ms,
            )
            .await
            .map_err(|e| to_status(&e))?;
        audit(
            "crypto_shred_proposed",
            Some(tenant),
            &admin,
            &format!("request {id}: {}", req.reason),
        );
        Ok(Response::new(ProposeTenantShredResponse {
            request_id: id,
            window_seconds: self.shred_window.as_secs(),
        }))
    }

    async fn approve_tenant_shred(
        &self,
        request: Request<TenantShredRequestRef>,
    ) -> Result<Response<TenantShredStepResponse>, Status> {
        let admin = require_admin(&request)?;
        let id = request.get_ref().request_id;
        self.group
            .approve_shred(id, admin.clone())
            .await
            .map_err(|e| to_status(&e))?;
        let tenant = self.group.shred_request(id).await.map(|r| OrgId(r.tenant));
        audit(
            "crypto_shred_approved",
            tenant,
            &admin,
            &format!("request {id}"),
        );
        Ok(Response::new(TenantShredStepResponse {}))
    }

    async fn respond_tenant_shred(
        &self,
        request: Request<RespondTenantShredRequest>,
    ) -> Result<Response<TenantShredStepResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let req = request.get_ref();
        let (response, event) = if req.acknowledge {
            (TenantResponse::Acknowledged, "crypto_shred_acknowledged")
        } else {
            (TenantResponse::Objected, "crypto_shred_objected")
        };
        self.group
            .respond_shred(req.request_id, tenant, response)
            .await
            .map_err(|e| to_status(&e))?;
        audit(
            event,
            Some(tenant),
            "tenant",
            &format!("request {}", req.request_id),
        );
        Ok(Response::new(TenantShredStepResponse {}))
    }

    async fn execute_tenant_shred(
        &self,
        request: Request<TenantShredRequestRef>,
    ) -> Result<Response<ExecuteTenantShredResponse>, Status> {
        let admin = require_admin(&request)?;
        let id = request.get_ref().request_id;
        let tenant = self.group.shred_request(id).await.map(|r| OrgId(r.tenant));
        match self.group.execute_shred(id, now_ms()).await {
            Ok(acknowledged) => {
                let event = if acknowledged {
                    "crypto_shred"
                } else {
                    "crypto_shred_force_override"
                };
                audit(event, tenant, &admin, &format!("break-glass request {id}"));
                Ok(Response::new(ExecuteTenantShredResponse { acknowledged }))
            }
            Err(e) => {
                audit(
                    "crypto_shred_refused",
                    tenant,
                    &admin,
                    &format!("request {id}: {e}"),
                );
                Err(to_status(&e))
            }
        }
    }
}
