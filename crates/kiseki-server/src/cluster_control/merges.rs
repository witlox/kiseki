//! I-L14: a merge in the control plane (ADR-034 §2a).
//!
//! Of two adjacent shards the upper one takes what the lower one has and stays
//! in the map. `PrepareMerge` reserves both, the lower one's log decides, and
//! `RecordMerge` changes the map once the upper one's log has taken the part.
//! The lower one moves from the map to the list of merged shards, and stays
//! open until no node needs its log any more.

use kiseki_common::ids::ShardId;
use kiseki_control::shard_topology::ShardTopologyConfig;
use kiseki_log::split_merge_kernel::can_merge_post_ratio_milli;
use serde::{Deserialize, Serialize};

use super::commands::ControlCommand;
use super::state_machine::{ControlStateMachine, ShardOwner, ShardSnapshot, StateMachineInner};
use super::types::ControlResponse;

/// A merge that is reserved and not in the map yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedMerge {
    /// Log index of the reservation. The lower shard's log knows the merge by
    /// it: a later split or merge of that shard has a higher one.
    pub number: u64,
    /// Whose map has the shards.
    pub namespace_id: String,
    /// The shard that gives all it has.
    pub lower: ShardId,
    /// The shard right above it, which takes that.
    pub upper: ShardId,
}

impl PreparedMerge {
    /// The command that ends it in the map.
    #[must_use]
    pub fn record(&self) -> ControlCommand {
        ControlCommand::RecordMerge {
            number: self.number,
            lower_shard_id: self.lower,
            upper_shard_id: self.upper,
        }
    }

    /// The command that ends its reservation.
    #[must_use]
    pub fn abandon(&self) -> ControlCommand {
        ControlCommand::AbandonMerge {
            number: self.number,
            lower_shard_id: self.lower,
            upper_shard_id: self.upper,
        }
    }
}

/// A shard that was merged into the one above it. It is in no map, takes no
/// key, and is open on every node until none of them needs its log any more
/// ([`super::closed`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedShard {
    /// In whose map it was.
    pub namespace_id: String,
    /// The shard that has its rows.
    pub into: ShardId,
    /// Its last record in the map.
    pub record: ShardSnapshot,
}

fn refuse(reason: String) -> (ControlResponse, bool) {
    (ControlResponse::MergeRejected { reason }, false)
}

/// `I-L11`: whether a namespace with `shards` has enough of them for `nodes` after a merge.
/// No more than the cap are asked for, however many nodes there are (ADR-033 §3).
pub(crate) fn leaves_enough(config: &ShardTopologyConfig, shards: u32, nodes: u32) -> bool {
    can_merge_post_ratio_milli(shards, nodes, config.ratio_floor_milli())
        || shards > config.shard_cap
}

impl StateMachineInner {
    /// How many members of the control plane are not evicted.
    pub(super) fn nodes_there(&self) -> u32 {
        let members = self.last_membership.membership().nodes();
        let nodes = members.filter(|(id, _)| !self.evicted_nodes.iter().any(|e| e.0 == **id));
        u32::try_from(nodes.count()).unwrap_or(u32::MAX)
    }

    /// Whether a merge of `shard` is reserved.
    pub(super) fn is_being_merged(&self, shard: ShardId) -> bool {
        let mut merges = self.prepared_merges.values();
        merges.any(|p| p.lower == shard || p.upper == shard)
    }

    /// Whether a split of `shard` is reserved.
    fn is_being_split(&self, shard: ShardId) -> bool {
        self.prepared_splits.contains_key(&shard.0)
    }

    /// The namespace whose map has the two, if they may be merged. The same on
    /// every replica; the first failing check decides.
    fn may_merge(&self, lower: ShardId, upper: ShardId) -> Result<String, String> {
        let mut maps = Vec::new();
        for shard in [lower, upper] {
            match self.owner_of(shard) {
                ShardOwner::Mapped(ns) => maps.push(ns),
                _ => return Err(format!("shard {:?} is not in one map", shard.0)),
            }
        }
        let ns = maps.swap_remove(0);
        if maps != [ns.clone()] {
            return Err(format!(
                "shards {:?} and {:?} are of two namespaces",
                lower.0, upper.0
            ));
        }
        let records = (self.shard_record(lower), self.shard_record(upper));
        let (Some(below), Some(above)) = records else {
            return Err(format!("shard {:?} or {:?} is unknown", lower.0, upper.0));
        };
        if lower == upper || below.range_end != above.range_start {
            return Err(format!(
                "shard {:?} does not begin where {:?} ends",
                upper.0, lower.0
            ));
        }
        let reserved = |s: &ShardId| self.is_being_merged(*s) || self.is_being_split(*s);
        if let Some(shard) = [lower, upper].into_iter().find(reserved) {
            return Err(format!("shard {:?} is being split or merged", shard.0));
        }
        // I-L11, which a merge keeps (I-L13 b).
        let nodes = self.nodes_there();
        let shards = self.namespaces.get(&ns).map_or(0, |m| m.shards.len());
        let shards = u32::try_from(shards).unwrap_or(u32::MAX);
        if !leaves_enough(&ShardTopologyConfig::default(), shards, nodes) {
            return Err(format!(
                "one shard less than {shards} is too few for {nodes} nodes (I-L11)"
            ));
        }
        Ok(ns)
    }

    /// `PrepareMerge`: the response, and whether anything was reserved. The
    /// same command again gets the same number.
    pub(super) fn prepare_merge(
        &mut self,
        lower: ShardId,
        upper: ShardId,
    ) -> (ControlResponse, bool) {
        let there = self.prepared_merges.get(&lower.0);
        if let Some(there) = there.filter(|p| p.upper == upper) {
            let number = there.number;
            return (ControlResponse::MergePrepared { number }, false);
        }
        if self.maintenance.has(lower) || self.maintenance.has(upper) {
            return refuse(super::maintenance::IN_MAINTENANCE.into());
        }
        let namespace_id = match self.may_merge(lower, upper) {
            Ok(ns) => ns,
            Err(reason) => return refuse(reason),
        };
        let index = |id| openraft::log_id::RaftLogId::index(id);
        let number = self.last_applied_log.as_ref().map_or(0, index);
        let merge = PreparedMerge {
            number,
            namespace_id,
            lower,
            upper,
        };
        self.prepared_merges.insert(lower.0, merge);
        (ControlResponse::MergePrepared { number }, true)
    }

    /// `AbandonMerge`: whether it ended a reservation.
    pub(super) fn abandon_merge(&mut self, number: u64, lower: ShardId) -> bool {
        let there = self.prepared_merges.get(&lower.0);
        let ends = there.is_some_and(|p| p.number == number);
        if ends {
            self.prepared_merges.remove(&lower.0);
        }
        ends
    }

    /// `RecordMerge`, returning the response and whether the map changed. Only
    /// what is reserved is recorded. One that is in the map already is
    /// recorded again, and nothing happens.
    pub(super) fn record_merge(
        &mut self,
        number: u64,
        lower: ShardId,
        upper: ShardId,
    ) -> (ControlResponse, bool) {
        if self.merged_to(lower) == Some(upper) {
            return (ControlResponse::Applied, false);
        }
        let reserved = self.prepared_merges.get(&lower.0);
        let merge = reserved.filter(|p| p.number == number && p.upper == upper);
        let Some(merge) = merge.cloned() else {
            return refuse(format!(
                "the merge of shard {:?} into {:?} is not prepared",
                lower.0, upper.0
            ));
        };
        let map = self.namespaces.get_mut(&merge.namespace_id);
        let taken = map.and_then(|map| {
            let at = map.shards.iter().position(|s| s.shard_id == lower)?;
            let above = map.shards.iter().position(|s| s.shard_id == upper)?;
            map.shards[above].range_start = map.shards[at].range_start;
            map.version += 1;
            Some(map.shards.remove(at))
        });
        let Some(record) = taken else {
            return refuse(format!("shard {:?} is in no map", lower.0));
        };
        self.prepared_merges.remove(&lower.0);
        let merged = MergedShard {
            namespace_id: merge.namespace_id,
            into: upper,
            record,
        };
        self.merged_shards.insert(lower.0, merged);
        (ControlResponse::Applied, true)
    }
}

impl ControlStateMachine {
    /// The reserved merge that `lower` gives itself away in.
    pub(crate) async fn prepared_merge(&self, lower: ShardId) -> Option<PreparedMerge> {
        let inner = self.inner.read().await;
        inner.prepared_merges.get(&lower.0).cloned()
    }

    /// The reserved merge that `upper` takes something in.
    pub(crate) async fn merge_into(&self, upper: ShardId) -> Option<PreparedMerge> {
        let inner = self.inner.read().await;
        let mut merges = inner.prepared_merges.values();
        merges.find(|p| p.upper == upper).cloned()
    }

    /// The shards that `upper` has taken.
    pub(crate) async fn merged_into(&self, upper: ShardId) -> Vec<ShardId> {
        let inner = self.inner.read().await;
        let merged = inner.merged_shards.values().filter(|m| m.into == upper);
        merged.map(|m| m.record.shard_id).collect()
    }

    /// The range that the map gives `shard`.
    pub(crate) async fn mapped_range(&self, shard: ShardId) -> Option<([u8; 32], [u8; 32])> {
        let inner = self.inner.read().await;
        let record = inner.shard_record(shard)?;
        Some((record.range_start, record.range_end))
    }

    /// Whether the range of `shard` is above that of `other`.
    pub(crate) async fn is_above(&self, shard: ShardId, other: ShardId) -> bool {
        let inner = self.inner.read().await;
        let start = |id| inner.shard_record(id).map(|s| s.range_start);
        start(shard) > start(other)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::commands::{NamespaceFidelity, ShardRecord};
    use super::super::store::ApplyHook;
    use super::*;
    use kiseki_common::ids::{NodeId, OrgId};
    use kiseki_control::shard_topology::NamespaceShardMapStore;
    use openraft::storage::{RaftSnapshotBuilder, RaftStateMachine};
    use std::sync::{Arc, Mutex};

    const TENANT: OrgId = OrgId(uuid::Uuid::nil());

    pub(in super::super) fn sid(n: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(n))
    }

    pub(in super::super) fn key(first: u8) -> [u8; 32] {
        let mut key = [0; 32];
        key[0] = first;
        key
    }

    /// Namespace `name` with a shard for each id, from key 0x00 on in steps of
    /// 0x20.
    pub(in super::super) fn create(name: &str, ids: &[u128]) -> ControlCommand {
        let shards = (0u8..).zip(ids).map(|(at, id)| ShardRecord {
            shard_id: sid(*id),
            range_start: key(at * 0x20),
            range_end: key((at + 1) * 0x20),
            leader_node: NodeId(1),
            members: vec![],
        });
        ControlCommand::CreateNamespace {
            namespace_id: name.into(),
            tenant_id: TENANT,
            shards: shards.collect(),
            fidelity: NamespaceFidelity::default(),
        }
    }

    /// The cluster has the nodes 1 to `n`.
    pub(in super::super) fn with_nodes(sm: &mut StateMachineInner, n: u64) {
        let ids: std::collections::BTreeSet<u64> = (1..=n).collect();
        let members = openraft::Membership::new_with_defaults(vec![ids.clone()], ids);
        sm.last_membership = openraft::StoredMembership::new(None, members);
    }

    /// One node and two namespaces.
    pub(in super::super) fn mapped() -> StateMachineInner {
        let mut sm = StateMachineInner::new();
        with_nodes(&mut sm, 1);
        sm.apply_outcome(&create("ns", &[10, 11, 12]));
        sm.apply_outcome(&create("other", &[20, 21]));
        sm
    }

    pub(in super::super) fn split(
        source: u128,
        new: u128,
        midpoint: [u8; 32],
    ) -> [ControlCommand; 2] {
        let (source_shard_id, new_shard_id) = (sid(source), sid(new));
        let prepare = ControlCommand::PrepareSplit {
            namespace_id: "ns".into(),
            source_shard_id,
            new_shard_id,
            midpoint,
            new_leader: NodeId(1),
            new_members: vec![NodeId(1)],
        };
        let record = ControlCommand::RecordSplit {
            namespace_id: "ns".into(),
            source_shard_id,
            new_shard_id,
            midpoint,
            new_leader: NodeId(1),
            new_members: vec![NodeId(1)],
        };
        [prepare, record]
    }

    fn state(sm: &StateMachineInner) -> String {
        let maps: std::collections::BTreeMap<_, _> = sm.namespaces.iter().collect();
        let reserved = (&sm.prepared_splits, &sm.prepared_merges);
        let gone = (&sm.merged_shards, &sm.closed_shards);
        format!("{maps:?} {reserved:?} {gone:?}")
    }

    pub(in super::super) fn unchanged(sm: &mut StateMachineInner, cmd: &ControlCommand) {
        let before = state(sm);
        let (r, dispatch) = sm.apply_outcome(cmd);
        let refused = matches!(
            r,
            ControlResponse::MergeRejected { .. } | ControlResponse::SplitRejected { .. }
        );
        assert!(refused && !dispatch, "{cmd}: {r}");
        assert_eq!(state(sm), before, "{cmd}");
    }

    pub(in super::super) fn reserved(
        sm: &mut StateMachineInner,
        lower: u128,
        upper: u128,
    ) -> PreparedMerge {
        let (r, _) = sm.prepare_merge(sid(lower), sid(upper));
        assert!(matches!(r, ControlResponse::MergePrepared { .. }), "{r}");
        sm.prepared_merges[&sid(lower).0].clone()
    }

    /// The upper shard gets the range, and the lower one leaves the map for
    /// the list. Nothing else is promised either of them meanwhile, and a
    /// merge that was not reserved is not recorded.
    #[test]
    fn a_reserved_merge_moves_the_range_up() {
        let mut sm = mapped();
        let merge = PreparedMerge {
            number: 0,
            namespace_id: "ns".into(),
            lower: sid(10),
            upper: sid(11),
        };
        unchanged(&mut sm, &merge.record());
        assert_eq!(reserved(&mut sm, 10, 11), merge);
        assert!(!sm.prepare_merge(sid(10), sid(11)).1, "a repetition");
        for (lower, upper) in [(10, 12), (11, 12)] {
            let cmd = ControlCommand::PrepareMerge {
                lower_shard_id: sid(lower),
                upper_shard_id: sid(upper),
            };
            unchanged(&mut sm, &cmd);
        }
        unchanged(&mut sm, &split(10, 30, key(0x10))[0]);
        unchanged(&mut sm, &split(11, 30, key(0x30))[0]);
        let other = |number, upper| ControlCommand::RecordMerge {
            number,
            lower_shard_id: sid(10),
            upper_shard_id: sid(upper),
        };
        unchanged(&mut sm, &other(0, 12));
        unchanged(&mut sm, &other(1, 11));

        assert_eq!(
            sm.apply_outcome(&merge.record()),
            (ControlResponse::Applied, true)
        );
        let map = &sm.namespaces["ns"];
        let ranges = map
            .shards
            .iter()
            .map(|s| (s.shard_id, s.range_start, s.range_end));
        let want = [
            (sid(11), key(0), key(0x40)),
            (sid(12), key(0x40), key(0x60)),
        ];
        assert!(ranges.eq(want), "{map:?}");
        assert_eq!((map.version, sm.prepared_merges.len()), (2, 0));
        assert_eq!(sm.owner_of(sid(10)), ShardOwner::Merged(sid(11)));

        let after = state(&sm);
        assert_eq!(
            sm.apply_outcome(&merge.record()),
            (ControlResponse::Applied, false)
        );
        assert_eq!(state(&sm), after, "it changes the map once");
    }

    /// The id of a merged shard is not free, and nothing is done with it.
    #[test]
    fn a_merged_shard_is_not_used_again() {
        let mut sm = mapped();
        let merge = reserved(&mut sm, 10, 11);
        sm.apply_outcome(&merge.record());
        assert!(!sm.is_new(sid(10)));
        unchanged(&mut sm, &split(10, 30, key(0x10))[0]);
        unchanged(&mut sm, &split(11, 10, key(0x20))[0]);
        unchanged(&mut sm, &create("third", &[10]));
        for (lower, upper) in [(10, 11), (10, 12), (11, 10)] {
            let cmd = ControlCommand::PrepareMerge {
                lower_shard_id: sid(lower),
                upper_shard_id: sid(upper),
            };
            unchanged(&mut sm, &cmd);
        }
        // The one that took it goes on as any other.
        let [prepare, record] = split(11, 30, key(0x20));
        assert!(sm.apply_outcome(&prepare).1 && sm.apply_outcome(&record).1);
    }

    #[test]
    fn only_neighbours_of_one_map_are_merged() {
        let mut sm = mapped();
        let split_first = split(12, 30, key(0x50))[0].clone();
        assert!(sm.apply_outcome(&split_first).1);
        // Not the right way round, not adjacent, itself, in two maps (one that
        // ends where the other begins), unknown, and one that is being split.
        for (lower, upper) in [(11, 10), (10, 12), (10, 10), (10, 21), (10, 99), (11, 12)] {
            let cmd = ControlCommand::PrepareMerge {
                lower_shard_id: sid(lower),
                upper_shard_id: sid(upper),
            };
            unchanged(&mut sm, &cmd);
        }
    }

    /// `I-L11`: at the floor of 1.5 and one below it, and at the cap.
    #[test]
    fn what_a_merge_leaves_is_enough() {
        let enough = |shards, nodes| leaves_enough(&ShardTopologyConfig::default(), shards, nodes);
        assert!(enough(7, 4));
        assert!(!enough(6, 4));
        assert!(!enough(5, 3));
        assert!(!enough(64, 1000));
        assert!(enough(65, 1000));
        assert!(!enough(5, 0), "no nodes are known");
    }

    /// I-L11: a merge leaves the namespace enough shards for the nodes. One
    /// that was evicted does not count.
    #[test]
    fn a_merge_keeps_the_ratio_floor() {
        let mut sm = mapped();
        with_nodes(&mut sm, 2);
        let cmd = ControlCommand::PrepareMerge {
            lower_shard_id: sid(10),
            upper_shard_id: sid(11),
        };
        unchanged(&mut sm, &cmd); // two shards for two nodes
        sm.evicted_nodes.insert(NodeId(2));
        assert!(sm.apply_outcome(&cmd).1);
    }

    #[test]
    fn an_abandoned_merge_frees_both_shards() {
        let mut sm = mapped();
        let merge = reserved(&mut sm, 10, 11);
        let later = PreparedMerge {
            number: merge.number + 1,
            ..merge.clone()
        };
        assert!(!sm.apply_outcome(&later.abandon()).1, "another merge's end");
        assert_eq!(sm.prepared_merges.len(), 1);
        assert!(sm.apply_outcome(&merge.abandon()).1);
        unchanged(&mut sm, &merge.record());
        assert!(sm.apply_outcome(&split(10, 30, key(0x10))[0]).1);
        assert!(sm.apply_outcome(&split(11, 31, key(0x30))[0]).1);
    }

    /// A node that learns of a merge by snapshot only opens the merged shard
    /// too, as the kind it is, and every map says the same.
    #[tokio::test]
    async fn a_snapshot_opens_merged_shards_and_carries_what_is_reserved() {
        #[derive(Default)]
        struct Opened(Mutex<Vec<String>>);
        impl ApplyHook for Opened {
            fn on_create_namespace(&self, _: &str, _: OrgId, shard: ShardId, _: NodeId) {
                let call = format!("create {}", shard.0.as_u128());
                self.0.lock().unwrap().push(call);
            }
            fn on_prepare_split(&self, parent: ShardId, new: ShardId) {
                let call = format!("{} of {}", new.0.as_u128(), parent.0.as_u128());
                self.0.lock().unwrap().push(call);
            }
        }

        let live = Arc::new(NamespaceShardMapStore::new());
        let mut leader = ControlStateMachine::new().with_shard_map(Arc::clone(&live));
        with_nodes(&mut *leader.inner.write().await, 1);
        let [prepare, record] = split(10, 9, key(0x10));
        for cmd in [create("ns", &[10, 11, 12, 13]), prepare, record] {
            leader.apply_for_tests(&cmd).await;
            ControlStateMachine::hydrate_shard_map(&live, &cmd);
        }
        // 10 into 9, 9 into 11: a merged shard that a merged one was split
        // from.
        for (lower, upper) in [(10, 9), (9, 11)] {
            let merge = reserved(&mut *leader.inner.write().await, lower, upper);
            leader.apply_for_tests(&merge.record()).await;
            ControlStateMachine::hydrate_shard_map(&live, &merge.record());
        }
        let last = reserved(&mut *leader.inner.write().await, 11, 12);
        let snap = leader.build_snapshot().await.unwrap();

        let hook = Arc::new(Opened::default());
        let map = Arc::new(NamespaceShardMapStore::new());
        let follower = ControlStateMachine::with_apply_hook(hook.clone());
        let mut follower = follower.with_shard_map(Arc::clone(&map));
        let installed = follower.install_snapshot(&snap.meta, snap.snapshot);
        installed.await.unwrap();
        let mut opened = hook.0.lock().unwrap().clone();
        assert_eq!(opened.pop().as_deref(), Some("9 of 10"), "after its parent");
        opened.sort();
        assert_eq!(opened, ["create 10", "create 11", "create 12", "create 13"]);
        assert_eq!(follower.merge_into(sid(12)).await, Some(last));
        assert_eq!(
            follower.split_owner(sid(9)).await,
            ShardOwner::Merged(sid(11))
        );
        assert_eq!(follower.merged_into(sid(9)).await, [sid(10)]);
        // Each of them can have a voter on a node that drains.
        let mut all = follower.shards_and_splits().await.0;
        all.sort_by_key(|s| s.0);
        assert_eq!(all, [9, 10, 11, 12, 13].map(sid));
        let shards = |map: &NamespaceShardMapStore| format!("{:?}", map.get("ns", TENANT));
        assert_eq!(shards(&map), shards(&live));
        assert_eq!(map.shard_count("ns"), Some(3));
    }
}
