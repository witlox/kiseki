//! D28e: `ControlService`'s retention holds, recorded in the control-plane
//! Raft (ADR-051 rev 2, Alternative C).
//!
//! A hold is acknowledged only once every voter has matched its entry
//! (`submit_and_wait_for_voters`), so an acknowledged hold is in every
//! node's state before any node is told it holds. Each node's reclaim
//! fence reads that state (`ControlStateMachine::with_reclaim_fence`).

use std::sync::Arc;

use kiseki_control::retention::{DurableHold, DurableHoldScope, RetentionHoldRegistry};
use tonic::Status;

use super::commands::{RetentionHoldRecord, RetentionHoldScope};
use super::{ControlCommand, OpenRaftControlStore};

/// How long a hold waits for every voter to match it.
const VOTER_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// [`RetentionHoldRegistry`] over this node's control-plane Raft.
pub struct ControlRaftHoldRegistry {
    store: Arc<OpenRaftControlStore>,
    self_node_id: u64,
}

impl ControlRaftHoldRegistry {
    /// Record holds through `store`; `self_node_id` is this node.
    #[must_use]
    pub fn new(store: Arc<OpenRaftControlStore>, self_node_id: u64) -> Self {
        Self {
            store,
            self_node_id,
        }
    }

    async fn submit(&self, op: &str, cmd: ControlCommand) -> Result<(), Status> {
        match self.store.raft().current_leader().await {
            Some(l) if l == self.self_node_id => {}
            Some(l) => {
                return Err(Status::unavailable(format!(
                    "{op}: this node is not the control-plane leader; retry on node-{l}"
                )))
            }
            None => {
                return Err(Status::unavailable(format!(
                    "{op}: no control-plane leader; retry"
                )))
            }
        }
        self.store
            .submit_and_wait_for_voters(cmd, VOTER_WAIT)
            .await
            .map(|_| ())
            .map_err(|e| {
                // The entry may be committed even though not every voter
                // confirmed it in time; it is then in force wherever it is
                // applied. The caller must not take this as success.
                Status::unavailable(format!(
                    "{op}: not confirmed on every node ({e}); it may already be \
                     in force where applied. Retry: the command is idempotent"
                ))
            })
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[tonic::async_trait]
impl RetentionHoldRegistry for ControlRaftHoldRegistry {
    async fn set_hold(&self, hold: DurableHold) -> Result<(), Status> {
        let scope = match hold.scope {
            DurableHoldScope::Org(o) => RetentionHoldScope::Org(o),
            DurableHoldScope::Namespace(n) => RetentionHoldScope::Namespace(n),
        };
        self.submit(
            "SetRetentionHold",
            ControlCommand::SetRetentionHold {
                hold_id: hold.hold_id,
                record: RetentionHoldRecord {
                    scope,
                    at_ms: now_ms(),
                    ttl_seconds: hold.ttl_seconds,
                    reason: hold.reason,
                },
            },
        )
        .await
    }

    async fn release_hold(&self, hold_id: &str) -> Result<(), Status> {
        self.submit(
            "ReleaseRetentionHold",
            ControlCommand::ReleaseRetentionHold {
                hold_id: hold_id.to_owned(),
            },
        )
        .await
    }
}
