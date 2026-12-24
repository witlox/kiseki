//! The first touch of a namespace: S3 `CreateBucket` of a new bucket
//! (ADR-033 §1). The namespace is created through the control plane, or on a
//! node without one in its composition store, and either way it is recorded in
//! its tenant's audit trail first (I-A7, route (a), R1 rev 4). What cannot be
//! recorded is not created.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NamespaceId, NodeId, OrgId};
use kiseki_composition::composition::CompositionStore;
use kiseki_control::control_audit::{
    audited, ControlAuditAction, ControlAuditRecorder, GATEWAY_ACTOR,
};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::{register_new_namespace, NamespaceProvisioner};
use tonic::Status;

use crate::cluster_control::commands::ShardRecord;
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::{
    bootstrap_namespace, ControlCommand, NamespaceFidelity, OpenRaftControlStore,
};
use crate::control_audit::AbortOnDrop;

/// How long a new namespace's shards may take to elect their leaders.
const WRITABLE_WAIT: Duration = Duration::from_secs(30);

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
        | tonic::Code::ResourceExhausted => GatewayError::ServiceUnavailable(why),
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
    pub(crate) active_nodes: Vec<NodeId>,
    /// openraft's `client_write` must run on the Raft runtime: on the host
    /// runtime it can deadlock with the leader's apply.
    pub(crate) raft_runtime: tokio::runtime::Handle,
}

/// The command a first touch proposes. One shard: casual S3 use is
/// sequential, and a tenant that writes in parallel has its namespace created
/// with an explicit shard count (`POST /admin/topology/namespaces`).
fn first_touch_command(namespace: NamespaceId, tenant: OrgId, nodes: &[NodeId]) -> ControlCommand {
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
    ControlCommand::CreateNamespace {
        namespace_id: namespace.0.to_string(),
        tenant_id: tenant,
        shards,
        fidelity: NamespaceFidelity::default(),
    }
}

/// The nodes a first touch may use, the shard's first leader in front. Only
/// that node starts the shard's group, so it is one known to be up: the
/// control-plane leader. A draining node takes no new shard (I-N1), unless
/// every node drains.
fn placement(nodes: &[NodeId], leader: NodeId, draining: &BTreeSet<NodeId>) -> Vec<NodeId> {
    let mut fit: Vec<NodeId> = nodes
        .iter()
        .copied()
        .filter(|n| !draining.contains(n))
        .collect();
    if fit.is_empty() {
        fit = nodes.to_vec();
    }
    fit.sort_by_key(|n| *n != leader);
    fit
}

/// Record and submit `cmd`. A namespace that somebody else created first is
/// there, which is all a first touch wants, but this record does not claim it.
async fn create_recorded(
    registry: Arc<ControlRaftRegistry>,
    audit: Arc<dyn ControlAuditRecorder>,
    action: ControlAuditAction,
    cmd: ControlCommand,
) -> Result<(), Status> {
    let submitted = audited(
        audit,
        GATEWAY_ACTOR.to_owned(),
        action,
        move || async move { registry.create_namespace(cmd).await },
    )
    .await;
    match submitted {
        Err(s) if s.code() == tonic::Code::AlreadyExists => Ok(()),
        other => other,
    }
}

/// Wait until this node knows the namespace and each of its shards has a
/// leader. Before that a bucket exists that no write reaches.
///
/// # Errors
/// `ALREADY_EXISTS` if the namespace is another tenant's; `UNAVAILABLE` after
/// [`WRITABLE_WAIT`].
async fn wait_until_writable(
    control: &OpenRaftControlStore,
    shards: &kiseki_log::RaftShardStore,
    namespace: &str,
    tenant: OrgId,
) -> Result<(), Status> {
    let state = control.state();
    let writable = async {
        loop {
            if let Some(map) = state.namespace(namespace).await {
                if map.tenant_id != tenant {
                    return Err(Status::already_exists("the name is taken"));
                }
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
    tokio::time::timeout(WRITABLE_WAIT, writable)
        .await
        .unwrap_or_else(|_| {
            Err(Status::unavailable(
                "created, but its shards have no leader yet; retry",
            ))
        })
}

#[async_trait::async_trait]
impl NamespaceProvisioner for ControlPlaneNamespaces {
    async fn provision(
        &self,
        namespace_id: NamespaceId,
        tenant_id: OrgId,
    ) -> Result<(), GatewayError> {
        // It is there from the start and never gets a map.
        if namespace_id == bootstrap_namespace() {
            return Ok(());
        }
        let nodes = self.active_nodes.clone();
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
            let cmd = first_touch_command(namespace_id, tenant_id, &nodes);
            create_recorded(registry, audit, action, cmd).await?;
            wait_until_writable(&control, &shards, &namespace_id.0.to_string(), tenant_id).await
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
}

#[async_trait::async_trait]
impl NamespaceProvisioner for LocalNamespaces {
    async fn provision(
        &self,
        namespace_id: NamespaceId,
        tenant_id: OrgId,
    ) -> Result<(), GatewayError> {
        if self.compositions.namespace(namespace_id).is_some() {
            return Ok(());
        }
        let store = Arc::clone(&self.compositions);
        audited(
            Arc::clone(&self.audit),
            GATEWAY_ACTOR.to_owned(),
            creation(namespace_id, tenant_id, 1),
            move || async move {
                register_new_namespace(&store, tenant_id, namespace_id)
                    .await
                    .map_err(|e| Status::unavailable(e.to_string()))
            },
        )
        .await
        .map_err(|s| refusal(&s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_control::ControlResponse;
    use crate::control_audit::ControlAuditLog;
    use kiseki_audit::store::{AuditLog, AuditOps, AuditQuery};
    use kiseki_common::ids::{SequenceNumber, ShardId};
    use kiseki_control::retention::{DurableHoldScope, RetentionHoldRegistry};
    use kiseki_control::shard_topology::NamespaceShardMapStore;

    const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(7));
    const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(9));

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
        }
        .provision(NS, TENANT)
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
        };
        for _ in 0..2 {
            local.provision(NS, TENANT).await.unwrap();
        }
        assert!(store.namespace(NS).is_some());
        let seen = trail(&audit);
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].ends_with(": requested"), "{seen:?}");
        assert!(seen[1].ends_with(": applied"), "{seen:?}");
    }

    async fn control() -> Arc<OpenRaftControlStore> {
        control_with(Arc::new(crate::cluster_control::NoopApplyHook), None).await
    }

    async fn control_with(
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
            active_nodes: vec![NodeId(1)],
        };
        let touched = gateway.provision(default, OrgId(uuid::Uuid::from_u128(1)));
        let touched = tokio::time::timeout(Duration::from_secs(5), touched).await;
        touched.expect("it is there already").unwrap();
        assert!(trail(&audit).is_empty(), "nothing was created");

        for named in ["default".to_owned(), default.0.to_string()] {
            let ControlCommand::CreateNamespace {
                tenant_id,
                shards,
                fidelity,
                ..
            } = first_touch_command(default, TENANT, &[NodeId(1)])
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
            fn on_split(&self, _: &str, _: ShardId, _: ShardId, _: NodeId) {}
            fn on_merge(&self, _: &str, _: ShardId, _: ShardId) {}
            fn on_retire(&self, _: &str, _: ShardId) {}
        }
        let maps = Arc::new(NamespaceShardMapStore::new());
        let hook = Arc::new(Registrar {
            maps: Arc::clone(&maps),
            mapped: std::sync::Mutex::default(),
        });
        let control = control_with(Arc::clone(&hook) as _, Some(maps)).await;
        let create = first_touch_command(NS, TENANT, &[NodeId(1)]);
        control.submit(create).await.unwrap();
        for _ in 0..500 {
            if !hook.mapped.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*hook.mapped.lock().unwrap(), [true]);
    }

    /// Two gateways touch one bucket. Both succeed, the shard map keeps the
    /// first one's shard, and only that one's record says it was applied.
    #[tokio::test]
    async fn the_loser_of_a_race_does_not_record_a_creation() {
        let dns = &uuid::Uuid::NAMESPACE_DNS;
        let ns = NamespaceId(uuid::Uuid::new_v5(dns, b"trials"));
        let control = control().await;
        let registry = Arc::new(ControlRaftRegistry::new(Arc::clone(&control), 1));
        let audit = Arc::new(AuditLog::new());
        let touch = |a: Arc<dyn ControlAuditRecorder>| {
            let cmd = first_touch_command(ns, TENANT, &[NodeId(1)]);
            create_recorded(Arc::clone(&registry), a, creation(ns, TENANT, 1), cmd)
        };
        let refused = touch(recorder(Arc::new(kiseki_audit::testing::RefusingAudit))).await;
        assert_eq!(refused.unwrap_err().code(), tonic::Code::Unavailable);
        let id = ns.0.to_string();
        assert!(control.state().namespace(&id).await.is_none(), "unrecorded");

        touch(recorder(Arc::clone(&audit) as _)).await.unwrap();
        let first = control.state().namespace(&id).await.unwrap().shards;
        touch(recorder(Arc::clone(&audit) as _)).await.unwrap();
        assert_eq!(control.state().namespace(&id).await.unwrap().shards, first);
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
