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

/// ADR-035 phase 3: a draining node is evictable once no shard lists it
/// as voter or learner. `views` must cover every shard (pure). An empty
/// `views` proves nothing, so it is not evictable.
pub(crate) fn evictable(target: u64, views: &[MembershipView]) -> bool {
    !views.is_empty()
        && views
            .iter()
            .all(|v| !v.voters.contains(&target) && !v.learners.contains(&target))
}

/// I-N6: a node lifecycle transition (or a refused one) as a system-scoped
/// audit event. `recorder` is the node writing it; the timestamp is left
/// at zero because `AuditOps::append` fills it (ADR-057 §4).
pub(crate) fn node_lifecycle_event(
    recorder: u64,
    actor: &str,
    description: String,
) -> kiseki_audit::event::AuditEvent {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    kiseki_audit::event::AuditEvent {
        sequence: kiseki_common::ids::SequenceNumber(0),
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 0,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(recorder),
            },
            wall: WallTime {
                millis_since_epoch: 0,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        event_type: kiseki_audit::event::AuditEventType::AdminAction,
        tenant_id: None,
        actor: actor.to_owned(),
        description,
    }
}

/// What the evictor does for one draining node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvictorAction {
    /// No shard holds the node: evict it (ADR-035 phase 3).
    Evict,
    /// The drain has not completed within the bound: abort it (ADR-035
    /// 2026-12-13 amendment). Replacements already made stay (I-N7).
    Abort,
    /// Keep waiting.
    Wait,
}

/// Decide for one draining node (pure).
pub(crate) fn evictor_action(
    evictable: bool,
    waited: Duration,
    timeout: Duration,
) -> EvictorAction {
    if evictable {
        EvictorAction::Evict
    } else if waited >= timeout {
        EvictorAction::Abort
    } else {
        EvictorAction::Wait
    }
}

/// The drain bound: `KISEKI_DRAIN_TIMEOUT_SECS`, default 30 minutes. A
/// tunable (policy), not a safety rule: the safety rule is that a learner
/// that has not caught up is never promoted.
fn drain_timeout() -> Duration {
    std::env::var("KISEKI_DRAIN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(30 * 60), Duration::from_secs)
}

/// Run the evictor: on the control-plane leader, propose `SetNodeEvicted`
/// for each draining node no shard holds any more. Every node hosts every
/// shard (D28g stage 1), so the leader's local views cover them all.
pub(crate) fn spawn_evictor(
    store: Arc<RaftShardStore>,
    control: Arc<crate::cluster_control::OpenRaftControlStore>,
    audit: Arc<dyn kiseki_audit::AuditOps + Send + Sync>,
) {
    let handle = store.raft_runtime_handle();
    let timeout = drain_timeout();
    handle.spawn(async move {
        // When this leader first saw each drain. Local, not replicated: a
        // new control leader restarts the clock, which only lengthens the
        // bound.
        let mut first_seen: std::collections::HashMap<u64, std::time::Instant> =
            std::collections::HashMap::new();
        loop {
            tokio::time::sleep(DRAIN_TICK).await;
            let m = {
                use openraft::type_config::async_runtime::WatchReceiver;
                control.raft().metrics().borrow_watched().clone()
            };
            if m.current_leader != Some(m.id) {
                first_seen.clear();
                continue;
            }
            let state = control.state();
            let evicted = state.evicted_nodes().await;
            let views: Vec<MembershipView> = store
                .shard_ids()
                .into_iter()
                .filter_map(|s| store.membership_view(s))
                .collect();
            let draining = state.draining_nodes().await;
            first_seen.retain(|n, _| draining.contains(&kiseki_common::ids::NodeId(*n)));
            for node in draining {
                if evicted.contains(&node) {
                    continue;
                }
                let since = *first_seen
                    .entry(node.0)
                    .or_insert_with(std::time::Instant::now);
                let action = evictor_action(evictable(node.0, &views), since.elapsed(), timeout);
                let cmd = match action {
                    EvictorAction::Wait => continue,
                    EvictorAction::Evict => {
                        crate::cluster_control::ControlCommand::SetNodeEvicted { node_id: node }
                    }
                    EvictorAction::Abort => {
                        tracing::warn!(
                            node = node.0,
                            timeout_secs = timeout.as_secs(),
                            "drain not complete within the bound: aborting (ADR-035)"
                        );
                        crate::cluster_control::ControlCommand::SetNodeDraining {
                            node_id: node,
                            draining: false,
                        }
                    }
                };
                if let Err(e) = control.submit(cmd).await {
                    tracing::warn!(node = node.0, error = %e, "drain lifecycle proposal failed");
                    continue;
                }
                // I-N6: only a committed transition is recorded.
                let description = match action {
                    EvictorAction::Evict => {
                        tracing::info!(node = node.0, "drained node evicted (ADR-035 phase 3)");
                        format!("node {}: Draining -> Evicted (no shard holds it)", node.0)
                    }
                    _ => format!(
                        "node {}: Draining -> Active (drain aborted: not complete within {}s)",
                        node.0,
                        timeout.as_secs()
                    ),
                };
                audit.append(node_lifecycle_event(m.id, "control-plane", description));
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

    /// ADR-035 phase 3: evictable only once no shard holds the node at
    /// all, and never from an empty view.
    #[test]
    fn a_node_is_evictable_only_when_no_shard_holds_it() {
        let a = view(1, &[1, 3, 4], &[5, 6], &[]);
        let b = view(1, &[1, 3, 4], &[2], &[]);
        assert!(evictable(2, std::slice::from_ref(&a)));
        assert!(!evictable(2, &[a.clone(), b]));
        assert!(!evictable(2, &[]));
    }

    /// ADR-035 amendment: evict when done, abort past the bound, else wait.
    #[test]
    fn the_evictor_evicts_aborts_or_waits() {
        let t = Duration::from_secs(60);
        assert_eq!(
            evictor_action(true, Duration::from_secs(90), t),
            EvictorAction::Evict
        );
        assert_eq!(
            evictor_action(false, Duration::from_secs(60), t),
            EvictorAction::Abort
        );
        assert_eq!(
            evictor_action(false, Duration::from_secs(59), t),
            EvictorAction::Wait
        );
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
