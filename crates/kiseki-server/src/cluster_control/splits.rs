//! I-L17: what the control plane does for a split (ADR-033 §3a, steps 1 and 6).
//!
//! It reserves a split, and later it changes the map. Whether the split is
//! carried out is decided between the two, in the log of the shard that is
//! split. So nothing here may refuse the map change once a split is reserved.

use kiseki_common::ids::{NodeId, ShardId};
use serde::{Deserialize, Serialize};

use super::commands::ControlCommand;
use super::state_machine::{
    ControlSnapshot, ShardOwner, ShardSnapshot, StateMachineInner, BOOTSTRAP_SHARD,
};
use super::types::{ControlResponse, CONTROL_RAFT_GROUP_ID};

/// The Raft groups that are in no namespace's map. A shard with such an id
/// would take the group's place on every node.
const OWN_GROUPS: [ShardId; 5] = [
    BOOTSTRAP_SHARD,
    CONTROL_RAFT_GROUP_ID,
    kiseki_audit::raft::openraft_store::AUDIT_RAFT_GROUP_ID,
    kiseki_keymanager::raft::openraft_store::KEYMANAGER_RAFT_GROUP_ID,
    kiseki_keymanager::raft::openraft_store::TENANT_KEY_RAFT_GROUP_ID,
];

/// A split that is reserved, and neither recorded nor given up.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PreparedSplit {
    /// The control-plane log index of the reservation. A later split of the
    /// shard has a higher one.
    pub number: u64,
    /// Whose map has the shard.
    pub namespace_id: String,
    /// The shard that is split.
    pub source: ShardId,
    /// The one it makes.
    pub new: ShardId,
    /// The first key of the new one.
    pub midpoint: [u8; 32],
    /// Where the new one is led from.
    pub leader: NodeId,
    /// The new one's voters.
    pub members: Vec<NodeId>,
}

impl PreparedSplit {
    /// The command that reserves it.
    #[cfg(test)]
    pub(crate) fn prepare(&self) -> ControlCommand {
        ControlCommand::PrepareSplit {
            namespace_id: self.namespace_id.clone(),
            source_shard_id: self.source,
            new_shard_id: self.new,
            midpoint: self.midpoint,
            new_leader: self.leader,
            new_members: self.members.clone(),
        }
    }

    /// The command that ends it in the map.
    #[must_use]
    pub fn record(&self) -> ControlCommand {
        ControlCommand::RecordSplit {
            namespace_id: self.namespace_id.clone(),
            source_shard_id: self.source,
            new_shard_id: self.new,
            midpoint: self.midpoint,
            new_leader: self.leader,
            new_members: self.members.clone(),
        }
    }
}

/// The shards that a split made or is to make, each with the shard it comes
/// from and its voters, and none before that shard.
pub(super) fn children(snap: &ControlSnapshot) -> Vec<(ShardId, ShardId, Vec<NodeId>)> {
    let mapped = snap.namespaces.values().flat_map(|ns| &ns.shards);
    let made = mapped.chain(snap.merged_shards.values().map(|m| &m.record));
    let made = made.filter_map(|s| Some((s.split_from?, s.shard_id, s.members.clone())));
    let prepared = snap.prepared_splits.values();
    let prepared = prepared.map(|p| (p.source, p.new, p.members.clone()));
    let mut left: Vec<_> = made.chain(prepared).collect();
    let mut ordered = Vec::new();
    while !left.is_empty() {
        let waiting: Vec<ShardId> = left.iter().map(|c| c.1).collect();
        let (ready, rest) = left.into_iter().partition(|c| !waiting.contains(&c.0));
        left = rest;
        if Vec::is_empty(&ready) {
            break; // No shard comes from itself.
        }
        ordered.extend(ready);
    }
    ordered
}

/// The fields of a `PrepareSplit` or a `RecordSplit`.
fn asked(cmd: &ControlCommand) -> PreparedSplit {
    let (ControlCommand::PrepareSplit {
        namespace_id,
        source_shard_id,
        new_shard_id,
        midpoint,
        new_leader,
        new_members,
    }
    | ControlCommand::RecordSplit {
        namespace_id,
        source_shard_id,
        new_shard_id,
        midpoint,
        new_leader,
        new_members,
    }) = cmd
    else {
        unreachable!("a split's command")
    };
    PreparedSplit {
        number: 0,
        namespace_id: namespace_id.clone(),
        source: *source_shard_id,
        new: *new_shard_id,
        midpoint: *midpoint,
        leader: *new_leader,
        members: new_members.clone(),
    }
}

fn refuse(reason: String) -> (ControlResponse, bool) {
    (ControlResponse::SplitRejected { reason }, false)
}

impl StateMachineInner {
    /// `PrepareSplit`: the response, and whether the hook fires. The same
    /// command again gets the same number.
    pub(super) fn prepare_split(&mut self, cmd: &ControlCommand) -> (ControlResponse, bool) {
        let mut split = asked(cmd);
        if let Some(there) = self.prepared_splits.get(&split.source.0) {
            split.number = there.number;
            if *there == split {
                let number = there.number;
                return (ControlResponse::SplitPrepared { number }, false);
            }
            return refuse(format!("shard {:?} is being split", split.source.0));
        }
        if !self.is_new(split.new) {
            return refuse(format!("shard {:?} already exists", split.new.0));
        }
        if self.maintenance.has(split.source) {
            return refuse(super::maintenance::IN_MAINTENANCE.into());
        }
        let evicted = split.members.iter().find(|m| self.is_evicted(**m));
        match self.may_split(&split) {
            Err(reason) => refuse(reason),
            Ok(_) if split.members.is_empty() => refuse("the new shard has no members".into()),
            Ok(_) if evicted.is_some() => refuse("a member of the new shard is evicted".into()),
            Ok(_) => {
                let index = |id| openraft::log_id::RaftLogId::index(id);
                split.number = self.last_applied_log.as_ref().map_or(0, index);
                let number = split.number;
                self.prepared_splits.insert(split.source.0, split);
                (ControlResponse::SplitPrepared { number }, true)
            }
        }
    }

    /// `AbandonSplit`: whether it ended a reservation.
    pub(super) fn abandon_split(&mut self, source: ShardId, new: ShardId) -> bool {
        let there = self.prepared_splits.get(&source.0);
        let ends = there.is_some_and(|p| p.new == new);
        if ends {
            self.prepared_splits.remove(&source.0);
            self.given_up_shards.insert(new.0);
        }
        ends
    }

    /// Whether `shard` is or was to be made by a split. Such an id is used
    /// once: every command about it is then about the same split, also one
    /// that comes late or twice.
    pub(super) fn is_of_a_split(&self, shard: ShardId) -> bool {
        let mut splits = self.prepared_splits.values();
        self.given_up_shards.contains(&shard.0) || splits.any(|p| p.new == shard)
    }

    /// Whether nothing has the id `shard`, or had it.
    pub(super) fn is_new(&self, shard: ShardId) -> bool {
        !OWN_GROUPS.contains(&shard)
            && self.shard_record(shard).is_none()
            && !self.is_of_a_split(shard)
            && !self.is_merged(shard)
    }

    /// Whether `shard` was merged into another one.
    pub(super) fn is_merged(&self, shard: ShardId) -> bool {
        self.merged_to(shard).is_some()
    }

    fn is_evicted(&self, node: NodeId) -> bool {
        self.evicted_nodes.contains(&node)
    }

    /// The namespace and the record of the source, if a split may be made of it
    /// (D41 architect verdict, 2026-12-21). Deterministic on every replica;
    /// the first failing check decides:
    /// 1. the source must be in exactly one map, and `namespace_id` must name
    ///    it: nothing would route to the upper half of another shard;
    /// 2. the source must not be in a merge;
    /// 3. the midpoint must be exactly `compute_midpoint` of the source
    ///    range (ADR-033 §3);
    /// 4. non-empty members must include the new leader.
    fn may_split(&self, split: &PreparedSplit) -> Result<ShardSnapshot, String> {
        let id = split.source.0;
        let named = match self.owner_of(split.source) {
            ShardOwner::Mapped(ns) => ns,
            ShardOwner::Bootstrap => {
                return Err(format!("source shard {id:?} is in no namespace's map"))
            }
            ShardOwner::Merged(into) => {
                return Err(format!("source shard {id:?} was merged into {:?}", into.0))
            }
            ShardOwner::Unknown => return Err(format!("unknown source shard {id:?}")),
            ShardOwner::Ambiguous => {
                return Err(format!("source shard {id:?} is in more than one map"))
            }
        };
        if split.namespace_id != named {
            return Err(format!(
                "source shard {id:?} belongs to {named:?}, not {:?}",
                split.namespace_id
            ));
        }
        let Some(source) = self.shard_record(split.source) else {
            return Err(format!("unknown source shard {id:?}"));
        };
        if self.is_being_merged(split.source) {
            return Err(format!("source shard {id:?} is being merged"));
        }
        if source.midpoint() != Some(split.midpoint) {
            return Err(format!(
                "the midpoint is not the source shard {id:?}'s midpoint"
            ));
        }
        if !split.members.is_empty() && !split.members.contains(&split.leader) {
            return Err(format!(
                "the new shard's members omit its leader, node {}",
                split.leader.0
            ));
        }
        Ok(source.clone())
    }

    /// `RecordSplit`, returning the response and whether the map changed. It
    /// is recorded as it was reserved. A split that is in the map already is
    /// recorded again, and nothing happens.
    pub(super) fn apply_split(&mut self, cmd: &ControlCommand) -> (ControlResponse, bool) {
        let mut split = asked(cmd);
        let recorded = ControlResponse::SplitRecorded {
            new_shard_id: split.new,
        };
        if let Some(existing) = self.shard_record(split.new) {
            let exact_retry = existing.range_start == split.midpoint
                && existing.leader_node == split.leader
                && existing.members == split.members
                && existing.split_from == Some(split.source);
            if exact_retry {
                return (recorded, false);
            }
            return refuse(format!("shard {:?} already exists", split.new.0));
        }
        let source = match self.may_split(&split) {
            Ok(source) => source,
            Err(reason) => return refuse(reason),
        };
        let prepared = self.prepared_splits.get(&split.source.0);
        split.number = prepared.map_or(0, |p| p.number);
        let map = self.namespaces.get_mut(&split.namespace_id);
        let (true, Some(map)) = (prepared == Some(&split), map) else {
            return refuse(format!(
                "this split of shard {:?} is not prepared",
                split.source.0
            ));
        };
        self.prepared_splits.remove(&split.source.0);
        for s in &mut map.shards {
            if s.shard_id == split.source {
                s.range_end = split.midpoint;
            }
        }
        map.shards.push(ShardSnapshot {
            shard_id: split.new,
            range_start: split.midpoint,
            range_end: source.range_end,
            leader_node: split.leader,
            members: split.members,
            split_from: Some(split.source),
        });
        map.shards.sort_by_key(|s| s.range_start);
        map.version += 1;
        (recorded, true)
    }
}
