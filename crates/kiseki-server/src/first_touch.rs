//! The first touch of a namespace: S3 `CreateBucket` of a new bucket
//! (ADR-033 §1). The namespace is created through the control plane, or on a
//! node without one in its composition store, and either way it is recorded in
//! its tenant's audit trail first (I-A7, route (a), R1 rev 4). What cannot be
//! recorded is not created. The gateway has asked before whether the requester may
//! (ADR-059 D8).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
use kiseki_common::rights::NamespaceRights;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::naming::NameKeySource;
use kiseki_composition::rights::{JudgedBy, RecordError, SealedRecord};
use kiseki_control::control_audit::{
    audited, ControlAuditAction, ControlAuditRecorder, GATEWAY_ACTOR,
};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::namespaces::name_is_taken;
use kiseki_gateway::mem_gateway::{register_new_namespace, NamespaceProvisioner, NewNamespace};
use tonic::Status;

use crate::cluster_control::commands::ShardRecord;
use crate::cluster_control::current::CATCH_UP_WAIT;
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::{
    bootstrap_namespace, ControlCommand, NamespaceFidelity, OpenRaftControlStore,
};
use crate::control_audit::AbortOnDrop;
use crate::leaders::takes_leadership;

/// How long a new namespace's shards may take to elect their leaders.
pub(crate) const WRITABLE_WAIT: Duration = Duration::from_secs(30);

fn creation(namespace: NamespaceId, tenant: OrgId, shards: usize) -> ControlAuditAction {
    ControlAuditAction::CreateNamespace {
        namespace_id: namespace.0.to_string(),
        tenant,
        shards,
        via: "gateway first touch",
        tags: "no compliance tags".to_owned(),
    }
}

/// What the gateway answers its client: a creation that may work later is a
/// retryable refusal.
fn refusal(s: &Status) -> GatewayError {
    let why = format!("namespace not created: {}", s.message());
    match s.code() {
        tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::ResourceExhausted
        // Something changed since this node looked.
        | tonic::Code::FailedPrecondition => GatewayError::ServiceUnavailable(why),
        tonic::Code::AlreadyExists => GatewayError::PreconditionFailed(why),
        _ => GatewayError::Upstream(why),
    }
}

/// First touch on a node with a control plane.
pub(crate) struct ControlPlaneNamespaces {
    pub(crate) control: Arc<OpenRaftControlStore>,
    /// Submits here, or forwards to the control-plane leader.
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn ControlAuditRecorder>,
    pub(crate) raft_store: Arc<kiseki_log::RaftShardStore>,
    /// Who gets the shards of a new namespace.
    pub(crate) nodes: ClusterNodes,
    pub(crate) node_id: u64,
    /// openraft's `client_write` must run on the Raft runtime: on the host
    /// runtime it can deadlock with the leader's apply.
    pub(crate) raft_runtime: tokio::runtime::Handle,
    /// For what the control plane keeps of a tenant's (`I-Acc8`).
    pub(crate) keys: Arc<dyn NameKeySource>,
}

/// What the control plane keeps of a new namespace beside its shard: both are the
/// tenant's, so both are sealed.
struct Sealed {
    rights: Option<SealedRecord>,
    name: SealedRecord,
}

impl Sealed {
    /// As made by the change `change`.
    async fn of(
        new: &NewNamespace,
        change: uuid::Uuid,
        keys: &dyn NameKeySource,
    ) -> Result<Self, RecordError> {
        let key = keys.name_key(new.tenant).await?;
        let of_list = |list: &Vec<_>| {
            let rights = NamespaceRights {
                list: list.clone(),
                policy: None,
            };
            // Nothing in it was judged by anything yet.
            let judged_by = JudgedBy::default();
            SealedRecord::of_namespace(new.id, &rights, &judged_by, change, key.as_ref())
        };
        Ok(Self {
            rights: new.list.as_ref().map(of_list).transpose()?,
            name: SealedRecord::of_name(new.id, &new.name, change, key.as_ref())?,
        })
    }
}

/// The command a first touch proposes. One shard: casual S3 use is
/// sequential, and a tenant that writes in parallel has its namespace created
/// with an explicit shard count (`POST /admin/topology/namespaces`).
fn first_touch_command(
    namespace: NamespaceId,
    tenant: OrgId,
    nodes: &[NodeId],
    sealed: Sealed,
) -> ControlCommand {
    let shards = kiseki_control::shard_topology::compute_shard_ranges(1, nodes)
        .into_iter()
        .map(|r| ShardRecord {
            shard_id: r.shard_id,
            range_start: r.range_start,
            range_end: r.range_end,
            leader_node: r.leader_node,
            members: r.members,
        })
        .collect();
    let Sealed { rights, name } = sealed;
    ControlCommand::MakeNamespace {
        namespace_id: namespace.0.to_string(),
        tenant_id: tenant,
        shards,
        fidelity: NamespaceFidelity::default(),
        rights,
        name: Some(name),
    }
}

/// The nodes that the shards of a new namespace can be given to now. A server on its own, which
/// has no list, is that one.
fn who_gets_shards(nodes: &ClusterNodes, me: u64) -> Vec<NodeId> {
    let nodes = nodes.who_may_get();
    if nodes.is_empty() {
        return vec![NodeId(me)];
    }
    nodes.ids().iter().copied().map(NodeId).collect()
}

/// The nodes a first touch may use, the shard's first leader in front. Only
/// that node starts the shard's group, so it is one known to be up: the
/// control-plane leader. A draining node takes no new shard (I-N1), unless
/// every node drains.
fn placement(nodes: &[NodeId], leader: NodeId, draining: &BTreeSet<NodeId>) -> Vec<NodeId> {
    let mut fit: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|n| takes_leadership(draining.contains(n)))
        .collect();
    if fit.is_empty() {
        fit = nodes.to_vec();
    }
    fit.sort_by_key(|n| *n != leader);
    fit
}

/// Record and submit a creation, whose namespace and change are `new`. "It is there
/// already" is no answer yet: what the control plane has of it says who made it
/// ([`wait_until_writable`]). An answer that was lost is looked for ([`settled`])
/// before the outcome is recorded.
async fn create_recorded<Fut>(
    control: Arc<OpenRaftControlStore>,
    audit: Arc<dyn ControlAuditRecorder>,
    action: ControlAuditAction,
    new: (NamespaceId, uuid::Uuid),
    create: impl FnOnce() -> Fut + Send + 'static,
) -> Result<(), Status>
where
    Fut: std::future::Future<Output = Result<(), Status>> + Send + 'static,
{
    let (namespace, change) = new;
    let submitted = audited(
        audit,
        GATEWAY_ACTOR.to_owned(),
        action,
        move || async move {
            let told = create().await;
            settled(&control, namespace, change, told).await
        },
    )
    .await;
    match submitted {
        Err(s) if s.code() == tonic::Code::AlreadyExists => Ok(()),
        other => other,
    }
}

/// What became of `change`, if the answer does not say: the leader may have committed
/// it, and only its answer was lost. Told "try again", its maker would find the name
/// taken, by themselves.
///
/// # Errors
/// `told`'s, unless the control plane has the change. It may still get it, from a
/// leader that is slow to propose it.
pub(crate) async fn settled(
    control: &OpenRaftControlStore,
    namespace: NamespaceId,
    change: uuid::Uuid,
    told: Result<(), Status>,
) -> Result<(), Status> {
    use tonic::Code::{DeadlineExceeded, Unavailable, Unknown};
    let Err(unsure) = told else {
        return Ok(());
    };
    // A node that stops leading says that too of what it had begun, and the next leader may finish it.
    let deposed = unsure.message() == kiseki_control::access_keys::NOT_LEADER;
    let open = deposed || matches!(unsure.code(), DeadlineExceeded | Unavailable | Unknown);
    if open && control.catch_up(CATCH_UP_WAIT).await.is_ok() {
        let made_by = control.state().namespace_made_by(namespace).await;
        if made_by == Some(change) {
            return Ok(());
        }
    }
    Err(unsure)
}

/// Wait until this node knows the namespace and each of its shards has a
/// leader. Before that a bucket exists that no write reaches.
///
/// One that `change` made is made, also if its shards take longer: whoever is told to
/// try again would find the name taken, by themselves. A write says that it has to
/// wait.
///
/// # Errors
/// `ALREADY_EXISTS` if it is not `change` that made the namespace: it is another
/// tenant's, or has the list of somebody else in this one. `UNAVAILABLE` if this node
/// does not know it after `within`.
async fn wait_until_writable(
    control: &OpenRaftControlStore,
    shards: &kiseki_log::RaftShardStore,
    namespace: NamespaceId,
    change: uuid::Uuid,
    within: Duration,
) -> Result<(), Status> {
    let state = control.state();
    let id = namespace.0.to_string();
    let mut made = false;
    let writable = async {
        loop {
            if let Some(map) = state.namespace(&id).await {
                if state.namespace_made_by(namespace).await != Some(change) {
                    return Err(Status::already_exists("the name is taken"));
                }
                made = true;
                let mut led = true;
                for s in &map.shards {
                    let health = kiseki_log::LogOps::shard_health(shards, s.shard_id).await;
                    led &= health.is_ok_and(|h| h.leader.is_some());
                }
                if led {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    match tokio::time::timeout(within, writable).await {
        Ok(told) => told,
        Err(_) if made => {
            tracing::warn!(namespace = %namespace.0, "made, but its shards have no leader yet");
            Ok(())
        }
        Err(_) => Err(Status::unavailable(
            "this node does not know yet whether it was created; retry",
        )),
    }
}

#[async_trait::async_trait]
impl NamespaceProvisioner for ControlPlaneNamespaces {
    async fn provision(&self, new: &NewNamespace) -> Result<(), GatewayError> {
        let (namespace_id, tenant_id) = (new.id, new.tenant);
        // It is there from the start and never gets a map.
        if namespace_id == bootstrap_namespace() {
            return Err(name_is_taken());
        }
        let change = uuid::Uuid::new_v4();
        let sealed = Sealed::of(new, change, self.keys.as_ref()).await;
        let sealed = sealed.map_err(|e| {
            let why = format!("namespace not created: {e}");
            GatewayError::ServiceUnavailable(why)
        })?;
        let nodes = who_gets_shards(&self.nodes, self.node_id);
        let action = creation(namespace_id, tenant_id, 1);
        let (control, registry) = (Arc::clone(&self.control), Arc::clone(&self.registry));
        let (audit, shards) = (Arc::clone(&self.audit), Arc::clone(&self.raft_store));
        // A client that leaves takes its place in the gateway's queue along.
        let mut task = AbortOnDrop(self.raft_runtime.spawn(async move {
            let Some(leader) = control.raft().current_leader().await else {
                return Err(Status::unavailable(
                    "no control-plane leader; not attempted",
                ));
            };
            let draining = control.state().draining_nodes().await;
            let nodes = placement(&nodes, NodeId(leader), &draining);
            let cmd = first_touch_command(namespace_id, tenant_id, &nodes, sealed);
            let create = move || async move { registry.create_namespace(cmd).await };
            let new = (namespace_id, change);
            create_recorded(Arc::clone(&control), audit, action, new, create).await?;
            wait_until_writable(&control, &shards, namespace_id, change, WRITABLE_WAIT).await
        }));
        (&mut task.0)
            .await
            .unwrap_or_else(|e| Err(Status::internal(e.to_string())))
            .map_err(|s| refusal(&s))
    }
}

/// First touch on a node without a control plane.
pub(crate) struct LocalNamespaces {
    pub(crate) compositions: Arc<CompositionStore>,
    pub(crate) audit: Arc<dyn ControlAuditRecorder>,
    /// One at a time: of two that ask for one name, one makes it.
    pub(crate) making: tokio::sync::Mutex<()>,
}

#[async_trait::async_trait]
impl NamespaceProvisioner for LocalNamespaces {
    async fn provision(&self, new: &NewNamespace) -> Result<(), GatewayError> {
        let (namespace_id, tenant_id) = (new.id, new.tenant);
        let _one = self.making.lock().await;
        if self.compositions.namespace(namespace_id).is_some() {
            return Err(name_is_taken());
        }
        let store = Arc::clone(&self.compositions);
        audited(
            Arc::clone(&self.audit),
            GATEWAY_ACTOR.to_owned(),
            creation(namespace_id, tenant_id, 1),
            move || async move {
                register_new_namespace(&store, tenant_id, namespace_id)
                    .await
                    .map_err(|e| match e {
                        GatewayError::PreconditionFailed(why) => Status::already_exists(why),
                        e => Status::unavailable(e.to_string()),
                    })
            },
        )
        .await
        .map_err(|s| refusal(&s))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cluster_control::ControlResponse;
    use crate::control_audit::ControlAuditLog;
    use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
    use kiseki_common::cluster_nodes::NodeAddresses;
    use kiseki_common::ids::{SequenceNumber, ShardId};
    use kiseki_composition::naming::NameKey;
    use kiseki_control::retention::{DurableHoldScope, RetentionHoldRegistry};
    use kiseki_control::shard_topology::NamespaceShardMapStore;

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
    const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(9));
    const SHORT: Duration = Duration::from_millis(500);

    fn new(id: NamespaceId, tenant: OrgId) -> NewNamespace {
        NewNamespace {
            id,
            tenant,
            name: "trials".into(),
            list: None,
        }
    }

    fn sealed(ns: NamespaceId, change: uuid::Uuid) -> Sealed {
        use kiseki_gateway::tenant_key_cache::TenantKeyMaterial;
        let roots = std::collections::BTreeMap::from([(1, [1; 32])]);
        let key = TenantKeyMaterial::new(roots, [2; 32]).unwrap();
        Sealed {
            rights: None,
            name: SealedRecord::of_name(ns, "trials", change, &key).unwrap(),
        }
    }

    /// What another change makes of `ns`.
    fn touch_of(ns: NamespaceId) -> ControlCommand {
        first_touch_command(ns, TENANT, &[NodeId(1)], sealed(ns, uuid::Uuid::new_v4()))
    }

    fn trail(audit: &AuditLog) -> Vec<String> {
        audit
            .query(&AuditQuery {
                tenant_id: Some(TENANT),
                from: SequenceNumber(0),
                limit: 20,
                event_type: None,
            })
            .into_iter()
            .map(|e| e.description.into_string())
            .collect()
    }

    fn recorder(audit: Arc<dyn AuditOps + Send + Sync>) -> Arc<dyn ControlAuditRecorder> {
        Arc::new(ControlAuditLog::new(audit, 1))
    }

    /// Without a control plane: recorded once, before it exists, and not
    /// created when it cannot be recorded.
    #[tokio::test]
    async fn a_local_first_touch_is_recorded_or_refused() {
        let store = Arc::new(CompositionStore::new());
        let refused = LocalNamespaces {
            compositions: Arc::clone(&store),
            audit: recorder(Arc::new(kiseki_audit::testing::RefusingAudit)),
            making: tokio::sync::Mutex::default(),
        }
        .provision(&new(NS, TENANT))
        .await;
        assert!(
            matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
            "{refused:?}"
        );
        assert!(store.namespace(NS).is_none(), "created unrecorded");

        let audit = Arc::new(AuditLog::new());
        let local = LocalNamespaces {
            compositions: Arc::clone(&store),
            audit: recorder(Arc::clone(&audit) as _),
            making: tokio::sync::Mutex::default(),
        };
        // Two at once: one of them made it.
        let new = new(NS, TENANT);
        let (one, other) = tokio::join!(local.provision(&new), local.provision(&new));
        assert!(one.is_ok() != other.is_ok(), "{one:?} {other:?}");
        let taken = one.and(other);
        assert!(matches!(taken, Err(GatewayError::PreconditionFailed(_))));
        assert!(store.namespace(NS).is_some());
        let seen = trail(&audit);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].ends_with(": requested"), "{seen:?}");
        assert!(seen[1].ends_with(": applied"), "{seen:?}");
    }

    async fn control() -> Arc<OpenRaftControlStore> {
        control_with(Arc::new(crate::cluster_control::NoopApplyHook), None).await
    }

    pub(crate) async fn control_with(
        hook: Arc<dyn crate::cluster_control::ApplyHook>,
        maps: Option<Arc<NamespaceShardMapStore>>,
    ) -> Arc<OpenRaftControlStore> {
        let listener = kiseki_raft::tcp_transport::RaftRpcListener::new("127.0.0.1:0".into(), None);
        let peers = std::collections::BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let store = OpenRaftControlStore::new(
            1,
            &peers,
            None,
            &listener.registry(),
            hook,
            true,
            None,
            maps,
            None,
        )
        .await
        .expect("control store");
        while store.raft().current_leader().await.is_none() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Arc::new(store)
    }

    /// A new bucket's shard starts on a node that is up and stays.
    #[test]
    fn a_first_touch_is_placed_on_the_leader_and_off_draining_nodes() {
        let n = |ids: &[u64]| ids.iter().map(|i| NodeId(*i)).collect::<Vec<_>>();
        let place = |leader, draining: &[u64]| {
            placement(
                &n(&[1, 2, 3]),
                NodeId(leader),
                &n(draining).into_iter().collect(),
            )
        };
        assert_eq!(place(2, &[]), n(&[2, 1, 3]));
        assert_eq!(place(3, &[1]), n(&[3, 2]));
        assert_eq!(place(1, &[1]), n(&[2, 3]));
        assert_eq!(place(3, &[1, 2, 3]), n(&[3, 1, 2]));
    }

    #[test]
    fn a_node_that_came_later_gets_shards() {
        let nodes = crate::cluster_nodes::numbered([1, 2]);
        assert_eq!(who_gets_shards(&nodes, 1), [NodeId(1), NodeId(2)]);
        nodes.replace((1..=3).map(|id| (id, NodeAddresses::default())).collect());
        let now = [NodeId(1), NodeId(2), NodeId(3)];
        assert_eq!(who_gets_shards(&nodes, 1), now);
        assert_eq!(who_gets_shards(&ClusterNodes::default(), 7), [NodeId(7)]);
    }

    struct NoKeys;

    #[async_trait::async_trait]
    impl NameKeySource for NoKeys {
        async fn name_key(
            &self,
            _: OrgId,
        ) -> Result<Arc<dyn NameKey>, kiseki_composition::sealing::DeltaCodecError> {
            Err(kiseki_composition::sealing::DeltaCodecError::KeyUnavailable)
        }
    }

    /// @lemma I-V2. What is stored in the bootstrap namespace lies in the
    /// bootstrap shard, which would be in no map made for it later: a file
    /// stored before would have no order with what is said about it after.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_bootstrap_namespace_never_gets_a_map() {
        let default = bootstrap_namespace();
        let control = control().await;
        let audit = Arc::new(AuditLog::new());
        let raft_store = Arc::new(kiseki_log::RaftShardStore::new(
            1,
            std::collections::BTreeMap::new(),
            None,
        ));
        let gateway = ControlPlaneNamespaces {
            control: Arc::clone(&control),
            registry: Arc::new(ControlRaftRegistry::new(Arc::clone(&control), 1)),
            audit: recorder(Arc::clone(&audit) as _),
            raft_runtime: raft_store.raft_runtime_handle(),
            raft_store,
            nodes: crate::cluster_nodes::numbered([1]),
            node_id: 1,
            keys: Arc::new(NoKeys),
        };
        let bucket = new(default, OrgId(uuid::Uuid::from_u128(1)));
        let touched = tokio::time::timeout(Duration::from_secs(5), gateway.provision(&bucket));
        let touched = touched.await.expect("it is there already");
        assert!(matches!(touched, Err(GatewayError::PreconditionFailed(_))));
        assert!(trail(&audit).is_empty(), "nothing was created");

        for named in ["default".to_owned(), default.0.to_string()] {
            let ControlCommand::MakeNamespace {
                tenant_id,
                shards,
                fidelity,
                ..
            } = touch_of(default)
            else {
                unreachable!()
            };
            let create = ControlCommand::CreateNamespace {
                namespace_id: named.clone(),
                tenant_id,
                shards,
                fidelity,
            };
            let answer = control.submit(create).await.unwrap();
            assert!(
                matches!(answer, ControlResponse::NamespaceExists { .. }),
                "{answer:?}"
            );
            assert!(control.state().namespace(&named).await.is_none());
        }
        // Its runtime must not be dropped on an async thread.
        tokio::task::spawn_blocking(move || drop(gateway))
            .await
            .unwrap();
    }

    /// @lemma I-V2. A node learns of a namespace from the hook. By then it has
    /// the namespace's shards, or it could not say where a write belongs.
    #[tokio::test]
    async fn a_node_has_the_map_before_the_namespace() {
        struct Registrar {
            maps: Arc<NamespaceShardMapStore>,
            mapped: std::sync::Mutex<Vec<bool>>,
        }
        impl crate::cluster_control::ApplyHook for Registrar {
            fn on_create_namespace(&self, _: &str, _: OrgId, _: ShardId, _: NodeId) {}
            fn on_namespace_applied(&self, ns: &str, tenant: OrgId, _: &NamespaceFidelity) {
                let mapped = self.maps.get(ns, tenant).is_ok();
                self.mapped.lock().unwrap().push(mapped);
            }
        }
        let maps = Arc::new(NamespaceShardMapStore::new());
        let hook = Arc::new(Registrar {
            maps: Arc::clone(&maps),
            mapped: std::sync::Mutex::default(),
        });
        let control = control_with(Arc::clone(&hook) as _, Some(maps)).await;
        let create = touch_of(NS);
        control.submit(create).await.unwrap();
        for _ in 0..500 {
            if !hook.mapped.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*hook.mapped.lock().unwrap(), [true]);
    }

    /// The leader made it and the node did not hear so. Its requester and the audit log
    /// are told what is, not that it failed: a second try would find the name taken.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_answer_that_was_lost_is_looked_for() {
        let control = control().await;
        let registry = Arc::new(ControlRaftRegistry::new(Arc::clone(&control), 1));
        let audit = Arc::new(AuditLog::new());
        let change = uuid::Uuid::from_u128(21);
        let cmd = first_touch_command(NS, TENANT, &[NodeId(1)], sealed(NS, change));
        let create = move || async move {
            registry.create_namespace(cmd).await?;
            Err(Status::unavailable("the connection broke"))
        };
        let (action, a) = (creation(NS, TENANT, 1), recorder(Arc::clone(&audit) as _));
        let told = create_recorded(control, a, action, (NS, change), create).await;
        told.expect("it is made");
        let seen = trail(&audit);
        assert!(seen[1].ends_with(": applied"), "{seen:?}");
    }

    /// Two gateways touch one bucket. The shard map keeps the first one's shard,
    /// only that one's record says it was applied, and only its requester is told
    /// that the bucket was made (ADR-059 D8).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_loser_of_a_race_does_not_record_a_creation() {
        let dns = &uuid::Uuid::NAMESPACE_DNS;
        let ns = NamespaceId(uuid::Uuid::new_v5(dns, b"trials"));
        let control = control().await;
        let registry = Arc::new(ControlRaftRegistry::new(Arc::clone(&control), 1));
        let audit = Arc::new(AuditLog::new());
        let touch = |change: uuid::Uuid, a: Arc<dyn ControlAuditRecorder>| {
            let cmd = first_touch_command(ns, TENANT, &[NodeId(1)], sealed(ns, change));
            let registry = Arc::clone(&registry);
            let create = move || async move { registry.create_namespace(cmd).await };
            let action = creation(ns, TENANT, 1);
            create_recorded(Arc::clone(&control), a, action, (ns, change), create)
        };
        let (first_one, lost) = (uuid::Uuid::from_u128(21), uuid::Uuid::from_u128(22));
        let refused = touch(
            lost,
            recorder(Arc::new(kiseki_audit::testing::RefusingAudit)),
        )
        .await;
        assert_eq!(refused.unwrap_err().code(), tonic::Code::Unavailable);
        let id = ns.0.to_string();
        assert!(control.state().namespace(&id).await.is_none(), "unrecorded");

        let audited = || recorder(Arc::clone(&audit) as _);
        touch(first_one, audited()).await.unwrap();
        let first = control.state().namespace(&id).await.unwrap().shards;
        touch(lost, audited()).await.unwrap();
        assert_eq!(control.state().namespace(&id).await.unwrap().shards, first);
        // It has the list of whoever made it, so nobody else is told that they did.
        assert_eq!(control.state().namespace_made_by(ns).await, Some(first_one));
        let shards = kiseki_log::RaftShardStore::new(1, std::collections::BTreeMap::new(), None);
        let told = |by| wait_until_writable(&control, &shards, ns, by, SHORT);
        let taken = told(lost).await.unwrap_err();
        assert_eq!(taken.code(), tonic::Code::AlreadyExists);
        // An answer that got lost is not a refusal, if the change is there.
        let told = |by, code| {
            let told = Err(Status::new(code, "told"));
            settled(&control, ns, by, told)
        };
        told(first_one, tonic::Code::Unavailable)
            .await
            .expect("it is made");
        told(lost, tonic::Code::Unavailable)
            .await
            .expect_err("somebody else's");
        told(first_one, tonic::Code::PermissionDenied)
            .await
            .expect_err("a refusal");
        // This node has no shard of it, so there is none with a leader. It is made.
        let written = wait_until_writable(&control, &shards, ns, first_one, SHORT);
        written.await.expect("it is made");
        // Its runtime must not be dropped on an async thread.
        tokio::task::spawn_blocking(move || drop(shards))
            .await
            .unwrap();
        // A hold on it is its owner's; one on an unknown name is nobody's.
        let on = |named: &str| DurableHoldScope::Namespace(named.to_owned());
        assert_eq!(registry.hold_tenant(&on(&id)).await, Some(TENANT));
        assert_eq!(registry.hold_tenant(&on("nowhere")).await, None);
        // S3 names it by its bucket. The bootstrap namespace is in no map.
        assert_eq!(registry.hold_tenant(&on("trials")).await, Some(TENANT));
        let root = Some(OrgId(uuid::Uuid::from_u128(1)));
        assert_eq!(registry.hold_tenant(&on("default")).await, root);
        let seen = trail(&audit);
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert!(seen[1].ends_with(": applied"), "{seen:?}");
        assert!(seen[3].contains("already exists"), "{seen:?}");
        assert!(!seen[3].ends_with(": applied"), "{seen:?}");
    }
}
