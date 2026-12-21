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
const VOTER_WAIT: std::time::Duration = crate::storage_admin::CONTROL_VOTER_WAIT;

/// [`RetentionHoldRegistry`] over this node's control-plane Raft.
pub struct ControlRaftHoldRegistry {
    store: Arc<OpenRaftControlStore>,
    self_node_id: u64,
    /// Every node's data-port address, to forward to the leader.
    peers: Vec<(u64, String)>,
    peer_tls: Option<tonic::transport::ClientTlsConfig>,
}

impl ControlRaftHoldRegistry {
    /// Record holds through `store`; `self_node_id` is this node.
    #[must_use]
    pub fn new(store: Arc<OpenRaftControlStore>, self_node_id: u64) -> Self {
        Self {
            store,
            self_node_id,
            peers: Vec::new(),
            peer_tls: None,
        }
    }

    /// Forward from a follower to the control-plane leader through its
    /// `SubmitControlCommand` (ADR-025, 2026-12-15 amendment), asking it
    /// to answer only once every voter has the hold. Without this a
    /// follower refuses and names the leader.
    #[must_use]
    pub fn with_forwarding(
        mut self,
        peers: Vec<(u64, String)>,
        peer_tls: Option<tonic::transport::ClientTlsConfig>,
    ) -> Self {
        self.peers = peers;
        self.peer_tls = peer_tls;
        self
    }

    async fn forward(&self, op: &str, leader: u64, cmd: &ControlCommand) -> Result<(), Status> {
        let Some((_, addr)) = self.peers.iter().find(|(id, _)| *id == leader) else {
            return Err(Status::unavailable(format!(
                "{op}: this node is not the control-plane leader; retry on node-{leader}"
            )));
        };
        let command_json = serde_json::to_vec(cmd)
            .map_err(|e| Status::internal(format!("{op}: encode control command: {e}")))?;
        let mut client =
            crate::storage_admin::open_admin_channel(addr, self.peer_tls.as_ref()).await?;
        client
            .submit_control_command(kiseki_proto::v1::SubmitControlCommandRequest {
                command_json,
                wait_for_voters: true,
            })
            .await
            .map(|_| ())
            .map_err(|s| {
                Status::unavailable(format!(
                    "{op}: forwarded to node-{leader}, not confirmed on every node ({}); it \
                     may already be in force where applied. Retry: the command is idempotent",
                    s.message()
                ))
            })
    }

    async fn submit(&self, op: &str, cmd: ControlCommand) -> Result<(), Status> {
        match self.store.raft().current_leader().await {
            Some(l) if l == self.self_node_id => {}
            Some(l) => return self.forward(op, l, &cmd).await,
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

    async fn hold_scope(&self, hold_id: &str) -> Option<DurableHoldScope> {
        self.store
            .retention_hold_scope(hold_id)
            .await
            .map(|scope| match scope {
                RetentionHoldScope::Org(o) => DurableHoldScope::Org(o),
                RetentionHoldScope::Namespace(n) => DurableHoldScope::Namespace(n),
            })
    }
}
