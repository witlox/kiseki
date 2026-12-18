//! #342 drain execution (ADR-035 §3, `I-N2`, `I-N3`).
//!
//! The control plane replicates which nodes are draining
//! (`ControlCommand::SetNodeDraining`, ADR-035 §2). Every node runs this
//! driver. For each shard it leads, it takes at most one membership step per
//! tick, chosen by [`plan`]:
//!
//! 1. A draining leader hands leadership to a healthy voter (`I-N2`).
//! 2. While the shard has fewer than RF healthy voters, a caught-up learner
//!    that is not draining is promoted (`I-N3` steps 2–4). Caught up is the
//!    verified `can_promote_caught_up_learner`.
//! 3. Once RF healthy voters exist, the draining voter is removed entirely
//!    (step 5). Removal never precedes promotion, so the shard never holds
//!    fewer than RF voters.
//! 4. A draining learner is removed.
//!
//! A shard whose voters are every node (the bootstrap shard) has no learner
//! to promote; step 3 removes the target once the rest hold RF.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use kiseki_control::node_drain_kernel::can_promote_caught_up_learner;
use kiseki_log::raft::MembershipView;
use kiseki_log::raft_shard_store::RaftShardStore;

/// Voters a shard keeps through a drain (ADR-026, `I-N3`).
pub(crate) const DRAIN_RF: usize = kiseki_control::shard_topology::SHARD_REPLICATION_FACTOR;

/// How often each node re-plans the shards it leads.
const DRAIN_TICK: Duration = Duration::from_millis(500);

/// One membership step for one shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrainStep {
    /// Nothing to do (not the leader, no draining member, or waiting for a
    /// learner to catch up).
    Idle,
    /// Hand leadership to this voter (`I-N2`).
    TransferLeader(u64),
    /// Promote this caught-up learner to voter (`I-N3`).
    Promote(u64),
    /// Remove this draining member entirely.
    Remove(u64),
}

/// The next step for one shard, from its leader's view (pure).
pub(crate) fn plan(view: &MembershipView, draining: &BTreeSet<u64>, rf: usize) -> DrainStep {
    if view.leader != Some(view.local) {
        return DrainStep::Idle;
    }
    let healthy: Vec<u64> = view
        .voters
        .iter()
        .copied()
        .filter(|v| !draining.contains(v))
        .collect();
    let draining_voters: Vec<u64> = view
        .voters
        .iter()
        .copied()
        .filter(|v| draining.contains(v))
        .collect();
    if draining_voters.is_empty() {
        // Voter slots are clear; drop any draining learner.
        return view
            .learners
            .iter()
            .copied()
            .find(|l| draining.contains(l))
            .map_or(DrainStep::Idle, DrainStep::Remove);
    }
    if draining.contains(&view.local) {
        return healthy
            .first()
            .copied()
            .map_or(DrainStep::Idle, DrainStep::TransferLeader);
    }
    if healthy.len() >= rf {
        return DrainStep::Remove(draining_voters[0]);
    }
    view.learners
        .iter()
        .copied()
        .filter(|l| !draining.contains(l))
        .find(|l| {
            let applied = view.matched.get(l).copied().unwrap_or(0);
            can_promote_caught_up_learner(applied, view.committed)
        })
        .map_or(DrainStep::Idle, DrainStep::Promote)
}

/// Run the driver on `store`'s runtime until the process exits.
pub(crate) fn spawn(store: Arc<RaftShardStore>) {
    let handle = store.raft_runtime_handle();
    handle.spawn(async move {
        loop {
            tokio::time::sleep(DRAIN_TICK).await;
            let draining = store.draining_nodes();
            if draining.is_empty() {
                continue;
            }
            for shard in store.shard_ids() {
                let Some(view) = store.membership_view(shard) else {
                    continue;
                };
                let step = plan(&view, &draining, DRAIN_RF);
                let res = match step {
                    DrainStep::Idle => continue,
                    DrainStep::TransferLeader(to) => store.transfer_leader(shard, to).await,
                    DrainStep::Promote(n) => store.promote_learner(shard, n).await,
                    DrainStep::Remove(n) => store.remove_member(shard, n).await,
                };
                match res {
                    Ok(()) => tracing::info!(shard_id = %shard.0, ?step, "drain step applied"),
                    Err(e) => {
                        tracing::warn!(shard_id = %shard.0, ?step, error = %e, "drain step failed");
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(
        local: u64,
        voters: &[u64],
        learners: &[u64],
        matched: &[(u64, u64)],
    ) -> MembershipView {
        MembershipView {
            local,
            leader: Some(local),
            voters: voters.iter().copied().collect(),
            learners: learners.iter().copied().collect(),
            matched: matched.iter().copied().collect(),
            committed: 10,
        }
    }

    fn set(ids: &[u64]) -> BTreeSet<u64> {
        ids.iter().copied().collect()
    }

    /// I-N3: promote before remove, and only a caught-up learner.
    #[test]
    fn a_draining_voter_is_replaced_by_a_caught_up_learner_before_removal() {
        let d = set(&[2]);
        // 3 voters, one draining: promote the caught-up learner 5, not 4.
        let v = view(1, &[1, 2, 3], &[4, 5], &[(4, 3), (5, 10)]);
        assert_eq!(plan(&v, &d, 3), DrainStep::Promote(5));
        // After promotion 3 healthy voters exist: now remove the target.
        let v = view(1, &[1, 2, 3, 5], &[4], &[(4, 3)]);
        assert_eq!(plan(&v, &d, 3), DrainStep::Remove(2));
        // No caught-up learner: wait, never drop below RF.
        let v = view(1, &[1, 2, 3], &[4], &[(4, 3)]);
        assert_eq!(plan(&v, &d, 3), DrainStep::Idle);
    }

    /// I-N2: a draining leader transfers leadership first.
    #[test]
    fn a_draining_leader_hands_off_first() {
        let v = view(2, &[1, 2, 3], &[4], &[(4, 10)]);
        assert_eq!(plan(&v, &set(&[2]), 3), DrainStep::TransferLeader(1));
    }

    /// A shard with every node voting drops the target once RF remain; a
    /// draining learner is removed; a follower does nothing.
    #[test]
    fn all_voter_shards_learners_and_followers() {
        let v = view(1, &[1, 2, 3, 4, 5, 6], &[], &[]);
        assert_eq!(plan(&v, &set(&[2]), 3), DrainStep::Remove(2));
        let v = view(1, &[1, 3, 4], &[2], &[]);
        assert_eq!(plan(&v, &set(&[2]), 3), DrainStep::Remove(2));
        let mut v = view(1, &[1, 2, 3], &[4], &[(4, 10)]);
        v.leader = Some(3);
        assert_eq!(plan(&v, &set(&[2]), 3), DrainStep::Idle);
    }
}
