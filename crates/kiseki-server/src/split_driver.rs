//! I-L17: carries a prepared split through (ADR-033 §3a).
//!
//! The control plane reserves a split, and the log of the shard that is split
//! decides it. This runs on every node and acts for the shards that the
//! node leads. It begins the split in the shard's log and takes the outcome to
//! the map. What is between the two, stopping the voters, the cut and the new
//! shard's birth, is the log's own (`kiseki-log`). Everything here is read
//! anew at each step, so whoever leads the shard next goes on from there.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kiseki_audit::audit_text;
use kiseki_common::ids::ShardId;
use kiseki_log::splitting::Splits;
use kiseki_log::RaftShardStore;

use crate::cluster_control::hold_registry::ControlRaftRegistry;
use crate::cluster_control::splits::PreparedSplit;
use crate::cluster_control::state_machine::ShardOwner;
use crate::cluster_control::{ControlCommand, OpenRaftControlStore};

/// Writes to the upper half wait from the begin to the map change.
const TICK: Duration = Duration::from_millis(100);

/// A step that failed is not repeated before.
const RETRY: Duration = Duration::from_secs(1);

/// How long the new shard may take to get a leader before the split is given
/// up. Nothing waits for it: the split has not begun.
const BEGIN_WITHIN: Duration = Duration::from_secs(30);

/// What the leader of the shard that is split does next.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Step {
    /// Nothing: the log's own supervisor is at work, or there is no split.
    Wait,
    /// Give the new shard its first members.
    Open,
    /// Begin the split in the shard's log.
    Begin,
    /// Rule it out there.
    GiveUp,
    /// It is ruled out there: end the reservation.
    Abandon,
    /// It is cut, and the new shard is born: change the map.
    Record,
    /// The map has it: end it in the shard's log.
    End(u64),
    /// It is cut, and neither reserved nor in the map. It cannot come to this.
    Lost,
}

/// What is known of the new shard here.
#[derive(Clone, Copy, Debug, Default)]
struct NewShard {
    led: bool,
    born: bool,
    in_map: bool,
}

/// The split to look at: its number and its new shard. One that the shard's
/// log has not ended comes before the next one that is reserved.
fn current(prepared: Option<&PreparedSplit>, log: &Splits) -> Option<(u64, ShardId)> {
    let reserved = prepared.map(|p| (p.number, p.new));
    log.begun().map(|b| (b.number, b.child)).or(reserved)
}

/// The next step of split `number` for a shard whose log says `log`. This
/// leader knows of the split since `waited`.
fn next(number: u64, reserved: bool, log: &Splits, new: NewShard, waited: Duration) -> Step {
    let late = waited > BEGIN_WITHIN;
    if log.child(number).is_some() {
        return match (new.in_map, reserved) {
            (true, _) if new.born => Step::End(number),
            (false, true) if new.born => Step::Record,
            (false, false) if late => Step::Lost,
            _ => Step::Wait,
        };
    }
    if !reserved || log.begun().is_some() {
        Step::Wait
    } else if log.ruled_out(number) {
        Step::Abandon
    } else if late {
        Step::GiveUp
    } else if new.led {
        Step::Begin
    } else {
        Step::Open
    }
}

/// What the loop needs.
pub(crate) struct SplitDriver {
    pub(crate) store: Arc<RaftShardStore>,
    pub(crate) control: Arc<OpenRaftControlStore>,
    pub(crate) registry: Arc<ControlRaftRegistry>,
    pub(crate) audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
    pub(crate) node_id: u64,
}

impl SplitDriver {
    /// Run until the process ends. Each shard has a task of its own: a step
    /// takes as long as the shard or the control plane has no majority, and
    /// that must not hold up the split of another shard.
    pub(crate) fn spawn(self) {
        let handle = self.store.raft_runtime_handle();
        let driver = Arc::new(self);
        handle.spawn(async move {
            let mut tasks: HashMap<ShardId, tokio::task::JoinHandle<()>> = HashMap::new();
            loop {
                tasks.retain(|_, task| !task.is_finished());
                for shard in driver.store.shard_ids() {
                    let drive = || tokio::spawn(Arc::clone(&driver).drive(shard));
                    tasks.entry(shard).or_insert_with(drive);
                }
                tokio::time::sleep(TICK).await;
            }
        });
    }

    /// Take step after step for `shard`, whenever this node leads it.
    async fn drive(self: Arc<Self>, shard: ShardId) {
        // The split that this leader is at, and since when.
        let mut at = (0, Instant::now());
        while self.store.has_shard(shard) {
            tokio::time::sleep(TICK).await;
            if !self.store.is_shard_leader(shard) {
                at = (0, Instant::now());
            } else if let Err(e) = self.step(shard, &mut at).await {
                tracing::warn!(shard_id = %shard.0, error = %e, "split: step failed; trying again");
                tokio::time::sleep(RETRY).await;
            }
        }
    }

    /// Take the next step for `shard`, which this node leads.
    async fn step(&self, shard: ShardId, at: &mut (u64, Instant)) -> Result<(), String> {
        let state = self.control.state();
        let prepared = state.prepared_split(shard).await;
        let log = self.store.splits(shard).await.map_err(|e| e.to_string())?;
        let Some((number, new)) = current(prepared.as_ref(), &log) else {
            return Ok(());
        };
        if at.0 != number {
            *at = (number, Instant::now());
        }
        let split = prepared.filter(|p| p.number == number);
        let here = NewShard {
            led: self.store.shard_leader(new).is_some(),
            born: self.store.is_born(new).await,
            in_map: matches!(state.split_owner(new).await, ShardOwner::Mapped(_)),
        };
        let step = next(number, split.is_some(), &log, here, at.1.elapsed());
        let done = match (step, split) {
            (Step::End(number), _) => self.store.end_split(shard, number).await,
            (Step::Lost, _) => {
                return Err(format!(
                    "split {number} is cut, and the control plane does not know it: nothing takes \
                     the keys of shard {} any more",
                    new.0
                ))
            }
            (Step::Wait, _) | (_, None) => return Ok(()),
            (Step::Open, Some(_)) => {
                // Until every member has opened it, it finds no majority.
                if let Err(e) = self.store.initialize_shard_async(new).await {
                    tracing::debug!(shard_id = %new.0, error = %e, "split: the new shard is not open yet");
                }
                return Ok(());
            }
            (Step::Begin, Some(p)) => {
                let begun = self.store.begin_split(shard, number, new, p.midpoint);
                begun.await
            }
            (Step::GiveUp, Some(_)) => self.store.abort_split(shard, number).await,
            (Step::Abandon, Some(p)) => {
                let cmd = ControlCommand::AbandonSplit {
                    source_shard_id: shard,
                    new_shard_id: new,
                };
                return self.carry_out(&p, cmd, "given up").await;
            }
            (Step::Record, Some(p)) => return self.carry_out(&p, p.record(), "made").await,
        };
        done.map_err(|e| format!("{step:?}: {e}"))
    }

    /// Submit what the shard's log has decided, and record it. The request
    /// was recorded before the split was prepared (I-A7).
    async fn carry_out(
        &self,
        split: &PreparedSplit,
        cmd: ControlCommand,
        outcome: &'static str,
    ) -> Result<(), String> {
        let done = self.registry.split(cmd).await;
        done.map_err(|e| e.message().to_owned())?;
        tracing::info!(shard_id = %split.source.0, new = %split.new.0, number = split.number, "split {outcome}");
        let what = audit_text![
            "split of shard ",
            split.source,
            " into ",
            split.new,
            ": ",
            outcome
        ];
        let event = crate::drain_driver::node_lifecycle_event(self.node_id, "control-plane", what);
        // Writes wait for what comes next, and need not for this.
        let audit = Arc::clone(&self.audit);
        tokio::spawn(async move {
            if let Err(e) = audit.append_committed(event).await {
                tracing::warn!(error = %e, "audit: the outcome of a split was not recorded");
            }
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster_control::store::ShardStoreApplyHook;
    use crate::cluster_control::ControlResponse;
    use kiseki_common::ids::NodeId;
    use kiseki_control::shard_topology::NamespaceShardMapStore;
    use openraft::type_config::async_runtime::WatchReceiver;
    use std::collections::BTreeMap;
    use std::future::Future;

    const LED: NewShard = NewShard {
        led: true,
        born: false,
        in_map: false,
    };

    const LATE: Duration = Duration::from_secs(31);

    fn prepared(number: u64) -> PreparedSplit {
        PreparedSplit {
            number,
            namespace_id: "ns".into(),
            source: ShardId(uuid::Uuid::from_u128(10)),
            new: ShardId(uuid::Uuid::from_u128(11)),
            midpoint: [0x80; 32],
            leader: NodeId(1),
            members: vec![NodeId(1)],
        }
    }

    /// Before the cut a split begins, or is given up; what the log has ruled
    /// out ends.
    #[test]
    fn a_prepared_split_begins_once_the_new_shard_has_a_leader() {
        let step = |log: &Splits, new, waited| next(5, true, log, new, waited);
        let none = Splits::default();
        let now = Duration::ZERO;
        assert_eq!(step(&none, NewShard::default(), now), Step::Open);
        assert_eq!(step(&none, LED, now), Step::Begin);
        assert_eq!(step(&none, LED, LATE), Step::GiveUp);
        assert_eq!(step(&none, NewShard::default(), LATE), Step::GiveUp);
        let begun = Splits::for_tests(5, true, false);
        assert_eq!(step(&begun, LED, LATE), Step::Wait, "the log decides");
        let aborted = Splits::for_tests(5, false, false);
        assert_eq!(step(&aborted, LED, now), Step::Abandon);
        let earlier = Splits::for_tests(4, false, false);
        assert_eq!(step(&earlier, LED, now), Step::Begin);
    }

    /// After the cut it goes only forward: the birth, the map, the end.
    #[test]
    fn a_cut_split_is_recorded_after_the_birth_and_ended_after_the_map() {
        let cut = Splits::for_tests(5, true, true);
        let born = NewShard { born: true, ..LED };
        let in_map = NewShard {
            in_map: true,
            ..born
        };
        assert_eq!(next(5, true, &cut, LED, LATE), Step::Wait);
        assert_eq!(next(5, true, &cut, born, LATE), Step::Record);
        // The reservation is over with the map change.
        assert_eq!(next(5, false, &cut, in_map, LATE), Step::End(5));
        assert_eq!(next(5, true, &cut, in_map, LATE), Step::End(5), "not twice");
        let unborn = NewShard {
            born: false,
            ..in_map
        };
        assert_eq!(next(5, false, &cut, unborn, LATE), Step::Wait);
        // This node's control plane can be behind, but not for long.
        for new in [LED, born] {
            assert_eq!(next(5, false, &cut, new, Duration::ZERO), Step::Wait);
            assert_eq!(next(5, false, &cut, new, LATE), Step::Lost);
        }
    }

    /// `SplitShard` returns when the map has the new shard, so the next split
    /// can be reserved before the log has ended the one before.
    #[test]
    fn a_split_that_is_not_ended_comes_before_the_next() {
        let split = prepared(9);
        let cut = Splits::for_tests(5, true, true);
        let child = cut.begun().unwrap().child;
        assert_eq!(current(Some(&split), &cut), Some((5, child)));
        let ended = Splits::for_tests(5, false, true);
        assert_eq!(current(Some(&split), &ended), Some((9, split.new)));
        assert_eq!(current(None, &ended), None);
    }

    struct Node {
        store: Arc<RaftShardStore>,
        control: Arc<OpenRaftControlStore>,
        map: Arc<NamespaceShardMapStore>,
    }

    /// A server's shards, control plane and split driver.
    async fn node(id: u64, peers: &BTreeMap<u64, String>, dir: &std::path::Path) -> Node {
        let shards = RaftShardStore::new(id, peers.clone(), Some(dir.join("shards")));
        let store = Arc::new(shards);
        let listener = store.ensure_listener_started(&peers[&id]);
        let runtime = store.raft_runtime_handle();
        let hook = ShardStoreApplyHook::new(Arc::clone(&store), id, runtime);
        let map = Arc::new(NamespaceShardMapStore::new());
        let dir = dir.join("control");
        let control = OpenRaftControlStore::new(
            id,
            peers,
            Some(&dir),
            &listener,
            Arc::new(hook),
            id == 1,
            None,
            Some(Arc::clone(&map)),
            None,
        );
        let control = Arc::new(control.await.expect("control plane"));
        let driver = SplitDriver {
            store: Arc::clone(&store),
            control: Arc::clone(&control),
            registry: Arc::new(ControlRaftRegistry::new(Arc::clone(&control), id)),
            audit: Arc::new(kiseki_audit::store::AuditLog::new()),
            node_id: id,
        };
        driver.spawn();
        Node {
            store,
            control,
            map,
        }
    }

    async fn eventually<F: Future<Output = bool>>(what: &str, holds: impl Fn() -> F) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !holds().await {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The node that leads both the control plane and `shard`. No admin service
    /// is here that would forward a command from one leader to the other.
    async fn together(nodes: &[Node], shard: ShardId) -> &Node {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            assert!(Instant::now() < deadline, "never: one leader for both");
            for n in nodes.iter().filter(|n| n.store.is_shard_leader(shard)) {
                let control = n.control.raft().metrics().borrow_watched().clone();
                match control.current_leader {
                    Some(leader) if leader == control.id => return n,
                    Some(leader) => {
                        let _ = n.store.transfer_leader(shard, leader).await;
                    }
                    None => {}
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Two splits right after each other are made on every node, and one is
    /// given up on every node.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "slow: 3-node Raft for the control plane and the shards"]
    #[allow(clippy::too_many_lines)] // one cluster, to start it once
    async fn a_prepared_split_is_carried_through_or_given_up_everywhere() {
        let ports = [(); 3].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let addrs = ports.map(|l| l.local_addr().unwrap().to_string());
        let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
        let dirs = [(); 3].map(|()| tempfile::tempdir().unwrap());
        let mut nodes = Vec::new();
        for (id, dir) in (1..).zip(&dirs) {
            nodes.push(node(id, &peers, dir.path()).await);
        }
        let nodes = &nodes;
        eventually("a control plane", || async {
            nodes[0].control.raft().current_leader().await.is_some()
        })
        .await;
        let leader = nodes[0].control.raft().current_leader().await.unwrap();
        let first = &nodes[usize::try_from(leader).unwrap() - 1];

        let shard = |n| ShardId(uuid::Uuid::from_u128(n));
        let (source, new, next, other) = (prepared(0).source, shard(11), shard(12), shard(13));
        let everyone: Vec<NodeId> = peers.keys().map(|id| NodeId(*id)).collect();
        let create = ControlCommand::CreateNamespace {
            namespace_id: "ns".into(),
            tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7)),
            shards: vec![crate::cluster_control::commands::ShardRecord {
                shard_id: source,
                range_start: [0; 32],
                range_end: [0xff; 32],
                leader_node: NodeId(leader),
                members: everyone.clone(),
            }],
            fidelity: crate::cluster_control::commands::NamespaceFidelity::default(),
        };
        first.control.submit(create).await.unwrap();
        let everywhere = |shard| nodes.iter().all(|n| n.store.has_shard(shard));
        eventually("the shard on every node", || async { everywhere(source) }).await;
        first.store.initialize_shard_async(source).await.unwrap();
        let first = together(nodes, source).await;

        let prepare = |new, end: [u8; 32]| PreparedSplit {
            new,
            midpoint: kiseki_log::auto_split::compute_midpoint(&[0; 32], &end).unwrap(),
            leader: NodeId(leader),
            members: everyone.clone(),
            ..prepared(0)
        };
        let split = prepare(new, [0xff; 32]);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        // Not even the end of the first is awaited.
        let split = loop {
            let first = together(nodes, source).await;
            let split = prepare(next, split.midpoint);
            let answer = first.control.submit(split.prepare()).await.unwrap();
            if matches!(answer, ControlResponse::SplitPrepared { .. }) {
                break split;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        eventually("both splits on every node", || async {
            together(nodes, source).await;
            let mut made = true;
            for n in nodes {
                let log = n.store.splits(source).await.unwrap();
                made &= log.begun().is_none() && log.children().len() == 2;
                made &= n.store.is_born(new).await && n.store.is_born(next).await;
                made &= n.map.shard_count("ns") == Some(3);
                made &= n.control.state().prepared_splits().await.is_empty();
            }
            made
        })
        .await;

        // The shard's log rules a third one out before it begins.
        let first = together(nodes, source).await;
        first.store.abort_split(source, 1 << 40).await.unwrap();
        let split = prepare(other, split.midpoint);
        let answer = first.control.submit(split.prepare()).await.unwrap();
        assert!(matches!(answer, ControlResponse::SplitPrepared { .. }));
        eventually("the third split is given up on every node", || async {
            together(nodes, source).await;
            let mut over = nodes.iter().all(|n| !n.store.has_shard(other));
            for n in nodes {
                over &= n.control.state().prepared_splits().await.is_empty();
            }
            over
        })
        .await;
        assert!(nodes.iter().all(|n| n.map.shard_count("ns") == Some(3)));

        // A node that drains does not keep the control plane: the leader has
        // to see the shards' logs.
        let first = together(nodes, source).await;
        let leaving = first.control.raft().metrics().borrow_watched().id;
        let drain = ControlCommand::SetNodeDraining {
            node_id: NodeId(leaving),
            draining: true,
        };
        first.control.submit(drain).await.unwrap();
        for n in nodes {
            let audit = Arc::new(kiseki_audit::store::AuditLog::new());
            crate::drain_driver::spawn_evictor(Arc::clone(&n.store), Arc::clone(&n.control), audit);
        }
        eventually("another node leads the control plane", || async {
            let leader = first.control.raft().current_leader().await;
            leader.is_some_and(|l| l != leaving)
        })
        .await;
        // A process that ends stops its shards; their runtimes must not end in
        // async code.
        for n in nodes {
            std::mem::forget(Arc::clone(&n.store));
        }
    }
}
