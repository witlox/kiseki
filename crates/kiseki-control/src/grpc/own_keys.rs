//! The calls for [`crate::own_keys`], for the tenant's admin alone.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};
use uuid::Uuid;

use super::authz::require_tenant_admin;
use super::control_service::{control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::own_keys::{Opened, OwnKeyAtNode};

fn id_of(bytes: &[u8]) -> Result<Uuid, Status> {
    Uuid::from_slice(bytes).map_err(|_| Status::invalid_argument("an id has 16 bytes"))
}

fn bytes_32(bytes: &[u8]) -> Result<[u8; 32], Status> {
    let bytes = bytes.try_into();
    bytes.map_err(|_| Status::invalid_argument("a digest, a check and a secret have 32 bytes"))
}

fn answer(opened: Opened) -> Response<pb::ProposedKeyResponse> {
    Response::new(pb::ProposedKeyResponse {
        node: opened.node,
        check: opened.check.to_vec(),
    })
}

impl ControlGrpc {
    fn own_key(&self) -> Result<&Arc<dyn OwnKeyAtNode>, Status> {
        let none = "this server asks no key providers: KISEKI_KMS_HOSTS names none, or it has no \
                    keyserver";
        self.own_keys
            .as_ref()
            .ok_or_else(|| Status::failed_precondition(none))
    }

    pub(super) async fn fill_own(
        &self,
        request: Request<pb::FillProposedKeyRequest>,
    ) -> Result<Response<pb::ProposedKeyResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let ask = request.get_ref();
        let (id, digest) = (id_of(&ask.id)?, bytes_32(&ask.digest)?);
        let secret = bytes_32(&ask.secret)?;
        let filled = self.own_key()?.fill(tenant, id, digest, secret).await?;
        Ok(answer(filled))
    }

    pub(super) async fn check_own(
        &self,
        request: Request<pb::CheckProposedKeyRequest>,
    ) -> Result<Response<pb::ProposedKeyResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let ask = request.get_ref();
        let (id, digest) = (id_of(&ask.id)?, bytes_32(&ask.digest)?);
        Ok(answer(self.own_key()?.check(tenant, id, digest).await?))
    }

    pub(super) async fn record_own(
        &self,
        request: Request<pb::RecordKeyShareRequest>,
    ) -> Result<Response<pb::RecordKeyShareResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let ask = request.get_ref();
        let (proposal, digest) = (id_of(&ask.id)?, bytes_32(&ask.digest)?);
        let check = bytes_32(&ask.check)?;
        let node = Arc::clone(self.own_key()?);
        node.records().await?;
        let recorder = Arc::clone(self.require_audit("RecordKeyShare")?);
        let actor = control_actor(&request);
        let action = ControlAuditAction::RecordKeyShare { tenant, proposal };
        let settles = audited(recorder, actor, action, move || async move {
            node.record(tenant, proposal, digest, check).await
        });
        let settles_in_ms = u64::try_from(settles.await?.as_millis()).unwrap_or(u64::MAX);
        Ok(Response::new(pb::RecordKeyShareResponse { settles_in_ms }))
    }

    pub(super) async fn own_key_seen(
        &self,
        request: Request<pb::GetOwnKeyAtNodeRequest>,
    ) -> Result<Response<pb::GetOwnKeyAtNodeResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let seen = self.own_key()?.seen(tenant).await?;
        let last = seen
            .last
            .map(|(id, at_ms, how)| pb::get_own_key_at_node_response::Last {
                id: id.as_bytes().to_vec(),
                at_ms,
                failure: how.err().unwrap_or_default(),
            });
        let adopted = seen.adopted.into_iter();
        let adopted = adopted.map(|of| pb::get_own_key_at_node_response::Config {
            id: of.id.as_bytes().to_vec(),
            since_ms: of.since_ms,
            address: of.address,
            key: of.key,
        });
        Ok(Response::new(pb::GetOwnKeyAtNodeResponse {
            node: seen.node,
            marked: seen.marked,
            has_keys: seen.has_keys,
            adopted: adopted.collect(),
            last,
        }))
    }
}
