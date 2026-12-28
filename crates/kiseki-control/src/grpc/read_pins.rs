//! The calls for [`crate::read_pins`], for the tenant's own admin.

use std::sync::Arc;

use kiseki_common::view_pin_kernel::DEFAULT_MAX_PIN_TTL_MS;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::require_tenant_admin;
use super::control_service::{asked_namespace, control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::read_pins::PinLimits;

impl ControlGrpc {
    async fn ready_pins(&self) -> Result<Arc<dyn PinLimits>, Status> {
        let limits = self.pin_limits.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group has no read pins")
        })?;
        limits.ready().await?;
        Ok(Arc::clone(limits))
    }

    pub(super) async fn longest_pin(
        &self,
        request: Request<pb::GetLongestReadPinRequest>,
    ) -> Result<Response<pb::GetLongestReadPinResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let namespace = asked_namespace(request.get_ref().namespace_id.as_ref())?;
        let longest_ms = self.ready_pins().await?.longest(tenant, namespace).await?;
        Ok(Response::new(pb::GetLongestReadPinResponse { longest_ms }))
    }

    pub(super) async fn set_longest_pin(
        &self,
        request: Request<pb::SetLongestReadPinRequest>,
    ) -> Result<Response<pb::SetLongestReadPinResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let asked = request.into_inner();
        let namespace = asked_namespace(asked.namespace_id.as_ref())?;
        let longest_ms = asked.longest_ms;
        if longest_ms.is_some_and(|ms| ms > DEFAULT_MAX_PIN_TTL_MS) {
            let why = format!("longest_ms: a read pin lasts {DEFAULT_MAX_PIN_TTL_MS} ms at most");
            return Err(Status::invalid_argument(why));
        }
        let recorder = Arc::clone(self.require_audit("SetLongestReadPin")?);
        let limits = self.ready_pins().await?;
        let action = ControlAuditAction::ChangeLongestPin {
            tenant,
            namespace,
            longest_ms,
        };
        audited(recorder, actor, action, move || async move {
            limits.set_longest(tenant, namespace, longest_ms).await
        })
        .await?;
        Ok(Response::new(pb::SetLongestReadPinResponse {}))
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
        set: Mutex<Vec<Option<u64>>>,
    }

    #[tonic::async_trait]
    impl PinLimits for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn longest(&self, tenant: OrgId, ns: NamespaceId) -> Result<Option<u64>, Status> {
            assert_eq!((tenant, ns), (TENANT, NS));
            Ok(self.set.lock().unwrap().last().copied().flatten())
        }

        async fn set_longest(
            &self,
            tenant: OrgId,
            ns: NamespaceId,
            longest_ms: Option<u64>,
        ) -> Result<(), Status> {
            assert_eq!((tenant, ns), (TENANT, NS));
            self.set.lock().unwrap().push(longest_ms);
            Ok(())
        }
    }

    fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let kept = Arc::new(kept);
        let svc = svc.with_pin_limits(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    fn set(role: CallerRole, longest_ms: Option<u64>) -> Request<pb::SetLongestReadPinRequest> {
        let value = NS.0.to_string();
        let namespace_id = Some(pb::NamespaceId { value });
        let body = pb::SetLongestReadPinRequest {
            namespace_id,
            longest_ms,
        };
        by(role, ADMIN, body)
    }

    fn get(role: CallerRole) -> Request<pb::GetLongestReadPinRequest> {
        let value = NS.0.to_string();
        let namespace_id = Some(pb::NamespaceId { value });
        let body = pb::GetLongestReadPinRequest { namespace_id };
        by(role, ADMIN, body)
    }

    /// `I-A7`: it is a policy change of the tenant, recorded with what is set.
    #[tokio::test]
    async fn the_longest_time_is_set_with_a_record() {
        for longest_ms in [Some(0), Some(300_000), None] {
            let (svc, trail, kept) = with(Kept::default());
            let own = || CallerRole::Tenant(TENANT);
            svc.set_longest_read_pin(set(own(), longest_ms))
                .await
                .unwrap();
            assert_eq!(*kept.set.lock().unwrap(), [longest_ms]);
            let recorded = ControlAuditAction::ChangeLongestPin {
                tenant: TENANT,
                namespace: NS,
                longest_ms,
            };
            assert_eq!(trail.one(ADMIN), recorded);
            let shown = svc.get_longest_read_pin(get(own())).await.unwrap();
            assert_eq!(shown.into_inner().longest_ms, longest_ms);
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
            let refused = svc.set_longest_read_pin(set(role, Some(1))).await;
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
            let refused = svc.get_longest_read_pin(get(role)).await;
            assert_eq!(refused.unwrap_err().code(), Code::PermissionDenied);
            assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
        }
        let (svc, trail, kept) = with(Kept::default());
        let own = || CallerRole::Tenant(TENANT);
        let refused = svc.set_longest_read_pin(set(own(), Some(300_001))).await;
        assert_eq!(refused.unwrap_err().code(), Code::InvalidArgument);
        assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());

        // Only the leader of the control plane writes the records.
        let (svc, trail, kept) = with(Kept {
            follows: true,
            ..Kept::default()
        });
        let refused = svc.set_longest_read_pin(set(own(), Some(1))).await;
        assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
        assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
    }
}
