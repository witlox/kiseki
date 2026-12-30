//! What each node still has under system keys that are being retired, as it said last, and what
//! that means for the cluster (ADR-003 Rev 3, "The counts").

use std::collections::{BTreeMap, BTreeSet};

use kiseki_common::ids::NodeId;
use kiseki_crypto::key_epoch_dedup_kernel::{
    rewrap_progress_is_done, rewrap_ready_for_atomic_switch,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A count that began longer ago says nothing about now. Nodes count each hour.
const LASTS_MS: u64 = 2 * 24 * 3600 * 1000;

/// A count from further ahead comes from a clock that is wrong.
pub(crate) const AHEAD_MS: u64 = 3600 * 1000;

/// What a node has on its disks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyCount {
    /// Fragments and whole copies of chunks.
    pub parts: u64,
    /// Fragments of slabs. They never leave.
    pub of_slabs: u64,
    /// Small objects.
    pub small: u64,
    /// Shards whose log, snapshot or waiting writes have something.
    pub logs: u64,
    /// Shards that the node has only files of.
    pub leftovers: u64,
    /// Of these how many belong to crypto-shredded tenants. They are not among the ones above, and
    /// nobody needs a key for them.
    pub of_shredded: u64,
    /// Something could not be counted. The node's log says what.
    pub failed: bool,
}

impl KeyCount {
    /// Whether all was counted, and nothing found that stands in the way.
    #[must_use]
    pub fn is_nothing(&self) -> bool {
        let of_shredded = self.of_shredded;
        *self
            == Self {
                of_shredded,
                ..Self::default()
            }
    }

    /// Whether there is something that needs one of the keys, or can. What could not be counted says
    /// neither yes nor no.
    #[must_use]
    pub fn is_something(&self) -> bool {
        let known = Self {
            failed: false,
            ..*self
        };
        !known.is_nothing()
    }
}

/// A node's last count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counted {
    /// For which retirement.
    pub retirement: Uuid,
    /// When the count began, by the node's clock, ms since the epoch.
    pub began_ms: u64,
    /// What it found.
    pub found: KeyCount,
}

impl Counted {
    /// Whether it says something about `now_ms`.
    fn is_fresh(&self, now_ms: u64) -> bool {
        self.began_ms.saturating_add(LASTS_MS) >= now_ms
            && self.began_ms <= now_ms.saturating_add(AHEAD_MS)
    }
}

/// The last count of each node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct KeyCounts(BTreeMap<u64, Counted>);

/// What the counts say about a retirement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    /// Nodes that have nothing.
    pub done: BTreeSet<u64>,
    /// Those of which it is not known.
    pub failed: BTreeSet<u64>,
    /// Those that have something.
    pub left: BTreeMap<u64, KeyCount>,
}

impl Verdict {
    fn total(&self) -> u64 {
        // A cluster has a few hundred nodes.
        (self.done.len() + self.failed.len() + self.left.len()) as u64
    }

    /// Nothing in the cluster needs the keys. A cluster without nodes has said nothing.
    #[must_use]
    pub fn is_ready(&self, is_cancelled: bool) -> bool {
        let (done, failed) = (self.done.len() as u64, self.failed.len() as u64);
        let total = self.total();
        total > 0 && rewrap_ready_for_atomic_switch(done, failed, total, is_cancelled)
    }

    /// What to tell the key group. Nothing as long as no node has something and not all are known:
    /// a node that starts again or cannot be reached for a while has not found anything.
    #[must_use]
    pub fn word(&self, is_cancelled: bool) -> Option<bool> {
        if is_cancelled {
            None
        } else if self.is_ready(false) {
            Some(true)
        } else {
            (!self.left.is_empty()).then_some(false)
        }
    }

    /// No node is known to have something. What is missing is only a word of those that failed.
    #[must_use]
    pub fn waits_for_words_only(&self) -> bool {
        let (done, failed) = (self.done.len() as u64, self.failed.len() as u64);
        rewrap_progress_is_done(done, failed, self.total(), false)
    }
}

impl KeyCounts {
    /// Keeps `counted` as the last count of `node`. The leader took it at `at_ms`, by its clock.
    ///
    /// One that says neither yes nor no is worth as much as no word at all: an earlier nothing
    /// holds as long as it would without it. Else a node that starts again, or one that cannot
    /// reach another for a minute, would hold up a cluster of a hundred.
    ///
    /// # Errors
    /// It says that there is nothing, and a later one is there: entries can come late.
    pub(crate) fn record(
        &mut self,
        node: NodeId,
        counted: Counted,
        at_ms: u64,
    ) -> Result<(), String> {
        let is_later = |last: &&Counted| {
            last.retirement == counted.retirement
                && last.began_ms > counted.began_ms
                // Else it is of a clock that was wrong, and would hide all others.
                && last.began_ms <= at_ms.saturating_add(AHEAD_MS)
        };
        let last = self.0.get(&node.0).filter(is_later);
        if let Some(last) = last.filter(|_| counted.found.is_nothing()) {
            return Err(format!(
                "node {} has counted later than that, at {} ms",
                node.0, last.began_ms
            ));
        }
        let holds = |last: &Counted| {
            let is_fresh = last.is_fresh(at_ms) && last.retirement == counted.retirement;
            is_fresh && last.found.is_nothing()
        };
        let says_something = counted.found.is_nothing() || counted.found.is_something();
        if says_something || !self.of(node.0).is_some_and(holds) {
            self.0.insert(node.0, counted);
        }
        Ok(())
    }

    /// The last count of `node`.
    #[must_use]
    pub fn of(&self, node: u64) -> Option<&Counted> {
        self.0.get(&node)
    }

    /// What is known about `retirement` on `nodes` at `now_ms`.
    #[must_use]
    pub fn verdict(
        &self,
        retirement: Uuid,
        nodes: impl IntoIterator<Item = u64>,
        now_ms: u64,
    ) -> Verdict {
        let mut verdict = Verdict::default();
        for node in nodes.into_iter().collect::<BTreeSet<u64>>() {
            let counted = self
                .0
                .get(&node)
                .filter(|c| c.retirement == retirement && c.is_fresh(now_ms));
            match counted.map(|c| c.found) {
                Some(found) if found.is_nothing() => {
                    verdict.done.insert(node);
                }
                Some(found) if found.is_something() => {
                    verdict.left.insert(node, found);
                }
                _ => {
                    verdict.failed.insert(node);
                }
            }
        }
        verdict
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const THIS: Uuid = Uuid::from_u128(1);
    const NOW: u64 = 100 * LASTS_MS;
    const NOTHING: KeyCount = KeyCount {
        parts: 0,
        of_slabs: 0,
        small: 0,
        logs: 0,
        leftovers: 0,
        of_shredded: 0,
        failed: false,
    };

    fn counted(began_ms: u64, found: KeyCount) -> Counted {
        Counted {
            retirement: THIS,
            began_ms,
            found,
        }
    }

    fn all_say(found: KeyCount) -> KeyCounts {
        let mut counts = KeyCounts::default();
        for node in 1..=3 {
            let one = counted(NOW, found);
            counts.record(NodeId(node), one, NOW).unwrap();
        }
        counts
    }

    #[test]
    fn it_is_ready_when_all_nodes_have_nothing() {
        let counts = all_say(NOTHING);
        let verdict = counts.verdict(THIS, 1..=3, NOW);
        assert_eq!(verdict.done, BTreeSet::from([1, 2, 3]));
        assert!(verdict.is_ready(false));
        assert!(!verdict.is_ready(true), "it is cancelled");
        // One more that has not counted.
        let verdict = counts.verdict(THIS, 1..=4, NOW);
        assert_eq!(verdict.failed, BTreeSet::from([4]));
        assert!(!verdict.is_ready(false) && verdict.waits_for_words_only());
        // Of one that is evicted nobody asks.
        assert!(counts.verdict(THIS, 1..=2, NOW).is_ready(false));
        let nobody = counts.verdict(THIS, [], NOW);
        assert!(!nobody.is_ready(false), "nobody has said anything");
        assert!(!counts
            .verdict(Uuid::from_u128(2), 1..=3, NOW)
            .is_ready(false));
    }

    /// Whatever is left of any kind stands in the way.
    #[test]
    fn each_kind_stands_in_the_way() {
        let kinds: [fn(&mut KeyCount); 6] = [
            |c| c.parts = 1,
            |c| c.of_slabs = 1,
            |c| c.small = 1,
            |c| c.logs = 1,
            |c| c.leftovers = 1,
            |c| c.failed = true,
        ];
        for kind in kinds {
            let mut found = NOTHING;
            kind(&mut found);
            let mut counts = all_say(NOTHING);
            counts.0.remove(&2);
            counts.record(NodeId(2), counted(NOW, found), NOW).unwrap();
            let verdict = counts.verdict(THIS, 1..=3, NOW);
            assert!(!verdict.is_ready(false), "{found:?}");
            assert_eq!(verdict.failed.contains(&2), found.failed);
            assert_eq!(verdict.left.get(&2), (!found.failed).then_some(&found));
            assert_eq!(verdict.waits_for_words_only(), found.failed);
            // One that could not count is no reason to say that there is something.
            assert_eq!(verdict.word(false), (!found.failed).then_some(false));
            found.failed = true;
            if found.is_something() {
                counts.record(NodeId(2), counted(NOW, found), NOW).unwrap();
                let verdict = counts.verdict(THIS, 1..=3, NOW);
                assert_eq!(verdict.word(false), Some(false), "{found:?}");
            }
        }
        let verdict = all_say(NOTHING).verdict(THIS, 1..=3, NOW);
        assert_eq!(
            (verdict.word(false), verdict.word(true)),
            (Some(true), None)
        );
    }

    #[test]
    fn an_old_count_says_nothing_and_neither_does_one_of_a_wrong_clock() {
        let at = |began_ms| {
            let mut counts = all_say(NOTHING);
            counts.0.insert(1, counted(began_ms, NOTHING));
            counts.verdict(THIS, 1..=3, NOW).is_ready(false)
        };
        assert!(at(NOW - LASTS_MS) && !at(NOW - LASTS_MS - 1));
        assert!(at(NOW + AHEAD_MS) && !at(NOW + AHEAD_MS + 1));
    }

    #[test]
    fn a_late_entry_does_not_take_the_place_of_a_later_count() {
        let left = KeyCount {
            parts: 5,
            ..NOTHING
        };
        let mut counts = KeyCounts::default();
        let mut record = |one| {
            let taken = counts.record(NodeId(1), one, NOW).is_ok();
            (taken, *counts.of(1).unwrap())
        };
        let (first, late) = (counted(NOW, left), counted(NOW - 1, NOTHING));
        assert_eq!(record(first), (true, first));
        assert_eq!(record(late), (false, first));
        // The same one again, as a node sends it when it got no answer.
        assert_eq!(record(first), (true, first));
        let nothing = counted(NOW + 1, NOTHING);
        assert_eq!(record(nothing), (true, nothing));
        // Nobody may miss that there is something, whatever the clocks say.
        let left = counted(NOW - 7, left);
        assert_eq!(record(left), (true, left));
    }

    /// A node starts again, or cannot reach another one. It is as if it had said nothing.
    #[test]
    fn a_count_that_says_neither_leaves_an_earlier_nothing_as_it_is() {
        let failed = KeyCount {
            failed: true,
            ..NOTHING
        };
        let mut counts = all_say(NOTHING);
        let later = |ms| counted(NOW + ms, failed);
        counts.record(NodeId(1), later(9), NOW + 9).unwrap();
        assert!(counts.verdict(THIS, 1..=3, NOW + 9).is_ready(false));
        // It holds no longer for that.
        let over = NOW + LASTS_MS + 1;
        assert!(!counts.verdict(THIS, 1..=3, over).is_ready(false));
        counts.record(NodeId(1), later(LASTS_MS + 1), over).unwrap();
        assert_eq!(counts.of(1), Some(&later(LASTS_MS + 1)));
        // And one of another retirement does not hold at all.
        let next = Counted {
            retirement: Uuid::from_u128(2),
            ..later(9)
        };
        counts.record(NodeId(2), next, NOW + 9).unwrap();
        assert_eq!(counts.of(2), Some(&next));
        // What was left is not known to be there any more.
        let left = KeyCount {
            small: 1,
            ..NOTHING
        };
        counts.record(NodeId(3), counted(NOW, left), NOW).unwrap();
        counts.record(NodeId(3), later(9), NOW + 9).unwrap();
        assert_eq!(counts.of(3), Some(&later(9)));
    }

    /// Neither for this retirement nor for the next one.
    #[test]
    fn a_count_of_a_wrong_clock_does_not_hide_the_ones_after_it() {
        let ahead = counted(NOW + AHEAD_MS + 1, NOTHING);
        let mut counts = KeyCounts::default();
        counts.record(NodeId(1), ahead, ahead.began_ms).unwrap();
        counts
            .record(NodeId(1), counted(NOW, NOTHING), NOW)
            .unwrap();
        assert!(counts.verdict(THIS, [1], NOW).is_ready(false));
        let next = Counted {
            retirement: Uuid::from_u128(2),
            ..counted(NOW - 5, NOTHING)
        };
        counts.record(NodeId(1), next, NOW).unwrap();
        assert_eq!(counts.of(1), Some(&next));
    }

    /// Through the control plane's log, and with its snapshot.
    #[tokio::test]
    async fn the_control_plane_keeps_what_each_node_said_last() {
        use crate::cluster_control::commands::ControlCommand;
        use crate::cluster_control::state_machine::{ControlSnapshot, ControlStateMachine};
        use crate::cluster_control::types::ControlResponse;

        let machine = ControlStateMachine::new();
        let node = NodeId(2);
        let says = |counted| ControlCommand::RecordKeyCount {
            node,
            counted,
            at_ms: NOW,
        };
        let applied = machine.apply_for_tests(&says(counted(NOW, NOTHING))).await;
        assert_eq!(applied, ControlResponse::Applied);
        let older = machine
            .apply_for_tests(&says(counted(NOW - 1, NOTHING)))
            .await;
        assert!(matches!(older, ControlResponse::AccessRejected { .. }));
        assert_eq!(
            machine.key_counts().await.of(2),
            Some(&counted(NOW, NOTHING))
        );

        let bytes = serde_json::to_vec(&machine.snapshot().await).unwrap();
        let read: ControlSnapshot = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(read.key_counts.of(2), Some(&counted(NOW, NOTHING)));

        // Nobody knows when one began whose clock is wrong. What it found is there all the same.
        let stamped = |ahead, found| {
            let said = ControlCommand::RecordKeyCount {
                node,
                counted: counted(NOW + ahead, found),
                at_ms: 0,
            };
            match said.stamped_by_leader(NOW).unwrap() {
                ControlCommand::RecordKeyCount { counted, at_ms, .. } => (counted, at_ms),
                other => panic!("{other}"),
            }
        };
        let fine = counted(NOW + AHEAD_MS, NOTHING);
        assert_eq!(stamped(AHEAD_MS, NOTHING), (fine, NOW));
        for parts in [0, 3] {
            let found = KeyCount { parts, ..NOTHING };
            let (taken, _) = stamped(AHEAD_MS + 1, found);
            let failed = KeyCount {
                failed: true,
                ..found
            };
            assert_eq!(taken, counted(NOW, failed));
        }
    }
}
