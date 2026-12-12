#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Recording `RaftMembershipAdapter` for the ADR-035 drain scenarios.
//!
//! Why this exists: the drain BDD steps used to perform the drain *inside
//! their own `Then`* — each called `DrainOrchestrator::record_voter_replaced`
//! in a loop and then asserted the state that loop had just produced. Those
//! assertions could not fail, whatever the orchestrator did, because nothing
//! the orchestrator does was on the path between the action and the check.
//!
//! `DrainOrchestrator::execute_drain` already drives a real protocol
//! (`resync_from_raft` → `request_drain` → `add_learner` + `replace_voter`
//! per shard → `record_voter_replaced` → auto-evict). It needs an adapter.
//! `kiseki-control` has one, but it is a private `#[cfg(test)]` fixture in
//! `node_lifecycle.rs`, so the acceptance crate cannot reach it — hence this
//! one, which additionally *records* every call so a `Then` can assert on
//! what the orchestrator actually did.
//!
//! The membership mutation is real: `replace_voter` removes one occurrence of
//! the target and adds the replacement, so `voter_ids()` afterwards reflects
//! the change. An adapter that recorded calls without mutating would let a
//! broken orchestrator still show a drained voter set.

use kiseki_common::ids::NodeId;
use kiseki_common::raft_adapter::{MembershipFuture, RaftMembershipAdapter};

/// One membership operation the orchestrator asked for, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MembershipCall {
    /// `add_learner(replacement)`
    AddLearner(NodeId),
    /// `replace_voter(target, replacement)`
    ReplaceVoter { target: NodeId, replacement: NodeId },
}

/// Records what the drain orchestrator drove, and models the voter set.
#[derive(Debug, Default)]
pub struct RecordingMembershipAdapter {
    /// Current voter slots. A node appearing N times holds N slots, which
    /// is the shape `resync_from_raft` expects.
    pub voters: Vec<NodeId>,
    /// Every call, in the order the orchestrator made it.
    pub calls: Vec<MembershipCall>,
}

impl RecordingMembershipAdapter {
    /// One voter slot per node.
    pub fn with_voters(voters: impl IntoIterator<Item = NodeId>) -> Self {
        Self {
            voters: voters.into_iter().collect(),
            calls: Vec::new(),
        }
    }

    /// How many times `replace_voter` was asked to hand a slot from
    /// `target` to `replacement`.
    pub fn replacements_from_to(&self, target: NodeId, replacement: NodeId) -> usize {
        self.calls
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    MembershipCall::ReplaceVoter { target: t, replacement: r }
                        if *t == target && *r == replacement
                )
            })
            .count()
    }

    /// `true` when the node holds no voter slot in the current membership.
    pub fn is_fully_removed(&self, target: NodeId) -> bool {
        !self.voters.contains(&target)
    }

    /// I-N3 ordering: a learner must be added before the voter it will
    /// replace is swapped out, for every replacement.
    pub fn learner_always_precedes_replacement(&self) -> bool {
        let mut pending_learner = false;
        for call in &self.calls {
            match call {
                MembershipCall::AddLearner(_) => pending_learner = true,
                MembershipCall::ReplaceVoter { .. } => {
                    if !pending_learner {
                        return false;
                    }
                    pending_learner = false;
                }
            }
        }
        true
    }
}

impl RaftMembershipAdapter for RecordingMembershipAdapter {
    fn add_learner(&mut self, replacement: NodeId) -> MembershipFuture<'_, ()> {
        self.calls.push(MembershipCall::AddLearner(replacement));
        Box::pin(async { Ok(()) })
    }

    fn replace_voter(&mut self, target: NodeId, replacement: NodeId) -> MembershipFuture<'_, ()> {
        self.calls.push(MembershipCall::ReplaceVoter {
            target,
            replacement,
        });
        // Promote-then-remove (ADR-035 §3 phase 2): the replacement joins
        // before the target's slot goes away, so the voter count never dips.
        if let Some(pos) = self.voters.iter().position(|v| *v == target) {
            self.voters.push(replacement);
            self.voters.remove(pos);
        }
        Box::pin(async { Ok(()) })
    }

    fn voter_ids(&self) -> MembershipFuture<'_, Vec<NodeId>> {
        let voters = self.voters.clone();
        Box::pin(async move { Ok(voters) })
    }
}
