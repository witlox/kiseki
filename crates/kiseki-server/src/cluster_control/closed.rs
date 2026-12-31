//! The merged shards whose logs are gone (ADR-034 §2b).
//!
//! A shard that was merged into another one stays open while somebody may need its log. When no
//! node does any more, `CloseMerged` takes it from the list of merged shards. What it leaves is
//! a record here, and with the shard logs ([`ClosedShard`]). Its id is never used again.

use kiseki_common::ids::ShardId;
use kiseki_log::counts::ClosedShard;
use serde::{Deserialize, Serialize};

use super::merges::MergedShard;
use super::state_machine::{ControlStateMachine, StateMachineInner};
use super::types::ControlResponse;

/// A merged shard whose log is gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedMerge {
    /// What it was until then.
    pub was: MergedShard,
    /// What answers in its place.
    pub left: ClosedShard,
}

impl StateMachineInner {
    /// `CloseMerged`: the response, and whether the shard was closed now. Once closed, it is
    /// closed again, and nothing happens.
    pub(super) fn close_merged(
        &mut self,
        shard: ShardId,
        left: &ClosedShard,
    ) -> (ControlResponse, bool) {
        if self.closed_shards.contains_key(&shard.0) {
            return (ControlResponse::Applied, false);
        }
        let merged = self.merged_shards.get(&shard.0);
        let Some(was) = merged.filter(|m| left.counts_in() == Some(m.into)) else {
            let reason = format!("shard {:?} was not merged into that one", shard.0);
            return (ControlResponse::MergeRejected { reason }, false);
        };
        let (was, left) = (was.clone(), left.clone());
        self.merged_shards.remove(&shard.0);
        self.shard_disks.remove(&shard.0);
        self.maintenance.shards.remove(&shard.0);
        self.closed_shards
            .insert(shard.0, ClosedMerge { was, left });
        (ControlResponse::Applied, true)
    }

    /// The shard that `shard` was merged into, whether its log is still there or not.
    pub(super) fn merged_to(&self, shard: ShardId) -> Option<ShardId> {
        let closed = || self.closed_shards.get(&shard.0).map(|c| &c.was);
        let merged = self.merged_shards.get(&shard.0).or_else(closed);
        merged.map(|m| m.into)
    }
}

impl ControlStateMachine {
    /// The merged shards whose logs are still there.
    pub(crate) async fn merged_shards(&self) -> Vec<MergedShard> {
        let inner = self.inner.read().await;
        inner.merged_shards.values().cloned().collect()
    }

    /// The ids of the merged shards whose logs are gone.
    pub(crate) async fn closed_shards(&self) -> std::collections::BTreeSet<uuid::Uuid> {
        let inner = self.inner.read().await;
        inner.closed_shards.keys().copied().collect()
    }

    #[cfg(test)]
    pub(crate) async fn closed_for_tests(&self, shard: ShardId) {
        let into = ShardId(uuid::Uuid::from_u128(1));
        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::nil());
        let record = super::state_machine::ShardSnapshot {
            shard_id: shard,
            range_start: [0; 32],
            range_end: [0; 32],
            leader_node: kiseki_common::ids::NodeId(1),
            members: vec![],
            split_from: None,
        };
        let was = MergedShard {
            namespace_id: "ns".into(),
            into,
            record,
        };
        let left = ClosedShard {
            tenant,
            gave_to: vec![into],
        };
        let mut inner = self.inner.write().await;
        let closed = ClosedMerge { was, left };
        inner.closed_shards.insert(shard.0, closed);
    }
}

#[cfg(test)]
mod tests;
