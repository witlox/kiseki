//! Whether the advisory service is on for a tenant, and for how much (ADR-021 §14).

use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use kiseki_advisory::bounds::{Compositions, Unknown};
use kiseki_advisory::rules::Rules;
use kiseki_common::advisory::InForce;
use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_composition::composition::CompositionStore;
use kiseki_control::advisory_policy::{AdvisoryPolicies, Change, Policies};
use tonic::Status;

use super::commands::ControlCommand;
use super::current::{Current, CATCH_UP_WAIT};
use super::hold_registry::ControlRaftRegistry;
use super::store::OpenRaftControlStore;

/// [`AdvisoryPolicies`] over this node's control-plane Raft.
pub(crate) struct AdvisoryAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
}

#[tonic::async_trait]
impl AdvisoryPolicies for AdvisoryAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn policies(&self) -> Result<Policies, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        let all = self.store.state().advisory_policies().await;
        let all = Policies::clone(&all.load());
        Ok(all)
    }

    async fn change(&self, tenant: Option<OrgId>, change: Change) -> Result<(), Status> {
        let cmd = ControlCommand::SetAdvisoryPolicy { tenant, change };
        self.registry.at_leader("SetAdvisoryPolicy", cmd).await
    }
}

/// What holds by this node's copy, as long as that is recent (D2).
pub(crate) struct ByThisCopy {
    copy: Arc<Current>,
    policies: Arc<ArcSwap<Policies>>,
}

impl ByThisCopy {
    pub(crate) async fn new(copy: Arc<Current>) -> Self {
        let policies = copy.store().state().advisory_policies().await;
        Self { copy, policies }
    }
}

impl Rules for ByThisCopy {
    fn of(&self, tenant: Option<OrgId>) -> Option<InForce> {
        self.copy
            .is_recent()
            .then(|| self.policies.load().in_force(tenant))
    }
}

/// How long one waits before it looks again for what a hint names.
const MOMENT: Duration = Duration::from_millis(25);

/// What hints name, by this node's store and its copy of the control plane.
pub(crate) struct NamedHere {
    pub(crate) store: Arc<CompositionStore>,
    /// `None` on a server of one node: it takes no holds.
    pub(crate) copy: Option<Arc<Current>>,
}

#[tonic::async_trait]
impl Compositions for NamedHere {
    fn place_of(&self, of: CompositionId) -> Result<Option<(OrgId, NamespaceId)>, Unknown> {
        self.store.place_of(of).map_err(|error| {
            tracing::warn!(%error, "advisory: a composition that a hint names cannot be looked up");
            Unknown
        })
    }

    fn may_miss(&self) -> bool {
        // What cannot be read is no proof that nothing is missing.
        self.store
            .with_storage_locked(|s| s.halted_any().unwrap_or(true))
    }

    async fn a_moment(&self) {
        let until = std::time::Instant::now() + MOMENT;
        // The wait wakes this node's hydrators.
        self.store.hydration().wait_until(until, || false).await;
    }

    async fn is_held(&self, tenant: OrgId, namespace: NamespaceId) -> bool {
        match &self.copy {
            Some(copy) => copy.store().state().is_held(tenant, namespace).await,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use kiseki_common::advisory::{OptOut, Priority};
    use kiseki_composition::persistent::HydrationBatch;
    use kiseki_control::advisory_policy::{Amount, Bound};
    use openraft::storage::RaftStateMachine as _;
    use openraft::RaftSnapshotBuilder as _;
    use tonic::Code;

    use super::super::access_keys::tests::{access_keys_from, OTHER, TENANT};
    use super::super::state_machine::ControlStateMachine;
    use super::*;

    async fn admin() -> AdvisoryAdmin {
        let made = access_keys_from(Arc::default()).await;
        AdvisoryAdmin {
            registry: made.registry,
            store: made.store,
        }
    }

    /// Set at the leader, it holds at the node, for this tenant and no other; what is refused
    /// changes nothing.
    #[tokio::test]
    async fn what_an_admin_sets_holds_at_the_node() {
        let admin = admin().await;
        let current = Current::watch(Arc::clone(&admin.store));
        let here = ByThisCopy::new(Arc::clone(&current)).await;
        current.confirm_now().await.expect("a recent copy");
        let state = |of| here.of(Some(of)).map(|holds| holds.state);
        assert_eq!(state(TENANT), Some(OptOut::Enabled));

        let at_once = admin.change(Some(TENANT), Change::State(OptOut::Disabled));
        let refused = at_once.await.expect_err("not without draining");
        assert_eq!(refused.code(), Code::FailedPrecondition);
        assert!(refused.message().contains("enabled"), "{refused}");
        assert_eq!(state(TENANT), Some(OptOut::Enabled));

        let change = admin.change(Some(TENANT), Change::State(OptOut::Draining));
        change.await.expect("changed");
        assert_eq!(state(TENANT), Some(OptOut::Draining));
        assert_eq!(state(OTHER), Some(OptOut::Enabled));
        let all = admin.change(None, Change::State(OptOut::Disabled));
        all.await.expect("a cluster admin's may");
        assert_eq!(state(OTHER), Some(OptOut::Disabled));

        let few = Change::Amounts(vec![(Amount::HintsPerSec, Some(5))]);
        admin.change(None, few).await.expect("changed");
        let more = Change::Amounts(vec![(Amount::HintsPerSec, Some(6))]);
        let refused = admin.change(Some(TENANT), more).await;
        let refused = refused.expect_err("above the cluster's");
        assert!(
            refused.message().contains("exceeds_cluster_ceiling"),
            "{refused}"
        );
        let shown = admin.policies().await.expect("shown");
        assert_eq!(shown.in_force(Some(TENANT)).budget.hints_per_sec, 5);
    }

    /// The nodes' logs hold these, so what a version has written the next ones read.
    #[test]
    fn what_a_log_holds_is_read_again() {
        let few = vec![
            (Amount::HintsPerSec, Some(5)),
            (Amount::Subscriptions, None),
        ];
        let bounds = vec![
            Bound::Priority(Some(Priority::Batch)),
            Bound::Profiles(None),
        ];
        for (change, bytes) in [
            (Change::State(OptOut::Draining), &[0, 1][..]),
            (Change::Amounts(few), &[1, 2, 0, 1, 5, 4, 0]),
            (Change::Bounds(bounds), &[2, 2, 0, 1, 1, 1, 0]),
        ] {
            assert_eq!(postcard::to_allocvec(&change).expect("encoded"), bytes);
        }
    }

    fn store_of(tenant: OrgId, namespace: NamespaceId) -> CompositionStore {
        let store = CompositionStore::new();
        store.add_namespace(kiseki_composition::namespace::Namespace {
            id: namespace,
            tenant_id: tenant,
            shard_id: kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
        store
    }

    /// The writer's own object is there as soon as the write is answered, and a look leaves no
    /// trace that a read could find.
    #[test]
    fn an_object_is_named_as_soon_as_it_is_written() {
        let of = NamespaceId(uuid::Uuid::from_u128(7));
        let store = store_of(TENANT, of);
        let held = store.create_volatile(of, Vec::new(), 1).expect("held");
        store.accept_pending(held);
        let here = NamedHere {
            store: Arc::new(store),
            copy: None,
        };
        assert_eq!(here.place_of(held).ok(), Some(Some((TENANT, of))));
        let none = CompositionId(uuid::Uuid::new_v4());
        assert_eq!(here.place_of(none).ok(), Some(None));
        assert!(!here.may_miss());
        let shard = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1));
        let mut batch = HydrationBatch::advance(shard, kiseki_common::ids::SequenceNumber(1));
        batch.halted = Some(true);
        here.store
            .with_storage_locked(|s| s.apply_hydration_batch(batch))
            .expect("stored");
        assert!(here.may_miss());
    }

    /// A node that never knew its copy to be recent does not go by it.
    #[tokio::test]
    async fn a_copy_that_nobody_confirmed_says_nothing() {
        let admin = admin().await;
        let current = Current::unconfirmed(Arc::clone(&admin.store));
        let here = ByThisCopy::new(Arc::clone(&current)).await;
        assert_eq!(here.of(Some(TENANT)), None);
        current.confirm_now().await.expect("confirmed");
        assert_eq!(here.of(Some(TENANT)), Some(InForce::default()));
    }

    /// A node that gets the state whole has the policies too, and whoever looks at them already
    /// sees the new ones.
    #[tokio::test]
    async fn a_snapshot_has_the_policies() {
        let admin = admin().await;
        for to in [OptOut::Draining, OptOut::Disabled, OptOut::Enabled] {
            let change = admin.change(Some(TENANT), Change::State(to));
            change.await.expect("changed");
        }
        let few = Change::Amounts(vec![(Amount::Workflows, Some(3))]);
        admin.change(None, few).await.expect("changed");
        let snapshot = admin.store.state().build_snapshot().await;
        let snapshot = snapshot.expect("a snapshot");

        let mut new = ControlStateMachine::new();
        let seen = new.advisory_policies().await;
        new.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("installed");
        let seen = seen.load().in_force(Some(TENANT));
        assert_eq!(seen.times_disabled, [0, 1]);
        assert_eq!(seen.budget.max_concurrent_workflows, 3);
        assert_eq!(
            seen,
            admin.policies().await.expect("all").in_force(Some(TENANT))
        );
    }
}
