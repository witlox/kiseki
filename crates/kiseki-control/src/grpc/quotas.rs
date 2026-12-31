//! The calls for [`crate::quotas`]: a cluster admin sets the ceiling of a tenant, and the tenant's
//! admin what the tenant and its namespaces may take below it (`I-T2`; ADR-025, amendment of
//! 2026-12-30).

use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_proto::v1 as pb;
use pb::set_quota_request::Scope;
use tonic::{Request, Response, Status};

use super::authz::{extract_role, require_admin, require_tenant_admin, CallerRole};
use super::control_service::{control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::quotas::{Change, Limits, Quotas, Whose};

#[allow(clippy::result_large_err)] // As every answer here.
fn uuid(value: &str, what: &str) -> Result<uuid::Uuid, Status> {
    let read = uuid::Uuid::parse_str(value);
    read.map_err(|_| Status::invalid_argument(format!("{what} is not a UUID")))
}

fn told(limits: Limits) -> pb::Quota {
    pb::Quota {
        capacity_bytes: Some(limits.capacity),
        iops: Some(limits.data_ops),
        metadata_ops_per_sec: Some(limits.metadata_ops),
    }
}

/// Whose limits a caller of this role may set with `scope`.
#[allow(clippy::result_large_err)]
fn whose(role: CallerRole, scope: Option<Scope>) -> Result<Whose, Status> {
    match (role, scope) {
        // Nothing says which workload a request is of (G62).
        (CallerRole::ClusterAdmin | CallerRole::Tenant(_), Some(Scope::WorkloadId(_))) => {
            Err(Status::unimplemented(
                "a workload has no quota of its own; nothing was changed. \
                 Give it a bucket, and that a capacity",
            ))
        }
        (CallerRole::ClusterAdmin, Some(Scope::OrgId(of))) => {
            Ok(Whose::Ceiling(OrgId(uuid(&of.value, "org_id")?)))
        }
        (CallerRole::ClusterAdmin, None) => Err(Status::invalid_argument("which tenant?")),
        (CallerRole::Tenant(tenant), None) => Ok(Whose::Tenant(tenant)),
        (CallerRole::Tenant(tenant), Some(Scope::OrgId(of)))
            if uuid(&of.value, "org_id")? == tenant.0 =>
        {
            Ok(Whose::Tenant(tenant))
        }
        (CallerRole::Tenant(tenant), Some(Scope::NamespaceId(of))) => {
            let namespace = NamespaceId(uuid(&of.value, "namespace_id")?);
            Ok(Whose::Namespace(tenant, namespace))
        }
        _ => Err(Status::permission_denied(
            "a cluster admin sets the ceiling of a tenant, and the tenant's admin what the tenant \
             and its namespaces may take",
        )),
    }
}

impl ControlGrpc {
    async fn ready_quotas(&self) -> Result<Arc<dyn Quotas>, Status> {
        let kept = self.quotas.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group has no quotas")
        })?;
        kept.ready().await?;
        Ok(Arc::clone(kept))
    }

    pub(super) async fn change_quota(
        &self,
        request: Request<pb::SetQuotaRequest>,
    ) -> Result<Response<pb::SetQuotaResponse>, Status> {
        let role = extract_role(&request);
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let whose = whose(role, asked.scope)?;
        let quota = asked.quota.unwrap_or_default();
        let change = Change {
            capacity: quota.capacity_bytes,
            data_ops: quota.iops,
            metadata_ops: quota.metadata_ops_per_sec,
        };
        if change == Change::default() {
            return Err(Status::invalid_argument("which limit?"));
        }
        let ops = [change.data_ops, change.metadata_ops];
        if matches!(whose, Whose::Namespace(..)) && ops.iter().any(Option::is_some) {
            return Err(Status::invalid_argument(
                "only the capacity of a bucket can be limited; nothing was changed",
            ));
        }
        let recorder = Arc::clone(self.require_audit("SetQuota")?);
        let kept = self.ready_quotas().await?;
        let before = kept.limits(whose).await?;
        let action = ControlAuditAction::ChangeQuota {
            whose,
            before,
            after: change.of(before),
        };
        audited(recorder, actor, action, move || async move {
            kept.set(whose, change).await
        })
        .await?;
        Ok(Response::new(pb::SetQuotaResponse {}))
    }

    pub(super) async fn tenant_usage(
        &self,
        request: Request<pb::GetTenantUsageRequest>,
    ) -> Result<Response<pb::GetTenantUsageResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let usage = self.ready_quotas().await?.usage(tenant).await?;
        let namespaces = usage.namespaces.iter().map(|of| pb::NamespaceUsage {
            namespace_id: Some(pb::NamespaceId {
                value: of.namespace.0.to_string(),
            }),
            capacity_bytes: of.limit,
            used_bytes: of.there,
            replaced_bytes: of.replaced,
            uploads_bytes: of.uploads,
            held: of.held,
        });
        Ok(Response::new(pb::GetTenantUsageResponse {
            ceiling: Some(told(usage.ceiling)),
            own: Some(told(usage.own)),
            holds: Some(told(usage.ceiling.and(usage.own))),
            namespaces: namespaces.collect(),
        }))
    }

    pub(super) async fn quota_ceilings(
        &self,
        request: Request<pb::ListQuotaCeilingsRequest>,
    ) -> Result<Response<pb::ListQuotaCeilingsResponse>, Status> {
        require_admin(&request)?;
        let set = self.ready_quotas().await?.ceilings().await?;
        let ceilings = set.into_iter().map(|(tenant, limits)| pb::QuotaCeiling {
            org_id: Some(pb::OrgId {
                value: tenant.0.to_string(),
            }),
            quota: Some(told(limits)),
        });
        Ok(Response::new(pb::ListQuotaCeilingsResponse {
            ceilings: ceilings.collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;

    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;
    use crate::quotas::{Usage, Used};

    const ADMIN: &str = "CN=alice";
    const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(9));

    const BEFORE: Limits = Limits {
        capacity: 5,
        data_ops: 6,
        metadata_ops: 7,
    };

    #[derive(Default)]
    struct Kept {
        follows: bool,
        set: Mutex<Vec<(Whose, Change)>>,
    }

    #[tonic::async_trait]
    impl Quotas for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn limits(&self, _whose: Whose) -> Result<Limits, Status> {
            Ok(BEFORE)
        }

        async fn set(&self, whose: Whose, change: Change) -> Result<(), Status> {
            self.set.lock().unwrap().push((whose, change));
            Ok(())
        }

        async fn usage(&self, tenant: OrgId) -> Result<Usage, Status> {
            assert_eq!(tenant, TENANT);
            Ok(Usage {
                ceiling: BEFORE,
                own: Limits {
                    capacity: 3,
                    ..Limits::default()
                },
                namespaces: vec![Used {
                    namespace: NS,
                    limit: 2,
                    there: 1,
                    replaced: 4,
                    held: true,
                    uploads: 9,
                }],
            })
        }

        async fn ceilings(&self) -> Result<Vec<(OrgId, Limits)>, Status> {
            Ok(vec![(TENANT, BEFORE)])
        }
    }

    fn with(follows: bool) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let set = Mutex::default();
        let kept = Arc::new(Kept { follows, set });
        let svc = svc.with_quotas(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    fn org(id: OrgId) -> Scope {
        let value = id.0.to_string();
        Scope::OrgId(pb::OrgId { value })
    }

    fn namespace() -> Scope {
        let value = NS.0.to_string();
        Scope::NamespaceId(pb::NamespaceId { value })
    }

    fn capacity(scope: impl Into<Option<Scope>>, bytes: u64) -> pb::SetQuotaRequest {
        let scope = scope.into();
        let quota = pb::Quota {
            capacity_bytes: Some(bytes),
            ..pb::Quota::default()
        };
        let quota = Some(quota);
        pb::SetQuotaRequest { scope, quota }
    }

    /// `I-A7`: recorded with what it was and what it is, and what is not named stays.
    #[tokio::test]
    async fn each_admin_sets_its_own_limits_with_a_record() {
        let own = CallerRole::Tenant(TENANT);
        for (role, scope, whose) in [
            (
                CallerRole::ClusterAdmin,
                Some(org(TENANT)),
                Whose::Ceiling(TENANT),
            ),
            (own, Some(org(TENANT)), Whose::Tenant(TENANT)),
            (own, None, Whose::Tenant(TENANT)),
            (own, Some(namespace()), Whose::Namespace(TENANT, NS)),
        ] {
            let (svc, trail, kept) = with(false);
            svc.set_quota(by(role, ADMIN, capacity(scope, 9)))
                .await
                .unwrap();
            let change = Change {
                capacity: Some(9),
                ..Change::default()
            };
            assert_eq!(*kept.set.lock().unwrap(), [(whose, change)]);
            let recorded = ControlAuditAction::ChangeQuota {
                whose,
                before: BEFORE,
                after: Limits {
                    capacity: 9,
                    ..BEFORE
                },
            };
            assert_eq!(trail.one(ADMIN), recorded);
        }
    }

    #[tokio::test]
    async fn nobody_sets_the_limits_of_somebody_else() {
        let own = CallerRole::Tenant(TENANT);
        let other = OrgId(uuid::Uuid::from_u128(77));
        let workload = || {
            let value = "w".into();
            Scope::WorkloadId(pb::WorkloadId { value })
        };
        let rate = pb::SetQuotaRequest {
            scope: Some(namespace()),
            quota: Some(pb::Quota {
                iops: Some(1),
                ..pb::Quota::default()
            }),
        };
        let nothing = pb::SetQuotaRequest {
            scope: Some(org(TENANT)),
            quota: None,
        };
        let denied = Code::PermissionDenied;
        for (role, asked, follows, code) in [
            (own, capacity(org(other), 1), false, denied),
            (
                CallerRole::ClusterAdmin,
                capacity(namespace(), 1),
                false,
                denied,
            ),
            (CallerRole::Sre, capacity(org(TENANT), 1), false, denied),
            (CallerRole::Unknown, capacity(org(TENANT), 1), false, denied),
            (CallerRole::Unknown, capacity(None, 1), false, denied),
            (
                CallerRole::ClusterAdmin,
                capacity(None, 1),
                false,
                Code::InvalidArgument,
            ),
            (own, capacity(workload(), 1), false, Code::Unimplemented),
            // Only the capacity of a bucket is counted: a rate would be believed.
            (own, rate, false, Code::InvalidArgument),
            (
                CallerRole::ClusterAdmin,
                nothing,
                false,
                Code::InvalidArgument,
            ),
            // Only the leader of the control plane writes the records.
            (own, capacity(None, 1), true, Code::FailedPrecondition),
        ] {
            let (svc, trail, kept) = with(follows);
            let what = format!("{role:?} {asked:?}");
            let refused = svc.set_quota(by(role, ADMIN, asked)).await.unwrap_err();
            assert_eq!(refused.code(), code, "{what}");
            assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
        }
    }

    /// `I-T4`: what a tenant takes, and what it allows itself, is for its own admin.
    #[tokio::test]
    async fn a_cluster_admin_sees_ceilings_and_no_usage() {
        let own = CallerRole::Tenant(TENANT);
        let (svc, _, _) = with(false);
        for (role, sees_usage, sees_ceilings) in [
            (own, true, false),
            (CallerRole::ClusterAdmin, false, true),
            (CallerRole::Sre, false, false),
            (CallerRole::Unknown, false, false),
        ] {
            let ask = by(role, ADMIN, pb::GetTenantUsageRequest {});
            assert_eq!(
                svc.get_tenant_usage(ask).await.is_ok(),
                sees_usage,
                "{role:?}"
            );
            let ask = by(role, ADMIN, pb::ListQuotaCeilingsRequest {});
            let ceilings = svc.list_quota_ceilings(ask).await;
            assert_eq!(ceilings.is_ok(), sees_ceilings, "{role:?}");
        }
        let ask = by(own, ADMIN, pb::GetTenantUsageRequest {});
        let usage = svc.get_tenant_usage(ask).await.unwrap().into_inner();
        assert_eq!(usage.holds.unwrap().capacity_bytes, Some(3));
        let of = &usage.namespaces[0];
        assert_eq!(
            (of.capacity_bytes, of.used_bytes, of.replaced_bytes, of.held),
            (2, 1, 4, true)
        );
        assert_eq!(of.uploads_bytes, 9);
    }
}
