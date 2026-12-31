//! The calls for [`crate::cache_policy`]: a tenant's admin about its tenant, a cluster admin about
//! the cluster (ADR-031 §12 K5). Neither sets the other's.

use std::sync::Arc;

use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::advisory_policy::whose;
use super::control_service::{control_actor, ControlGrpc};
use crate::cache_policy::{CachePolicies, InForce, Level, Modes, Setting, TTL_MOST_MS};
use crate::control_audit::{audited, ControlAuditAction};

/// The modes, as they are said.
#[must_use]
pub fn said_modes(modes: Modes) -> Vec<i32> {
    let all = [
        (modes.pinned, pb::CacheMode::Pinned),
        (modes.organic, pb::CacheMode::Organic),
        (modes.bypass, pb::CacheMode::Bypass),
    ];
    let has = all.into_iter().filter(|(has, _)| *has);
    has.map(|(_, mode)| mode.into()).collect()
}

/// Nothing that this does not understand is left out silently.
fn asked_modes(modes: &[i32]) -> Result<Modes, Status> {
    let mut all = Modes::default();
    for mode in modes {
        match pb::CacheMode::try_from(*mode) {
            Ok(pb::CacheMode::Pinned) => all.pinned = true,
            Ok(pb::CacheMode::Organic) => all.organic = true,
            Ok(pb::CacheMode::Bypass) => all.bypass = true,
            _ => return Err(Status::invalid_argument("modes: an unknown one")),
        }
    }
    Ok(all)
}

fn said(level: &Level) -> pb::CachePolicy {
    pb::CachePolicy {
        enabled: level.enabled,
        modes: level.modes.map(said_modes).unwrap_or_default(),
        max_bytes: level.max_bytes,
        metadata_ttl_ms: level.ttl_ms,
        staging: level.staging,
    }
}

fn said_in_force(holds: &InForce) -> pb::CachePolicy {
    said(&Level {
        enabled: Some(holds.enabled),
        modes: Some(holds.modes),
        max_bytes: Some(holds.max_bytes),
        ttl_ms: Some(holds.ttl_ms),
        staging: Some(holds.staging),
    })
}

fn changed(ask: &pb::SetCachePolicyRequest) -> Result<Vec<Setting>, Status> {
    let set = ask.set.clone().unwrap_or_default();
    if set.metadata_ttl_ms.is_some_and(|ttl| ttl > TTL_MOST_MS) {
        let why = format!("metadata_ttl_ms: {TTL_MOST_MS} at most");
        return Err(Status::invalid_argument(why));
    }
    let modes = (!set.modes.is_empty()).then(|| asked_modes(&set.modes));
    let to = [
        set.enabled.map(|to| Setting::Enabled(Some(to))),
        modes.transpose()?.map(|to| Setting::Modes(Some(to))),
        set.max_bytes.map(|to| Setting::MaxBytes(Some(to))),
        set.metadata_ttl_ms.map(|to| Setting::TtlMs(Some(to))),
        set.staging.map(|to| Setting::Staging(Some(to))),
    ];
    let mut all: Vec<Setting> = to.into_iter().flatten().collect();
    for field in &ask.unset {
        let none = match pb::CacheField::try_from(*field) {
            Ok(pb::CacheField::Enabled) => Setting::Enabled(None),
            Ok(pb::CacheField::Modes) => Setting::Modes(None),
            Ok(pb::CacheField::MaxBytes) => Setting::MaxBytes(None),
            Ok(pb::CacheField::MetadataTtlMs) => Setting::TtlMs(None),
            Ok(pb::CacheField::Staging) => Setting::Staging(None),
            _ => return Err(Status::invalid_argument("unset: an unknown field")),
        };
        let is_same = |had: &Setting| std::mem::discriminant(had) == std::mem::discriminant(&none);
        if all.iter().any(is_same) {
            return Err(Status::invalid_argument("a field is there twice"));
        }
        all.push(none);
    }
    if all.is_empty() {
        return Err(Status::invalid_argument("name what to change"));
    }
    Ok(all)
}

impl ControlGrpc {
    async fn ready_cache_policies(&self) -> Result<Arc<dyn CachePolicies>, Status> {
        let policies = self.cache_policies.as_ref().ok_or_else(|| {
            Status::failed_precondition("a server without a control-plane group has no such policy")
        })?;
        policies.ready().await?;
        Ok(Arc::clone(policies))
    }

    pub(super) async fn cache_policy(
        &self,
        request: Request<pb::GetCachePolicyRequest>,
    ) -> Result<Response<pb::GetCachePolicyResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let all = self.ready_cache_policies().await?.policies().await?;
        Ok(Response::new(pb::GetCachePolicyResponse {
            set: Some(said(&all.level(who))),
            in_force: Some(said_in_force(&all.in_force(who))),
        }))
    }

    pub(super) async fn change_cache_policy(
        &self,
        request: Request<pb::SetCachePolicyRequest>,
    ) -> Result<Response<pb::SetCachePolicyResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let change = changed(request.get_ref())?;
        let actor = control_actor(&request);
        let recorder = Arc::clone(self.require_audit("SetCachePolicy")?);
        let policies = self.ready_cache_policies().await?;
        let action = ControlAuditAction::ChangeCachePolicy {
            tenant: who,
            change: change.clone(),
        };
        audited(recorder, actor, action, move || async move {
            policies.change(who, change).await
        })
        .await?;
        Ok(Response::new(pb::SetCachePolicyResponse {}))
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
    use crate::cache_policy::Policies;

    const WHO: &str = "CN=bob";
    const OWN: CallerRole = CallerRole::Tenant(TENANT);
    const ADMIN: CallerRole = CallerRole::ClusterAdmin;

    #[derive(Default)]
    struct Kept {
        follows: bool,
        all: Mutex<Policies>,
    }

    #[tonic::async_trait]
    impl CachePolicies for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn policies(&self) -> Result<Policies, Status> {
            Ok(self.all.lock().unwrap().clone())
        }

        async fn change(&self, who: Option<OrgId>, change: Vec<Setting>) -> Result<(), Status> {
            let changed = self.all.lock().unwrap().change(who, &change);
            changed.map_err(|why| Status::failed_precondition(why.to_string()))
        }
    }

    fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let kept = Arc::new(kept);
        let svc = svc.with_cache_policies(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    async fn set(
        svc: &ControlGrpc,
        role: CallerRole,
        cluster: bool,
        set: pb::CachePolicy,
        unset: &[pb::CacheField],
    ) -> Result<(), Code> {
        let unset = unset.iter().map(|field| (*field).into()).collect();
        let ask = pb::SetCachePolicyRequest {
            cluster,
            set: Some(set),
            unset,
        };
        let done = svc.set_cache_policy(by(role, WHO, ask)).await;
        done.map(|_| ()).map_err(|e| e.code())
    }

    fn most(bytes: u64) -> pb::CachePolicy {
        pb::CachePolicy {
            max_bytes: Some(bytes),
            ..pb::CachePolicy::default()
        }
    }

    /// `I-A7`: on record for the tenant or the cluster before it is made. What is shown is what the
    /// admin has set, and beside it what holds.
    #[tokio::test]
    async fn each_admin_changes_its_own_with_a_record() {
        use pb::CacheMode as Mode;
        let (svc, trail, _) = with(Kept::default());
        let shown = async |role, cluster| {
            let ask = by(role, WHO, pb::GetCachePolicyRequest { cluster });
            let shown = svc.get_cache_policy(ask).await.unwrap().into_inner();
            (shown.set.unwrap(), shown.in_force.unwrap())
        };
        let defaults = pb::CachePolicy {
            enabled: Some(true),
            modes: vec![Mode::Organic.into()],
            max_bytes: Some(10 << 30),
            metadata_ttl_ms: Some(5000),
            staging: Some(false),
        };
        let nothing = pb::CachePolicy::default();
        assert_eq!(shown(OWN, false).await, (nothing.clone(), defaults.clone()));

        let all = pb::CachePolicy {
            enabled: Some(true),
            modes: vec![Mode::Pinned.into(), Mode::Organic.into()],
            max_bytes: Some(9),
            metadata_ttl_ms: Some(4000),
            staging: Some(true),
        };
        set(&svc, ADMIN, true, all.clone(), &[]).await.unwrap();
        let modes = Modes {
            pinned: true,
            organic: true,
            bypass: false,
        };
        let change = vec![
            Setting::Enabled(Some(true)),
            Setting::Modes(Some(modes)),
            Setting::MaxBytes(Some(9)),
            Setting::TtlMs(Some(4000)),
            Setting::Staging(Some(true)),
        ];
        let tenant = None;
        let recorded = ControlAuditAction::ChangeCachePolicy { tenant, change };
        assert_eq!(trail.one(WHO), recorded);
        assert_eq!(shown(ADMIN, true).await, (all.clone(), all.clone()));

        set(&svc, OWN, false, most(8), &[]).await.unwrap();
        let recorded = ControlAuditAction::ChangeCachePolicy {
            tenant: Some(TENANT),
            change: vec![Setting::MaxBytes(Some(8))],
        };
        assert_eq!(trail.one(WHO), recorded);
        let holds = pb::CachePolicy {
            max_bytes: Some(8),
            ..all
        };
        assert_eq!(shown(OWN, false).await, (most(8), holds));

        // Nobody has set any of it any more.
        let every = [
            pb::CacheField::Enabled,
            pb::CacheField::Modes,
            pb::CacheField::MaxBytes,
            pb::CacheField::MetadataTtlMs,
            pb::CacheField::Staging,
        ];
        for (role, cluster) in [(ADMIN, true), (OWN, false)] {
            let gone = set(&svc, role, cluster, nothing.clone(), &every);
            gone.await.unwrap();
            assert_eq!(
                shown(role, cluster).await,
                (nothing.clone(), defaults.clone())
            );
        }
    }

    #[tokio::test]
    async fn nobody_changes_anothers() {
        let (svc, trail, kept) = with(Kept::default());
        for (role, cluster) in [
            (OWN, true),
            (ADMIN, false),
            (CallerRole::Unknown, true),
            (CallerRole::Unknown, false),
        ] {
            let refused = set(&svc, role, cluster, most(5), &[]).await;
            assert_eq!(refused, Err(Code::PermissionDenied), "{cluster}");
            let ask = by(role, WHO, pb::GetCachePolicyRequest { cluster });
            let refused = svc.get_cache_policy(ask).await.unwrap_err();
            assert_eq!(refused.code(), Code::PermissionDenied);
        }
        assert!(trail.seen.lock().unwrap().is_empty());
        assert!(kept.all.lock().unwrap().is_unset());
    }

    /// Nothing that is not understood is left out silently, and nothing of it is changed.
    #[tokio::test]
    async fn what_makes_no_sense_is_refused() {
        let (svc, trail, kept) = with(Kept::default());
        let unknown = |modes| pb::CachePolicy { modes, ..most(5) };
        let too_long = pb::CachePolicy {
            metadata_ttl_ms: Some(5001),
            ..most(5)
        };
        for (policy, unset) in [
            (pb::CachePolicy::default(), &[][..]),
            (unknown(vec![0]), &[]),
            (unknown(vec![4]), &[]),
            (too_long, &[]),
            (most(5), &[pb::CacheField::MaxBytes]),
            (most(5), &[pb::CacheField::Unspecified]),
        ] {
            let refused = set(&svc, OWN, false, policy.clone(), unset).await;
            assert_eq!(refused, Err(Code::InvalidArgument), "{policy:?} {unset:?}");
        }
        assert!(trail.seen.lock().unwrap().is_empty());
        assert!(kept.all.lock().unwrap().is_unset());
    }

    #[tokio::test]
    async fn only_the_leader_answers() {
        let (svc, trail, _) = with(Kept {
            follows: true,
            ..Kept::default()
        });
        let refused = set(&svc, OWN, false, most(5), &[]).await;
        assert_eq!(refused, Err(Code::FailedPrecondition));
        let (alone, _) = fixture();
        let refused = set(&alone, OWN, false, most(5), &[]).await;
        assert_eq!(refused, Err(Code::FailedPrecondition));
        assert!(trail.seen.lock().unwrap().is_empty());
    }
}
