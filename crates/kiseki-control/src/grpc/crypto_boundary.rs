//! The calls for [`crate::crypto_boundary`]: the tenant's admin says whether a shred has to reach
//! every key, a cluster admin whether clients get any. If the one is taken back, so is the other.

use std::sync::Arc;

use kiseki_common::ids::NamespaceId;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::{require_admin, require_tenant_admin};
use super::control_service::{asked_namespace, control_actor, ControlGrpc};
use crate::control_audit::{audited, ControlAuditAction};
use crate::crypto_boundary::{Change, CryptoBoundaries, Shown};

/// One thing at a time, so that a record says one thing.
fn asked_change(ask: &pb::SetCryptoBoundaryRequest) -> Result<Change, Status> {
    match (ask.best_effort_shred, ask.trusted_compute) {
        (Some(on), None) => Ok(Change::BestEffort(on)),
        (None, Some(on)) => Ok(Change::Trusted(on)),
        _ => Err(Status::invalid_argument(
            "name one of best_effort_shred and trusted_compute",
        )),
    }
}

/// Whether whoever asks may make this change, to buckets of any tenant or of theirs only.
fn may<T>(request: &Request<T>, change: Change) -> Result<(), Status> {
    match change {
        Change::BestEffort(_) => require_tenant_admin(request).map(drop),
        Change::Trusted(_) => require_admin(request),
    }
}

/// What is set for `namespace`, if whoever asks may see it. Another tenant's is not there.
async fn shown<T: Sync>(
    kept: &dyn CryptoBoundaries,
    request: &Request<T>,
    namespace: NamespaceId,
) -> Result<Shown, Status> {
    let own = match require_admin(request) {
        Ok(()) => None,
        Err(_) => Some(require_tenant_admin(request)?),
    };
    let shown = kept.of(namespace).await?;
    if own.is_some_and(|own| own != shown.tenant) {
        return Err(Status::not_found("no such namespace"));
    }
    Ok(shown)
}

impl ControlGrpc {
    async fn ready_boundaries(&self) -> Result<Arc<dyn CryptoBoundaries>, Status> {
        let kept = self.crypto_boundaries.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group gives no keys out")
        })?;
        kept.ready().await?;
        Ok(Arc::clone(kept))
    }

    pub(super) async fn crypto_boundary_of(
        &self,
        request: Request<pb::GetCryptoBoundaryRequest>,
    ) -> Result<Response<pb::GetCryptoBoundaryResponse>, Status> {
        require_admin(&request).or_else(|_| require_tenant_admin(&request).map(drop))?;
        let namespace = asked_namespace(request.get_ref().namespace_id.as_ref())?;
        let kept = self.ready_boundaries().await?;
        let Shown { set, against, .. } = shown(kept.as_ref(), &request, namespace).await?;
        Ok(Response::new(pb::GetCryptoBoundaryResponse {
            best_effort_shred: set.best_effort,
            trusted_compute: set.trusted,
            in_force: set.trusted && against.is_none(),
            against: against.map_or_else(String::new, |against| against.why().to_owned()),
        }))
    }

    pub(super) async fn change_crypto_boundary(
        &self,
        request: Request<pb::SetCryptoBoundaryRequest>,
    ) -> Result<Response<pb::SetCryptoBoundaryResponse>, Status> {
        let change = asked_change(request.get_ref())?;
        may(&request, change)?;
        let namespace = asked_namespace(request.get_ref().namespace_id.as_ref())?;
        let recorder = Arc::clone(self.require_audit("SetCryptoBoundary")?);
        let kept = self.ready_boundaries().await?;
        let Shown { tenant, .. } = shown(kept.as_ref(), &request, namespace).await?;
        let action = ControlAuditAction::ChangeCryptoBoundary {
            tenant,
            namespace,
            change,
        };
        audited(
            recorder,
            control_actor(&request),
            action,
            move || async move { kept.change(tenant, namespace, change).await },
        )
        .await?;
        Ok(Response::new(pb::SetCryptoBoundaryResponse {}))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_common::ids::OrgId;
    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;
    use uuid::Uuid;

    use super::super::authz::CallerRole;
    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;
    use crate::crypto_boundary::{Against, Boundary};

    const ADMIN: &str = "CN=bob";
    const OTHER: OrgId = OrgId(Uuid::from_u128(0xf0));
    const THERE: NamespaceId = NamespaceId(Uuid::from_u128(5));

    #[derive(Default)]
    struct Kept {
        follows: bool,
        set: Mutex<Vec<(OrgId, NamespaceId, Change)>>,
    }

    #[tonic::async_trait]
    impl CryptoBoundaries for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn of(&self, namespace: NamespaceId) -> Result<Shown, Status> {
            if namespace != THERE {
                return Err(Status::not_found("no such namespace"));
            }
            let set = Boundary {
                best_effort: true,
                trusted: true,
            };
            let against = Some(Against::Hipaa);
            Ok(Shown {
                tenant: TENANT,
                set,
                against,
            })
        }

        async fn change(
            &self,
            tenant: OrgId,
            namespace: NamespaceId,
            change: Change,
        ) -> Result<(), Status> {
            self.set.lock().unwrap().push((tenant, namespace, change));
            Ok(())
        }
    }

    fn with(follows: bool) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let set = Mutex::default();
        let kept = Arc::new(Kept { follows, set });
        let svc = svc.with_crypto_boundaries(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    fn set(change: Option<Change>, namespace: NamespaceId) -> pb::SetCryptoBoundaryRequest {
        let (best_effort_shred, trusted_compute) = match change {
            Some(Change::BestEffort(on)) => (Some(on), None),
            Some(Change::Trusted(on)) => (None, Some(on)),
            None => (Some(true), Some(true)),
        };
        pb::SetCryptoBoundaryRequest {
            namespace_id: Some(pb::NamespaceId {
                value: namespace.0.to_string(),
            }),
            best_effort_shred,
            trusted_compute,
        }
    }

    /// `I-NG6c`, ADR-042 §10.1 B1: who may change what. What is refused changes nothing and is
    /// not on record as done.
    #[tokio::test]
    async fn each_admin_sets_their_own() {
        use CallerRole::{ClusterAdmin, Sre, Tenant, Unknown};
        use Change::{BestEffort, Trusted};
        let own = Tenant(TENANT);
        for (change, allowed) in [
            (BestEffort(true), vec![own]),
            (BestEffort(false), vec![own]),
            (Trusted(true), vec![ClusterAdmin]),
            (Trusted(false), vec![ClusterAdmin]),
        ] {
            for role in [own, ClusterAdmin, Sre, Unknown] {
                let (svc, trail, kept) = with(false);
                let asked = by(role, ADMIN, set(Some(change), THERE));
                let got = svc.set_crypto_boundary(asked).await;
                let made = kept.set.lock().unwrap().clone();
                if allowed.contains(&role) {
                    got.expect("allowed");
                    assert_eq!(made, [(TENANT, THERE, change)]);
                    let recorded = ControlAuditAction::ChangeCryptoBoundary {
                        tenant: TENANT,
                        namespace: THERE,
                        change,
                    };
                    assert_eq!(trail.one(ADMIN), recorded);
                } else {
                    let refused = got.unwrap_err().code();
                    assert_eq!(refused, Code::PermissionDenied, "{change:?} by {role:?}");
                    assert!(made.is_empty() && trail.seen.lock().unwrap().is_empty());
                }
            }
        }
    }

    /// `I-T1`: another tenant's bucket is answered like one that is not there.
    #[tokio::test]
    async fn another_tenants_is_not_there() {
        let nowhere = NamespaceId(Uuid::from_u128(6));
        let (svc, _, kept) = with(false);
        let mut answers = Vec::new();
        for (role, namespace) in [
            (CallerRole::Tenant(OTHER), THERE),
            (CallerRole::Tenant(TENANT), nowhere),
        ] {
            let change = set(Some(Change::BestEffort(true)), namespace);
            let refused = svc.set_crypto_boundary(by(role, ADMIN, change)).await;
            answers.push(refused.unwrap_err());
            let namespace_id = Some(pb::NamespaceId {
                value: namespace.0.to_string(),
            });
            let get = pb::GetCryptoBoundaryRequest { namespace_id };
            let refused = svc.get_crypto_boundary(by(role, ADMIN, get)).await;
            answers.push(refused.unwrap_err());
        }
        for answer in &answers {
            assert_eq!(answer.code(), Code::NotFound);
            assert_eq!(answer.message(), answers[0].message());
        }
        assert!(kept.set.lock().unwrap().is_empty());
    }

    /// What is set and does not hold is shown as not in force, with the reason.
    #[tokio::test]
    async fn both_see_what_holds() {
        for role in [CallerRole::ClusterAdmin, CallerRole::Tenant(TENANT)] {
            let (svc, _, _) = with(false);
            let namespace_id = Some(pb::NamespaceId {
                value: THERE.0.to_string(),
            });
            let get = by(role, ADMIN, pb::GetCryptoBoundaryRequest { namespace_id });
            let got = svc.get_crypto_boundary(get).await.unwrap().into_inner();
            assert!(got.best_effort_shred && got.trusted_compute && !got.in_force);
            assert!(got.against.contains("HIPAA"), "{got:?}");
        }
    }

    #[tokio::test]
    async fn one_thing_at_a_time_and_at_the_leader() {
        let own = CallerRole::Tenant(TENANT);
        let (svc, _, _) = with(false);
        let refused = svc.set_crypto_boundary(by(own, ADMIN, set(None, THERE)));
        assert_eq!(refused.await.unwrap_err().code(), Code::InvalidArgument);
        let (svc, trail, kept) = with(true);
        let change = set(Some(Change::BestEffort(true)), THERE);
        let refused = svc.set_crypto_boundary(by(own, ADMIN, change)).await;
        assert_eq!(refused.unwrap_err().code(), Code::FailedPrecondition);
        assert!(kept.set.lock().unwrap().is_empty() && trail.seen.lock().unwrap().is_empty());
    }
}
