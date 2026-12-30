//! The calls for [`crate::compression`], for the tenant's own admin.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::require_tenant_admin;
use super::control_service::{control_actor, ControlGrpc};
use crate::compression::Compression;
use crate::control_audit::{audited, ControlAuditAction};

impl ControlGrpc {
    async fn ready_compression(&self) -> Result<Arc<dyn Compression>, Status> {
        let kept = self.compression.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group compresses nothing")
        })?;
        kept.ready().await?;
        Ok(Arc::clone(kept))
    }

    pub(super) async fn compression_of(
        &self,
        request: Request<pb::GetCompressionRequest>,
    ) -> Result<Response<pb::GetCompressionResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let (on, hipaa) = self.ready_compression().await?.of(tenant).await?;
        Ok(Response::new(pb::GetCompressionResponse { on, hipaa }))
    }

    pub(super) async fn turn_compression(
        &self,
        request: Request<pb::SetCompressionRequest>,
    ) -> Result<Response<pb::SetCompressionResponse>, Status> {
        let tenant = require_tenant_admin(&request)?;
        let actor = control_actor(&request);
        let on = request.into_inner().on;
        let recorder = Arc::clone(self.require_audit("SetCompression")?);
        let kept = self.ready_compression().await?;
        let action = ControlAuditAction::ChangeCompression { tenant, on };
        audited(recorder, actor, action, move || async move {
            kept.turn(tenant, on).await
        })
        .await?;
        Ok(Response::new(pb::SetCompressionResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_common::ids::OrgId;
    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;

    use super::super::authz::CallerRole;
    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;

    const ADMIN: &str = "tenant t admin CN=bob";

    #[derive(Default)]
    struct Kept {
        follows: bool,
        set: Mutex<Vec<bool>>,
    }

    #[tonic::async_trait]
    impl Compression for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn of(&self, tenant: OrgId) -> Result<(bool, bool), Status> {
            assert_eq!(tenant, TENANT);
            Ok((self.set.lock().unwrap().last() == Some(&true), true))
        }

        async fn turn(&self, tenant: OrgId, on: bool) -> Result<(), Status> {
            assert_eq!(tenant, TENANT);
            self.set.lock().unwrap().push(on);
            Ok(())
        }
    }

    fn with(follows: bool) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let set = Mutex::default();
        let kept = Arc::new(Kept { follows, set });
        let svc = svc.with_compression(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    /// `I-A7`: it is a policy change of the tenant, recorded with what is set.
    #[tokio::test]
    async fn it_is_turned_on_and_off_with_a_record() {
        let own = CallerRole::Tenant(TENANT);
        for on in [true, false] {
            let (svc, trail, kept) = with(false);
            let set = by(own, ADMIN, pb::SetCompressionRequest { on });
            svc.set_compression(set).await.unwrap();
            assert_eq!(*kept.set.lock().unwrap(), [on]);
            let tenant = TENANT;
            let recorded = ControlAuditAction::ChangeCompression { tenant, on };
            assert_eq!(trail.one(ADMIN), recorded);
            let get = by(own, ADMIN, pb::GetCompressionRequest {});
            let shown = svc.get_compression(get).await.unwrap().into_inner();
            assert_eq!((shown.on, shown.hipaa), (on, true));
        }
    }

    #[tokio::test]
    async fn only_the_tenants_admin_turns_it_at_the_leader() {
        let own = CallerRole::Tenant(TENANT);
        let denied = Code::PermissionDenied;
        for (role, follows, code) in [
            (CallerRole::ClusterAdmin, false, denied),
            (CallerRole::Sre, false, denied),
            (CallerRole::Unknown, false, denied),
            // Only the leader of the control plane writes the records.
            (own, true, Code::FailedPrecondition),
        ] {
            let (svc, trail, kept) = with(follows);
            let set = by(role, ADMIN, pb::SetCompressionRequest { on: true });
            let refused = svc.set_compression(set).await.unwrap_err();
            assert_eq!(refused.code(), code);
            let get = by(role, ADMIN, pb::GetCompressionRequest {});
            assert_eq!(svc.get_compression(get).await.unwrap_err().code(), code);
            assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
        }
    }
}
