//! The pipeline of a tenant (ADR-009 §7): somebody outside fetches its records, and says up to
//! where it has them. Until then none of them leaves the log.
//!
//! What is confirmed of a node is everything that ended before a time. That is only true if
//! nothing came in between that is from before that time, so whoever confirms says of which list
//! it speaks.

use kiseki_common::ids::{CompositionId, NodeId, OrgId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Ledger, OfNode, OfTenant};
use crate::operations::ship::Stored;

/// A tenant has one, or had one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Pipeline {
    on: bool,
    /// How often it was turned on. What was confirmed to an earlier one does not count.
    generation: u64,
    last: Option<Confirmed>,
    /// The receiver has the events of the tenant's own stream up to this number.
    #[serde(default)]
    events: u64,
}

/// When somebody confirmed something, by the clock of the leader, and who.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirmed {
    /// When.
    pub at_ms: u64,
    /// The name in the certificate.
    pub by: String,
}

/// Everything of a tenant at `node` that ended before `to_ms`, as it was listed when the
/// node had `late`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpTo {
    /// Where.
    pub node: NodeId,
    /// Before that.
    pub to_ms: u64,
    /// How often something had come late from this node.
    pub late: u64,
}

/// What a tenant is told of its pipeline.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineOf {
    /// Whether it is on.
    pub on: bool,
    /// Which one it is.
    pub generation: u64,
    /// The last time that something was confirmed.
    pub last: Option<Confirmed>,
    /// Of each node, up to where. Those of which nothing is confirmed have 0.
    pub nodes: Vec<UpTo>,
}

/// What waits for a receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    /// Whose.
    pub tenant: OrgId,
    /// How much.
    pub bytes: u64,
    /// When the oldest of these records ended.
    pub since_ms: u64,
}

impl Pipeline {
    pub(super) const fn is_on(&self) -> bool {
        self.on
    }
}

impl OfNode {
    /// Something came that ended at `from_ms` or later. If that is before what the node had handed over
    /// completely, somebody may have read a list without it.
    pub(super) fn hear_of(&mut self, from_ms: Option<u64>, complete_to_ms: u64) {
        let Some(from_ms) = from_ms.filter(|from| *from < complete_to_ms) else {
            return;
        };
        self.late = self.late.saturating_add(1);
        for tenant in self.tenants.values_mut() {
            tenant.confirmed_ms = tenant.confirmed_ms.min(from_ms);
        }
    }
}

impl OfTenant {
    /// In its place by the time at which it ends.
    pub(super) fn insert(&mut self, stored: Stored) {
        let there = &self.segments;
        let at = there.partition_point(|s| s.ended_ms.1 <= stored.ended_ms.1);
        self.segments.insert(at, stored);
    }
}

impl Ledger {
    /// `tenant` has a pipeline from now on, or has none. A new one has nothing confirmed. `false`, and
    /// nothing is changed, if there was another one since `after`.
    pub(super) fn set_pipeline(&mut self, tenant: OrgId, on: bool, after: u64) -> bool {
        let pipeline = self.pipelines.entry(tenant.0).or_default();
        // The same command, once more.
        let is_done = on && pipeline.on && pipeline.generation == after.saturating_add(1);
        if pipeline.generation != after {
            return is_done;
        }
        if on && !pipeline.on {
            pipeline.generation = pipeline.generation.saturating_add(1);
            pipeline.last = None;
            pipeline.events = 0;
            let nodes = self.nodes.values_mut();
            for of in nodes.filter_map(|n| n.tenants.get_mut(&tenant.0)) {
                of.confirmed_ms = 0;
                of.given_up.clear();
            }
        }
        pipeline.on = on;
        true
    }

    pub(crate) fn has_receiver(&self, tenant: Uuid) -> bool {
        self.pipelines.get(&tenant).is_some_and(Pipeline::is_on)
    }

    /// Whether the tenant has a pipeline, and that is `generation`.
    pub(crate) fn is_pipeline(&self, tenant: OrgId, generation: u64) -> bool {
        let there = self.pipelines.get(&tenant.0);
        there.is_some_and(|p| p.on && p.generation == generation)
    }

    /// The tenants that have a pipeline.
    pub(crate) fn with_receiver(&self) -> impl Iterator<Item = OrgId> + '_ {
        let on = self.pipelines.iter().filter(|(_, p)| p.on);
        on.map(|(id, _)| OrgId(*id))
    }

    /// The receiver of the pipeline that there is has the events up to this number.
    pub(crate) fn events_confirmed(&self, tenant: Uuid) -> u64 {
        self.pipelines.get(&tenant).map_or(0, |p| p.events)
    }

    pub(crate) fn confirm_events(&mut self, tenant: OrgId, events: u64, by: &Confirmed) {
        if let Some(pipeline) = self.pipelines.get_mut(&tenant.0) {
            if pipeline.events < events {
                pipeline.events = events;
                pipeline.last = Some(by.clone());
            }
        }
    }

    /// For which nodes it holds what the receiver of the pipeline `generation` says, whether it is news
    /// or not. The second is `false` if nothing is.
    #[must_use]
    pub fn holds(&self, tenant: OrgId, generation: u64, of: &[UpTo]) -> (Vec<NodeId>, bool) {
        let holds = self.those_that_hold(tenant, generation, of);
        let has = |of: &UpTo| {
            let node = self.nodes.get(&of.node.0);
            let there = node.and_then(|n| n.tenants.get(&tenant.0));
            there.map_or(0, |t| t.confirmed_ms)
        };
        let is_news = holds.iter().any(|up_to| has(up_to) < up_to.to_ms);
        (holds.iter().map(|up_to| up_to.node).collect(), is_news)
    }

    fn those_that_hold(&self, tenant: OrgId, generation: u64, of: &[UpTo]) -> Vec<UpTo> {
        if !self.is_pipeline(tenant, generation) {
            return Vec::new();
        }
        let holds = of.iter().filter(|up_to| {
            let node = self.nodes.get(&up_to.node.0);
            node.is_some_and(|n| n.late == up_to.late && up_to.to_ms <= n.complete_to_ms)
        });
        holds.copied().collect()
    }

    /// The receiver of the pipeline `generation` has these. Gives [`Self::holds`].
    pub(crate) fn confirm(
        &mut self,
        tenant: OrgId,
        generation: u64,
        of: &[UpTo],
        by: &Confirmed,
    ) -> Vec<NodeId> {
        let (nodes, is_news) = self.holds(tenant, generation, of);
        for up_to in self.those_that_hold(tenant, generation, of) {
            if let Some(node) = self.nodes.get_mut(&up_to.node.0) {
                let tenant = node.tenants.entry(tenant.0).or_default();
                tenant.confirmed_ms = tenant.confirmed_ms.max(up_to.to_ms);
            }
        }
        if let Some(pipeline) = self.pipelines.get_mut(&tenant.0).filter(|_| is_news) {
            pipeline.last = Some(by.clone());
        }
        nodes
    }

    /// `false`, and nothing is changed, if `tenant` has no pipeline or no such segment there.
    pub(super) fn give_up(
        &mut self,
        tenant: OrgId,
        generation: u64,
        node: NodeId,
        segment: CompositionId,
    ) -> bool {
        if !self.is_pipeline(tenant, generation) {
            return false;
        }
        let node = self.nodes.get_mut(&node.0);
        let there = node.and_then(|n| n.tenants.get_mut(&tenant.0));
        let Some(there) = there.filter(|t| t.segments.iter().any(|s| s.object == segment)) else {
            return false;
        };
        there.given_up.insert(segment.0);
        true
    }

    /// Of each tenant with a pipeline for whose receiver something waits.
    #[must_use]
    pub fn waiting(&self) -> Vec<Waiting> {
        let on = self.pipelines.iter().filter(|(_, p)| p.on);
        let waiting = on.filter_map(|(id, _)| {
            let there = self.nodes.values().filter_map(|n| n.tenants.get(id));
            let waits = there.flat_map(|t| {
                let segments = t.segments.iter();
                segments.filter(|s| s.ended_ms.1 >= t.confirmed_ms)
            });
            let (mut bytes, mut since_ms) = (0_u64, None);
            for s in waits {
                bytes = bytes.saturating_add(s.bytes);
                since_ms = Some(since_ms.unwrap_or(u64::MAX).min(s.ended_ms.0));
            }
            let tenant = OrgId(*id);
            since_ms.map(|since_ms| Waiting {
                tenant,
                bytes,
                since_ms,
            })
        });
        waiting.collect()
    }

    /// What is known of the pipeline of `tenant`.
    #[must_use]
    pub fn pipeline(&self, tenant: OrgId) -> PipelineOf {
        let there = self.pipelines.get(&tenant.0).cloned().unwrap_or_default();
        let nodes = self.nodes.iter().map(|(id, node)| UpTo {
            node: NodeId(*id),
            to_ms: node.tenants.get(&tenant.0).map_or(0, |t| t.confirmed_ms),
            late: node.late,
        });
        PipelineOf {
            on: there.on,
            generation: there.generation,
            last: there.last,
            nodes: nodes.collect(),
        }
    }
}

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
