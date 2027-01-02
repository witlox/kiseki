//! A bucket that a tenant's admin makes with more than one shard, and the bounds for it (`I-L10`,
//! ADR-033 §1a). One that a client makes is in [`crate::first_touch`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, ShardId};
use kiseki_composition::naming::{NameKey, NameKeySource};
use kiseki_composition::rights::SealedRecord;
use kiseki_control::control_audit::{audited, ControlAuditAction};
use kiseki_control::first_shards::{Asked, Bounds, FirstShards, Made};
use kiseki_control::shard_topology::{compute_shard_ranges, ShardRange};
use kiseki_gateway::s3_server::{is_bucket_name, namespace_from_bucket};
use kiseki_log::{LogOps, RaftShardStore};
use tonic::{Code, Status};
use uuid::Uuid;

use crate::by_itself::room::{Question, Room};
use crate::by_itself::{ask, takes_more, Answer, Full, Most};
use crate::cluster_control::commands::ShardRecord;
use crate::cluster_control::current::CATCH_UP_WAIT;
use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::maintenance::IN_MAINTENANCE;
use crate::cluster_control::rights::KeptRights;
use crate::cluster_control::state_machine::Topology;
use crate::cluster_control::{
    bootstrap_namespace, ControlCommand, NamespaceFidelity, OpenRaftControlStore,
};
use crate::control_audit::AbortOnDrop;
use crate::first_touch::settled;
use crate::leaders::takes_leadership;
use crate::storage_admin::refused_by_control_plane;

/// A node that did not answer so long ago either is left out, if it does not vote in the control
/// plane: in a large cluster some node is always away. It opens the shards when it is back.
const AWAY: Duration = Duration::from_secs(3600);

/// [`FirstShards`] over this node's control-plane Raft.
#[derive(Clone)]
pub(crate) struct BucketMaker {
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) shards: Arc<RaftShardStore>,
    /// See `ControlPlaneNamespaces::raft_runtime`.
    pub(crate) raft_runtime: tokio::runtime::Handle,
    pub(crate) keys: Arc<dyn NameKeySource>,
    pub(crate) rights: Arc<KeptRights>,
    pub(crate) room: Room,
    /// Only they get shards, as from a client.
    pub(crate) nodes: ClusterNodes,
    pub(crate) node_id: u64,
    /// How long the shards may take to elect their leaders.
    pub(crate) wait: Duration,
    /// Since when a node has not answered.
    pub(crate) silent: Arc<std::sync::Mutex<HashMap<u64, Instant>>>,
    /// One at a time: each counts the shards of the one before.
    pub(crate) making: Arc<tokio::sync::Mutex<()>>,
    /// Nothing begins by itself here (`KISEKI_SHARDS_BY_ITSELF=off`).
    pub(crate) off: bool,
    /// How many shards there may be with the new ones.
    pub(crate) most: Most,
}

#[tonic::async_trait]
impl FirstShards for BucketMaker {
    async fn ready(&self) -> Result<(), Status> {
        self.registry.leads().await
    }

    async fn bounds(&self, tenant: OrgId) -> Result<Option<Bounds>, Status> {
        self.catch_up().await?;
        Ok(self.control.state().shard_bounds(tenant).await)
    }

    async fn set(&self, tenant_id: OrgId, bounds: Option<Bounds>) -> Result<(), Status> {
        let cmd = ControlCommand::SetShardBounds { tenant_id, bounds };
        self.registry.at_leader("SetShardBounds", cmd).await
    }

    async fn make(&self, asked: Asked) -> Result<Made, Status> {
        let task = self.clone().make_it(asked);
        let mut task = AbortOnDrop(self.raft_runtime.spawn(task));
        let made = (&mut task.0).await;
        made.unwrap_or_else(|e| Err(Status::internal(e.to_string())))
    }
}

fn unread() -> Status {
    Status::unavailable("what your tenant has set cannot be read now")
}

impl BucketMaker {
    async fn catch_up(&self) -> Result<(), Status> {
        let current = self.control.catch_up(CATCH_UP_WAIT).await;
        current.map_err(|e| Status::unavailable(e.to_string()))
    }

    async fn make_it(self, asked: Asked) -> Result<Made, Status> {
        if !is_bucket_name(&asked.name) {
            return Err(Status::invalid_argument(
                "no bucket can have that name: S3 takes 3 to 63 of a-z, 0-9, `-` and `.`",
            ));
        }
        let (tenant, namespace) = (asked.tenant, namespace_from_bucket(&asked.name));
        // Before it is anybody's turn: a provider of this tenant's own may take long, and then
        // the others would wait for it.
        let key = self.keys.name_key(tenant).await;
        let key = key.map_err(|_| unread())?;
        let one = Arc::clone(&self.making).lock_owned().await;
        self.catch_up().await?;
        self.is_free(tenant, namespace).await?;
        let shards = self.may(tenant, asked.shards).await?;
        let nodes = self.who_takes(namespace, shards).await?;
        self.are_enough(&nodes).await?;
        let ranges = compute_shard_ranges(shards, &nodes);
        let ids: Vec<ShardId> = ranges.iter().map(|range| range.shard_id).collect();
        let change = Uuid::new_v4();
        let made = self.command(tenant, namespace, &asked.name, change, ranges, key.as_ref());
        let made = made.await?;
        let action = ControlAuditAction::CreateNamespace {
            namespace_id: namespace.0.to_string(),
            tenant,
            shards: ids.len(),
            via: "the tenant's admin",
            tags: "no compliance tags".to_owned(),
        };
        let here = self.clone();
        let made = audited(asked.recorder, asked.actor, action, move || async move {
            // To ask the nodes and to record it took a while.
            if here.may(tenant, asked.shards).await? != shards {
                return Err(Status::failed_precondition(
                    "the bounds were changed meanwhile; ask again",
                ));
            }
            here.still_take_shards(&nodes).await?;
            let told = here.propose(made).await;
            settled(&here.control, namespace, change, told).await?;
            Ok(one)
        });
        let _one = match made.await {
            // Somebody was faster.
            Err(e) if e.code() == Code::AlreadyExists => {
                return Err(self.is_free(tenant, namespace).await.err().unwrap_or(e));
            }
            made => made?,
        };
        let map = self.control.state().topology().await;
        let merges = map.by_itself.is_on() && !self.off && map.merging.below_pct() > 0;
        // The next is looked at after that: before, the disks do not show what these take.
        let without_leader = self.without_leader(ids).await;
        Ok(Made {
            namespace,
            shards,
            without_leader,
            merged_after_hours: merges.then(|| map.merging.after_hours()),
        })
    }

    /// Whether nobody has it yet.
    async fn is_free(&self, tenant: OrgId, namespace: NamespaceId) -> Result<(), Status> {
        let state = self.control.state();
        let is_first = namespace == bootstrap_namespace();
        let Some(map) = state.namespace(&namespace.0.to_string()).await else {
            let taken = is_first.then(|| Status::already_exists("the name is not available"));
            return taken.map_or(Ok(()), Err);
        };
        if map.tenant_id != tenant {
            return Err(Status::already_exists("the name is not available"));
        }
        let kept = match state.kept_shards(tenant, namespace).await.flatten() {
            None => "they are merged as the cluster merges shards".to_owned(),
            Some(0) => "they are kept".to_owned(),
            Some(pct) => format!("they are merged only below {pct} per cent"),
        };
        Err(Status::already_exists(format!(
            "your tenant has this bucket already, with {} shards; {kept}",
            map.shards.len()
        )))
    }

    /// With how many shards a bucket of `tenant` begins now for which `asked` are asked for.
    async fn may(&self, tenant: OrgId, asked: u32) -> Result<u32, Status> {
        let state = self.control.state();
        if state.in_maintenance().await.all {
            return Err(Status::failed_precondition(IN_MAINTENANCE));
        }
        let bounds = state.shard_bounds(tenant).await.ok_or_else(|| {
            Status::failed_precondition(
                "your tenant has no bounds for the shards of a bucket: a cluster admin sets them \
                 (kiseki-admin shards bounds)",
            )
        })?;
        let shards = bounds.begins_with(asked).ok_or_else(|| {
            let max = bounds.max;
            Status::failed_precondition(format!("a bucket of your tenant has at most {max} shards"))
        })?;
        match takes_more(&state.topology().await, tenant, shards, self.most) {
            Ok(()) => Ok(shards),
            Err(Full::Tenant { has, most }) => Err(Status::failed_precondition(format!(
                "your tenant has {has} shards, and at most {most} with a new bucket"
            ))),
            Err(Full::Cluster { has, most }) => {
                tracing::warn!(tenant = %tenant.0, shards, has, most, "a tenant's admin gets no bucket: the cluster would have too many shards");
                Err(Status::failed_precondition(
                    "the cluster has nearly as many shards as it may have; ask for fewer",
                ))
            }
        }
    }

    /// The nodes for `shards` new ones. They all open each of them when they apply the command,
    /// and one that cannot stops, so everybody is asked before.
    async fn who_takes(&self, namespace: NamespaceId, shards: u32) -> Result<Vec<NodeId>, Status> {
        let map = self.control.state().topology().await;
        let voters = self.control.voters().into_iter().map(|(id, _)| id);
        let voters: BTreeSet<u64> = voters.collect();
        // That of the registry are all nodes. Who takes shards must be among them anyhow.
        let known = self.nodes.who_may_get();
        let known = known.ids().iter().copied();
        let known = known.chain(self.registry.other_nodes());
        let mut others: BTreeSet<u64> = known.chain(voters.iter().copied()).collect();
        others.remove(&self.node_id);
        others.retain(|node| !map.evicted.contains(&NodeId(*node)));
        let question = Question {
            shards,
            ..Question::default()
        };
        let others = others.into_iter().map(|node| {
            let question = &question;
            async move { (node, ask(&self.registry, node, question).await) }
        });
        let here = self.room.answer(question.clone());
        let (others, here) = tokio::join!(futures::future::join_all(others), here);
        let mut says: BTreeMap<u64, Answer> = others.into_iter().collect();
        says.insert(self.node_id, here);

        let answered = self.fit(&says, &voters, Instant::now())?;
        Ok(self.places(&map, &answered, namespace))
    }

    /// Those of `answered` that take shards, in the order in which they lead them.
    fn places(
        &self,
        map: &Topology,
        answered: &BTreeSet<u64>,
        namespace: NamespaceId,
    ) -> Vec<NodeId> {
        let is_fit = |node: &NodeId| {
            answered.contains(&node.0) && takes_leadership(map.draining.contains(node))
        };
        let nodes = self.nodes.who_may_get();
        let nodes = nodes.ids().iter().copied().map(NodeId);
        in_turn(nodes.filter(is_fit), namespace)
    }

    /// Each shard is to have three voters, or as many as there are nodes. With fewer it would stay
    /// like that, and stop with the first node that does.
    async fn are_enough(&self, nodes: &[NodeId]) -> Result<(), Status> {
        let map = self.control.state().topology().await;
        let all = self.nodes.who_may_get();
        let there = all
            .ids()
            .iter()
            .filter(|n| !map.evicted.contains(&NodeId(**n)));
        let (takes, needs) = (nodes.len(), there.count().clamp(1, 3));
        if takes >= needs {
            return Ok(());
        }
        Err(Status::failed_precondition(format!(
            "nothing was made: {takes} nodes take shards now, and {needs} are needed"
        )))
    }

    /// The nodes were asked a while ago. One that was drained and evicted since would never begin
    /// the shards that it is to lead.
    async fn still_take_shards(&self, nodes: &[NodeId]) -> Result<(), Status> {
        let map = self.control.state().topology().await;
        let left = |node: &&NodeId| map.draining.contains(node) || map.evicted.contains(node);
        match nodes.iter().find(left) {
            None => Ok(()),
            Some(node) => Err(Status::failed_precondition(format!(
                "nothing was made: node {} is drained by now; ask again",
                node.0
            ))),
        }
    }

    /// Those that have room, if nobody else is in the way.
    fn fit(
        &self,
        says: &BTreeMap<u64, Answer>,
        voters: &BTreeSet<u64>,
        now: Instant,
    ) -> Result<BTreeSet<u64>, Status> {
        use kiseki_common::locks::LockOrDie as _;
        let mut silent = self.silent.lock().lock_or_die("bucket_maker.silent");
        let (mut fit, mut against) = (BTreeSet::new(), Vec::new());
        for (node, says) in says {
            if *says != Answer::Silent {
                silent.remove(node);
            }
            let why = match says {
                Answer::Says(says) if says.room => {
                    fit.insert(*node);
                    continue;
                }
                Answer::Says(_) => "has no room for them",
                Answer::IsOlder => "has an older version",
                Answer::Silent => {
                    let since = *silent.entry(*node).or_insert(now);
                    if !voters.contains(node) && now.duration_since(since) >= AWAY {
                        continue;
                    }
                    "does not answer"
                }
            };
            against.push(format!("node {node} {why}"));
        }
        if against.is_empty() {
            return Ok(fit);
        }
        Err(Status::failed_precondition(format!(
            "nothing was made: {}",
            against.join(", ")
        )))
    }

    /// As from a client, but with the list of an operator's: whoever makes it gets no data.
    async fn command(
        &self,
        tenant: OrgId,
        namespace: NamespaceId,
        name: &str,
        change: Uuid,
        ranges: Vec<ShardRange>,
        key: &dyn NameKey,
    ) -> Result<ControlCommand, Status> {
        let rights = self
            .rights
            .list_of_an_operators(tenant, namespace, change, Some(key))
            .await;
        let rights = rights.map_err(|_| unread())?;
        let name = SealedRecord::of_name(namespace, name, change, key);
        let name = name.map_err(|_| unread())?;
        let shards = ranges.into_iter().map(record);
        Ok(ControlCommand::MakeNamespace {
            namespace_id: namespace.0.to_string(),
            tenant_id: tenant,
            shards: shards.collect(),
            fidelity: NamespaceFidelity::default(),
            rights,
            name: Some(name),
        })
    }

    /// At this node only: another one that leads by now has not looked at the caps.
    async fn propose(&self, made: ControlCommand) -> Result<(), Status> {
        let told = self.control.submit(made).await.map_err(|e| {
            let why = e.to_string();
            if why.contains("forward request to") {
                Status::failed_precondition(kiseki_control::access_keys::NOT_LEADER)
            } else {
                Status::unavailable(format!(
                    "it is not known whether the bucket was made ({why}); ask again: if it was, \
                     the answer says so"
                ))
            }
        })?;
        refused_by_control_plane("MakeBucket", &told)
    }

    /// Those of `shards` that have no leader when the wait is over.
    async fn without_leader(&self, mut shards: Vec<ShardId>) -> Vec<ShardId> {
        let deadline = Instant::now() + self.wait;
        loop {
            let mut without = Vec::new();
            for shard in shards {
                let health = LogOps::shard_health(&*self.shards, shard).await;
                if !health.is_ok_and(|health| health.leader.is_some()) {
                    without.push(shard);
                }
            }
            if without.is_empty() || Instant::now() >= deadline {
                return without;
            }
            shards = without;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

fn record(range: ShardRange) -> ShardRecord {
    ShardRecord {
        shard_id: range.shard_id,
        range_start: range.range_start,
        range_end: range.range_end,
        leader_node: range.leader_node,
        members: range.members,
    }
}

/// The first of them leads the first shard, and so on. Not every bucket begins at the same one.
fn in_turn(nodes: impl Iterator<Item = NodeId>, namespace: NamespaceId) -> Vec<NodeId> {
    let mut nodes: Vec<NodeId> = nodes.collect();
    nodes.sort_unstable_by_key(|node| node.0);
    let turn = namespace.0.as_u128() % (nodes.len() as u128).max(1);
    nodes.rotate_left(usize::try_from(turn).unwrap_or(0));
    nodes
}

#[cfg(test)]
mod tests;
