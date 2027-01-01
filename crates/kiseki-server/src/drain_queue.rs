//! How many shards change their voters for a drain at a time (`I-SF4`, `I-N5`, ADR-035 §3).
//!
//! Every node has every shard, so each leader sees by itself which shards still have a voter
//! that drains, and all put them in the same order: those that have begun first, then by id.
//! The first ones of that order go, as many as the verified `migration_within_concurrency_cap`
//! lets run in a cluster of this size.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_common::ids::ShardId;
use kiseki_common::locks::LockOrDie as _;
use kiseki_control::node_drain_kernel::migration_within_concurrency_cap;
use kiseki_log::raft::MembershipView;

/// How long a shard that has its turn may go without a change. Then the others go first: one
/// whose learners do not catch up holds up nobody for good.
const STANDS_STILL: Duration = Duration::from_secs(60);

/// The members of a shard: its voters and its learners.
pub(crate) type Members = (BTreeSet<u64>, BTreeSet<u64>);

/// What one node knows of the order.
#[derive(Default)]
pub(crate) struct DrainQueue(Line);

/// Shards that wait to change their voters, in the order that every node puts them in.
#[derive(Default)]
pub(crate) struct Line {
    /// Since when a shard has its turn, and with which members.
    turns: HashMap<ShardId, (Members, Instant)>,
    /// Those that had a turn and did nothing with it, the last one last.
    passed_over: Vec<(ShardId, Members)>,
}

impl DrainQueue {
    /// Which shards may change a voter for a drain now. `keep`: how many voters a shard keeps.
    pub(crate) fn next(
        &mut self,
        views: &HashMap<ShardId, MembershipView>,
        draining: &BTreeSet<u64>,
        keep: impl Fn(ShardId) -> usize,
        now: Instant,
    ) -> HashSet<ShardId> {
        let waits = |view: &MembershipView| !view.voters.is_disjoint(draining);
        let due = views.iter().filter(|(_, view)| waits(view));
        let due = due.map(|(shard, view)| {
            let staying = view.voters.difference(draining).count();
            let begun = staying >= keep(*shard);
            let members = (view.voters.clone(), view.learners.clone());
            (*shard, Due { members, begun })
        });
        let nodes = views.values().flat_map(|v| v.voters.union(&v.learners));
        let nodes: BTreeSet<_> = nodes.filter(|n| !draining.contains(n)).collect();
        let nodes = u32::try_from(nodes.len()).unwrap_or(u32::MAX);
        self.0.next(&due.collect(), nodes, now)
    }
}

/// The shards whose members somebody is changing now: the drain driver, or a move of a vote
/// (ADR-030). Each step of one is made for members that stay the same meanwhile.
#[derive(Clone, Default)]
pub(crate) struct Claims(Arc<Mutex<HashSet<ShardId>>>);

/// A shard whose members only this one changes, until it is dropped.
pub(crate) struct Claim {
    shard: ShardId,
    of: Claims,
}

impl Claims {
    /// `None`: somebody else has it.
    pub(crate) fn claim(&self, shard: ShardId) -> Option<Claim> {
        let is_free = self.0.lock().lock_or_die("drain.claims").insert(shard);
        is_free.then(|| Claim {
            shard,
            of: self.clone(),
        })
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.of
            .0
            .lock()
            .lock_or_die("drain.claims")
            .remove(&self.shard);
    }
}

/// A shard that is to change its voters.
pub(crate) struct Due {
    pub(crate) members: Members,
    /// It has begun, and goes before those that have not.
    pub(crate) begun: bool,
}

impl Line {
    /// Which of those that are `due` go now, in a cluster of so many `nodes`.
    pub(crate) fn next(
        &mut self,
        due: &HashMap<ShardId, Due>,
        nodes: u32,
        now: Instant,
    ) -> HashSet<ShardId> {
        let same = |shard: &ShardId, then: &Members| {
            let now = due.get(shard);
            now.is_some_and(|due| due.members == *then)
        };
        self.passed_over.retain(|(shard, then)| same(shard, then));
        for (shard, (then, since)) in &self.turns {
            if same(shard, then) && now.saturating_duration_since(*since) >= STANDS_STILL {
                self.passed_over.retain(|(s, _)| s != shard);
                self.passed_over.push((*shard, then.clone()));
            }
        }
        let mut order: Vec<ShardId> = due.keys().copied().collect();
        order.sort_by_key(|shard| {
            let turn = self.passed_over.iter().position(|(s, _)| s == shard);
            (turn.map_or(0, |at| at + 1), !due[shard].begun, shard.0)
        });
        let turn: HashSet<ShardId> = (1u32..)
            .zip(order)
            .take_while(|(running, _)| migration_within_concurrency_cap(*running, nodes))
            .map(|(_, shard)| shard)
            .collect();
        self.turns.retain(|shard, (then, since)| {
            turn.contains(shard)
                && same(shard, then)
                && now.saturating_duration_since(*since) < STANDS_STILL
        });
        for shard in &turn {
            let begins = || (due[shard].members.clone(), now);
            self.turns.entry(*shard).or_insert_with(begins);
        }
        turn
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEEP: usize = 3;
    const SECOND: Duration = Duration::from_secs(1);

    fn shard(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    fn shards(ids: &[u128]) -> HashSet<ShardId> {
        ids.iter().map(|n| shard(*n)).collect()
    }

    /// A cluster whose nodes have every shard; node 1 is a voter of each and drains.
    struct There {
        views: HashMap<ShardId, MembershipView>,
        draining: BTreeSet<u64>,
        now: Instant,
    }

    impl There {
        fn new(nodes: u64, ids: &[u128]) -> Self {
            let view = MembershipView {
                voters: (1..=3).collect(),
                learners: (4..=nodes).collect(),
                ..MembershipView::default()
            };
            Self {
                views: ids.iter().map(|n| (shard(*n), view.clone())).collect(),
                draining: BTreeSet::from([1]),
                now: Instant::now(),
            }
        }

        fn next(&self, queue: &mut DrainQueue) -> HashSet<ShardId> {
            queue.next(&self.views, &self.draining, |_| KEEP, self.now)
        }

        fn promote(&mut self, n: u128) {
            let view = self.views.get_mut(&shard(n)).unwrap();
            view.learners.remove(&4);
            view.voters.insert(4);
        }

        fn remove(&mut self, n: u128) {
            self.views.get_mut(&shard(n)).unwrap().voters.remove(&1);
        }

        fn after(&mut self, time: Duration) {
            self.now += time;
        }
    }

    #[test]
    fn as_many_go_as_the_cluster_bears() {
        let ids: Vec<u128> = (1..=9).collect();
        // Nodes that stay, and how many shards go at a time.
        for (nodes, at_once) in [(5, 1), (20, 1), (21, 2), (30, 2), (31, 3), (200, 9)] {
            let there = There::new(nodes, &ids);
            let turn = there.next(&mut DrainQueue::default());
            assert_eq!(turn, shards(&ids[..at_once]), "{nodes} nodes");
        }
    }

    #[test]
    fn who_has_begun_ends_before_the_next_one_begins() {
        let mut there = There::new(5, &[1, 2, 3]);
        let mut queue = DrainQueue::default();
        there.promote(2);
        assert_eq!(there.next(&mut queue), shards(&[2]));
        there.remove(2);
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.promote(1);
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.remove(1);
        assert_eq!(there.next(&mut queue), shards(&[3]));
        there.promote(3);
        there.remove(3);
        assert_eq!(there.next(&mut queue), shards(&[]));
    }

    #[test]
    fn a_shard_that_stands_still_lets_the_others_go_first() {
        let mut there = There::new(5, &[1, 2, 3]);
        let mut queue = DrainQueue::default();
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(STANDS_STILL.saturating_sub(SECOND));
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(SECOND);
        assert_eq!(there.next(&mut queue), shards(&[2]));
        // To have waited is not to stand still.
        there.after(STANDS_STILL.saturating_sub(SECOND));
        assert_eq!(there.next(&mut queue), shards(&[2]));
        there.promote(2);
        assert_eq!(there.next(&mut queue), shards(&[2]));
        there.after(SECOND);
        assert_eq!(there.next(&mut queue), shards(&[2]), "it has moved");
        there.remove(2);
        assert_eq!(there.next(&mut queue), shards(&[3]));
        there.after(STANDS_STILL);
        assert_eq!(there.next(&mut queue), shards(&[1]), "again");
        there.after(STANDS_STILL);
        assert_eq!(there.next(&mut queue), shards(&[3]), "in turn");
        // It moves at last.
        there.promote(1);
        assert_eq!(there.next(&mut queue), shards(&[1]));
    }

    /// The time begins anew with each change, and with each turn.
    #[test]
    fn only_the_time_since_the_last_change_in_its_turn_counts() {
        let almost = STANDS_STILL.saturating_sub(SECOND);
        let mut there = There::new(5, &[1, 2, 3]);
        let mut queue = DrainQueue::default();
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(almost);
        there.promote(1);
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(almost);
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(SECOND);
        assert_eq!(there.next(&mut queue), shards(&[2]), "no more than that");

        let mut there = There::new(5, &[1, 2, 3]);
        let mut queue = DrainQueue::default();
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.promote(2);
        assert_eq!(there.next(&mut queue), shards(&[2]), "it has begun");
        there.after(almost);
        there.remove(2);
        assert_eq!(there.next(&mut queue), shards(&[1]));
        there.after(SECOND);
        assert_eq!(
            there.next(&mut queue),
            shards(&[1]),
            "it has its turn since then"
        );
    }

    /// A drain and a move of a vote do not change the members of one shard at the same time.
    #[test]
    fn a_shard_has_one_that_changes_its_members() {
        let claims = Claims::default();
        let one = claims.claim(shard(1)).expect("it is free");
        assert!(claims.clone().claim(shard(1)).is_none());
        assert!(claims.claim(shard(2)).is_some(), "another shard");
        drop(one);
        assert!(claims.claim(shard(1)).is_some(), "it is free again");
    }

    #[test]
    fn a_shard_that_no_drain_concerns_is_not_counted() {
        let mut there = There::new(5, &[1, 2]);
        there.remove(1);
        assert_eq!(there.next(&mut DrainQueue::default()), shards(&[2]));
        there.draining.clear();
        assert_eq!(there.next(&mut DrainQueue::default()), shards(&[]));
    }
}
