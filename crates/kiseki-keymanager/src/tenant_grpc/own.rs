//! The steps towards a key of a tenant's own (ADR-028, "As built", P2 to P4): who may take which.
//! What a step does is in [`crate::own_key`].

use kiseki_audit::{audit_text, AuditText, Principal};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1::{self as pb, TenantKeysRequest};
use kiseki_transport::roles::{unique_cluster_role_id, ROLE_FABRIC};
use tonic::{Request, Status};
use uuid::Uuid;

use super::{
    leaf_cert, now_ms, require_admin, require_tenant_admin, tenant_of, to_status, Caller,
    TenantKeyStoreGrpc,
};
use crate::key_audit::{audited, KeyAction, KeyEventKind};
use crate::own_key::{Config, Share, Step};

fn id_of(bytes: &[u8]) -> Result<Uuid, Status> {
    Uuid::from_slice(bytes).map_err(|_| Status::invalid_argument("an id has 16 bytes"))
}

fn bytes_32(bytes: &[u8]) -> Result<[u8; 32], Status> {
    bytes
        .try_into()
        .map_err(|_| Status::invalid_argument("a digest, a secret and a check have 32 bytes"))
}

fn of(tenant: Option<pb::OrgId>) -> Result<OrgId, Status> {
    tenant_of(&TenantKeysRequest { tenant_id: tenant })
}

/// The storage node that asks.
fn node<R>(request: &Request<R>) -> Result<Caller, Status> {
    let name = unique_cluster_role_id(&leaf_cert(request)?, ROLE_FABRIC);
    let name = name.ok_or_else(|| Status::permission_denied("only a storage node does this"))?;
    Ok(Caller {
        actor: audit_text!["node ", Principal(&name)],
        slot: format!("fabric/{name}"),
    })
}

impl TenantKeyStoreGrpc {
    /// The step is on record before it is taken (`I-A7`).
    async fn step(
        &self,
        tenant: OrgId,
        caller: Caller,
        what: AuditText,
        step: Step,
    ) -> Result<pb::OwnKeyStepResponse, Status> {
        if !self.group.is_leader().await {
            return Err(crate::grpc::not_leader());
        }
        let action = KeyAction {
            kind: KeyEventKind::Provider,
            tenant: Some(tenant),
            actor: caller.actor,
            what,
            slot: Some(self.in_flight.enter(caller.slot)?),
        };
        let group = self.group.clone();
        let take = move || async move {
            let done = group.take_step(tenant, step).await;
            done.map_err(|e| to_status(&e))
        };
        audited(self.audit.clone(), action, take, |()| "applied".into()).await?;
        Ok(pb::OwnKeyStepResponse {})
    }

    pub(super) async fn mark(
        &self,
        request: Request<pb::MarkOwnKeyRequest>,
    ) -> Result<pb::OwnKeyStepResponse, Status> {
        let admin = require_tenant_admin(&request);
        let own = request.get_ref().own;
        let tenant = of(request.get_ref().tenant_id.clone())?;
        let caller = match admin {
            Ok((of, caller)) if of == tenant => caller,
            Ok(_) => return Err(Status::permission_denied("it is another tenant's admin")),
            // Who could take it back would decide against the tenant for good: the next request
            // that needs a key makes one.
            Err(_) if own => require_admin(&request)?,
            Err(not) => return Err(not),
        };
        let (what, step) = if own {
            (
                "the tenant takes a key of its own",
                Step::Mark { at_ms: now_ms() },
            )
        } else {
            (
                "the tenant does not take a key of its own after all",
                Step::Unmark,
            )
        };
        self.step(tenant, caller, what.into(), step).await
    }

    pub(super) async fn propose(
        &self,
        request: Request<pb::ProposeOwnKeyRequest>,
    ) -> Result<pb::ProposeOwnKeyResponse, Status> {
        let (tenant, caller) = require_tenant_admin(&request)?;
        let asked = request.into_inner();
        let config = asked.config.unwrap_or_default();
        let config = Config::from(config);
        // The group checks it too. It is not worth a record if it is none.
        config.check().map_err(Status::invalid_argument)?;
        let id = Uuid::new_v4();
        let step = Step::Propose {
            id,
            config,
            secret_hash: bytes_32(&asked.secret_hash)?,
            at_ms: now_ms(),
        };
        let what = audit_text!["propose an external key, ", id];
        self.step(tenant, caller, what, step).await?;
        Ok(pb::ProposeOwnKeyResponse {
            id: id.as_bytes().to_vec(),
        })
    }

    pub(super) async fn fill(
        &self,
        request: Request<pb::FillOwnKeyRequest>,
    ) -> Result<pb::OwnKeyStepResponse, Status> {
        let caller = node(&request)?;
        let by = unique_cluster_role_id(&leaf_cert(&request)?, ROLE_FABRIC).unwrap_or_default();
        let asked = request.into_inner();
        let (tenant, id) = (of(asked.tenant_id)?, id_of(&asked.id)?);
        let step = Step::Fill {
            id,
            secret: bytes_32(&asked.secret)?,
            share: Share {
                wrapped: asked.wrapped_share,
                check: bytes_32(&asked.check)?,
            },
            by,
            at_ms: now_ms(),
        };
        let what = audit_text!["check the external key of the proposal ", id];
        self.step(tenant, caller, what, step).await
    }

    pub(super) async fn adopt(
        &self,
        request: Request<pb::AdoptOwnKeyRequest>,
    ) -> Result<pb::OwnKeyStepResponse, Status> {
        let (tenant, caller) = require_tenant_admin(&request)?;
        let id = id_of(&request.get_ref().id)?;
        let step = Step::Adopt {
            id,
            digest: bytes_32(&request.get_ref().digest)?,
            at_ms: now_ms(),
        };
        let what = audit_text!["put the external key of the proposal ", id, " into force"];
        self.step(tenant, caller, what, step).await
    }

    pub(super) async fn let_go(
        &self,
        request: Request<pb::DropOwnKeyRequest>,
    ) -> Result<pb::OwnKeyStepResponse, Status> {
        let (tenant, caller) = require_tenant_admin(&request)?;
        let id = id_of(&request.get_ref().id)?;
        let what = audit_text!["drop the external key of the proposal ", id];
        self.step(tenant, caller, what, Step::Drop { id }).await
    }

    pub(super) async fn told(
        &self,
        request: Request<TenantKeysRequest>,
    ) -> Result<pb::GetOwnKeyResponse, Status> {
        let to_node = node(&request);
        let tenant = of(request.get_ref().tenant_id.clone())?;
        if let Err(not) = &to_node {
            let admin = require_tenant_admin(&request).map_err(|_| not.clone())?;
            if admin.0 != tenant {
                return Err(Status::permission_denied("it is another tenant's admin"));
            }
        }
        let (own, has_keys) = (self.group.own_key(tenant).await).map_err(|e| to_status(&e))?;
        let marked = own.is_some();
        let own = own.unwrap_or_default();
        let proposal = own.proposal.map(|p| {
            let (share, by) = p
                .filled
                .map_or((None, String::new()), |(s, by)| (Some(s), by));
            pb::OwnKeyProposal {
                id: p.id.as_bytes().to_vec(),
                config: Some((&p.config).into()),
                at_ms: p.at_ms,
                check: share.as_ref().map_or(Vec::new(), |s| s.check.to_vec()),
                wrapped_share: share.map_or(Vec::new(), |s| s.wrapped),
                filled_by: by,
            }
        });
        let mut told = pb::GetOwnKeyResponse {
            marked,
            has_keys,
            proposal,
            adopted: own.adopted.iter().map(Into::into).collect(),
        };
        if to_node.is_err() {
            let proposed = told.proposal.iter_mut().map(|p| &mut p.wrapped_share);
            let adopted = told.adopted.iter_mut().map(|a| &mut a.wrapped_share);
            proposed.chain(adopted).for_each(Vec::clear);
        }
        Ok(told)
    }
}
