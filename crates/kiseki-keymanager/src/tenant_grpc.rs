//! `TenantKeyStoreService` (GH #332): the keyserver's delivery of
//! Internal-mode tenant keys to storage nodes.
//!
//! Served only by `kiseki-keyserver`, only over TLS that requires a
//! client certificate. Every RPC requires a `fabric` (storage node)
//! certificate: tenants, keyservers and role-less certificates get
//! `PERMISSION_DENIED`.

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_proto::v1::tenant_key_store_service_server::TenantKeyStoreService;
use kiseki_proto::v1::{ShredTenantKeysResponse, TenantKek, TenantKeysRequest, TenantKeysResponse};
use kiseki_transport::roles::ROLE_FABRIC;
use tonic::{Request, Response, Status};

use crate::error::KeyManagerError;
use crate::tenant_keys::{TenantKeyGroup, TenantKeys};

/// gRPC handler over one member of the tenant key group.
pub struct TenantKeyStoreGrpc {
    group: Arc<TenantKeyGroup>,
}

impl TenantKeyStoreGrpc {
    /// Serve `group`. Must be served with TLS that requires a client
    /// certificate.
    #[must_use]
    pub fn new(group: Arc<TenantKeyGroup>) -> Self {
        Self { group }
    }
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
        KeyManagerError::TenantShredded => Status::failed_precondition(e.to_string()),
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
        require_fabric(&request)?;
        let tenant = tenant_of(request.get_ref())?;
        self.group.shred(tenant).await.map_err(|e| to_status(&e))?;
        Ok(Response::new(ShredTenantKeysResponse {}))
    }
}
