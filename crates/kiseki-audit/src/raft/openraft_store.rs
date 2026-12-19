//! OpenRaft-backed audit store.
//!
//! Wraps a `Raft<AuditTypeConfig>` handle for consensus-replicated
//! audit event logging. Reads from shared state machine inner, writes
//! go through `client_write()`.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_raft::{
    tcp_transport, FjallRaftLogStore, KisekiNode, KisekiRaftConfig, MemLogStore,
    StubNetworkFactory, TcpNetworkFactory,
};
use openraft::Raft;

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId};
use uuid::Uuid;

/// Constant `ShardId` for the audit-log Raft group. Per-tenant
/// audit shards are still distinct logical groups (ADR-009); the
/// `ShardId` here represents the multiplexed-transport routing key
/// for ALL audit Raft traffic on a single node, distinct from the
/// log shards. Pick a deterministic UUID derived from `audit_RG`.
pub const AUDIT_RAFT_GROUP_ID: ShardId = ShardId(Uuid::from_u128(
    0x6175_6469_745f_5261_6674_4772_6f75_7000_u128, // "audit_RaftGroup" ASCII
));

use super::state_machine::{AuditSmInner, AuditStateMachine};
use super::types::AuditTypeConfig;
use crate::error::AuditError;
use crate::event::AuditEvent;
use crate::health::{AuditHealth, AuditStatus};
use crate::raft_store::AuditCommand;
use crate::store::AuditQuery;

type C = AuditTypeConfig;

/// OpenRaft-backed audit store.
///
/// Single-node Raft for now. Writes go through `client_write()`,
/// reads from the shared `AuditSmInner`.
pub struct OpenRaftAuditStore {
    raft: Raft<C, AuditStateMachine>,
    state: Arc<tokio::sync::Mutex<AuditSmInner>>,
}

impl OpenRaftAuditStore {
    /// Create and bootstrap a Raft audit store.
    ///
    /// When `peers` is empty, runs single-node with stub network.
    /// When `peers` has entries, uses TCP transport for multi-node Raft.
    pub async fn new(
        node_id: u64,
        peers: &BTreeMap<u64, String>,
        data_dir: Option<&std::path::Path>,
    ) -> Result<Self, AuditError> {
        Self::open(node_id, peers, data_dir, None).await
    }

    /// Create the audit group, registering it on the node's multiplexed
    /// Raft listener (ADR-041) when `registry` is given (D29a-i). Every
    /// member registers before any initializes, so the first
    /// `AppendEntries` finds the group. Only the lowest-id member
    /// initializes a fresh group, as for the key groups: concurrent
    /// `initialize` calls are not safe.
    ///
    /// # Errors
    /// `AuditError::Unavailable` when the log store or Raft cannot start.
    pub async fn open(
        node_id: u64,
        peers: &BTreeMap<u64, String>,
        data_dir: Option<&std::path::Path>,
        registry: Option<&kiseki_raft::RegistryHandle>,
    ) -> Result<Self, AuditError> {
        let config = KisekiRaftConfig::default_config();
        let state_inner = Arc::new(tokio::sync::Mutex::new(AuditSmInner::new()));
        let mut state_machine = AuditStateMachine::new(Arc::clone(&state_inner));
        // D29a-i: a durable group persists its snapshots next to its log, so
        // a restart after openraft's purge does not lose events.
        if let Some(dir) = data_dir {
            let raft_dir = dir.join("raft");
            std::fs::create_dir_all(&raft_dir).map_err(|_| AuditError::Unavailable)?;
            state_machine = state_machine.with_snapshot_path(raft_dir.join("audit.snapshot"));
        }

        let members: BTreeMap<u64, KisekiNode> = if peers.len() > 1 {
            peers
                .iter()
                .map(|(id, addr)| (*id, KisekiNode::new(addr)))
                .collect()
        } else {
            let mut m = BTreeMap::new();
            let addr = peers.get(&node_id).map_or("localhost:9103", String::as_str);
            m.insert(node_id, KisekiNode::new(addr));
            m
        };

        let (raft, already_initialized) = if let Some(dir) = data_dir {
            let raft_dir = dir.join("raft");
            std::fs::create_dir_all(&raft_dir).ok();
            let log_path = raft_dir.join("audit");
            let log_store =
                FjallRaftLogStore::<C>::open(&log_path).map_err(|e| {
                    tracing::warn!(error = %e, path = %log_path.display(), "audit raft log store: open failed");
                    AuditError::Unavailable
                })?;
            let has_state = log_store.has_state();
            let raft = if peers.len() > 1 {
                let network = TcpNetworkFactory::<C>::new(AUDIT_RAFT_GROUP_ID);
                Raft::new(node_id, config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                Raft::new(node_id, config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            };
            (raft, has_state)
        } else {
            let log_store = MemLogStore::<C>::new();
            let raft = if peers.len() > 1 {
                let network = TcpNetworkFactory::<C>::new(AUDIT_RAFT_GROUP_ID);
                Raft::new(node_id, config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                Raft::new(node_id, config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            };
            (raft, false)
        };

        if let Some(registry) = registry {
            registry.register_shard::<C, AuditStateMachine>(
                AUDIT_RAFT_GROUP_ID,
                Arc::new(raft.clone()),
            );
        }
        let initializer = members.keys().next() == Some(&node_id);
        if !already_initialized && initializer {
            raft.initialize(members)
                .await
                .map_err(|_| AuditError::Unavailable)?;
        }

        Ok(Self {
            raft,
            state: state_inner,
        })
    }

    /// Spawn the Raft RPC server for the audit Raft group.
    /// Uses the multiplexed transport (ADR-041) with a single
    /// registered shard at `AUDIT_RAFT_GROUP_ID`.
    #[must_use]
    pub fn spawn_rpc_server(
        &self,
        addr: String,
    ) -> tokio::task::JoinHandle<Result<(), std::io::Error>> {
        let raft = Arc::new(self.raft.clone());
        tokio::spawn(async move {
            tcp_transport::run_single_raft_group_listener::<C>(
                &addr,
                AUDIT_RAFT_GROUP_ID,
                raft,
                None,
            )
            .await
        })
    }

    /// Append an audit event through Raft consensus.
    #[tracing::instrument(skip(self, description), fields(event_type, actor, has_tenant = tenant_id.is_some()))]
    pub async fn append_event(
        &self,
        event_type: &str,
        actor: &str,
        tenant_id: Option<[u8; 16]>,
        description: &str,
    ) -> Result<(), AuditError> {
        self.raft
            .client_write(AuditCommand::AppendEventAt {
                tenant_id,
                event_type: event_type.to_owned(),
                actor: actor.to_owned(),
                description: description.to_owned(),
                // This entry point takes loose fields rather than an
                // `AuditEvent`, so there is no emitter timestamp to
                // preserve: read the clock here (ADR-057 §4).
                timestamp: crate::store::stamped_now(),
            })
            .await
            .map_err(|e| {
                tracing::warn!(error = ?e, "audit append_event: Raft client_write failed");
                AuditError::Unavailable
            })?;

        Ok(())
    }

    /// Get the total event count from the state machine.
    pub async fn event_count(&self) -> u64 {
        let inner = self.state.lock().await;
        inner.event_count
    }

    /// Get health status.
    pub async fn health(&self) -> AuditHealth {
        let inner = self.state.lock().await;
        AuditHealth {
            status: AuditStatus::Healthy,
            event_count: inner.event_count,
        }
    }

    /// Append an `AuditEvent` through Raft consensus.
    ///
    /// This is the async equivalent of `AuditOps::append`. The event is
    /// serialized into an `AuditCommand::AppendEventAt` and written
    /// through the Raft log for consensus-replicated, append-only storage.
    pub async fn append(&self, event: AuditEvent) -> Result<(), AuditError> {
        let mut event = event;
        crate::store::stamp_if_zero(&mut event);
        self.raft
            .client_write(AuditCommand::AppendEventAt {
                tenant_id: event.tenant_id.map(|o| *o.0.as_bytes()),
                event_type: crate::raft_store::RaftAuditStore::event_type_to_str_pub(
                    &event.event_type,
                )
                .to_owned(),
                timestamp: event.timestamp,
                actor: event.actor,
                description: event.description,
            })
            .await
            .map_err(|_| AuditError::Unavailable)?;
        Ok(())
    }

    /// Query audit events from the shared state machine.
    ///
    /// Async equivalent of `AuditOps::query`.
    pub async fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        let inner = self.state.lock().await;
        inner.query(q)
    }

    /// Get the tip (latest sequence number) for a tenant or system shard.
    ///
    /// Async equivalent of `AuditOps::tip`.
    pub async fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        let inner = self.state.lock().await;
        inner.tip(tenant_id)
    }

    /// Total event count across all shards.
    ///
    /// Async equivalent of `AuditOps::total_events`.
    pub async fn total_events(&self) -> usize {
        let inner = self.state.lock().await;
        inner.total_events()
    }

    /// Export all events for a specific tenant.
    ///
    /// Async equivalent of `AuditOps::tenant_export`.
    pub async fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        let inner = self.state.lock().await;
        inner.tenant_export(tenant_id)
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;

    /// D29a-i: events behind a snapshot survive a restart. Append, build
    /// a snapshot, purge the log behind it, shut down, reopen the same
    /// directory: the events are back. Before the snapshot was persisted,
    /// the purged prefix was gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn events_behind_a_purged_snapshot_survive_a_restart() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let peers = BTreeMap::new();
        let store = OpenRaftAuditStore::new(1, &peers, Some(dir.path()))
            .await
            .expect("open");
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .current_leader(1, "elected")
            .await
            .expect("elected");
        for i in 0..5 {
            store
                .append_event("AdminAction", "CN=ops", None, &format!("event {i}"))
                .await
                .expect("append");
        }
        store.raft.trigger().snapshot().await.expect("snapshot");
        let applied = store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .metrics(|m| m.snapshot.is_some(), "snapshot built")
            .await
            .expect("snapshot built");
        let last = applied.snapshot.expect("snapshot log id");
        store
            .raft
            .trigger()
            .purge_log(last.index())
            .await
            .expect("purge");
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .purged(Some(last), "log purged")
            .await
            .expect("purged");
        assert_eq!(store.event_count().await, 5);
        store.raft.shutdown().await.expect("shutdown");
        drop(store);

        // A real restart is a new process. Here the first store's log may
        // still be releasing its files when the second opens them, which
        // under a loaded `make` took long enough to fail a single attempt.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let reopened = loop {
            match OpenRaftAuditStore::new(1, &peers, Some(dir.path())).await {
                Ok(s) => break s,
                Err(e) => {
                    assert!(tokio::time::Instant::now() < deadline, "reopen: {e:?}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        };
        reopened
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .applied_index_at_least(Some(last.index()), "restored")
            .await
            .expect("restored");
        assert_eq!(
            reopened.event_count().await,
            5,
            "I-A1: the purged events come back from the persisted snapshot"
        );
    }
}
