//! OpenRaft-backed audit store.
//!
//! Wraps a `Raft<AuditTypeConfig>` handle for consensus-replicated
//! audit event logging. Reads from shared state machine inner, writes
//! go through `client_write()`.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_raft::{
    tcp_transport, FjallRaftLogStore, KisekiRaftConfig, MemLogStore, StubNetworkFactory,
    TcpNetworkFactory,
};
use openraft::type_config::async_runtime::WatchReceiver;
use openraft::Raft;

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId};
use kiseki_common::locks::LockOrDie as _;
use uuid::Uuid;

/// Constant `ShardId` for the audit-log Raft group. Per-tenant
/// audit shards are still distinct logical groups (ADR-009); the
/// `ShardId` here represents the multiplexed-transport routing key
/// for ALL audit Raft traffic on a single node, distinct from the
/// log shards. Pick a deterministic UUID derived from `audit_RG`.
pub const AUDIT_RAFT_GROUP_ID: ShardId = ShardId(Uuid::from_u128(
    0x6175_6469_745f_5261_6674_4772_6f75_7000_u128, // "audit_RaftGroup" ASCII
));

use super::ages::{Age, EventsDue, Heard};
use super::state_machine::{AuditSmInner, AuditStateMachine};
use super::types::AuditTypeConfig;
use crate::error::AuditError;
use crate::event::AuditEvent;
use crate::health::{AuditHealth, AuditStatus};
use crate::operations::group::{Ask, Reply};
use crate::operations::ledger::{Answer, Change, Ledger, Waiting};
use crate::operations::places::Fills;
use crate::raft_store::AuditCommand;
use crate::store::AuditQuery;

type C = AuditTypeConfig;

/// Whether a forwarded record took effect (S3c).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppendedFrom {
    /// Newly committed.
    Applied,
    /// Its `(origin_node, origin_incarnation, origin_seq)` was already
    /// committed: a retry.
    Duplicate,
}

/// Why a forwarded record did not commit (S3c).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppendFromError {
    /// This node is not the group's leader; the hint, if known.
    NotLeader(Option<u64>),
    /// No commit, for another reason.
    Unavailable,
}

/// `NotLeader` only for openraft's forward-to-leader answer: the forwarder
/// re-resolves the leader on it, and retries in place on `Unavailable`
/// (S3c review F8).
fn map_append_error(
    e: openraft::errors::RaftError<C, openraft::error::ClientWriteError<C>>,
) -> AppendFromError {
    use openraft::error::ClientWriteError;
    use openraft::errors::RaftError;
    match e {
        RaftError::APIError(ClientWriteError::ForwardToLeader(hint)) => {
            AppendFromError::NotLeader(hint.leader_id)
        }
        _ => AppendFromError::Unavailable,
    }
}

/// OpenRaft-backed audit store.
///
/// Single-node Raft for now. Writes go through `client_write()`,
/// reads from the shared `AuditSmInner`.
/// The members `open(node_id, peers, ..)` initializes a new group with, as
/// `(raft_id, "host:port")`. One source for `open` and for the runtime's
/// membership check (2d-3c review F7, add-voter review F1), so the two
/// cannot drift.
#[must_use]
pub fn initial_members(node_id: u64, peers: &BTreeMap<u64, String>) -> BTreeMap<u64, String> {
    if peers.len() > 1 {
        peers.clone()
    } else {
        let addr = peers
            .get(&node_id)
            .map_or_else(|| "localhost:9103".to_owned(), Clone::clone);
        std::iter::once((node_id, addr)).collect()
    }
}

/// What a restarted audit group holds as membership (2d-3c review F7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredMembership {
    /// The log held no state at open: a first boot, or a fresh node not yet
    /// replicated to.
    FirstBoot,
    /// The members that have a seat in the group, as `(raft_id, "host:port")`:
    /// its voters, and those that lost their disk and are being taken in again.
    Voters(BTreeMap<u64, String>),
    /// The log held state but no membership was loaded in time: a vote
    /// saved before any membership arrived, or a slow start.
    Unread,
}

pub struct OpenRaftAuditStore {
    raft: Raft<C, AuditStateMachine>,
    state: Arc<std::sync::Mutex<AuditSmInner>>,
    /// The durable log held state when this store opened: a restart, not a
    /// first boot.
    had_state: bool,
    /// The members it is configured with.
    configured: BTreeMap<u64, String>,
    /// This node.
    node_id: u64,
    /// Where the voters that the group had are kept.
    seats: Option<std::path::PathBuf>,
    /// Who has left the cluster.
    left: kiseki_raft::Left,
    /// How full the nodes said their disks are, if this one leads.
    fills: std::sync::Mutex<Fills>,
    /// What it said, as the group's leader, to those that hand over files.
    heard: std::sync::Mutex<Heard>,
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
        let disk = registry.and_then(kiseki_raft::RegistryHandle::disk);
        let state_inner = Arc::new(std::sync::Mutex::new(AuditSmInner::new()));
        let mut state_machine = AuditStateMachine::new(Arc::clone(&state_inner));
        // D29a-i: a durable group persists its snapshots next to its log, so
        // a restart after openraft's purge does not lose events.
        if let Some(dir) = data_dir {
            let raft_dir = dir.join("raft");
            std::fs::create_dir_all(&raft_dir).map_err(|_| AuditError::Unavailable)?;
            state_machine = state_machine.with_snapshot_path(raft_dir.join("audit.snapshot"));
        }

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
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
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
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        tracing::warn!(error = %e, "audit raft: start failed");
                        AuditError::Unavailable
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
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
        let voters = initial_members(node_id, peers);
        let configured = voters.clone();
        let seats = data_dir.map(|dir| dir.join("raft").join("audit.voters"));
        let left = kiseki_raft::Left::default();
        let tended = kiseki_raft::Tended {
            group: AUDIT_RAFT_GROUP_ID,
            node: node_id,
            disk,
            begins: voters.keys().next() == Some(&node_id),
            voters,
            seats: seats.clone(),
            tls: None,
            left: left.clone(),
        };
        tended.start(raft.clone()).await.map_err(|e| {
            tracing::warn!(error = %e, "audit raft: not begun");
            AuditError::Unavailable
        })?;

        Ok(Self {
            raft,
            state: state_inner,
            had_state: already_initialized,
            configured,
            node_id,
            seats,
            left,
            fills: std::sync::Mutex::default(),
            heard: std::sync::Mutex::default(),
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

    /// Stop this member. It takes nothing and leads nothing after that.
    pub async fn shutdown(&self) {
        if let Err(error) = self.raft.shutdown().await {
            tracing::warn!(%error, "audit raft: did not stop in order");
        }
    }

    /// Where this node notes which nodes have left the cluster: they lose their votes here.
    #[must_use]
    pub fn left(&self) -> &kiseki_raft::Left {
        &self.left
    }

    /// The audit group's current leader, if one is known.
    pub async fn current_leader(&self) -> Option<u64> {
        self.raft.current_leader().await
    }

    /// The current voters as `(raft_id, "host:port")`, read from the live
    /// membership. Learners are excluded: only a voter may forward (S3
    /// design). Empty before membership is initialized.
    #[must_use]
    pub fn voters(&self) -> Vec<(u64, String)> {
        let metrics = self.raft.metrics();
        let m = metrics.borrow_watched();
        let membership = m.membership_config.membership();
        let voters: std::collections::BTreeSet<u64> = membership.voter_ids().collect();
        membership
            .nodes()
            .filter(|(id, _)| voters.contains(id))
            .map(|(id, node)| (*id, node.addr.clone()))
            .collect()
    }

    /// The membership stored on disk, waiting up to `within` for the Raft
    /// core to load it after `open`. `FirstBoot` at once when the log held
    /// no state. The runtime compares it with the configured peers (2d-3c
    /// review F7).
    pub async fn stored_membership(&self, within: std::time::Duration) -> StoredMembership {
        if !self.had_state {
            return StoredMembership::FirstBoot;
        }
        let _ = self
            .raft
            .wait(Some(within))
            .metrics(
                |m| {
                    m.membership_config
                        .membership()
                        .voter_ids()
                        .next()
                        .is_some()
                },
                "stored membership loaded",
            )
            .await;
        let mut members: BTreeMap<u64, String> = self.voters().into_iter().collect();
        if members.is_empty() {
            return StoredMembership::Unread;
        }
        for id in self.coming_back() {
            if let Some(addr) = self.configured.get(&id) {
                members.entry(id).or_insert_with(|| addr.clone());
            }
        }
        StoredMembership::Voters(members)
    }

    /// Members that lost their disk and are no voters at present. This node is
    /// one if it holds a log of a group that does not name it.
    fn coming_back(&self) -> std::collections::BTreeSet<u64> {
        let kept = self.seats.clone().map(kiseki_raft::seats);
        let mut back = kept.and_then(Result::ok).unwrap_or_default();
        let now = self
            .raft
            .metrics()
            .borrow_watched()
            .membership_config
            .clone();
        // Nothing else makes a learner of this group.
        back.extend(now.membership().learner_ids());
        back.insert(self.node_id);
        back
    }

    /// Commit a record forwarded by `origin_node`, at most once per
    /// `(origin_node, origin_incarnation, origin_seq)` (S3c, D39e; the
    /// incarnation is S3c review F3).
    ///
    /// `origin_node` is the FQDN the caller's certificate authenticated.
    /// Any `origin_node` on `event` is ignored: the state machine sets the
    /// field from the command, never from the caller.
    ///
    /// # Errors
    /// `NotLeader` when this node cannot commit because another node leads;
    /// `Unavailable` for any other failure.
    pub async fn append_from(
        &self,
        origin_node: &str,
        origin_incarnation: u64,
        origin_seq: u64,
        event: AuditEvent,
    ) -> Result<AppendedFrom, AppendFromError> {
        let mut event = event;
        crate::store::stamp_if_zero(&mut event);
        let resp = self
            .raft
            .client_write(AuditCommand::AppendEventFrom {
                origin_node: origin_node.to_owned(),
                origin_incarnation,
                origin_seq,
                tenant_id: event.tenant_id.map(|o| *o.0.as_bytes()),
                event_type: crate::raft_store::RaftAuditStore::event_type_to_str_pub(
                    &event.event_type,
                )
                .to_owned(),
                actor: event.actor.into_string(),
                description: event.description.into_string(),
                timestamp: event.timestamp,
            })
            .await
            .map_err(map_append_error)?;
        Ok(match resp.response() {
            super::types::AuditResponse::Duplicate => AppendedFrom::Duplicate,
            _ => AppendedFrom::Applied,
        })
    }

    /// Get the total event count from the state machine.
    #[must_use]
    pub fn event_count(&self) -> u64 {
        let inner = super::state_machine::lock(&self.state);
        inner.event_count
    }

    /// Get health status.
    #[must_use]
    pub fn health(&self) -> AuditHealth {
        let inner = super::state_machine::lock(&self.state);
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
                actor: event.actor.into_string(),
                description: event.description.into_string(),
            })
            .await
            .map_err(|_| AuditError::Unavailable)?;
        Ok(())
    }

    /// Carry out `change` in the group. For its leader.
    ///
    /// # Errors
    /// `NotLeader` when another node leads; `Unavailable` for any other failure, and then
    /// it may have been carried out.
    pub async fn change_operations(&self, mut change: Change) -> Result<Answer, AppendFromError> {
        if let Change::HandOver(file) | Change::Taken { file, .. } = &change {
            let latest = crate::store::now_ms().saturating_add(crate::operations::AHEAD_MS);
            let is_ahead = file.complete_to_ms > latest;
            let mut heard = self.heard.lock().lock_or_die("audit.heard");
            heard.hear(tokio::time::Instant::now(), file.node, is_ahead);
            drop(heard);
            if is_ahead {
                // Its records could not be removed for as long as it is ahead (`I-A8`).
                return Ok(Answer::NotNow);
            }
        }
        if let Change::HandOver(file) = change {
            change = Change::Taken { file, at_ms: 0 };
        }
        match &mut change {
            // A lower limit counts for what is made after it, so nobody else may say when it was.
            Change::Limits { at_ms: when, .. }
            | Change::Room { at_ms: when, .. }
            | Change::Taken { at_ms: when, .. }
            | Change::Hold {
                since_ms: Some(when),
                ..
            } => *when = crate::store::now_ms(),
            Change::Confirm { by, .. } | Change::Received { by, .. } => {
                by.at_ms = crate::store::now_ms();
            }
            _ => {}
        }
        let written = self.raft.client_write(AuditCommand::Operations(change));
        let written = written.await.map_err(map_append_error)?;
        match written.response() {
            super::types::AuditResponse::Operations(answer) => Ok(answer.clone()),
            _ => Err(AppendFromError::Unavailable),
        }
    }

    /// What the group knows of the records of operations, with everything that it was told
    /// before this call. For its leader.
    ///
    /// # Errors
    /// Like [`Self::change_operations`].
    pub async fn operations<T>(
        &self,
        look: impl FnOnce(&Ledger) -> T + Send,
    ) -> Result<T, AppendFromError> {
        self.now(|state| look(&state.operations)).await
    }

    async fn now<T>(
        &self,
        look: impl FnOnce(&AuditSmInner) -> T + Send,
    ) -> Result<T, AppendFromError> {
        use openraft::errors::{LinearizableReadError, RaftError};
        let read = self
            .raft
            .ensure_linearizable(openraft::ReadPolicy::ReadIndex);
        read.await.map_err(|e| match e {
            RaftError::APIError(LinearizableReadError::ForwardToLeader(hint)) => {
                AppendFromError::NotLeader(hint.leader_id)
            }
            _ => AppendFromError::Unavailable,
        })?;
        Ok(look(&super::state_machine::lock(&self.state)))
    }

    /// Carry out `age` in the group. For its leader, whose time is in it.
    ///
    /// # Errors
    /// Like [`Self::change_operations`].
    pub async fn age(&self, age: Age) -> Result<bool, AppendFromError> {
        let written = self.raft.client_write(AuditCommand::Age(age)).await;
        match written.map_err(map_append_error)?.response() {
            super::types::AuditResponse::Age(done) => Ok(*done),
            _ => Err(AppendFromError::Unavailable),
        }
    }

    /// What is to be done about the age of the events at `now_ms`, if HIPAA applies to
    /// `tenants`. For the group's leader.
    ///
    /// # Errors
    /// Like [`Self::change_operations`].
    pub async fn events_due(
        &self,
        now_ms: u64,
        tenants: &[OrgId],
    ) -> Result<EventsDue, AppendFromError> {
        let look = |state: &AuditSmInner| EventsDue {
            hipaa: state.not_known_for_hipaa(tenants),
            may_mark: state.may_mark(now_ms) && {
                let heard = self.heard.lock().lock_or_die("audit.heard");
                heard.agree(tokio::time::Instant::now(), &state.operations.there())
            },
            removable: state.removable_events(now_ms),
            last_mark_ms: state.last_mark_ms(),
            overdue: state.overdue(),
        };
        self.now(look).await
    }

    /// What changes nothing has no place in the log: a receiver may confirm as often as it likes.
    async fn change_if_news(&self, change: Change) -> Result<Answer, AppendFromError> {
        match change {
            Change::Confirm {
                tenant,
                generation,
                of,
                by,
            } => {
                let look = |ledger: &Ledger| ledger.holds(tenant, generation, &of);
                let (holds, is_news) = self.operations(look).await?;
                if !is_news {
                    return Ok(Answer::Holds(holds));
                }
                let change = Change::Confirm {
                    tenant,
                    generation,
                    of,
                    by,
                };
                self.change_operations(change).await
            }
            Change::Received {
                tenant,
                generation,
                of,
                events,
                by,
            } => {
                let look = |state: &AuditSmInner| state.receives(tenant, generation, &of, events);
                let (nodes, holds, is_news) = self.now(look).await?;
                if !is_news {
                    return Ok(Answer::Received {
                        nodes,
                        events: holds,
                    });
                }
                let change = Change::Received {
                    tenant,
                    generation,
                    of,
                    events,
                    by,
                };
                self.change_operations(change).await
            }
            change => self.change_operations(change).await,
        }
    }

    /// Answer a node's question about its records of operations. For the group's leader.
    ///
    /// # Errors
    /// Like [`Self::change_operations`].
    pub async fn ask(&self, ask: Ask) -> Result<Reply, AppendFromError> {
        match ask {
            Ask::Change(change) => self.change_if_news(change).await.map(Reply::Change),
            Ask::Events {
                tenant,
                after,
                limit,
            } => {
                let look = move |state: &AuditSmInner| {
                    Reply::Events(state.events_after(tenant, after, limit))
                };
                self.now(look).await
            }
            Ask::Position { node, of } => {
                let look = move |ledger: &Ledger| Reply::Position(ledger.position(node, of));
                self.operations(look).await
            }
            Ask::Mergeable { node, without } => {
                let look =
                    move |ledger: &Ledger| Reply::Mergeable(ledger.mergeable(node, &without));
                self.operations(look).await
            }
            Ask::Limits => {
                let look = |ledger: &Ledger| Reply::Limits(ledger.limits());
                self.operations(look).await
            }
            Ask::Held(tenant) => {
                let look = move |state: &AuditSmInner| {
                    let mut held = state.operations.held(tenant);
                    held.from_ms = held.from_ms.max(state.horizon_ms(Some(tenant)));
                    Reply::Held(held)
                };
                self.now(look).await
            }
            Ask::KeepEvents(kept_ms) => {
                let kept = self.age(Age::Keep { kept_ms }).await?;
                Ok(Reply::Change(if kept {
                    Answer::Done
                } else {
                    Answer::NotNow
                }))
            }
            Ask::EventsKept => {
                let look = |state: &AuditSmInner| Reply::EventsKept(state.events_kept_ms());
                self.now(look).await
            }
            Ask::Pipeline(tenant) => {
                let look = move |ledger: &Ledger| Reply::Pipeline(ledger.pipeline(tenant));
                self.operations(look).await
            }
            Ask::Waiting => self.waiting().await.map(Reply::Waiting),
            Ask::Filled { node, filled } => {
                // One that does not lead any more forgets nothing, and does not answer.
                let listed = self.operations(Ledger::listed).await?;
                let now = tokio::time::Instant::now();
                let mut fills = self.fills.lock().lock_or_die("audit.fills");
                fills.hear(now, node, filled);
                Ok(Reply::Places(fills.places(now, node, &listed)))
            }
            Ask::Of(tenant) => {
                let now = self
                    .raft
                    .metrics()
                    .borrow_watched()
                    .membership_config
                    .clone();
                let look = move |ledger: &Ledger| {
                    let members = now.membership().nodes().map(|(id, _)| *id);
                    Reply::Of(ledger.of_all(tenant, members))
                };
                self.operations(look).await
            }
        }
    }

    /// What waits for the receivers of the tenants. For the group's leader.
    ///
    /// # Errors
    /// Like [`Self::change_operations`].
    pub async fn waiting(&self) -> Result<Vec<Waiting>, AppendFromError> {
        self.now(AuditSmInner::waiting).await
    }

    /// Query audit events from this replica's applied state.
    ///
    /// Synchronous, like `AuditOps::query`.
    #[must_use]
    pub fn query(&self, q: &AuditQuery) -> Vec<AuditEvent> {
        let inner = super::state_machine::lock(&self.state);
        inner.query(q)
    }

    /// Like [`Self::query`], and before what time events may have left that stream (`I-A8`).
    #[must_use]
    pub fn query_told(&self, q: &AuditQuery) -> (Vec<AuditEvent>, u64) {
        let inner = super::state_machine::lock(&self.state);
        (inner.query(q), inner.horizon_ms(q.tenant_id))
    }

    /// Get the tip (latest sequence number) for a tenant or system shard.
    ///
    /// Synchronous, like `AuditOps::tip`.
    #[must_use]
    pub fn tip(&self, tenant_id: Option<OrgId>) -> SequenceNumber {
        let inner = super::state_machine::lock(&self.state);
        inner.tip(tenant_id)
    }

    /// Total event count across all shards.
    ///
    /// Synchronous, like `AuditOps::total_events`.
    #[must_use]
    pub fn total_events(&self) -> usize {
        let inner = super::state_machine::lock(&self.state);
        inner.total_events()
    }

    /// Export all events for a specific tenant.
    ///
    /// Synchronous, like `AuditOps::tenant_export`.
    #[must_use]
    pub fn tenant_export(&self, tenant_id: OrgId) -> Vec<AuditEvent> {
        let inner = super::state_machine::lock(&self.state);
        inner.tenant_export(tenant_id)
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use kiseki_raft::KisekiNode;

    /// S3c review F8: a forward-to-leader answer is `NotLeader` with its
    /// hint; a stopped group is `Unavailable`.
    #[test]
    fn append_errors_map_to_not_leader_only_on_forward_to_leader() {
        use openraft::error::{ClientWriteError, ForwardToLeader};
        use openraft::errors::{Fatal, RaftError};
        let fwd = RaftError::APIError(ClientWriteError::ForwardToLeader(
            ForwardToLeader::<C>::new(3, KisekiNode::new("n3.example:9103")),
        ));
        assert_eq!(map_append_error(fwd), AppendFromError::NotLeader(Some(3)));
        let unknown = RaftError::APIError(ClientWriteError::ForwardToLeader(
            ForwardToLeader::<C>::empty(),
        ));
        assert_eq!(map_append_error(unknown), AppendFromError::NotLeader(None));
        let stopped = RaftError::<C, ClientWriteError<C>>::Fatal(Fatal::Stopped);
        assert_eq!(map_append_error(stopped), AppendFromError::Unavailable);
    }

    /// S3c: the leader commits a forwarded record once per (FQDN, seq),
    /// records the FQDN as `origin_node`, and reports leadership and voters
    /// for the forwarding handler.
    #[tokio::test(flavor = "multi_thread")]
    async fn append_from_commits_once_per_origin_and_records_the_fqdn() {
        let mut peers = BTreeMap::new();
        peers.insert(1, "storage-1.example:9103".to_owned());
        let store = OpenRaftAuditStore::new(1, &peers, None)
            .await
            .expect("open");
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .current_leader(1, "elected")
            .await
            .expect("elected");
        assert_eq!(store.current_leader().await, Some(1));
        assert_eq!(
            store.voters(),
            vec![(1, "storage-1.example:9103".to_owned())]
        );
        // A learner is a member but not a voter, and may not forward. Wait
        // until the initial membership entry is applied first: before that,
        // a membership change answers `InProgress` (seen in CI on #478).
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .metrics(
                |m| {
                    let applied = m.last_applied.as_ref().map(openraft::LogId::index);
                    let membership = m
                        .membership_config
                        .log_id()
                        .as_ref()
                        .map(openraft::LogId::index);
                    applied.is_some() && applied >= membership
                },
                "initial membership applied",
            )
            .await
            .expect("membership applied");
        store
            .raft
            .add_learner(2, KisekiNode::new("storage-2.example:9103"), false)
            .await
            .expect("add learner");
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .metrics(
                |m| m.membership_config.membership().nodes().count() == 2,
                "learner in membership",
            )
            .await
            .expect("learner added");
        assert_eq!(
            store.voters(),
            vec![(1, "storage-1.example:9103".to_owned())],
            "a learner is not a voter"
        );
        let event = AuditEvent {
            sequence: SequenceNumber(0),
            timestamp: crate::store::stamped_now(),
            event_type: crate::event::AuditEventType::AdminAction,
            tenant_id: None,
            actor: "CN=ops".into(),
            description: "forwarded".into(),
            origin_node: Some("caller-chosen.example".into()),
        };
        assert_eq!(
            store
                .append_from("storage-2.example", 1, 9, event.clone())
                .await,
            Ok(AppendedFrom::Applied)
        );
        assert_eq!(
            store
                .append_from("storage-2.example", 1, 9, event.clone())
                .await,
            Ok(AppendedFrom::Duplicate)
        );
        assert_eq!(
            store
                .append_from("storage-2.example", 2, 9, event.clone())
                .await,
            Ok(AppendedFrom::Applied),
            "a new incarnation of the same FQDN is not a retry (S3c review F3)"
        );
        let all = store.query(&AuditQuery {
            tenant_id: None,
            from: SequenceNumber(0),
            limit: 10,
            event_type: None,
        });
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[0].origin_node.as_deref(),
            Some("storage-2.example"),
            "the origin is the one the leader authenticated, not the event's"
        );
    }

    /// A restart keeps the stored membership, whatever peers it is given,
    /// and `stored_voters` reports it. The runtime's membership check
    /// (2d-3c review F7) relies on both.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_keeps_the_stored_membership() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let one: BTreeMap<u64, String> = [(1, "n1.example.org:9300".to_owned())].into();
        let store = OpenRaftAuditStore::new(1, &one, Some(dir.path()))
            .await
            .expect("open");
        store
            .raft
            .wait(Some(std::time::Duration::from_secs(10)))
            .current_leader(1, "elected")
            .await
            .expect("elected");
        store.raft.shutdown().await.expect("shutdown");
        drop(store);

        let three: BTreeMap<u64, String> = [
            (1, "n1.example.org:9300".to_owned()),
            (2, "n2.example.org:9300".to_owned()),
            (3, "n3.example.org:9300".to_owned()),
        ]
        .into();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
        let reopened = loop {
            match OpenRaftAuditStore::new(1, &three, Some(dir.path())).await {
                Ok(s) => break s,
                Err(e) => {
                    assert!(tokio::time::Instant::now() < deadline, "reopen: {e:?}");
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                }
            }
        };
        assert_eq!(
            reopened
                .stored_membership(std::time::Duration::from_secs(5))
                .await,
            StoredMembership::Voters(one.clone()),
            "the stored one-voter membership must survive the restart"
        );
        reopened.raft.shutdown().await.expect("shutdown");
    }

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
        assert_eq!(store.event_count(), 5);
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
            reopened.event_count(),
            5,
            "I-A1: the purged events come back from the persisted snapshot"
        );
    }

    /// A receiver may ask as often as it likes, and does not say when that was.
    #[tokio::test]
    async fn a_confirmation_is_in_the_log_once_with_the_time_of_the_group() {
        use crate::operations::ledger::tests::{handed, segment, NODE};
        use crate::operations::ledger::{Confirmed, UpTo};
        use crate::operations::tests::tenant;
        let peers = BTreeMap::new();
        let within = Some(std::time::Duration::from_secs(10));
        let store = OpenRaftAuditStore::new(1, &peers, None).await;
        let store = store.expect("create");
        let led = store.raft.wait(within).current_leader(1, "elected").await;
        led.expect("elected");
        let file = Change::HandOver(handed(1, vec![segment(1, (1, 5))]));
        let on = Change::Pipeline {
            tenant: tenant(1),
            on: true,
            after: 0,
        };
        for change in [file, on] {
            assert_eq!(store.change_operations(change).await, Ok(Answer::Done));
        }
        let pipeline = || async {
            let look = |ledger: &Ledger| ledger.pipeline(tenant(1));
            store.operations(look).await.expect("read")
        };
        let confirm = |at_ms| {
            Ask::Change(Change::Confirm {
                tenant: tenant(1),
                generation: 1,
                of: vec![UpTo {
                    node: NODE,
                    to_ms: 3,
                    late: 0,
                }],
                by: Confirmed {
                    at_ms,
                    by: "receiver".to_owned(),
                },
            })
        };
        let since = crate::store::now_ms();
        let holds = Reply::Change(Answer::Holds(vec![NODE]));
        assert_eq!(store.ask(confirm(7)).await, Ok(holds.clone()));
        let told = pipeline().await;
        assert_eq!(told.nodes[0].to_ms, 3);
        let at_ms = told.last.expect("confirmed").at_ms;
        assert!((since..=crate::store::now_ms()).contains(&at_ms), "{at_ms}");

        // Where the next entry goes. It changes nothing, and is one itself.
        let next = || async {
            let nothing = Change::Pipeline {
                tenant: tenant(1),
                on: true,
                after: 0,
            };
            let written = store.raft.client_write(AuditCommand::Operations(nothing));
            written.await.expect("written").log_id.index
        };
        let id = Some(*tenant(1).0.as_bytes());
        let taken = store.append_event("KeyRotation", "a", id, "d").await;
        taken.expect("an event");
        let received = || {
            let Ask::Change(Change::Confirm {
                tenant,
                generation,
                of,
                by,
            }) = confirm(9)
            else {
                unreachable!()
            };
            Ask::Change(Change::Received {
                tenant,
                generation,
                of,
                events: 1,
                by,
            })
        };
        let both = Reply::Change(Answer::Received {
            nodes: vec![NODE],
            events: true,
        });
        assert_eq!(store.ask(received()).await, Ok(both.clone()));
        let told = pipeline().await.last.expect("confirmed").at_ms;
        assert!(told >= since, "{told}");
        let before = next().await;
        for _ in 0..5 {
            assert_eq!(store.ask(confirm(9)).await, Ok(holds.clone()));
            assert_eq!(store.ask(received()).await, Ok(both.clone()));
        }
        assert_eq!(next().await, before + 1);
    }

    /// The ledger of the records of operations is of the group: a restart and a snapshot
    /// keep it, and a file from the future is not taken.
    #[tokio::test]
    async fn the_ledger_of_operations_outlives_a_restart() {
        use crate::operations::ledger::tests::{handed, of, segment, NODE, SPOOL};
        use crate::operations::ledger::{HeldBy, LimitsOf};
        use crate::operations::limits::{SetLimits, DAY_MS};
        use crate::operations::ship::HandOver;
        use crate::operations::tests::tenant;
        let dir = tempfile::tempdir().expect("tempdir");
        let peers = BTreeMap::new();
        let within = Some(std::time::Duration::from_secs(10));
        let store = OpenRaftAuditStore::new(1, &peers, Some(dir.path())).await;
        let store = store.expect("create");
        let led = store.raft.wait(within).current_leader(1, "elected").await;
        led.expect("elected");
        let change = |c| store.change_operations(c);
        let first = Change::HandOver(handed(1, vec![segment(1, (1, 5))]));
        assert_eq!(change(first.clone()).await, Ok(Answer::Done));
        assert_eq!(change(first).await, Ok(Answer::Done));
        let begun = Change::Begun {
            node: NODE,
            spool: SPOOL,
            records: vec![of(2, 9)],
        };
        assert_eq!(change(begun).await, Ok(Answer::NotFor(vec![])));
        let snapshot = store.raft.trigger().snapshot().await;
        snapshot.expect("snapshot");
        let built = store.raft.wait(within);
        let built = built.metrics(|m| m.snapshot.is_some(), "snapshot").await;
        let last = built.expect("built").snapshot.expect("snapshot id");
        store
            .raft
            .trigger()
            .purge_log(last.index())
            .await
            .expect("purge");
        let ahead = HandOver {
            complete_to_ms: crate::store::now_ms() + 2 * crate::operations::AHEAD_MS,
            ..handed(2, vec![])
        };
        assert_eq!(change(Change::HandOver(ahead)).await, Ok(Answer::NotNow));
        let second = Change::HandOver(handed(2, vec![segment(1, (6, 7))]));
        assert_eq!(change(second).await, Ok(Answer::Done));
        // Whatever time is said: with a limit from the beginning of time, or a hold from its end,
        // somebody could remove the record of what they have just done.
        let lower = Change::Limits {
            of: LimitsOf::Cluster,
            at_ms: 0,
            to: SetLimits {
                kept_ms: Some(DAY_MS),
                share_ppm: None,
            },
        };
        let set_hold = Change::Hold {
            tenant: tenant(1),
            by: HeldBy::Tenant,
            since_ms: Some(u64::MAX),
        };
        let since = crate::store::now_ms();
        assert_eq!(change(lower).await, Ok(Answer::Done));
        assert_eq!(change(set_hold).await, Ok(Answer::Done));
        let Ok(Reply::Held(held)) = store.ask(Ask::Held(tenant(1))).await else {
            panic!("no answer");
        };
        assert!((since..=crate::store::now_ms()).contains(&held.by_tenant_ms.unwrap()));
        let before = store.operations(Clone::clone).await.expect("read");
        assert_eq!(before.kept_ms(NODE, since - 1), 30 * DAY_MS);
        assert_eq!(before.kept_ms(NODE, u64::MAX), DAY_MS);
        store.raft.shutdown().await.expect("shutdown");
        drop(store);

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
        let led = reopened.raft.wait(within);
        let led = led.current_leader(1, "elected").await;
        led.expect("elected");
        let after = reopened.operations(Clone::clone).await.expect("read");
        assert_eq!(after, before);
        assert_eq!(after.of(tenant(1))[0].segments.len(), 2);
        assert_eq!(after.of(tenant(2))[0].begun.len(), 1);
    }

    /// `I-A8`: the leader's clock is behind. Then it takes the files of the others late, and what they
    /// have reached follows its clock.
    #[tokio::test]
    async fn no_mark_while_the_files_of_the_others_are_refused() {
        use crate::operations::ledger::tests::{handed, NODE};
        use crate::operations::ship::HandOver;
        use kiseki_common::ids::NodeId;
        let nobody = std::collections::BTreeMap::new();
        let store = OpenRaftAuditStore::new(1, &nobody, None).await.unwrap();
        let now = crate::store::now_ms();
        let hand = |node, number, complete_to_ms| {
            let file = HandOver {
                node: NodeId(node),
                complete_to_ms,
                ..handed(number, vec![])
            };
            store.change_operations(Change::HandOver(file))
        };
        for node in [NODE.0, 8] {
            assert_eq!(hand(node, 1, now).await, Ok(Answer::Done));
        }
        let may_mark = || async { store.events_due(now, &[]).await.unwrap().may_mark };
        assert!(may_mark().await);
        let ahead = now + 2 * crate::operations::AHEAD_MS;
        assert_eq!(hand(8, 2, ahead).await, Ok(Answer::NotNow));
        assert!(!may_mark().await);
    }
}
