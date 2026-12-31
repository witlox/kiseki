//! The calls for [`crate::kept_shards`], for the tenant's own admin.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::require_tenant_admin;
use super::control_service::{asked_namespace, control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::kept_shards::KeptShards;

/// More would let a merge fill a shard that is soon split again.
const HIGHEST_PCT: u8 = 50;

impl ControlGrpc {
    async fn ready_kept(&self) -> Result<Arc<dyn KeptShards>, Status> {
        let kept = self.kept_shards.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group merges nothing")
        })?;
        kept.ready().await?;
        Ok(Arc::clone(kept))
    }

    pub(super) async fn shards_kept(
        &self,
        request: Request<pb::GetKeptShardsRequest>,
    ) -> Result<Response<pb::GetKeptShardsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let namespace = asked_namespace(request.get_ref().namespace_id.as_ref())?;
        let below_pct = self.ready_kept().await?.of(tenant, namespace).await?;
        Ok(Response::new(pb::GetKeptShardsResponse {
            below_pct: below_pct.map(u32::from),
        }))
    }

    pub(super) async fn keep_shards_of(
        &self,
        request: Request<pb::KeepShardsRequest>,
    ) -> Result<Response<pb::KeepShardsResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let namespace = asked_namespace(asked.namespace_id.as_ref())?;
        let below_pct = asked.below_pct.map(|pct| match u8::try_from(pct) {
            Ok(pct @ 0..=HIGHEST_PCT) => Ok(pct),
            _ => Err(Status::invalid_argument(format!(
                "below_pct: {HIGHEST_PCT} at most"
            ))),
        });
        let below_pct = below_pct.transpose()?;
        let recorder = Arc::clone(self.require_audit("KeepShards")?);
        let kept = self.ready_kept().await?;
        let action = ControlAuditAction::KeepShards {
            tenant,
            namespace,
            below_pct,
        };
        audited(recorder, actor, action, move || async move {
            kept.keep(tenant, namespace, below_pct).await
        })
        .await?;
        Ok(Response::new(pb::KeepShardsResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_common::ids::{NamespaceId, OrgId};
    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::authz::CallerRole;
    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;

    const ADMIN: &str = "tenant t admin CN=bob";
    const NS: NamespaceId = NamespaceId(Uuid::from_u128(5));

    #[derive(Default)]
    struct Kept {
        follows: bool,
        set: Mutex<Vec<Option<u8>>>,
    }

    #[tonic::async_trait]
    impl KeptShards for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn of(&self, tenant: OrgId, ns: NamespaceId) -> Result<Option<u8>, Status> {
            assert_eq!((tenant, ns), (TENANT, NS));
            Ok(self.set.lock().unwrap().last().copied().flatten())
        }

        async fn keep(
            &self,
            tenant: OrgId,
            ns: NamespaceId,
            below_pct: Option<u8>,
        ) -> Result<(), Status> {
            assert_eq!((tenant, ns), (TENANT, NS));
            self.set.lock().unwrap().push(below_pct);
            Ok(())
        }
    }

    fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let kept = Arc::new(kept);
        let svc = svc.with_kept_shards(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    fn set(role: CallerRole, below_pct: Option<u8>) -> Request<pb::KeepShardsRequest> {
        let value = NS.0.to_string();
        let namespace_id = Some(pb::NamespaceId { value });
        let body = pb::KeepShardsRequest {
            namespace_id,
            below_pct: below_pct.map(u32::from),
        };
        by(role, ADMIN, body)
    }

    fn get(role: CallerRole) -> Request<pb::GetKeptShardsRequest> {
        let value = NS.0.to_string();
        let namespace_id = Some(pb::NamespaceId { value });
        let body = pb::GetKeptShardsRequest { namespace_id };
        by(role, ADMIN, body)
    }

    /// `I-A7`: it is a policy change of the tenant, recorded with what is set.
    #[tokio::test]
    async fn what_is_kept_is_set_with_a_record() {
        for below_pct in [Some(0), Some(50), None] {
            let (svc, trail, kept) = with(Kept::default());
            let own = || CallerRole::Tenant(TENANT);
            svc.keep_shards(set(own(), below_pct)).await.unwrap();
            assert_eq!(*kept.set.lock().unwrap(), [below_pct]);
            let recorded = ControlAuditAction::KeepShards {
                tenant: TENANT,
                namespace: NS,
                below_pct,
            };
            assert_eq!(trail.one(ADMIN), recorded);
            let shown = svc.get_kept_shards(get(own())).await.unwrap();
            assert_eq!(shown.into_inner().below_pct, below_pct.map(u32::from));
        }
    }

    #[tokio::test]
    async fn only_the_tenants_admin_sets_it_and_none_above_the_limit() {
        for role in [
            CallerRole::ClusterAdmin,
            CallerRole::Sre,
            CallerRole::Unknown,
        ] {
            let (svc, trail, kept) = with(Kept::default());
            let refused = svc.keep_shards(set(role, Some(1))).await;
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
            let refused = svc.get_kept_shards(get(role)).await;
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
            assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
        }
        let (svc, trail, kept) = with(Kept::default());
        let own = || CallerRole::Tenant(TENANT);
        let refused = svc.keep_shards(set(own(), Some(51))).await;
        assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
        assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());

        // Only the leader of the control plane writes the records.
        let (svc, trail, kept) = with(Kept {
            follows: true,
            ..Kept::default()
        });
        let refused = svc.keep_shards(set(own(), Some(1))).await;
        assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
        assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
    }
}
