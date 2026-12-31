//! The calls for [`crate::advisory_policy`]: a tenant's admin about its tenant, a cluster admin
//! about the cluster (ADR-021 §14 D1). Neither sets the other's.

use std::sync::Arc;

use kiseki_common::advisory::{HintBudget, OptOut, Priority, Profiles, WorkloadProfile};
use kiseki_common::ids::OrgId;
use kiseki_proto::v1 as pb;
use tonic::{Request, Response, Status};

use super::authz::{require_admin, require_tenant_admin};
use super::control_service::{control_actor, ControlGrpc};
use crate::advisory_policy::{AdvisoryPolicies, Amount, Bound, Change};
use crate::control_audit::{audited, ControlAuditAction};

/// Whose policy it is about, if whoever asks may ask that. `None` is the cluster's.
pub(super) fn whose<T>(request: &Request<T>, cluster: bool) -> Result<Option<OrgId>, Status> {
    if cluster {
        require_admin(request).map(|()| None)
    } else {
        require_tenant_admin(request).map(Some)
    }
}

const fn said(state: OptOut) -> pb::AdvisoryServiceState {
    match state {
        OptOut::Enabled => pb::AdvisoryServiceState::Enabled,
        OptOut::Draining => pb::AdvisoryServiceState::Draining,
        OptOut::Disabled => pb::AdvisoryServiceState::Disabled,
    }
}

const fn asked(state: pb::AdvisoryServiceState) -> Option<OptOut> {
    match state {
        pb::AdvisoryServiceState::Unspecified => None,
        pb::AdvisoryServiceState::Enabled => Some(OptOut::Enabled),
        pb::AdvisoryServiceState::Draining => Some(OptOut::Draining),
        pb::AdvisoryServiceState::Disabled => Some(OptOut::Disabled),
    }
}

const fn named(of: Amount) -> pb::AdvisoryAmount {
    match of {
        Amount::HintsPerSec => pb::AdvisoryAmount::HintsPerSecond,
        Amount::Workflows => pb::AdvisoryAmount::Workflows,
        Amount::Phases => pb::AdvisoryAmount::Phases,
        Amount::PrefetchBytesPerSec => pb::AdvisoryAmount::PrefetchBytesPerSecond,
        Amount::Subscriptions => pb::AdvisoryAmount::Subscriptions,
    }
}

fn limits(amounts: impl IntoIterator<Item = (Amount, u64)>) -> Vec<pb::AdvisoryLimit> {
    let limits = amounts.into_iter().map(|(of, value)| pb::AdvisoryLimit {
        amount: named(of).into(),
        value: Some(value),
    });
    limits.collect()
}

const fn amount(budget: &HintBudget, of: Amount) -> u64 {
    match of {
        Amount::HintsPerSec => budget.hints_per_sec as u64,
        Amount::Workflows => budget.max_concurrent_workflows as u64,
        Amount::Phases => budget.max_phases_per_workflow as u64,
        Amount::PrefetchBytesPerSec => budget.prefetch_bytes_per_sec,
        Amount::Subscriptions => budget.subscriptions as u64,
    }
}

/// What to change. Nothing that this does not understand is left out silently.
fn changed(limits: &[pb::AdvisoryLimit]) -> Result<Change, Status> {
    let mut amounts: Vec<(Amount, Option<u64>)> = Vec::new();
    for limit in limits {
        let is_asked = |of: &Amount| i32::from(named(*of)) == limit.amount;
        let of = Amount::ALL.into_iter().find(is_asked);
        let of = of.ok_or_else(|| Status::invalid_argument("limits: an unknown amount"))?;
        if amounts.iter().any(|(had, _)| *had == of) {
            return Err(Status::invalid_argument("limits: an amount is there twice"));
        }
        if limit.value.is_some_and(|value| value > of.most()) {
            let why = format!("limits: {} is {} at most", of.name(), of.most());
            return Err(Status::invalid_argument(why));
        }
        amounts.push((of, limit.value));
    }
    if amounts.is_empty() {
        return Err(Status::invalid_argument("limits: name what to change"));
    }
    Ok(Change::Amounts(amounts))
}

const fn said_priority(priority: Priority) -> pb::Priority {
    match priority {
        Priority::Bulk => pb::Priority::Bulk,
        Priority::Batch => pb::Priority::Batch,
        Priority::Interactive => pb::Priority::Interactive,
    }
}

const fn said_profile(profile: WorkloadProfile) -> pb::WorkloadProfile {
    match profile {
        WorkloadProfile::AiTraining => pb::WorkloadProfile::AiTraining,
        WorkloadProfile::AiInference => pb::WorkloadProfile::AiInference,
        WorkloadProfile::HpcCheckpoint => pb::WorkloadProfile::HpcCheckpoint,
        WorkloadProfile::BatchEtl => pb::WorkloadProfile::BatchEtl,
        WorkloadProfile::Interactive => pb::WorkloadProfile::Interactive,
    }
}

fn said_profiles(profiles: Profiles) -> pb::AdvisoryProfiles {
    let profiles = profiles.each().map(|one| said_profile(one).into());
    pb::AdvisoryProfiles {
        profiles: profiles.collect(),
    }
}

/// As with [`changed`]: nothing unknown is left out silently.
fn bounded(ask: &pb::SetAdvisoryBoundsRequest) -> Result<Change, Status> {
    let mut all = Vec::new();
    if let Some(asked) = ask.priority {
        let is_asked = |of: &Priority| i32::from(said_priority(*of)) == asked;
        let to = Priority::ALL.into_iter().find(is_asked);
        if to.is_none() && asked != i32::from(pb::Priority::Unspecified) {
            return Err(Status::invalid_argument("priority: an unknown one"));
        }
        all.push(Bound::Priority(to));
    }
    if let Some(asked) = &ask.profiles {
        let one = |asked: &i32| {
            let is_asked = |of: &WorkloadProfile| i32::from(said_profile(*of)) == *asked;
            let of = WorkloadProfile::ALL.into_iter().find(is_asked);
            of.ok_or_else(|| Status::invalid_argument("profiles: an unknown one"))
        };
        let to = asked.profiles.iter().map(one);
        let to = to.collect::<Result<Profiles, Status>>()?;
        all.push(Bound::Profiles((!asked.profiles.is_empty()).then_some(to)));
    }
    if all.is_empty() {
        return Err(Status::invalid_argument("name what to change"));
    }
    Ok(Change::Bounds(all))
}

impl ControlGrpc {
    async fn ready_policies(&self) -> Result<Arc<dyn AdvisoryPolicies>, Status> {
        let policies = self.advisory_policies.as_ref().ok_or_else(|| {
            Status::failed_precondition(
                "a server without a control-plane group has no advisory policy",
            )
        })?;
        policies.ready().await?;
        Ok(Arc::clone(policies))
    }

    pub(super) async fn advisory_policy(
        &self,
        request: Request<pb::GetAdvisoryPolicyRequest>,
    ) -> Result<Response<pb::GetAdvisoryPolicyResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let all = self.ready_policies().await?.policies().await?;
        let (set, holds) = (all.level(who), all.in_force(who));
        let every = Amount::ALL.map(|of| (of, amount(&holds.budget, of)));
        Ok(Response::new(pb::GetAdvisoryPolicyResponse {
            set: Some(pb::AdvisoryPolicy {
                state: said(set.state).into(),
                limits: limits(set.amounts),
                priority: set.priority.map_or(0, |to| said_priority(to).into()),
                profiles: set.profiles.map(said_profiles),
            }),
            in_force: Some(pb::AdvisoryPolicy {
                state: said(holds.state).into(),
                limits: limits(every),
                priority: said_priority(holds.bounds.priority).into(),
                profiles: Some(said_profiles(holds.bounds.profiles)),
            }),
        }))
    }

    pub(super) async fn change_advisory_state(
        &self,
        request: Request<pb::SetAdvisoryStateRequest>,
    ) -> Result<Response<pb::SetAdvisoryStateResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let state = asked(request.get_ref().state())
            .ok_or_else(|| Status::invalid_argument("state: enabled, draining or disabled"))?;
        let actor = control_actor(&request);
        let change = Change::State(state);
        self.change_advisory("SetAdvisoryState", actor, who, change)
            .await?;
        Ok(Response::new(pb::SetAdvisoryStateResponse {}))
    }

    pub(super) async fn change_advisory_limits(
        &self,
        request: Request<pb::SetAdvisoryLimitsRequest>,
    ) -> Result<Response<pb::SetAdvisoryLimitsResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let change = changed(&request.get_ref().limits)?;
        let actor = control_actor(&request);
        self.change_advisory("SetAdvisoryLimits", actor, who, change)
            .await?;
        Ok(Response::new(pb::SetAdvisoryLimitsResponse {}))
    }

    pub(super) async fn change_advisory_bounds(
        &self,
        request: Request<pb::SetAdvisoryBoundsRequest>,
    ) -> Result<Response<pb::SetAdvisoryBoundsResponse>, Status> {
        let who = whose(&request, request.get_ref().cluster)?;
        let change = bounded(request.get_ref())?;
        let actor = control_actor(&request);
        self.change_advisory("SetAdvisoryBounds", actor, who, change)
            .await?;
        Ok(Response::new(pb::SetAdvisoryBoundsResponse {}))
    }

    async fn change_advisory(
        &self,
        call: &'static str,
        actor: String,
        who: Option<OrgId>,
        change: Change,
    ) -> Result<(), Status> {
        let recorder = Arc::clone(self.require_audit(call)?);
        let policies = self.ready_policies().await?;
        let action = ControlAuditAction::ChangeAdvisoryPolicy {
            tenant: who,
            change: change.clone(),
        };
        audited(recorder, actor, action, move || async move {
            policies.change(who, change).await
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use kiseki_proto::v1::control_service_server::ControlService as _;
    use tonic::Code;

    use super::super::authz::CallerRole;
    use super::super::control_service::action_audit_tests::{by, fixture, Trail, TENANT};
    use super::*;
    use crate::advisory_policy::Policies;

    const WHO: &str = "CN=bob";
    const OWN: CallerRole = CallerRole::Tenant(TENANT);

    #[derive(Default)]
    struct Kept {
        follows: bool,
        all: Mutex<Policies>,
    }

    #[tonic::async_trait]
    impl AdvisoryPolicies for Kept {
        async fn ready(&self) -> Result<(), Status> {
            let not_leader = || Status::failed_precondition(crate::access_keys::NOT_LEADER);
            (!self.follows).then_some(()).ok_or_else(not_leader)
        }

        async fn policies(&self) -> Result<Policies, Status> {
            Ok(self.all.lock().unwrap().clone())
        }

        async fn change(&self, who: Option<OrgId>, change: Change) -> Result<(), Status> {
            let changed = self.all.lock().unwrap().change(who, &change);
            changed.map_err(|why| Status::failed_precondition(why.to_string()))
        }
    }

    fn with(kept: Kept) -> (ControlGrpc, Arc<Trail>, Arc<Kept>) {
        let (svc, trail) = fixture();
        let kept = Arc::new(kept);
        let svc = svc.with_advisory_policies(Arc::clone(&kept) as _);
        (svc, trail, kept)
    }

    async fn switch(
        svc: &ControlGrpc,
        role: CallerRole,
        cluster: bool,
        state: pb::AdvisoryServiceState,
    ) -> Result<(), Code> {
        let state = state.into();
        let ask = by(role, WHO, pb::SetAdvisoryStateRequest { cluster, state });
        let done = svc.set_advisory_state(ask).await;
        done.map(|_| ()).map_err(|e| e.code())
    }

    async fn limit(
        svc: &ControlGrpc,
        role: CallerRole,
        cluster: bool,
        limits: &[(i32, Option<u64>)],
    ) -> Result<(), Code> {
        let limits = limits.iter().map(|(amount, value)| pb::AdvisoryLimit {
            amount: *amount,
            value: *value,
        });
        let limits = limits.collect();
        let ask = by(role, WHO, pb::SetAdvisoryLimitsRequest { cluster, limits });
        let done = svc.set_advisory_limits(ask).await;
        done.map(|_| ()).map_err(|e| e.code())
    }

    async fn bound(
        svc: &ControlGrpc,
        role: CallerRole,
        cluster: bool,
        (priority, profiles): (Option<i32>, Option<&[i32]>),
    ) -> Result<(), Code> {
        let profiles = profiles.map(|all| pb::AdvisoryProfiles {
            profiles: all.to_vec(),
        });
        let ask = pb::SetAdvisoryBoundsRequest {
            cluster,
            priority,
            profiles,
        };
        let done = svc.set_advisory_bounds(by(role, WHO, ask)).await;
        done.map(|_| ()).map_err(|e| e.code())
    }

    /// I-WA14: what is asked for is changed and nothing else, and the names stay the same all the
    /// way.
    #[tokio::test]
    async fn an_admin_bounds_what_hints_ask_for() {
        use pb::{Priority as To, WorkloadProfile as Of};
        let (svc, trail, _) = with(Kept::default());
        let shown = |cluster, role| {
            let show = by(role, WHO, pb::GetAdvisoryPolicyRequest { cluster });
            let svc = &svc;
            async move {
                let shown = svc.get_advisory_policy(show).await.unwrap().into_inner();
                let read = |policy: Option<pb::AdvisoryPolicy>| {
                    let policy = policy.unwrap();
                    let profiles = policy.profiles.as_ref();
                    (
                        policy.priority(),
                        profiles.map(|all| all.profiles().collect::<Vec<_>>()),
                    )
                };
                (read(shown.set), read(shown.in_force))
            }
        };
        let every = vec![
            Of::AiTraining,
            Of::AiInference,
            Of::HpcCheckpoint,
            Of::BatchEtl,
            Of::Interactive,
        ];
        let nothing = (To::Unspecified, None);
        let (set, holds) = shown(false, OWN).await;
        assert_eq!(set, nothing);
        assert_eq!(holds, (To::Interactive, Some(every.clone())));

        let few = [Of::BatchEtl.into(), Of::AiTraining.into()];
        let to = (Some(To::Batch.into()), Some(&few[..]));
        bound(&svc, OWN, false, to).await.unwrap();
        let profiles = [WorkloadProfile::BatchEtl, WorkloadProfile::AiTraining];
        let recorded = ControlAuditAction::ChangeAdvisoryPolicy {
            tenant: Some(TENANT),
            change: Change::Bounds(vec![
                Bound::Priority(Some(Priority::Batch)),
                Bound::Profiles(Some(profiles.into_iter().collect())),
            ]),
        };
        assert_eq!(trail.one(WHO), recorded);
        let few = Some(vec![Of::AiTraining, Of::BatchEtl]);
        let (set, holds) = shown(false, OWN).await;
        assert_eq!((&set, &holds), (&(To::Batch, few.clone()), &set));

        // The default of one, and the other as it was.
        bound(&svc, OWN, false, (Some(0), None)).await.unwrap();
        let (set, _) = shown(false, OWN).await;
        assert_eq!(set, (To::Unspecified, few));
        bound(&svc, OWN, false, (None, Some(&[]))).await.unwrap();
        assert_eq!(shown(false, OWN).await.0, nothing);

        // The cluster allows one that the tenant does not: then there is none, and that is said.
        for (role, cluster, of) in [
            (OWN, false, Of::Interactive),
            (CallerRole::ClusterAdmin, true, Of::BatchEtl),
        ] {
            let one = [of.into()];
            bound(&svc, role, cluster, (None, Some(&one)))
                .await
                .unwrap();
        }
        assert_eq!(shown(false, OWN).await.1, (To::Interactive, Some(vec![])));
    }

    /// `I-A7`: on record for the tenant or the cluster before it is made. What is shown is what the
    /// admin has set, and beside it what holds.
    #[tokio::test]
    async fn each_admin_changes_its_own_with_a_record() {
        use pb::{AdvisoryAmount as Of, AdvisoryServiceState as State};
        let (svc, trail, _) = with(Kept::default());
        let admin = CallerRole::ClusterAdmin;
        for (role, cluster, tenant) in [(OWN, false, Some(TENANT)), (admin, true, None)] {
            switch(&svc, role, cluster, State::Draining).await.unwrap();
            let change = Change::State(OptOut::Draining);
            let recorded = ControlAuditAction::ChangeAdvisoryPolicy { tenant, change };
            assert_eq!(trail.one(WHO), recorded);
        }
        switch(&svc, OWN, false, State::Disabled).await.unwrap();
        let _ = trail.one(WHO);
        let few = [(Of::Workflows.into(), Some(3)), (Of::Phases.into(), None)];
        limit(&svc, admin, true, &few).await.unwrap();
        let change = Change::Amounts(vec![(Amount::Workflows, Some(3)), (Amount::Phases, None)]);
        let recorded = ControlAuditAction::ChangeAdvisoryPolicy {
            tenant: None,
            change,
        };
        assert_eq!(trail.one(WHO), recorded);

        let show = pb::GetAdvisoryPolicyRequest { cluster: false };
        let shown = svc.get_advisory_policy(by(OWN, WHO, show)).await.unwrap();
        let shown = shown.into_inner();
        let (set, holds) = (shown.set.unwrap(), shown.in_force.unwrap());
        assert_eq!((set.state(), set.limits), (State::Disabled, vec![]));
        let holds: Vec<_> = holds
            .limits
            .iter()
            .map(|of| (of.amount(), of.value))
            .collect();
        let expected = [
            (Of::HintsPerSecond, Some(100)),
            (Of::Workflows, Some(3)),
            (Of::Phases, Some(1024)),
            (Of::PrefetchBytesPerSecond, Some(256 << 30)),
            (Of::Subscriptions, Some(4)),
        ];
        assert_eq!(holds, expected);
        let show = pb::GetAdvisoryPolicyRequest { cluster: true };
        let shown = svc.get_advisory_policy(by(admin, WHO, show)).await.unwrap();
        let set = shown.into_inner().set.unwrap();
        assert_eq!(set.state(), State::Draining);
        assert_eq!(set.limits.len(), 1);
    }

    /// `I-T4`: neither admin sets or sees the other's, and nobody else any.
    #[tokio::test]
    async fn nobody_else_changes_it() {
        let state = pb::AdvisoryServiceState::Draining;
        let one = [(pb::AdvisoryAmount::Workflows.into(), Some(1))];
        for (role, cluster) in [
            (CallerRole::ClusterAdmin, false),
            (OWN, true),
            (CallerRole::Sre, true),
            (CallerRole::Sre, false),
            (CallerRole::Unknown, true),
            (CallerRole::Unknown, false),
        ] {
            let (svc, trail, kept) = with(Kept::default());
            let denied = Err(Code::PermissionDenied);
            assert_eq!(switch(&svc, role, cluster, state).await, denied);
            assert_eq!(limit(&svc, role, cluster, &one).await, denied);
            let bulk = (Some(pb::Priority::Bulk.into()), None);
            assert_eq!(bound(&svc, role, cluster, bulk).await, denied);
            let show = pb::GetAdvisoryPolicyRequest { cluster };
            let shown = svc.get_advisory_policy(by(role, WHO, show)).await;
            assert_eq!(shown.unwrap_err().code(), Code::PermissionDenied);
            assert_eq!(*kept.all.lock().unwrap(), Policies::default());
            assert!(trail.seen.lock().unwrap().is_empty());
        }
    }

    /// Nothing of a request that is not understood is done, and only the leader writes a record.
    #[tokio::test]
    async fn what_is_not_understood_changes_nothing() {
        use pb::AdvisoryAmount as Of;
        let (svc, trail, kept) = with(Kept::default());
        let invalid = Err(Code::InvalidArgument);
        for limits in [
            &[][..],
            &[(0, Some(1))],
            &[(Of::Workflows.into(), Some(1)), (6, Some(1))],
            &[
                (Of::Workflows.into(), Some(1)),
                (Of::Workflows.into(), Some(2)),
            ],
            &[(Of::Workflows.into(), Some(1 << 32))],
        ] {
            assert_eq!(limit(&svc, OWN, false, limits).await, invalid, "{limits:?}");
        }
        let batch = Some(pb::Priority::Batch.into());
        for asked in [
            (None, None),
            (Some(4), None),
            (batch, Some(&[0][..])),
            (batch, Some(&[1, 6])),
        ] {
            assert_eq!(bound(&svc, OWN, false, asked).await, invalid, "{asked:?}");
        }
        let none = pb::AdvisoryServiceState::Unspecified;
        assert_eq!(switch(&svc, OWN, false, none).await, invalid);
        assert_eq!(*kept.all.lock().unwrap(), Policies::default());
        assert!(trail.seen.lock().unwrap().is_empty());

        let (svc, trail, _) = with(Kept {
            follows: true,
            ..Kept::default()
        });
        let state = pb::AdvisoryServiceState::Draining;
        let refused = switch(&svc, OWN, false, state).await;
        assert_eq!(refused, Err(Code::FailedPrecondition));
        assert!(trail.seen.lock().unwrap().is_empty());
    }
}
