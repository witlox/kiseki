//! Who is to lead a shard (`I-L12`, `I-N2`).
//!
//! The voter that leads the fewest shards of the namespace, and of two such the one with the
//! lower id. Asked when a leader drains, and for the shard that a split makes. A shard of a
//! new namespace has its leader from the list of the nodes, in turn (`I-L10`), or is led by
//! the node that is known to be up (the first touch of a bucket).
//!
//! It is a choice of the moment. Nothing keeps the balance afterwards, and two nodes that
//! choose at the same time can choose the same voter.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use kiseki_common::ids::{NodeId, ShardId};
use kiseki_control::node_lifecycle::NodeState;
use kiseki_control::shard_topology::select_min_leader_node;
use kiseki_log::raft::MembershipView;
use kiseki_log::{LogError, RaftShardStore};

use crate::cluster_control::OpenRaftControlStore;

/// A voter that has been silent for longer is given nothing: until the others elect one of
/// them, the shard would take no writes.
const ANSWERED_WITHIN: Duration = Duration::from_secs(3);

/// The cluster knows of a node that it drains, which it still does when the node is
/// evicted. It has no record of a `Degraded` one.
fn state_of(draining: bool) -> NodeState {
    if draining {
        NodeState::Draining
    } else {
        NodeState::Active
    }
}

/// `I-N1`, `I-N2`: whether a node may be given shards to lead.
pub(crate) fn takes_leadership(draining: bool) -> bool {
    state_of(draining).accepts_new_leadership()
}

/// `I-N3`, `I-N4`: whether a node may take the slot, of a voter or of a chunk, that another
/// one gives up.
pub(crate) fn takes_a_slot(draining: bool) -> bool {
    state_of(draining).is_voter_replacement_eligible()
}

/// Who leads what, as far as this node knows.
pub(crate) struct Leaders<'a> {
    control: Option<&'a OpenRaftControlStore>,
    /// What this node has just given away, and to whom. Its own replicas say so later.
    given: HashMap<ShardId, u64>,
}

impl<'a> Leaders<'a> {
    pub(crate) fn new(control: Option<&'a OpenRaftControlStore>) -> Self {
        let given = HashMap::new();
        Self { control, given }
    }

    /// `I-N2`: this node drains, and gives `shard` to its [`heir`](Self::heir).
    ///
    /// # Errors
    /// No voter that stays has answered lately and has the whole log. The shard keeps its leader until one does.
    pub(crate) async fn hand_over(
        &mut self,
        store: &RaftShardStore,
        shard: ShardId,
        draining: &BTreeSet<u64>,
    ) -> Result<(), LogError> {
        let to = self.hand_over_to(store, shard, draining, |_| true);
        to.await.map(|_| ())
    }

    /// As [`Self::hand_over`], to a voter that `may` lead. This node is none of them. Returns to
    /// whom.
    ///
    /// # Errors
    /// None of them has answered lately and has the whole log.
    pub(crate) async fn hand_over_to(
        &mut self,
        store: &RaftShardStore,
        shard: ShardId,
        draining: &BTreeSet<u64>,
        may: impl Fn(u64) -> bool + Send + Sync,
    ) -> Result<u64, LogError> {
        let heir = self.heir_of(store, shard, draining, may).await;
        let to = heir.ok_or(LogError::Unavailable)?;
        self.given.insert(shard, to);
        store.transfer_leader(shard, to).await.map(|()| to)
    }

    /// Who is to lead `shard`, which this node leads now: this node, or a voter that has
    /// answered it lately and is not behind. `None`: nobody that may.
    pub(crate) async fn heir(
        &self,
        store: &RaftShardStore,
        shard: ShardId,
        draining: &BTreeSet<u64>,
    ) -> Option<u64> {
        self.heir_of(store, shard, draining, |_| true).await
    }

    async fn heir_of(
        &self,
        store: &RaftShardStore,
        shard: ShardId,
        draining: &BTreeSet<u64>,
        may: impl Fn(u64) -> bool + Send + Sync,
    ) -> Option<u64> {
        let view = store.membership_view(shard)?;
        let there = store.members_that_answer(shard, ANSWERED_WITHIN);
        let may = view.voters.iter().copied().filter(|n| may(*n));
        let may = may.filter(|n| *n == view.local || there.contains(n) && has_all(&view, *n));
        let beside = match self.control {
            Some(control) => control.state().namespace_shards(shard).await,
            None => Vec::new(),
        };
        let leader_of = |s: &ShardId| {
            let given = self.given.get(s).copied();
            given.or_else(|| store.shard_leader(*s))
        };
        let others = beside.iter().filter(|s| **s != shard);
        fewest(may, draining, others.filter_map(leader_of))
    }
}

/// Whether `node` has what this node, the leader, has applied. One that is behind stands for
/// election in vain, or once it has caught up, and until then nobody takes a write. One that
/// has just come back leads nothing, and so would be the first to be asked.
fn has_all(view: &MembershipView, node: u64) -> bool {
    view.matched.get(&node) >= Some(&view.committed)
}

/// Of `may`, who leads the fewest of the other shards, which `leaders` lead.
fn fewest(
    may: impl Iterator<Item = u64>,
    draining: &BTreeSet<u64>,
    leaders: impl Iterator<Item = u64>,
) -> Option<u64> {
    let mut leads: BTreeMap<u64, u32> = BTreeMap::new();
    for leader in leaders {
        *leads.entry(leader).or_default() += 1;
    }
    let may = may.filter(|n| takes_leadership(draining.contains(n)));
    let candidates: Vec<(NodeId, u32)> = may
        .map(|n| (NodeId(n), leads.get(&n).copied().unwrap_or(0)))
        .collect();
    select_min_leader_node(&candidates).map(|n| n.0)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn asked(may: &[u64], draining: &[u64], leaders: &[u64]) -> Option<u64> {
        let draining = draining.iter().copied().collect();
        fewest(may.iter().copied(), &draining, leaders.iter().copied())
    }

    /// `I-L12`: the fewest, and of two the lower id.
    #[test]
    fn who_leads_the_fewest_is_next() {
        assert_eq!(asked(&[1, 2, 3], &[], &[]), Some(1));
        assert_eq!(asked(&[3, 2], &[], &[]), Some(2));
        assert_eq!(asked(&[1, 2, 3], &[], &[1, 1, 2, 2, 3]), Some(3));
        assert_eq!(asked(&[1, 2, 3], &[], &[1, 3, 3]), Some(2));
        assert_eq!(asked(&[1, 2, 3], &[], &[1, 2, 3]), Some(1));
        // Who is no candidate does not count, however few it leads.
        assert_eq!(asked(&[1, 2], &[], &[1, 1, 2]), Some(2));
    }

    /// A voter that is down is given nothing, though it leads nothing and has the lowest id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_voter_is_not_next() {
        const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(10));
        let ports = [(); 3].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let addrs = ports.map(|l| l.local_addr().unwrap().to_string());
        let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
        let up = [2, 3].map(|id| {
            let store = Arc::new(RaftShardStore::new(id, peers.clone(), None));
            store.create_shard(
                SHARD,
                kiseki_common::ids::OrgId(uuid::Uuid::from_u128(7)),
                NodeId(id),
                kiseki_log::shard::ShardConfig::default(),
                Some(&peers[&id]),
            );
            store
        });
        up[0].initialize_shard_async(SHARD).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let heir = loop {
            assert!(std::time::Instant::now() < deadline, "never: an heir");
            let leads = up.iter().find(|s| s.is_shard_leader(SHARD));
            if let Some(store) = leads {
                let local = store.membership_view(SHARD).unwrap().local;
                let leaders = Leaders::new(None);
                let heir = leaders.heir(store, SHARD, &BTreeSet::from([local])).await;
                if let Some(heir) = heir {
                    break (local, heir);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert!(matches!(heir, (2, 3) | (3, 2)), "{heir:?}");
        // Their runtimes must not end in async code.
        up.into_iter().for_each(std::mem::forget);
    }

    /// A voter that lacks a part of the log is not next, nor one of which nothing is known.
    #[test]
    fn a_voter_that_is_behind_is_not_next() {
        let view = MembershipView {
            local: 1,
            leader: Some(1),
            voters: BTreeSet::from([1, 2, 3, 4]),
            learners: BTreeSet::new(),
            matched: BTreeMap::from([(2, 9), (3, 10)]),
            committed: 10,
            joint: false,
        };
        assert_eq!([2, 3, 4].map(|n| has_all(&view, n)), [false, true, false]);
    }

    /// `I-N2`: a node that drains is given nothing, and if all do nobody is.
    #[test]
    fn a_draining_node_is_not_next() {
        assert_eq!(asked(&[1, 2, 3], &[1], &[2, 3, 3]), Some(2));
        assert_eq!(asked(&[1, 2], &[1, 2], &[]), None);
        assert!(takes_leadership(false));
        assert!(!takes_leadership(true));
    }
}
