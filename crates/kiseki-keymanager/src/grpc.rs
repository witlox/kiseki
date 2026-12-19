//! gRPC service implementation for the Key Manager.
//!
//! Wraps a `dyn KeyManagerOps` behind the tonic-generated
//! `KeyManagerService` trait. Maps domain errors to `tonic::Status`.

use std::sync::Arc;

use kiseki_common::tenancy::KeyEpoch as DomainKeyEpoch;
use kiseki_proto::v1::key_manager_service_server::KeyManagerService;
use kiseki_proto::v1::{
    CurrentEpochRequest, CurrentEpochResponse, FetchMasterKeyRequest, FetchMasterKeyResponse,
    KeyManagerHealthRequest, KeyManagerHealthResponse, RotateSystemKeyRequest,
    RotateSystemKeyResponse,
};
use kiseki_transport::roles::{ROLE_FABRIC, ROLE_KEYSERVER};
use tonic::{Request, Response, Status};

use crate::epoch::KeyManagerOps;
use crate::error::KeyManagerError;

/// gRPC handler wrapping a `KeyManagerOps` implementation.
///
/// `T: ?Sized` so callers can pass `Arc<dyn KeyManagerOps>` (the
/// runtime swaps between an `InstrumentedKeyManager` wrapper and
/// the bare `PersistentKeyStore` based on `KISEKI_OBSERVABILITY`).
pub struct KeyManagerGrpc<T: KeyManagerOps + ?Sized> {
    ops: Arc<T>,
    /// `true` only in `kiseki-keyserver` (ADR-007 amendment, GH #109):
    /// `FetchMasterKey` returns the key to storage-node (`fabric`)
    /// certificates, `RotateSystemKey` is keyserver-only, and every RPC
    /// requires a cluster role. `false` everywhere else (the storage
    /// server's own UI-facing instance): no key material leaves.
    delivering: bool,
    /// D26c-ii: the key group's profile, reported in `CurrentEpoch`.
    /// Empty when not set.
    profile: String,
}

impl<T: KeyManagerOps + ?Sized> KeyManagerGrpc<T> {
    /// A handler that never returns key material.
    #[must_use]
    pub fn new(ops: Arc<T>) -> Self {
        Self {
            ops,
            delivering: false,
            profile: String::new(),
        }
    }

    /// The keyserver's handler: delivers master keys to storage nodes
    /// over the mTLS connection it is served on. Must only be served
    /// with TLS that requires a client certificate; a request with no
    /// peer certificate is refused.
    #[must_use]
    pub fn delivering(ops: Arc<T>) -> Self {
        Self {
            ops,
            delivering: true,
            profile: String::new(),
        }
    }

    /// Report `profile` as the key group's deployment profile (D26c-ii).
    /// The keyserver passes its own, which it has agreed with the group.
    #[must_use]
    pub fn with_profile(mut self, profile: &str) -> Self {
        profile.clone_into(&mut self.profile);
        self
    }

    /// In delivering mode, require the caller's certificate to carry one
    /// of `roles`; otherwise allow.
    fn require_role<R>(&self, request: &Request<R>, roles: &[&str]) -> Result<(), Status> {
        if !self.delivering {
            return Ok(());
        }
        let certs = request
            .peer_certs()
            .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
        let leaf = certs
            .first()
            .ok_or_else(|| Status::unauthenticated("a client certificate is required"))?;
        if roles
            .iter()
            .any(|r| kiseki_transport::roles::cluster_role_id(leaf.as_ref(), r).is_some())
        {
            Ok(())
        } else {
            Err(Status::permission_denied(format!(
                "this call requires a {} certificate",
                roles.join(" or ")
            )))
        }
    }
}

fn to_status(e: &KeyManagerError) -> Status {
    match e {
        KeyManagerError::EpochNotFound(_) | KeyManagerError::TenantNotFound => {
            Status::not_found(e.to_string())
        }
        KeyManagerError::KeyGenerationFailed => Status::internal(e.to_string()),
        KeyManagerError::Unavailable => Status::unavailable(e.to_string()),
        KeyManagerError::RotationInProgress => Status::already_exists(e.to_string()),
        // A shredded tenant is gone for good: FAILED_PRECONDITION, not
        // NOT_FOUND, so a caller cannot mistake it for one not yet created.
        KeyManagerError::Misconfigured(_)
        | KeyManagerError::TenantShredded
        | KeyManagerError::ShredRefused(_) => Status::failed_precondition(e.to_string()),
    }
}

/// Convert a domain `KeyEpoch` to the proto `KeyEpoch` message.
fn to_proto_epoch(epoch: DomainKeyEpoch) -> kiseki_proto::v1::KeyEpoch {
    kiseki_proto::v1::KeyEpoch { value: epoch.0 }
}

#[tonic::async_trait]
impl<T: KeyManagerOps + Send + Sync + ?Sized + 'static> KeyManagerService for KeyManagerGrpc<T> {
    async fn fetch_master_key(
        &self,
        request: Request<FetchMasterKeyRequest>,
    ) -> Result<Response<FetchMasterKeyResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.FetchMasterKey");
        // Delivery (ADR-003 "Serves: master_key to authenticated
        // kiseki-server processes"; ADR-007 amendment 2026-12-16): only a
        // storage node's certificate receives key material, and only
        // from the keyserver's delivering handler.
        self.require_role(&request, &[ROLE_FABRIC])?;
        let req = request.into_inner();
        let epoch_val = req
            .epoch
            .ok_or_else(|| Status::invalid_argument("epoch required"))?;
        let epoch = DomainKeyEpoch(epoch_val.value);

        let key = self
            .ops
            .fetch_master_key(epoch)
            .await
            .map_err(|e| to_status(&e))?;
        let key_material = if self.delivering {
            key.material().to_vec()
        } else {
            Vec::new()
        };

        Ok(Response::new(FetchMasterKeyResponse {
            key_material,
            epoch: Some(to_proto_epoch(epoch)),
            algorithm: "AES-256-GCM".into(),
            created_at: None,
        }))
    }

    async fn current_epoch(
        &self,
        request: Request<CurrentEpochRequest>,
    ) -> Result<Response<CurrentEpochResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.CurrentEpoch");
        self.require_role(&request, &[ROLE_FABRIC, ROLE_KEYSERVER])?;
        let epoch = self.ops.current_epoch().await.map_err(|e| to_status(&e))?;
        let retained: Vec<kiseki_proto::v1::KeyEpoch> = self
            .ops
            .list_epochs()
            .await
            .into_iter()
            .filter(|e| !e.is_current)
            .map(|e| to_proto_epoch(e.epoch))
            .collect();

        Ok(Response::new(CurrentEpochResponse {
            current: Some(to_proto_epoch(epoch)),
            retained,
            profile: self.profile.clone(),
        }))
    }

    async fn rotate_system_key(
        &self,
        request: Request<RotateSystemKeyRequest>,
    ) -> Result<Response<RotateSystemKeyResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.RotateSystemKey");
        // Storage nodes never rotate the system key.
        self.require_role(&request, &[ROLE_KEYSERVER])?;
        let new_epoch = self.ops.rotate().await.map_err(|e| to_status(&e))?;
        Ok(Response::new(RotateSystemKeyResponse {
            new_epoch: Some(to_proto_epoch(new_epoch)),
        }))
    }

    async fn health(
        &self,
        request: Request<KeyManagerHealthRequest>,
    ) -> Result<Response<KeyManagerHealthResponse>, Status> {
        let _s = kiseki_tracing::span("KeyManagerService.Health");
        self.require_role(&request, &[ROLE_FABRIC, ROLE_KEYSERVER])?;
        let epoch = self.ops.current_epoch().await.map_err(|e| to_status(&e))?;
        Ok(Response::new(KeyManagerHealthResponse {
            current_epoch: Some(to_proto_epoch(epoch)),
            raft_members: Vec::new(), // filled by Raft layer
            leader: 0,                // filled by Raft layer
            healthy: true,
        }))
    }
}
