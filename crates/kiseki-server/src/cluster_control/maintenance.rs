//! What is in maintenance (`I-O6`; ADR-025).
//!
//! The control plane has the setting. Each node's shard store refuses new writes by its copy of it
//! ([`kiseki_log::maintenance::Maintenance`]), and nothing that would change shards or free a
//! tenant's data begins meanwhile.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{OrgId, ShardId};
use kiseki_control::maintenance::ClusterMaintenance;
use kiseki_gateway::write_memory::WriteMemory;
use kiseki_log::maintenance::{InMaintenance, Maintenance};
use kiseki_proto::v1 as pb;
use prometheus::core::{Collector, Desc};
use prometheus::proto::MetricFamily;
use prometheus::IntGauge;
use tonic::Status;

use super::commands::ControlCommand;
use super::current::CATCH_UP_WAIT;
use super::hold_registry::ControlRaftRegistry;
use super::state_machine::{
    ControlStateMachine, ShardOwner, StateMachineInner, BOOTSTRAP_NAMESPACE,
};
use super::store::OpenRaftControlStore;
use super::types::ControlResponse;

/// So long an answer of another node may take.
const ANSWER_WITHIN: Duration = Duration::from_secs(3);

/// Why something does not begin.
pub(crate) const IN_MAINTENANCE: &str = "the cluster is in maintenance, or the shard";

/// Why a shard cannot be set now: half of its keys, or all, would go to a shard that is not.
pub(crate) const BEING_CHANGED: &str = "the shard is being split or merged; try again afterwards";

/// Why a shard cannot be set.
pub(crate) const NO_SUCH_SHARD: &str = "there is no such shard in a map";

impl StateMachineInner {
    /// `SetMaintenance`. What is set already is set again, and nothing happens.
    pub(super) fn set_maintenance(&mut self, shard: Option<ShardId>, on: bool) -> ControlResponse {
        let Some(shard) = shard else {
            self.maintenance.all = on;
            return ControlResponse::Applied;
        };
        if !on && self.maintenance.shards.remove(&shard.0) {
            return ControlResponse::Applied;
        }
        if !matches!(
            self.owner_of(shard),
            ShardOwner::Mapped(_) | ShardOwner::Bootstrap
        ) {
            let reason = NO_SUCH_SHARD.to_owned();
            return ControlResponse::AccessRejected { reason };
        }
        if !on {
            return ControlResponse::Applied;
        }
        if self.is_being_merged(shard) || self.prepared_splits.contains_key(&shard.0) {
            let reason = BEING_CHANGED.to_owned();
            return ControlResponse::AccessRejected { reason };
        }
        self.maintenance.shards.insert(shard.0);
        ControlResponse::Applied
    }

    /// For how many reasons nothing of a tenant is freed now: each retention hold, and maintenance
    /// of the cluster (`I-C2b`).
    pub(super) fn reasons_to_free_nothing(&self) -> usize {
        self.retention_holds.len() + usize::from(self.maintenance.all)
    }
}

impl ControlStateMachine {
    /// What is in maintenance, as far as this copy knows.
    pub(crate) async fn in_maintenance(&self) -> InMaintenance {
        self.inner.read().await.maintenance.clone()
    }

    /// The tenant whose shard it is. `None`: it is in no map.
    pub(crate) async fn tenant_of_shard(&self, shard: ShardId) -> Option<OrgId> {
        let inner = self.inner.read().await;
        match inner.owner_of(shard) {
            ShardOwner::Mapped(namespace) => inner.namespaces.get(&namespace).map(|n| n.tenant_id),
            ShardOwner::Bootstrap => Some(BOOTSTRAP_NAMESPACE.1),
            _ => None,
        }
    }
}

/// The setting, over this node's control-plane Raft, and what this node does by it.
#[derive(Clone)]
pub(crate) struct MaintenanceAdmin {
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) store: Arc<OpenRaftControlStore>,
    /// What this node goes by.
    pub(crate) mark: Arc<Maintenance>,
    /// The files that this node holds and has not stored.
    pub(crate) files: Arc<WriteMemory>,
    pub(crate) node_id: u64,
}

#[tonic::async_trait]
impl ClusterMaintenance for MaintenanceAdmin {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn turn(&self, on: bool) -> Result<(), Status> {
        self.set(None, on).await
    }
}

impl MaintenanceAdmin {
    /// Whether this node can change it.
    pub(crate) async fn leads(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    /// Put the cluster or one shard into maintenance, or end it.
    pub(crate) async fn set(&self, shard_id: Option<ShardId>, on: bool) -> Result<(), Status> {
        let cmd = ControlCommand::SetMaintenance { shard_id, on };
        self.registry.at_leader("SetMaintenance", cmd).await
    }

    /// Whether this node goes by `asked`, and whether what it took before is stored.
    pub(crate) fn says(&self, asked: &InMaintenance) -> pb::MarksMaintenanceResponse {
        let (now, writes) = self.mark.stands();
        pb::MarksMaintenanceResponse {
            same: *now == *asked,
            writes,
            unstored_bytes: self.files.held(),
        }
    }

    /// What is set, and what every node that is not evicted says.
    ///
    /// # Errors
    /// This node cannot confirm what is set.
    pub(crate) async fn shown(&self) -> Result<pb::MaintenanceMode, Status> {
        let current = self.store.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))?;
        let set = self.store.state().in_maintenance().await;
        let mut nodes: BTreeSet<u64> = self.registry.other_nodes().collect();
        nodes.extend(self.store.voters().into_iter().map(|(id, _)| id));
        nodes.insert(self.node_id);
        for gone in self.store.state().evicted_nodes().await {
            nodes.remove(&gone.0);
        }
        let set = &set;
        let asked = nodes.into_iter().map(|node_id| async move {
            let says = if node_id == self.node_id {
                Some(self.says(set))
            } else {
                let says = tokio::time::timeout(ANSWER_WITHIN, self.ask(node_id, set)).await;
                says.ok().flatten()
            };
            pb::NodeMaintenance { node_id, says }
        });
        let nodes = futures::future::join_all(asked).await;
        Ok(pb::MaintenanceMode {
            cluster: set.all,
            shard_ids: set.shards.iter().map(ToString::to_string).collect(),
            nodes,
        })
    }

    async fn ask(&self, node: u64, set: &InMaintenance) -> Option<pb::MarksMaintenanceResponse> {
        let ask = pb::MarksMaintenanceRequest {
            cluster: set.all,
            shard_ids: set.shards.iter().map(|s| s.as_bytes().to_vec()).collect(),
        };
        let says = match self.registry.connect(node).await {
            Ok(mut there) => there.marks_maintenance(ask).await,
            Err(e) => Err(e),
        };
        says.map(tonic::Response::into_inner)
            .inspect_err(|e| {
                let why = e.message();
                tracing::debug!(
                    node,
                    why,
                    "a node does not say whether it is in maintenance"
                );
            })
            .ok()
    }
}

/// Tells the metrics what this node goes by, whenever they are asked for.
pub(crate) struct Gauges {
    mark: Arc<Maintenance>,
    cluster: IntGauge,
    shards: IntGauge,
}

impl Gauges {
    /// # Errors
    /// A name is taken.
    pub(crate) fn register(
        registry: &prometheus::Registry,
        mark: Arc<Maintenance>,
    ) -> Result<(), prometheus::Error> {
        let cluster = IntGauge::new(
            "kiseki_cluster_maintenance",
            "1 while the whole cluster is in maintenance, as far as this node knows. Nothing ends it by itself.",
        )?;
        let shards = IntGauge::new(
            "kiseki_shards_in_maintenance",
            "Shards that are set to maintenance by themselves, as far as this node knows. Nothing ends it by itself.",
        )?;
        let gauges = Self {
            mark,
            cluster,
            shards,
        };
        registry.register(Box::new(gauges))
    }
}

impl Collector for Gauges {
    fn desc(&self) -> Vec<&Desc> {
        let mut all = self.cluster.desc();
        all.extend(self.shards.desc());
        all
    }

    fn collect(&self) -> Vec<MetricFamily> {
        let now = self.mark.now();
        self.cluster.set(i64::from(now.all));
        let shards = i64::try_from(now.shards.len());
        self.shards.set(shards.unwrap_or(i64::MAX));
        let mut all = self.cluster.collect();
        all.extend(self.shards.collect());
        all
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use kiseki_chunk::{Cover, ReclaimFence};
    use kiseki_common::ids::NamespaceId;
    use openraft::storage::{RaftSnapshotBuilder as _, RaftStateMachine as _};
    use uuid::Uuid;

    use super::super::commands::ControlCommand;
    use super::super::merges::tests::{create, mapped, reserved, split};
    use super::super::store::{ApplyHook, NoopApplyHook};
    use super::*;

    fn sid(n: u128) -> ShardId {
        ShardId(Uuid::from_u128(n))
    }

    fn set(shard: Option<u128>, on: bool) -> ControlCommand {
        let shard_id = shard.map(sid);
        ControlCommand::SetMaintenance { shard_id, on }
    }

    fn refused_for_it(answer: &ControlResponse) -> bool {
        matches!(answer, ControlResponse::SplitRejected { reason }
            | ControlResponse::MergeRejected { reason } if reason == IN_MAINTENANCE)
    }

    /// W3: no split, merge or namespace begins; the audit log's own namespace may.
    #[test]
    fn nothing_begins_in_maintenance() {
        let mut sm = mapped();
        let half = [0x10; 32].map(|_| 0);
        let mut midpoint = half;
        midpoint[0] = 0x10;
        let merge = |lower, upper| ControlCommand::PrepareMerge {
            lower_shard_id: sid(lower),
            upper_shard_id: sid(upper),
        };
        let prepare = split(10, 30, midpoint)[0].clone();
        assert_eq!(
            sm.apply_outcome(&set(None, true)).0,
            ControlResponse::Applied
        );
        for cmd in [&prepare, &merge(20, 21), &create("new", &[40])] {
            let (answer, dispatch) = sm.apply_outcome(cmd);
            assert!(refused_for_it(&answer) && !dispatch, "{cmd}: {answer}");
        }
        let mut own = create(&NamespaceId::AUDIT_SEGMENTS.0.to_string(), &[50]);
        if let ControlCommand::CreateNamespace { tenant_id, .. } = &mut own {
            *tenant_id = kiseki_common::ids::OrgId::CLUSTER;
        }
        let made = sm.apply_outcome(&own).0;
        assert_eq!(made, ControlResponse::NamespaceCreated { shard_count: 1 });

        assert_eq!(
            sm.apply_outcome(&set(None, false)).0,
            ControlResponse::Applied
        );
        let begun = sm.apply_outcome(&prepare).0;
        assert!(
            matches!(begun, ControlResponse::SplitPrepared { .. }),
            "{begun}"
        );
        // What has begun is asked for again, and goes on.
        sm.apply_outcome(&set(None, true));
        let again = sm.apply_outcome(&prepare).0;
        assert!(
            matches!(again, ControlResponse::SplitPrepared { .. }),
            "{again}"
        );
    }

    /// W5: one shard. The others go on, and it has to be a shard.
    #[test]
    fn one_shard_is_in_maintenance() {
        let mut sm = mapped();
        let none = sm.apply_outcome(&set(Some(99), true)).0;
        let reason = NO_SUCH_SHARD.to_owned();
        let refused = ControlResponse::AccessRejected { reason };
        assert_eq!(none, refused);
        assert!(sm.maintenance.is_empty());
        // Whoever mistyped it hears that, or believes that it is over.
        assert_eq!(sm.apply_outcome(&set(Some(99), false)).0, refused);
        let not_set = sm.apply_outcome(&set(Some(11), false)).0;
        assert_eq!(not_set, ControlResponse::Applied);
        for shard in [11, 21] {
            sm.apply_outcome(&set(Some(shard), true));
        }
        for (lower, upper) in [(10, 11), (11, 12), (20, 21)] {
            let cmd = ControlCommand::PrepareMerge {
                lower_shard_id: sid(lower),
                upper_shard_id: sid(upper),
            };
            assert!(refused_for_it(&sm.apply_outcome(&cmd).0), "{cmd}");
        }
        assert_eq!(sm.reasons_to_free_nothing(), 0);
        sm.apply_outcome(&set(Some(11), false));
        // Its keys would go on without it.
        let mut midpoint = [0; 32];
        midpoint[0] = 0x50;
        reserved(&mut sm, 10, 11);
        let begun = sm.apply_outcome(&split(12, 30, midpoint)[0]).0;
        assert!(
            matches!(begun, ControlResponse::SplitPrepared { .. }),
            "{begun}"
        );
        for shard in [10, 11, 12] {
            let answer = sm.apply_outcome(&set(Some(shard), true)).0;
            let reason = BEING_CHANGED.to_owned();
            assert_eq!(
                answer,
                ControlResponse::AccessRejected { reason },
                "{shard}"
            );
        }
        assert_eq!(sm.maintenance.shards, [sid(21).0].into());
    }

    #[derive(Default)]
    struct Heard(parking_lot::Mutex<Vec<InMaintenance>>);

    impl ApplyHook for Heard {
        fn on_maintenance(&self, now: &InMaintenance) {
            self.0.lock().push(now.clone());
        }
        fn on_create_namespace(
            &self,
            namespace_id: &str,
            tenant_id: kiseki_common::ids::OrgId,
            shard_id: ShardId,
            leader_node: kiseki_common::ids::NodeId,
        ) {
            NoopApplyHook.on_create_namespace(namespace_id, tenant_id, shard_id, leader_node);
        }
    }

    /// A node that takes the state over from another one has the setting, tells its shard store,
    /// and frees nothing of a tenant.
    #[tokio::test]
    async fn the_setting_is_in_the_snapshot() {
        let mut from = ControlStateMachine::new();
        let off = serde_json::to_string(&from.snapshot().await).unwrap();
        assert!(
            !off.contains("maintenance"),
            "an older node reads it: {off}"
        );
        from.apply_for_tests(&set(None, true)).await;
        let taken = from.build_snapshot().await.unwrap();

        let (heard, fence) = (Arc::new(Heard::default()), Arc::new(ReclaimFence::new()));
        fence.set_caught_up(true);
        let mut to = ControlStateMachine::with_apply_hook(Arc::clone(&heard) as _)
            .with_reclaim_fence(Arc::clone(&fence));
        assert!(fence.reclaim_allowed(Cover::Holds));
        to.install_snapshot(&taken.meta, taken.snapshot)
            .await
            .unwrap();
        let all = InMaintenance {
            all: true,
            ..InMaintenance::default()
        };
        assert_eq!(to.in_maintenance().await, all);
        assert_eq!(*heard.0.lock(), [all]);
        assert!(!fence.reclaim_allowed(Cover::Holds));
        assert!(fence.reclaim_allowed(Cover::Nothing), "the audit log's own");
    }

    /// The setting of a node that is the whole control plane.
    pub(crate) async fn alone() -> MaintenanceAdmin {
        let made = super::super::access_keys::tests::access_keys_from(Arc::default()).await;
        MaintenanceAdmin {
            registry: made.registry,
            store: made.store,
            mark: Arc::default(),
            files: WriteMemory::new(1 << 20),
            node_id: 1,
        }
    }

    /// W4: a node says it is done only once it goes by what is set, and has stored what it took.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_says_when_it_is_done() {
        let admin = alone().await;
        let tenant = kiseki_common::ids::OrgId(Uuid::from_u128(7));
        let before = admin.mark.take(sid(9), tenant).unwrap();
        admin.turn(true).await.expect("set");
        let shown = |says| pb::MaintenanceMode {
            cluster: true,
            shard_ids: Vec::new(),
            nodes: vec![pb::NodeMaintenance { node_id: 1, says }],
        };
        let says = |same, writes| {
            Some(pb::MarksMaintenanceResponse {
                same,
                writes,
                unstored_bytes: 0,
            })
        };
        // Its log has not heard of it.
        assert_eq!(admin.shown().await.unwrap(), shown(says(false, false)));
        admin.mark.set(admin.store.state().in_maintenance().await);
        assert_eq!(admin.shown().await.unwrap(), shown(says(true, true)));
        drop(before);
        assert_eq!(admin.shown().await.unwrap(), shown(says(true, false)));

        // One shard, beside the cluster. What is said to be set has to be the same.
        let own = ShardId(Uuid::from_u128(1));
        admin.set(Some(own), true).await.expect("set");
        let now = admin.shown().await.unwrap();
        assert_eq!(now.shard_ids, [own.0.to_string()]);
        assert!(!now.nodes[0].says.unwrap().same);
        let refused = admin.set(Some(sid(99)), true).await.unwrap_err();
        assert!(refused.message().contains(NO_SUCH_SHARD), "{refused}");
    }

    /// The metrics say it as it is when they are asked for.
    #[test]
    fn the_metrics_say_what_is_set() {
        let registry = prometheus::Registry::new();
        let mark = Arc::new(Maintenance::default());
        Gauges::register(&registry, Arc::clone(&mark)).unwrap();
        let said = || {
            let all = registry.gather();
            let of = |m: &MetricFamily| m.get_metric()[0].get_gauge().value();
            all.iter().map(of).collect::<Vec<_>>()
        };
        assert_eq!(said(), [0.0, 0.0]);
        mark.set(InMaintenance {
            all: true,
            shards: [Uuid::from_u128(1), Uuid::from_u128(2)].into(),
        });
        assert_eq!(said(), [1.0, 2.0]);
    }
}
