//! Access requests (`I-T4`): who sees them, and when a cluster admin may rely on one.

use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::{extract_role, AuthenticatedIdentity, CallerRole};
use super::control_service::ControlGrpc;
use crate::iam::{wall_clock_ms, AccessLevel, AccessRequest, AccessScope, RequestStatus};

/// The same words for every reason, so that nobody learns which one it was.
const NO_APPROVAL: &str = "a cluster admin reads a tenant's namespaces only under an access \
                           request that it made itself, and that the tenant's admin approved and \
                           whose time is not over: ask for one with `kiseki-admin access request` \
                           (I-T4, I-A7)";

pub(super) fn no_approval() -> Status {
    Status::permission_denied(NO_APPROVAL)
}

/// The cluster admin by its certificate. Without one nobody can say whose a request is.
fn admin_by_certificate<T>(request: &Request<T>) -> Result<&str, Status> {
    let identity = request.extensions().get::<AuthenticatedIdentity>();
    let identity = identity.map(|identity| identity.0.as_str());
    identity.ok_or_else(|| {
        Status::permission_denied("this operation requires a cluster admin's certificate")
    })
}

fn told(request: AccessRequest, now_ms: u64) -> pb::KnownAccessRequest {
    let state = match request.status_at(now_ms) {
        RequestStatus::Pending => pb::AccessState::Pending,
        RequestStatus::Approved => pb::AccessState::Approved,
        RequestStatus::Denied => pb::AccessState::Denied,
        RequestStatus::Expired => pb::AccessState::Expired,
    };
    let level = match request.access_level {
        AccessLevel::ReadOnly => pb::AccessLevel::ReadOnly,
        AccessLevel::ReadWrite => pb::AccessLevel::ReadWrite,
    };
    pb::KnownAccessRequest {
        until_ms: request.until_ms().unwrap_or_default(),
        request_id: request.id,
        requester: request.requester_id,
        tenant_id: Some(pb::OrgId {
            value: request.tenant_id,
        }),
        only_namespace: match request.scope {
            AccessScope::Namespace => request.scope_target,
            AccessScope::Tenant => String::new(),
        },
        access_level: level.into(),
        duration_hours: request.duration_hours,
        requested_ms: request.requested_at_ms,
        state: state.into(),
    }
}

impl ControlGrpc {
    pub(super) async fn known_access_requests(
        &self,
        request: &Request<pb::ListAccessRequestsRequest>,
    ) -> Result<Response<pb::ListAccessRequestsResponse>, Status> {
        let (by, of) = match extract_role(request) {
            CallerRole::ClusterAdmin => (Some(admin_by_certificate(request)?), None),
            CallerRole::Tenant(tenant) => (None, Some(tenant.0.to_string())),
            _ => {
                return Err(Status::permission_denied(
                    "this operation requires a cluster admin's or a tenant admin's certificate",
                ))
            }
        };
        self.access_requests.caught_up().await?;
        let mut all = self.access_requests.all().await;
        all.retain(|r| by.is_none_or(|by| r.requester_id == by));
        all.retain(|r| of.as_ref().is_none_or(|of| r.tenant_id == *of));
        all.sort_by(|a, b| (b.requested_at_ms, &b.id).cmp(&(a.requested_at_ms, &a.id)));
        let now_ms = wall_clock_ms();
        Ok(Response::new(pb::ListAccessRequestsResponse {
            requests: all.into_iter().map(|r| told(r, now_ms)).collect(),
        }))
    }

    /// The approval `id` of `tenant`, if the cluster admin who asks made the request.
    pub(super) async fn approval_of<T>(
        &self,
        request: &Request<T>,
        id: &str,
        tenant: OrgId,
    ) -> Result<AccessRequest, Status> {
        let admin = admin_by_certificate(request)?;
        self.access_requests.caught_up().await?;
        let known = self.access_requests.get(id).await;
        let tenant = tenant.0.to_string();
        known
            .filter(|r| r.requester_id == admin && r.can_access(&tenant))
            .ok_or_else(no_approval)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;

    use super::super::authz::AuthenticatedRole;
    use super::super::control_service::action_audit_tests::{by, fixture, TENANT};
    use super::*;
    use crate::iam::{AccessRequestRegistry, LocalAccessRequests};

    const OTHER: OrgId = OrgId(uuid::Uuid::from_u128(8));

    /// A copy that has not heard of the last requests until somebody waits for it.
    struct Late {
        now: LocalAccessRequests,
        copy: LocalAccessRequests,
        cut_off: bool,
    }

    #[tonic::async_trait]
    impl AccessRequestRegistry for Late {
        async fn record(&self, request: AccessRequest) -> Result<(), Status> {
            self.now.record(request).await
        }
        async fn answer(&self, id: &str, approve: bool) -> Result<(), Status> {
            self.copy.answer(id, approve).await
        }
        async fn get(&self, id: &str) -> Option<AccessRequest> {
            self.copy.get(id).await
        }
        async fn all(&self) -> Vec<AccessRequest> {
            self.copy.all().await
        }
        async fn caught_up(&self) -> Result<(), Status> {
            if self.cut_off {
                return Err(Status::unavailable("this node lags behind"));
            }
            for request in self.now.all().await {
                let (id, approved) = (request.id.clone(), request.answered(true));
                self.copy.record(request).await?;
                if approved {
                    self.copy.answer(&id, true).await?;
                }
            }
            Ok(())
        }
    }

    fn late(cut_off: bool) -> (ControlGrpc, Arc<Late>) {
        let kept = Arc::new(Late {
            now: LocalAccessRequests::default(),
            copy: LocalAccessRequests::default(),
            cut_off,
        });
        let (svc, _) = fixture();
        (svc.with_access_requests(Arc::clone(&kept) as _), kept)
    }

    fn request(id: &str, who: &str, of: OrgId, only: Option<&str>, asked_ms: u64) -> AccessRequest {
        let scope = only.map_or(AccessScope::Tenant, |_| AccessScope::Namespace);
        let (of, only) = (of.0.to_string(), only.unwrap_or_default());
        let mut made = AccessRequest::new(id, who, &of, scope, only, AccessLevel::ReadWrite, 2);
        made.requested_at_ms = asked_ms;
        made
    }

    async fn listed(
        svc: &ControlGrpc,
        role: CallerRole,
        who: &str,
    ) -> Result<Vec<pb::KnownAccessRequest>, Status> {
        let ask = by(role, who, pb::ListAccessRequestsRequest {});
        let listed = svc.list_access_requests(ask).await?;
        Ok(listed.into_inner().requests)
    }

    /// `I-T4`: a cluster admin sees what it asked for itself, a tenant's admin what it is asked,
    /// each with all that was there when it looked, the newest first.
    #[tokio::test]
    async fn each_sees_its_own() {
        let (svc, kept) = late(false);
        let now = wall_clock_ms();
        for (id, who, of, only, before) in [
            ("a", "CN=alice", TENANT, None, 9),
            ("b", "CN=alice", OTHER, Some("trials"), 5),
            ("c", "CN=carol", TENANT, None, 1),
        ] {
            let asked = request(id, who, of, only, now - before);
            kept.record(asked).await.unwrap();
        }
        let admin = CallerRole::ClusterAdmin;
        for (role, who, want) in [
            (admin, "CN=alice", &["b", "a"][..]),
            (admin, "CN=carol", &["c"]),
            (admin, "CN=dave", &[]),
            (CallerRole::Tenant(TENANT), "CN=bob", &["c", "a"]),
            (CallerRole::Tenant(OTHER), "CN=bob", &["b"]),
        ] {
            let got = listed(&svc, role, who).await.unwrap();
            let got: Vec<_> = got.iter().map(|r| r.request_id.as_str()).collect();
            assert_eq!(got, want, "{role:?} {who}");
        }
        kept.answer("b", true).await.unwrap();
        let shown = &listed(&svc, CallerRole::Tenant(OTHER), "").await.unwrap()[0];
        let until = shown.until_ms;
        assert!(until >= now + 2 * 3_600_000, "{shown:?}");
        let want = pb::KnownAccessRequest {
            request_id: "b".into(),
            requester: "CN=alice".into(),
            tenant_id: Some(pb::OrgId {
                value: OTHER.0.to_string(),
            }),
            only_namespace: "trials".into(),
            access_level: pb::AccessLevel::ReadWrite.into(),
            duration_hours: 2,
            requested_ms: now - 5,
            until_ms: until,
            state: pb::AccessState::Approved.into(),
        };
        assert_eq!(*shown, want);
    }

    #[tokio::test]
    async fn nobody_else_sees_any() {
        let (svc, _) = late(false);
        for role in [
            CallerRole::AuditReceiver(TENANT),
            CallerRole::Sre,
            CallerRole::Unknown,
        ] {
            let refused = listed(&svc, role, "CN=alice").await.unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied, "{role:?}");
        }
        // A cluster admin without a certificate: whose requests would they be?
        let mut ask = Request::new(pb::ListAccessRequestsRequest {});
        let role = AuthenticatedRole(CallerRole::ClusterAdmin);
        ask.extensions_mut().insert(role);
        let refused = svc.list_access_requests(ask).await.unwrap_err();
        assert_eq!(refused.code(), Code::PermissionDenied);
    }

    /// A tenant's admin answers at any node what was asked at another one a moment ago. One that
    /// cannot tell says so, and not that there is no such request.
    #[tokio::test]
    async fn what_was_asked_elsewhere_is_answered_here() {
        let own = CallerRole::Tenant(TENANT);
        let approve = || {
            let ask = pb::ApproveAccessRequest {
                request_id: "a".into(),
                ..Default::default()
            };
            by(own, "CN=bob", ask)
        };
        for cut_off in [false, true] {
            let (svc, kept) = late(cut_off);
            let asked = request("a", "CN=alice", TENANT, None, wall_clock_ms());
            kept.record(asked).await.unwrap();
            let answered = svc.approve_access(approve()).await;
            let seen = listed(&svc, own, "CN=bob").await;
            if cut_off {
                assert_eq!(answered.unwrap_err().code(), Code::Unavailable);
                assert_eq!(seen.unwrap_err().code(), Code::Unavailable);
            } else {
                answered.expect("approved");
                assert_eq!(seen.unwrap()[0].state(), pb::AccessState::Approved);
            }
        }
    }

    /// A cluster admin can use an approval at any node as soon as the tenant's admin has it.
    #[tokio::test]
    async fn what_was_approved_elsewhere_counts_here() {
        for cut_off in [false, true] {
            let (svc, kept) = late(cut_off);
            let asked = request("a", "CN=alice", TENANT, None, wall_clock_ms());
            kept.now.record(asked).await.unwrap();
            kept.now.answer("a", true).await.unwrap();
            let uses = by(CallerRole::ClusterAdmin, "CN=alice", ());
            let approval = svc.approval_of(&uses, "a", TENANT).await;
            if cut_off {
                assert_eq!(approval.unwrap_err().code(), Code::Unavailable);
            } else {
                assert_eq!(approval.expect("approved").id, "a");
            }
        }
    }

    #[test]
    fn what_is_over_is_shown_as_over() {
        let mut asked = request("a", "a", TENANT, None, 5);
        assert_eq!(told(asked.clone(), 6).state(), pb::AccessState::Pending);
        let mut denied = asked.clone();
        denied.deny().unwrap();
        assert_eq!(told(denied, 6).state(), pb::AccessState::Denied);
        asked.approve_at(10).unwrap();
        let until = 10 + 2 * 3_600_000;
        for (now, state) in [
            (until - 1, pb::AccessState::Approved),
            (until, pb::AccessState::Expired),
        ] {
            let shown = told(asked.clone(), now);
            assert_eq!((shown.state(), shown.until_ms), (state, until));
        }
    }
}
