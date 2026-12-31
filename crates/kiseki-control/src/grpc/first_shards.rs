//! The calls for [`crate::first_shards`]: a cluster admin sets the bounds of a tenant, and the
//! tenant's admin makes a bucket within them (`I-L10`, ADR-033 §1a).

use std::sync::Arc;

use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::{extract_role, require_admin, require_tenant_admin, CallerRole};
use super::control_service::{control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::first_shards::{Asked, Bounds, FirstShards, HIGHEST};

#[allow(clippy::result_large_err)] // As every answer here.
fn tenant_of(asked: Option<&pb::OrgId>) -> Result<OrgId, Status> {
    let asked = asked.ok_or_else(|| Status::invalid_argument("which tenant?"))?;
    let id = uuid::Uuid::parse_str(&asked.value);
    id.map(OrgId)
        .map_err(|_| Status::invalid_argument("org_id is not a UUID"))
}

impl ControlGrpc {
    async fn ready_first_shards(&self) -> Result<Arc<dyn FirstShards>, Status> {
        let kept = self.first_shards.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "on a server without a control-plane group a bucket has one shard",
            )
        })?;
        kept.ready().await?;
        Ok(Arc::clone(kept))
    }

    pub(super) async fn shard_bounds(
        &self,
        request: Request<pb::GetShardBoundsRequest>,
    ) -> Result<Response<pb::GetShardBoundsResponse>, Status> {
        let asked = request.get_ref().org_id.as_ref();
        let tenant = if extract_role(&request) == CallerRole::ClusterAdmin {
            tenant_of(asked)?
        } else {
            let own = require_tenant_admin(&request)?;
            if asked.is_some() && tenant_of(asked)? != own {
                return Err(Status::permission_denied("these are another tenant's"));
            }
            own
        };
        let bounds = self.ready_first_shards().await?.bounds(tenant).await?;
        let bounds = bounds.map(|Bounds { min, max }| pb::ShardBounds { min, max });
        Ok(Response::new(pb::GetShardBoundsResponse { bounds }))
    }

    pub(super) async fn change_shard_bounds(
        &self,
        request: Request<pb::SetShardBoundsRequest>,
    ) -> Result<Response<pb::SetShardBoundsResponse>, Status> {
        require_admin(&request)?;
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let tenant = tenant_of(asked.org_id.as_ref())?;
        if tenant == OrgId::CLUSTER {
            return Err(Status::invalid_argument("there is no such tenant"));
        }
        let bounds = asked
            .bounds
            .map(|pb::ShardBounds { min, max }| Bounds { min, max });
        if bounds.is_some_and(|bounds| !bounds.are_valid()) {
            return Err(Status::invalid_argument(format!(
                "bounds: 1 <= min <= max <= {HIGHEST}"
            )));
        }
        let recorder = Arc::clone(self.require_audit("SetShardBounds")?);
        let kept = self.ready_first_shards().await?;
        let action = ControlAuditAction::ChangeShardBounds { tenant, bounds };
        audited(recorder, actor, action, move || async move {
            kept.set(tenant, bounds).await
        })
        .await?;
        Ok(Response::new(pb::SetShardBoundsResponse {}))
    }

    pub(super) async fn bucket_made(
        &self,
        request: Request<pb::MakeBucketRequest>,
    ) -> Result<Response<pb::MakeBucketResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let pb::MakeBucketRequest { name, shards } = request.into_inner();
        if shards == 0 {
            return Err(Status::invalid_argument("with how many shards?"));
        }
        let recorder = Arc::clone(self.require_audit("MakeBucket")?);
        let asked = Asked {
            tenant,
            name,
            shards,
            actor,
            recorder,
        };
        let made = self.ready_first_shards().await?.make(asked).await?;
        let without_leader = made.without_leader.iter();
        Ok(Response::new(pb::MakeBucketResponse {
            namespace_id: Some(pb::NamespaceId {
                value: made.namespace.0.to_string(),
            }),
            shards: made.shards,
            without_leader: without_leader.map(|s| s.0.to_string()).collect(),
            merged_after_hours: made.merged_after_hours.map(u32::from),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_common::ids::{NamespaceId, ShardId};
    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;
    use crate::first_shards::Made;

    const ADMIN: &str = "CN=alice";
    const NS: NamespaceId = NamespaceId(Uuid::from_u128(5));
    const BOUNDS: Bounds = Bounds { min: 2, max: 8 };

    #[derive(Default)]
    struct Kept {
        follows: bool,
        set: Mutex<Vec<(OrgId, Option<Bounds>)>>,
        made: Mutex<Vec<(OrgId, String, u32, String)>>,
    }

    #[tonic::async_trait]
    impl FirstShards for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn bounds(&self, tenant: OrgId) -> Result<Option<Bounds>, Status> {
            Ok((tenant == TENANT).then_some(BOUNDS))
        }

        async fn set(&self, tenant: OrgId, bounds: Option<Bounds>) -> Result<(), Status> {
            self.set.lock().unwrap().push((tenant, bounds));
            Ok(())
        }

        async fn make(&self, asked: Asked) -> Result<Made, Status> {
            let made = (asked.tenant, asked.name, asked.shards, asked.actor);
            self.made.lock().unwrap().push(made);
            Ok(Made {
                namespace: NS,
                shards: 4,
                without_leader: vec![ShardId(Uuid::from_u128(6))],
                merged_after_hours: Some(24),
            })
        }
    }

    fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let kept = Arc::new(kept);
        let svc = svc.with_first_shards(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    fn org(tenant: OrgId) -> pb::OrgId {
        let value = tenant.0.to_string();
        pb::OrgId { value }
    }

    fn set(role: CallerRole, bounds: Option<(u32, u32)>) -> Request<pb::SetShardBoundsRequest> {
        let body = pb::SetShardBoundsRequest {
            org_id: Some(org(TENANT)),
            bounds: bounds.map(|(min, max)| pb::ShardBounds { min, max }),
        };
        by(role, ADMIN, body)
    }

    fn make(role: CallerRole, shards: u32) -> Request<pb::MakeBucketRequest> {
        let name = "trials".to_owned();
        by(role, ADMIN, pb::MakeBucketRequest { name, shards })
    }

    /// `I-A7`: it is a policy change about the tenant.
    #[tokio::test]
    async fn a_cluster_admin_sets_the_bounds_with_a_record() {
        for (asked, bounds) in [(Some((2, 8)), Some(BOUNDS)), (None, None)] {
            let (svc, trail, kept) = with(Kept::default());
            let done = svc.set_shard_bounds(set(CallerRole::ClusterAdmin, asked));
            done.await.unwrap();
            assert_eq!(*kept.set.lock().unwrap(), [(TENANT, bounds)]);
            let tenant = TENANT;
            let recorded = ControlAuditAction::ChangeShardBounds { tenant, bounds };
            assert_eq!(trail.one(ADMIN), recorded);
        }
        let refused = |role, bounds, code| async move {
            let (svc, trail, kept) = with(Kept::default());
            let refused = svc.set_shard_bounds(set(role, bounds)).await;
            assert_eq!(refused.unwrap_err().code(), code, "{bounds:?}");
            assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
        };
        for wrong in [(0, 1), (2, 1), (1, 65)] {
            refused(CallerRole::ClusterAdmin, Some(wrong), Code::InvalidArgument).await;
        }
        for role in [CallerRole::Tenant(TENANT), CallerRole::Sre] {
            refused(role, Some((1, 2)), Code::PermissionDenied).await;
        }
    }

    #[tokio::test]
    async fn a_tenants_admin_reads_its_own_bounds() {
        let (svc, _, _) = with(Kept::default());
        let get = |role, org_id| {
            let svc = &svc;
            let ask = by(role, ADMIN, pb::GetShardBoundsRequest { org_id });
            async move { svc.get_shard_bounds(ask).await }
        };
        let own = || CallerRole::Tenant(TENANT);
        let other = OrgId(Uuid::from_u128(77));
        let bounds = Some(pb::ShardBounds { min: 2, max: 8 });
        for (role, org_id) in [
            (own(), None),
            (own(), Some(org(TENANT))),
            (CallerRole::ClusterAdmin, Some(org(TENANT))),
        ] {
            let said = get(role, org_id).await.unwrap().into_inner();
            assert_eq!(said.bounds, bounds);
        }
        let of_other = get(CallerRole::ClusterAdmin, Some(org(other))).await;
        assert_eq!(of_other.unwrap().into_inner().bounds, None);
        for (role, org_id, code) in [
            (own(), Some(org(other)), Code::PermissionDenied),
            (CallerRole::Sre, Some(org(TENANT)), Code::PermissionDenied),
            (CallerRole::ClusterAdmin, None, Code::InvalidArgument),
        ] {
            assert_eq!(get(role, org_id).await.unwrap_err().code(), code);
        }
    }

    #[tokio::test]
    async fn only_the_tenants_admin_makes_its_buckets() {
        let own = || CallerRole::Tenant(TENANT);
        let (svc, _, kept) = with(Kept::default());
        let made = svc.make_bucket(make(own(), 3)).await.unwrap().into_inner();
        let asked = (TENANT, "trials".to_owned(), 3, ADMIN.to_owned());
        assert_eq!(*kept.made.lock().unwrap(), [asked]);
        assert_eq!(made.namespace_id.unwrap().value, NS.0.to_string());
        let left = Uuid::from_u128(6).to_string();
        let said = (made.shards, made.without_leader, made.merged_after_hours);
        assert_eq!(said, (4, vec![left], Some(24)));

        for (role, shards, follows, code) in [
            (CallerRole::ClusterAdmin, 3, false, Code::PermissionDenied),
            (CallerRole::Unknown, 3, false, Code::PermissionDenied),
            (own(), 0, false, Code::InvalidArgument),
            (own(), 3, true, Code::FailedPrecondition),
        ] {
            let (svc, _, kept) = with(Kept {
                follows,
                ..Kept::default()
            });
            let refused = svc.make_bucket(make(role, shards)).await.unwrap_err();
            assert_eq!(refused.code(), code);
            assert!(kept.made.lock().unwrap().is_empty());
        }
    }
}
