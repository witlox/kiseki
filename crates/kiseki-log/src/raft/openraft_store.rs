//! OpenRaft-backed log store.
//!
//! Wraps a `Raft<LogTypeConfig>` handle for consensus-replicated
//! shard operations. Reads from shared state machine inner, writes
//! go through `client_write()`.
//!
//! Provides async methods matching the `LogOps` trait API. The sync
//! `LogOps` trait cannot be implemented directly because the Raft
//! layer is async, but all equivalent operations are available as
//! async methods on this type.

use std::collections::BTreeMap;
use std::sync::Arc;

use kiseki_common::ids::{OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::derive_inline_key;
use kiseki_raft::snapshot_file::load_meta;
use kiseki_raft::{
    Beginner, DiskId, FjallRaftLogStore, KisekiNode, KisekiRaftConfig, MemLogStore,
    StubNetworkFactory, TcpNetworkFactory, VoterChanges,
};
use openraft::alias::LogIdOf;
use openraft::type_config::async_runtime::WatchReceiver;
use openraft::Raft;

use super::last_about::LastAbout;
use super::state_machine::{ClusterChunkStateEntry, ShardSmInner, ShardStateMachine};
use super::types::{LogResponse, LogTypeConfig};
use crate::delta::{Delta, OperationType};
use crate::error::LogError;
use crate::intent::{PerspectiveSeq, WriteIntent};
use crate::leases::{GivenLeases, Judged, LeaseAnswer, LeaseChange, LeaseProof};
use crate::old_keys::{brings_old, is_old, Looked, StillOld};
use crate::raft_store::LogCommand;
use crate::round::Voters;
use crate::settled::Settled;
use crate::shard::{ShardInfo, ShardState};
use crate::split_merge_kernel::can_replay_unpruned_delta_log;
use crate::splitting::{Child, Splits};
use crate::traits::{AppendDeltaRequest, Placed, ReadDeltasRequest};
use kiseki_common::locks::LockOrDie;

type C = LogTypeConfig;

/// See [`OpenRaftLogStore::settled_of`].
pub(crate) struct SettledHere {
    /// The pending intents that are in the log or ruled out.
    pub gone: Vec<PerspectiveSeq>,
    /// How many of them the floor passed though the log never had them. An
    /// acknowledged one among them is lost (ADR-047 R3-1).
    pub never_in_the_log: usize,
    /// The state as the voter has to know it.
    pub applied: crate::voter::Applied,
    /// How many sequences are held above the floor.
    pub above: usize,
    pub min_acks: Option<usize>,
}

/// See [`OpenRaftLogStore::terms`].
#[derive(Clone, Debug, Default)]
pub(crate) struct Terms {
    pub voters: Voters,
    /// The last entry that this node has applied.
    pub applied: Option<LogIdOf<C>>,
    /// The disk that the applied membership names for this node.
    pub own_disk: Option<DiskId>,
    pub floor: Option<PerspectiveSeq>,
    pub min_acks: Option<usize>,
    /// The shard's key range.
    pub range: ([u8; 32], [u8; 32]),
}

fn min_acks_of(inner: &ShardSmInner) -> Option<usize> {
    Some(usize::try_from(inner.min_acks?).unwrap_or(usize::MAX))
}

/// OpenRaft-backed log store for a single shard.
///
/// Single-node Raft for now. Writes go through `client_write()`,
/// reads from the shared `ShardSmInner`.
///
/// The state machine stores full delta data, consumer watermarks,
/// and shard metadata — enabling `read_deltas`, `truncate_log`,
/// `compact_shard`, and watermark operations.
pub struct OpenRaftLogStore {
    raft: Raft<C, ShardStateMachine>,
    /// Shared between the `RaftStateMachine` apply path and outside
    /// readers (`read_deltas`, routing).
    ///
    /// **`parking_lot::Mutex`, deliberately.** Each write takes it several times, for
    /// a microsecond or less, and a snapshot, a read of many deltas and an applied
    /// batch for milliseconds. Two other kinds were measured, and neither will do:
    ///
    /// - `futures::lock::Mutex` (until 2026-12-13) lets whoever comes by take it before
    ///   a task that waits is woken: a hydrator with a backlog kept all writes out
    ///   for 20 s (`measure_sm_mutex_contention`). This one is handed on every half
    ///   millisecond or so, to whoever is parked longest. The state machine stays
    ///   parked until it has it, so writes go on: they take about twice as long.
    /// - `tokio::sync::Mutex` (until 2026-12-28) is always handed on in order, so it is
    ///   idle until the next task has been woken and polled. With 64 writers each
    ///   waited 1 to 2.6 ms at every turn, and a small PUT took 21 ms instead of 8.
    ///
    /// The guard is not `Send`, so nobody can hold it over an `await`. Outside the state
    /// machine take it by [`Self::state`] only, which does not block its thread.
    state: Arc<parking_lot::Mutex<ShardSmInner>>,
    shard_id: ShardId,
    tenant_id: OrgId,
    /// Local Raft node id (ADR-042 §4). Stashed at construction so that nobody has
    /// to look into the openraft metrics watch for it. See [`Self::node_id`].
    local_node_id: u64,
    /// Inline write rate meter (I-SF7): tracks bytes written in the
    /// current sliding window. When rate exceeds budget, the effective
    /// inline threshold drops to floor.
    inline_rate: std::sync::Mutex<InlineRateMeter>,
    /// I-SF5: whether bytes of small objects may be missing here.
    pub(crate) payload_mark: Option<Arc<crate::payloads::PayloadMark>>,
    voter_changes: VoterChanges<C>,
    pin_desk: Arc<crate::pins::PinDesk>,
    release_desk: Arc<crate::pins::ReleaseDesk>,
    /// The Raft log, if it is on a disk.
    entries: Option<FjallRaftLogStore<C>>,
    /// See [`Self::let_go`].
    looked: tokio::sync::Mutex<Looked>,
}

/// The path of the shard's snapshot, and its payload mark (I-SF5).
type OnDisk = (std::path::PathBuf, Arc<crate::payloads::PayloadMark>);

/// What the shard's state machine keeps in the data directory.
fn on_disk(data_dir: &std::path::Path, shard_id: ShardId) -> Result<OnDisk, LogError> {
    // #372 (D28a): beside the shard's Raft log, which it lets openraft purge.
    let path = data_dir
        .join("raft")
        .join(format!("shard-{}.snapshot", shard_id.0));
    let mark = crate::payloads::PayloadMark::open(&path)
        .map_err(|e| LogError::StoreConstruction(format!("payload mark: {e}")))?;
    Ok((path, mark))
}

/// Sliding-window rate meter for inline write throughput (I-SF7).
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    dead_code
)]
struct InlineRateMeter {
    /// Bytes written in the current window.
    window_bytes: u64,
    /// Window start time (epoch ms).
    window_start_ms: u64,
    /// Window duration (ms).
    window_ms: u64,
    /// Budget in bytes per second.
    budget_bytes_per_sec: u64,
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
impl InlineRateMeter {
    fn new(budget_mbps: u64) -> Self {
        Self {
            window_bytes: 0,
            window_start_ms: 0,
            window_ms: 10_000, // 10-second sliding window
            budget_bytes_per_sec: budget_mbps * 1024 * 1024,
        }
    }

    /// Record an inline write and return whether the rate is exceeded.
    fn record(&mut self, bytes: u64) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        // Reset window if expired.
        if now.saturating_sub(self.window_start_ms) > self.window_ms {
            self.window_bytes = 0;
            self.window_start_ms = now;
        }

        self.window_bytes += bytes;

        // Check if rate exceeds budget.
        let elapsed_secs = (now.saturating_sub(self.window_start_ms)).max(1) as f64 / 1000.0;
        let rate = self.window_bytes as f64 / elapsed_secs;
        rate > self.budget_bytes_per_sec as f64
    }

    /// Check if the current rate exceeds the budget (without recording).
    fn is_exceeded(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);

        if now.saturating_sub(self.window_start_ms) > self.window_ms {
            return false; // Window expired, rate is zero.
        }

        let elapsed_secs = (now.saturating_sub(self.window_start_ms)).max(1) as f64 / 1000.0;
        let rate = self.window_bytes as f64 / elapsed_secs;
        rate > self.budget_bytes_per_sec as f64
    }
}

/// What a node that does not lead `shard_id` answers to a write: who does.
fn led_by(leader: Option<u64>, shard_id: ShardId) -> LogError {
    match leader {
        Some(id) => LogError::ForwardToLeader {
            shard_id,
            leader_node_id: kiseki_common::ids::NodeId(id),
        },
        None => LogError::LeaderUnavailable(shard_id),
    }
}

/// How long a write waits for the birth of its shard.
const BIRTH_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// How long a write waits for a cut, which is given up after 2 s.
const CUT_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
/// So many bytes of the Raft log at once, when a member looks for what is under old keys.
const LOOKS_AT: usize = 4 << 20;
/// How long the member's snapshot is waited for, so that the next shard's comes after it: each one
/// holds up its shard, and is in memory as a whole.
const SNAPSHOT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// How long an entry may take. Whoever leads without a majority would wait for ever.
const ENTRY_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// What the state has under old keys.
#[derive(Clone, Copy, Default)]
struct OldInState {
    count: u64,
    /// The last entry is among them.
    is_last: bool,
    /// The state is the one after this entry of the Raft log.
    applied: u64,
}

/// How often either looks.
const SPLIT_POLL: std::time::Duration = std::time::Duration::from_millis(20);

/// The shard's Raft log at `log_path`.
fn open_log(
    log_path: &std::path::Path,
    shard_id: ShardId,
) -> Result<FjallRaftLogStore<C>, LogError> {
    // #151 (W6) — opt-in fsync coalescing. Off by default;
    // operators enable per-deployment by setting both
    // env vars. The window is a duration in microseconds
    // that a fsync request waits for stragglers; the batch
    // is the max waiters per merged fsync. See the
    // `kiseki_raft::fsync_coalescer` module docs for the
    // tuning trade-off (low values approximate the legacy
    // per-AE-round fsync; high values amortise the fsync
    // tax across more entries at the cost of a small
    // floor under low load).
    let fsync_window_us: Option<u64> = std::env::var("KISEKI_RAFT_FSYNC_WINDOW_US")
        .ok()
        .and_then(|s| s.parse().ok());
    let fsync_max_batch: Option<usize> = std::env::var("KISEKI_RAFT_FSYNC_BATCH")
        .ok()
        .and_then(|s| s.parse().ok());
    match (fsync_window_us, fsync_max_batch) {
        (Some(w), Some(b)) if w > 0 && b > 0 => {
            tracing::info!(
                shard_id = %shard_id.0,
                window_us = w,
                max_batch = b,
                "FjallRaftLogStore: fsync coalescing ON (#151 / W6)",
            );
            FjallRaftLogStore::<C>::open_with_fsync_coalescing(log_path, w, b).map_err(|e| {
                LogError::StoreConstruction(format!(
                    "fjall open (coalesced) at {}: {e}",
                    log_path.display()
                ))
            })
        }
        _ => FjallRaftLogStore::<C>::open(log_path).map_err(|e| {
            LogError::StoreConstruction(format!("fjall open at {}: {e}", log_path.display()))
        }),
    }
}

impl OpenRaftLogStore {
    /// Create a Raft log store for a shard. **Does not call
    /// `initialize()`** — handle construction is always non-blocking.
    /// Membership setup is a separate, explicit step:
    /// [`OpenRaftLogStore::initialize_membership`] is the seed-node
    /// call; followers learn membership from the leader via
    /// `AppendEntries` and never need to call it.
    ///
    /// Decoupling these two phases is what unblocks ADR-033 §4
    /// cluster-wide split: the apply hook on every node creates
    /// (and registers) the new shard's Raft group locally without
    /// blocking on votes from peers that haven't yet applied the
    /// same command. The leader of the new shard then calls
    /// `initialize_membership` once every replica is registered.
    ///
    /// When `peers` is empty, runs in single-node mode with a stub
    /// network. When `peers` contains entries, uses the multiplexed
    /// TCP transport (ADR-041).
    pub async fn new(
        node_id: u64,
        shard_id: ShardId,
        tenant_id: OrgId,
        peers: &BTreeMap<u64, String>,
        data_dir: Option<&std::path::Path>,
        inline_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    ) -> Result<Self, LogError> {
        let member = (node_id, None);
        Self::open(member, shard_id, tenant_id, peers, data_dir, inline_store).await
    }

    /// [`Self::new`] for a node whose disk is known: it stands for election
    /// only once the shard's membership names that disk.
    ///
    /// # Errors
    /// [`LogError::StoreConstruction`]: the log did not open, or its Raft did
    /// not start.
    pub async fn open(
        (node_id, disk): (u64, Option<DiskId>),
        shard_id: ShardId,
        tenant_id: OrgId,
        peers: &BTreeMap<u64, String>,
        data_dir: Option<&std::path::Path>,
        inline_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    ) -> Result<Self, LogError> {
        let config = KisekiRaftConfig::default_config();
        let mut sm_inner = ShardSmInner::new(shard_id, tenant_id);
        if let Some(store) = inline_store {
            sm_inner = sm_inner.with_inline_store(store);
        }
        let on_disk = data_dir.map(|dir| on_disk(dir, shard_id)).transpose()?;
        sm_inner.payload_mark = on_disk.as_ref().map(|(_, mark)| Arc::clone(mark));
        let state_inner = Arc::new(parking_lot::Mutex::new(sm_inner));
        let mut state_machine = ShardStateMachine::new(Arc::clone(&state_inner));
        if let Some((path, _)) = &on_disk {
            state_machine = state_machine.with_snapshot_path(path.clone());
        }

        // Select log store backend: persistent (fjall) or in-memory.
        // Errors are surfaced as `LogError::StoreConstruction(<source>)`
        // so operators see the underlying fjall / openraft failure
        // instead of the prior opaque `Unavailable`. Each call site
        // tags its phase so the message reads e.g.
        // "fjall open at /data/raft/shard-…: <fjall::Error>".
        let (raft, voter_changes, entries) = if let Some(dir) = data_dir {
            let raft_dir = dir.join("raft");
            std::fs::create_dir_all(&raft_dir).map_err(|e| {
                LogError::StoreConstruction(format!("create_dir_all({}): {e}", raft_dir.display()))
            })?;
            let log_path = raft_dir.join(format!("shard-{}", shard_id.0));
            let log_store = open_log(&log_path, shard_id)?;
            let entries = log_store.clone();
            let unread =
                |e| LogError::StoreConstruction(format!("read {}: {e}", log_path.display()));
            let snapshot = on_disk.as_ref().map(|(path, _)| load_meta::<C>(path));
            let snapshot = snapshot.transpose().map_err(unread)?.flatten();
            let changes = log_store.voter_changes(snapshot.as_ref()).map_err(unread)?;
            let state_machine = state_machine.with_voter_changes(changes.clone());
            let raft = if peers.len() > 1 {
                let network = TcpNetworkFactory::<C>::new(shard_id);
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        LogError::StoreConstruction(format!("Raft::new multi-node: {e}"))
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        LogError::StoreConstruction(format!("Raft::new single-node: {e}"))
                    })?
            };
            (raft, changes, Some(entries))
        } else {
            let log_store = MemLogStore::<C>::new();
            let changes = log_store.voter_changes();
            let state_machine = state_machine.with_voter_changes(changes.clone());
            let raft = if peers.len() > 1 {
                let network = TcpNetworkFactory::<C>::new(shard_id);
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        LogError::StoreConstruction(format!(
                            "Raft::new multi-node (mem-store): {e}"
                        ))
                    })?
            } else {
                let network = StubNetworkFactory::<C>::new();
                kiseki_raft::open((node_id, disk), config, network, log_store, state_machine)
                    .await
                    .map_err(|e| {
                        LogError::StoreConstruction(format!(
                            "Raft::new single-node (mem-store): {e}"
                        ))
                    })?
            };
            (raft, changes, None)
        };

        Ok(Self {
            raft,
            state: state_inner,
            shard_id,
            tenant_id,
            local_node_id: node_id,
            inline_rate: std::sync::Mutex::new(InlineRateMeter::new(10)), // 10 MB/s default
            payload_mark: on_disk.map(|(_, mark)| mark),
            voter_changes,
            pin_desk: Arc::default(),
            release_desk: Arc::default(),
            entries,
            looked: tokio::sync::Mutex::default(),
        })
    }

    /// Begin this shard's group, if that is safe ([`Beginner::begin`]): one
    /// attempt. A group that has begun stays as it is.
    ///
    /// # Errors
    /// [`LogError::Unavailable`]: not begun. Try again.
    pub async fn begin(
        &self,
        voters: &BTreeMap<u64, String>,
        disk: Option<DiskId>,
        made_on: Option<&BTreeMap<u64, DiskId>>,
    ) -> Result<(), LogError> {
        // A store without peers is a cluster of one.
        let alone = [(self.local_node_id, "localhost:9201".to_owned())].into();
        let voters = if voters.is_empty() { &alone } else { voters };
        let beginner = Beginner {
            group: self.shard_id,
            node: self.local_node_id,
            disk,
            voters,
            made_on,
            tls: None,
        };
        beginner.begin(&self.raft).await.map_err(|e| {
            tracing::debug!(shard_id = %self.shard_id.0, error = %e, "the shard's group does not begin yet");
            LogError::Unavailable
        })
    }

    /// The members of this shard, as this node's log has them.
    pub(crate) fn members(&self) -> BTreeMap<u64, KisekiNode> {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let nodes = metrics.membership_config.membership().nodes();
        nodes.map(|(id, node)| (*id, node.clone())).collect()
    }

    /// Whether this node is a member with the disk it has. If not it has lost
    /// one, or is new, and can vouch for nothing until the group takes it in.
    pub(crate) fn is_member_on(&self, disk: Option<DiskId>) -> bool {
        let me = self.members().remove(&self.local_node_id);
        me.is_some_and(|me| me.disk == disk)
    }

    /// [`kiseki_raft::voters_change`], for this node with this `disk`.
    pub(crate) fn voters_change(&self, disk: Option<DiskId>) -> bool {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let members = metrics.membership_config.membership();
        kiseki_raft::voters_change(members, self.local_node_id, disk)
    }

    /// Initialize the membership as it is given, asking nobody: for tests that
    /// make a group by hand. A shard begins with [`Self::begin`]. Call
    /// this ONLY on the seed node, ONLY once, and ONLY after every
    /// replica's `OpenRaftLogStore::new` has registered the shard
    /// with the multiplexed transport — otherwise the seed's vote
    /// requests race against peer registration.
    ///
    /// Idempotent against persistent restarts (`already_initialized`
    /// state is checked internally by openraft) and against
    /// repeated calls on the same handle (subsequent calls return
    /// `NotAllowed` which we map to `Ok(())`).
    pub async fn initialize_membership(
        &self,
        peers: &BTreeMap<u64, String>,
    ) -> Result<(), LogError> {
        let members: BTreeMap<u64, KisekiNode> = if peers.len() > 1 {
            peers
                .iter()
                .map(|(id, addr)| (*id, KisekiNode::new(addr)))
                .collect()
        } else {
            // Single-node fallback: same address derivation as `new`.
            let mut m = BTreeMap::new();
            let node_id = peers.keys().copied().next().unwrap_or(1);
            let addr = peers.get(&node_id).map_or("localhost:9201", String::as_str);
            m.insert(node_id, KisekiNode::new(addr));
            m
        };
        match self.raft.initialize(members).await {
            Ok(()) => Ok(()),
            // openraft returns `NotAllowed` when the group is
            // already initialized (persistent restart) — treat as
            // success so the runtime's bootstrap path is idempotent.
            Err(e) => {
                let s = format!("{e}");
                if s.contains("not allowed") || s.contains("already initialized") {
                    Ok(())
                } else {
                    tracing::warn!(error = %s, "initialize_membership failed");
                    Err(LogError::Unavailable)
                }
            }
        }
    }

    /// Check if the inline write rate is currently exceeded (I-SF7).
    ///
    /// Returns `true` if the effective inline threshold should drop
    /// to floor to prevent inline writes from starving Raft.
    #[must_use]
    pub fn inline_rate_exceeded(&self) -> bool {
        self.inline_rate
            .lock()
            .lock_or_die("openraft_store.inline_rate")
            .is_exceeded()
    }

    /// Record an inline write for rate tracking (I-SF7).
    pub fn record_inline_write(&self, bytes: u64) -> bool {
        self.inline_rate
            .lock()
            .lock_or_die("openraft_store.inline_rate")
            .record(bytes)
    }

    /// Get a shareable handle to this shard's `Raft` instance.
    ///
    /// Per ADR-041, the per-node `RaftRpcListener` owns the TCP
    /// listener; each shard registers its `Raft` handle into the
    /// listener's `RegistryHandle` so inbound RPCs route correctly.
    /// This method returns the handle that goes into
    /// `RegistryHandle::register_shard(shard_id, raft_handle)`.
    #[must_use]
    pub fn raft_handle(&self) -> Arc<openraft::Raft<C, ShardStateMachine>> {
        Arc::new(self.raft.clone())
    }

    /// This shard's current Raft **voter** node ids, read from the live
    /// membership metrics (ADR-047 phase 5b). Learners are excluded — only
    /// voters carry the durability quorum the recovery gather counts against.
    /// The set includes this node when it is itself a voter; the caller (the
    /// [`TransportIntentGatherer`](crate::intent_sync)) drops the local id
    /// before fanning out. Empty before membership is initialized.
    #[must_use]
    pub fn voter_ids(&self) -> Vec<u64> {
        self.raft
            .metrics()
            .borrow_watched()
            .membership_config
            .membership()
            .voter_ids()
            .collect()
    }

    /// The voters of the newest membership in this node's log, applied or not:
    /// a leader counts by them.
    pub(crate) fn voters(&self) -> Voters {
        let metrics = self.raft.metrics().borrow_watched().clone();
        Voters::of(&metrics.membership_config)
    }

    /// D28g stage 1: on the leader, add every configured peer that is in
    /// neither the voter nor the learner set as a learner (non-blocking).
    /// Shards have 3 placed voters (ADR-026); learners keep the full log on
    /// every other node so local reads, hydration and forwarding still work.
    /// Idempotent; a no-op on a follower. Returns how many were added.
    pub async fn ensure_learners(&self, peers: &BTreeMap<u64, KisekiNode>) -> usize {
        if !self.is_leader() || self.members_may_change().await.is_err() {
            return 0;
        }
        let known: std::collections::BTreeSet<u64> = self
            .raft
            .metrics()
            .borrow_watched()
            .membership_config
            .membership()
            .nodes()
            .map(|(id, _)| *id)
            .collect();
        let mut added = 0;
        for (id, node) in peers {
            if known.contains(id) {
                continue;
            }
            match self.raft.add_learner(*id, node.clone(), false).await {
                Ok(_) => added += 1,
                Err(e) => {
                    tracing::warn!(shard_id = %self.shard_id.0, node = id, error = %e, "add_learner failed");
                }
            }
        }
        added
    }

    /// #342: this shard's membership as the local node sees it. `matched`
    /// (each follower's or learner's replicated log index) is known only on
    /// the leader.
    #[must_use]
    pub fn membership_view(&self) -> crate::raft::MembershipView {
        let m = self.raft.metrics().borrow_watched().clone();
        let membership = m.membership_config.membership();
        let voters: std::collections::BTreeSet<u64> = membership.voter_ids().collect();
        let learners: std::collections::BTreeSet<u64> = membership
            .nodes()
            .map(|(id, _)| *id)
            .filter(|id| !voters.contains(id))
            .collect();
        let matched = m
            .replication
            .as_ref()
            .map(|r| {
                r.iter()
                    .map(|(id, l)| (*id, l.as_ref().map_or(0, openraft::LogId::index)))
                    .collect()
            })
            .unwrap_or_default();
        crate::raft::MembershipView {
            local: self.local_node_id,
            leader: m.current_leader,
            voters,
            learners,
            matched,
            committed: m.last_applied.as_ref().map_or(0, openraft::LogId::index),
            joint: membership.get_joint_config().len() > 1,
        }
    }

    /// Leader only: when each member last acknowledged Raft traffic.
    pub(crate) fn acknowledged_at(&self) -> std::collections::BTreeMap<u64, std::time::Instant> {
        self.raft
            .metrics()
            .borrow_watched()
            .heartbeat
            .iter()
            .flatten()
            .filter_map(|(id, at)| {
                let age = openraft::Instant::elapsed(&**at.as_ref()?);
                Some((*id, std::time::Instant::now().checked_sub(age)?))
            })
            .collect()
    }

    /// Whether the shard's voters are being changed (a joint configuration).
    pub(crate) fn voters_changing(&self) -> bool {
        self.raft
            .metrics()
            .borrow_watched()
            .membership_config
            .membership()
            .get_joint_config()
            .len()
            > 1
    }

    /// ADR-033 §3a, ADR-034 §2a: a split or a merge that has begun holds the
    /// members ([`Splits::holds_members`]). That lasts seconds.
    pub(crate) async fn members_may_change(&self) -> Result<(), LogError> {
        let inner = self.state().await;
        if inner.splits.holds_members() {
            return Err(LogError::ShardBusy {
                shard_id: self.shard_id,
                reason: "split in progress",
            });
        }
        Ok(())
    }

    /// Finish a change of the members that was half made
    /// ([`kiseki_raft::finish_change`]). `false`: there was none.
    ///
    /// # Errors
    /// [`LogError::Unavailable`]: not committed.
    pub(crate) async fn finish_change(&self) -> Result<bool, LogError> {
        if !self.voters().joint {
            return Ok(false);
        }
        self.members_may_change().await?;
        let finished = kiseki_raft::finish_change(&self.raft).await;
        finished.map_err(|e| {
            tracing::debug!(shard_id = %self.shard_id.0, error = %e, "a change of the members is not finished");
            LogError::Unavailable
        })
    }

    /// #342 (I-N3 step 4): promote a caught-up learner to voter.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] when the change is refused.
    pub async fn promote_learner(&self, node: u64) -> Result<(), LogError> {
        self.members_may_change().await?;
        let ids = std::collections::BTreeSet::from([node]);
        self.raft
            .change_membership(openraft::ChangeMembers::AddVoterIds(ids), true)
            .await
            .map(|_| ())
            .map_err(|e| {
                tracing::warn!(shard_id = %self.shard_id.0, node, error = %e, "promote_learner");
                LogError::Unavailable
            })
    }

    /// #342 (I-N3 step 5): remove `node` from the shard entirely, voter or
    /// learner. Only called once the remaining voters hold RF.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] when the change is refused.
    pub async fn remove_member(&self, node: u64) -> Result<(), LogError> {
        self.members_may_change().await?;
        let ids = std::collections::BTreeSet::from([node]);
        let is_voter = self.voter_ids().contains(&node);
        let change = if is_voter {
            openraft::ChangeMembers::RemoveVoters(ids)
        } else {
            openraft::ChangeMembers::RemoveNodes(ids)
        };
        self.raft
            .change_membership(change, false)
            .await
            .map(|_| ())
            .map_err(|e| {
                tracing::warn!(shard_id = %self.shard_id.0, node, error = %e, "remove_member");
                LogError::Unavailable
            })
    }

    /// Take the vote of `node`, which goes on as a learner.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] when the change is refused.
    pub(crate) async fn demote_voter(&self, node: u64) -> Result<(), LogError> {
        self.members_may_change().await?;
        let ids = std::collections::BTreeSet::from([node]);
        let change = openraft::ChangeMembers::RemoveVoters(ids);
        let made = self.raft.change_membership(change, true).await;
        made.map(|_| ()).map_err(|e| {
            tracing::warn!(shard_id = %self.shard_id.0, node, error = %e, "demote_voter");
            LogError::Unavailable
        })
    }

    /// #342 (I-N2): hand leadership to `to` before this node leaves.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] when openraft refuses.
    pub async fn transfer_leader(&self, to: u64) -> Result<(), LogError> {
        self.raft
            .trigger()
            .transfer_leader(to)
            .await
            .map_err(|_| LogError::Unavailable)
    }

    /// Is this node the **established leader** of this shard's Raft group right
    /// now (ADR-047 `LeaderSink` leadership detection)? Reads
    /// `ServerState::Leader` from the live metrics watch — a cheap, lock-free
    /// borrow, safe to poll on the committer supervisor's tick. A deposed
    /// leader flips to `Candidate`/`Follower` here as soon as openraft sees a
    /// higher term, which is the supervisor's signal to stop draining.
    #[must_use]
    pub fn is_leader(&self) -> bool {
        self.raft.is_leader()
    }

    /// The term in which this node leads the shard, if it does.
    pub(crate) fn leading_term(&self) -> Option<u64> {
        let metrics = self.raft.metrics().borrow_watched().clone();
        (metrics.current_leader == Some(metrics.id)).then_some(metrics.current_term)
    }

    /// The node id this shard's Raft group currently regards as leader, if any
    /// (ADR-047 `LeaderSink` — the `put_intent_and_fan` fan-includes-leader
    /// target). `None` during an election (no committed leader). Read from the
    /// live metrics watch.
    #[must_use]
    pub fn current_leader_id(&self) -> Option<u64> {
        self.raft.metrics().borrow_watched().current_leader
    }

    /// Propose `cmd`, if this node leads the shard. The caller sends a command
    /// that was refused with [`LogError::ForwardToLeader`] to the leader, so
    /// that must mean that it is in no log. Openraft says the same of an entry
    /// that this node logged as leader and that a snapshot of the next leader
    /// replaced, and that entry can be committed (I-L16, I-C2).
    ///
    /// # Errors
    /// [`LogError::ForwardToLeader`] or [`LogError::LeaderUnavailable`]: not
    /// proposed. [`LogError::Unavailable`]: it may be in the log or get there.
    async fn propose_as_leader(&self, cmd: LogCommand) -> Result<LogResponse, LogError> {
        let Some(term) = self.leading_term() else {
            return Err(led_by(self.current_leader_id(), self.shard_id));
        };
        let refused = match self.raft.client_write(cmd).await {
            Ok(done) => return Ok(done.data),
            Err(refused) => refused,
        };
        if let Some(hint) = refused.forward_to_leader() {
            // Who has led all the time has lost no entry. It takes none while
            // it hands the lead over.
            if self.still_leads(term).await {
                return Err(led_by(hint.leader_id, self.shard_id));
            }
        }
        tracing::warn!(shard = %self.shard_id.0, error = %refused, "a proposal has no outcome");
        Err(LogError::Unavailable)
    }

    /// Whether this node leads the shard, and has since `term`. The metrics
    /// can be behind.
    async fn still_leads(&self, term: u64) -> bool {
        let id = self.local_node_id;
        let look = self.raft.with_raft_state(move |state| {
            let vote = state.vote_ref();
            vote.is_committed() && (vote.leader_id().term, vote.leader_id().node_id) == (term, id)
        });
        look.await.unwrap_or(false)
    }

    /// Shard-local pre-flight every append shares: W4 maintenance mode and
    /// the shard's hashed-key range (`I-L15`).
    ///
    /// Both checks are taken under one lock acquisition, which is also why
    /// this exists as a helper. The six append entry points each carried
    /// their own copy of the maintenance preamble; `append_delta`'s
    /// docstring claimed it also pre-checked the key range and **no entry
    /// point did**, on either side -- the state machine stores
    /// `range_start`/`range_end` from `UpdateShardRange` and never reads
    /// them. So an out-of-range key was committed through Raft consensus and
    /// replicated, while the single-node `MemShardStore` rejected the same
    /// request at `store.rs:333`. Two implementations of one operation
    /// disagreeing is precisely what a sixth inline copy would have
    /// preserved.
    ///
    /// A comment on `append_delta_with_forwarding` asked that the preamble
    /// stay inline to keep the two methods diff-comparable during the
    /// ADR-042 §4 review. That review has landed, and six copies of a
    /// correctness check is how the drift above happened.
    pub(crate) async fn precheck_append(
        &self,
        operation: crate::delta::OperationType,
        hashed_key: &[u8; 32],
    ) -> Result<(), LogError> {
        // The shard map has a new shard once its leader has the birth. The other
        // nodes have it a moment later.
        let began = std::time::Instant::now();
        while let Err(unborn) = self.born().await {
            if began.elapsed() >= BIRTH_WAIT {
                return Err(unborn);
            }
            tokio::time::sleep(SPLIT_POLL).await;
        }
        let inner = self.state().await;
        inner.effective_state().admit_write(self.shard_id)?;
        if !inner.takes(operation, hashed_key) {
            return Err(LogError::KeyOutOfRange(self.shard_id));
        }
        Ok(())
    }

    /// ADR-059 D7: up to where this replica has applied something about the names
    /// with these `keys`. `None`: the range that it has applied does not have
    /// one of them.
    pub(crate) async fn last_about(&self, keys: &[[u8; 32]]) -> Option<SequenceNumber> {
        self.state().await.last_about(keys)
    }

    /// Wait while a split has stopped the writes about `key` (ADR-033 §3a). The
    /// voters would refuse an intent now. After the cut the shard does, and
    /// then the writer knows that it can go to the new one.
    pub(crate) async fn await_cut(&self, key: &[u8; 32]) {
        let began = std::time::Instant::now();
        while began.elapsed() < CUT_WAIT && self.state().await.splits.is_leaving(key) {
            tokio::time::sleep(SPLIT_POLL).await;
        }
    }

    /// Append a delta through Raft consensus.
    ///
    /// Accepts an `AppendDeltaRequest` (the `LogOps` trait's request type).
    /// Pre-checks maintenance mode and the shard key range before writing
    /// (see [`Self::precheck_append`]). Returns the assigned sequence
    /// number.
    ///
    /// # Errors
    /// - [`LogError::MaintenanceMode`] if the shard is in maintenance.
    /// - [`LogError::KeyOutOfRange`] if `hashed_key` is outside this
    ///   shard's replicated range.
    pub async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        self.precheck_append(req.operation, &req.hashed_key).await?;

        let cmd = LogCommand::AppendDelta {
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: req.operation.code(),
            hashed_key: req.hashed_key,
            chunk_refs: req.chunk_refs.clone(),
            payload: req.payload,
            has_inline_data: req.has_inline_data,
        };

        let resp = self.raft.client_write(cmd).await.map_err(|e| {
            if matches!(
                e,
                openraft::errors::RaftError::APIError(
                    openraft::error::ClientWriteError::ForwardToLeader(_)
                )
            ) {
                LogError::LeaderUnavailable(self.shard_id)
            } else {
                LogError::Unavailable
            }
        })?;

        resp.response().appended(self.shard_id).map(SequenceNumber)
    }

    /// Append a delta through Raft consensus, surfacing the
    /// openraft `ForwardToLeader` hint to the caller (ADR-042 §4).
    ///
    /// Identical to [`Self::append_delta`] in success behavior, but
    /// the error mapping is different:
    ///
    /// | openraft outcome                                                  | this method            | [`Self::append_delta`] |
    /// |---|---|---|
    /// | `Ok(_)`                                                           | `Ok(seq)`              | `Ok(seq)`              |
    /// | `ClientWriteError::ForwardToLeader(hint)` with `Some(leader_id)`  | `Err(ForwardToLeader)` | `Err(LeaderUnavailable)` |
    /// | `ClientWriteError::ForwardToLeader(hint)` with `None`             | `Err(LeaderUnavailable)` | `Err(LeaderUnavailable)` |
    /// | Other Raft errors                                                 | `Err(Unavailable)`     | `Err(Unavailable)`     |
    ///
    /// Callers that opt into the forwarding hint (the S3 gateway's
    /// 307-redirect path; the native client's topology-cache refresh
    /// path) use this method. Existing
    /// callers that don't yet handle `ForwardToLeader` keep using
    /// [`Self::append_delta`] and observe no behavior change.
    ///
    /// # Errors
    /// - [`LogError::MaintenanceMode`] if the shard is in maintenance.
    /// - [`LogError::ForwardToLeader`] if the local replica is a
    ///   follower and openraft knows the leader id.
    /// - [`LogError::LeaderUnavailable`] if no leader is currently known.
    /// - [`LogError::Unavailable`] for any other Raft-side write
    ///   failure.
    pub async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.precheck_append(req.operation, &req.hashed_key).await?;

        let cmd = LogCommand::AppendDelta {
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: req.operation.code(),
            hashed_key: req.hashed_key,
            chunk_refs: req.chunk_refs.clone(),
            payload: req.payload,
            has_inline_data: req.has_inline_data,
        };

        let resp = self.propose_as_leader(cmd).await?;

        resp.appended(self.shard_id).map(SequenceNumber)
    }

    /// Append a delta through Raft consensus (raw parameters).
    ///
    /// Lower-level method that accepts raw byte arrays. Prefer
    /// `append_delta` with `AppendDeltaRequest` for type safety.
    pub async fn append_delta_raw(
        &self,
        tenant_id_bytes: [u8; 16],
        operation: u8,
        hashed_key: [u8; 32],
        chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
        payload: Vec<u8>,
        has_inline_data: bool,
    ) -> Result<SequenceNumber, LogError> {
        self.precheck_append(
            crate::delta::OperationType::from_code(operation),
            &hashed_key,
        )
        .await?;

        let cmd = LogCommand::AppendDelta {
            tenant_id_bytes,
            operation,
            hashed_key,
            chunk_refs,
            payload,
            has_inline_data,
        };

        let resp = self.raft.client_write(cmd).await.map_err(|e| {
            if matches!(
                e,
                openraft::errors::RaftError::APIError(
                    openraft::error::ClientWriteError::ForwardToLeader(_)
                )
            ) {
                LogError::LeaderUnavailable(self.shard_id)
            } else {
                LogError::Unavailable
            }
        })?;

        resp.response().appended(self.shard_id).map(SequenceNumber)
    }

    /// Atomic chunk-meta-create + delta-append (Phase 16b D-4).
    /// Submits a single `ChunkAndDelta` Raft proposal so every replica
    /// applies the `cluster_chunk_state` seed and the delta together.
    pub async fn append_chunk_and_delta(
        &self,
        req: AppendDeltaRequest,
        new_chunks: Vec<crate::raft_store::NewChunkMeta>,
        inline_payloads: Vec<([u8; 32], Vec<u8>)>,
    ) -> Result<SequenceNumber, LogError> {
        self.precheck_append(req.operation, &req.hashed_key).await?;

        let cmd = LogCommand::ChunkAndDelta {
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: req.operation.code(),
            hashed_key: req.hashed_key,
            chunk_refs: req.chunk_refs.clone(),
            payload: req.payload,
            has_inline_data: req.has_inline_data,
            new_chunks,
            inline_payloads: inline_payloads
                .into_iter()
                .map(
                    |(chunk_id, payload)| crate::raft_store::InlinePayloadEntry {
                        chunk_id,
                        payload,
                    },
                )
                .collect(),
        };

        let resp = self.raft.client_write(cmd).await.map_err(|e| {
            if matches!(
                e,
                openraft::errors::RaftError::APIError(
                    openraft::error::ClientWriteError::ForwardToLeader(_)
                )
            ) {
                LogError::LeaderUnavailable(self.shard_id)
            } else {
                LogError::Unavailable
            }
        })?;

        resp.response().appended(self.shard_id).map(SequenceNumber)
    }

    /// ADR-047 PART 8 — incorporate a BATCH of async-committed intents into
    /// the Raft log as a single [`LogCommand::IncorporateIntents`] command.
    ///
    /// Replaces the per-intent `append_intent` (Finding U). Each item runs
    /// through the per-item SM gate (ADR-047 R3-1): an item whose sequence
    /// the log has, or that is at or below the settled floor, is a no-op. Atomicity is preserved across the batch — the
    /// whole apply runs under one SM-lock-held block.
    ///
    /// # Errors
    /// [`LogError::MaintenanceMode`] if the shard is draining;
    /// [`LogError::LeaderUnavailable`] if this node is not the leader;
    /// [`LogError::Unavailable`] on any other Raft client-write failure.
    pub async fn append_intents(
        &self,
        items: Vec<crate::raft_store::IncorporateItem>,
    ) -> Result<SequenceNumber, LogError> {
        // Not the range: these may have been acknowledged, and one outside it
        // would hold up all that come after it (ADR-033 §3a). Whoever takes an
        // intent checks it (`put_intent_and_fan`).
        let state = self.state().await.effective_state();
        state.admit_write(self.shard_id)?;
        if items.is_empty() {
            // Nothing to do — return the current tip so callers can rely on
            // a SequenceNumber result.
            return Ok(self.current_tip().await);
        }

        let cmd = LogCommand::IncorporateIntents { items };
        let resp = self.raft.client_write(cmd).await.map_err(|e| {
            if matches!(
                e,
                openraft::errors::RaftError::APIError(
                    openraft::error::ClientWriteError::ForwardToLeader(_)
                )
            ) {
                LogError::LeaderUnavailable(self.shard_id)
            } else {
                LogError::Unavailable
            }
        })?;

        resp.response().appended(self.shard_id).map(SequenceNumber)
    }

    /// GH #230 — ENQUEUE a batched `IncorporateIntents` command without
    /// waiting for apply (the pipelined committer's submit half).
    ///
    /// Uses `client_write_ff` + a [`openraft::impls::ProgressResponder`]:
    /// when this method returns, the command is in the Raft core's input
    /// queue — two sequential calls from one task therefore append in
    /// call order (submission order == log order). The returned future
    /// resolves once the entry is APPLIED on this leader's state machine
    /// (or errs on a Raft failure; the entry may still have committed —
    /// callers retry at-least-once and the SM dedup gate makes that
    /// exactly-once).
    ///
    /// # Errors
    /// [`LogError::MaintenanceMode`] if the shard is draining;
    /// [`LogError::Unavailable`] if the Raft core is gone.
    pub async fn submit_intents(
        &self,
        items: Vec<crate::raft_store::IncorporateItem>,
    ) -> Result<impl std::future::Future<Output = Result<(), LogError>> + Send + 'static, LogError>
    {
        {
            let inner = self.state().await;
            inner.effective_state().admit_write(self.shard_id)?;
        }
        let cmd = LogCommand::IncorporateIntents { items };
        let (responder, _commit_rx, complete_rx) = openraft::impls::ProgressResponder::new();
        self.raft
            .client_write_ff(cmd, Some(responder))
            .await
            .map_err(|_| LogError::Unavailable)?;
        let shard_id = self.shard_id;
        Ok(async move {
            let result = complete_rx.await.map_err(|_| LogError::Unavailable)?;
            let resp = result.map_err(|e| {
                if matches!(e, openraft::error::ClientWriteError::ForwardToLeader(_)) {
                    LogError::LeaderUnavailable(shard_id)
                } else {
                    LogError::Unavailable
                }
            })?;
            resp.response().appended(shard_id).map(|_| ())
        })
    }

    /// ADR-042 §4 — `append_chunk_and_delta` that surfaces
    /// `LogError::ForwardToLeader` instead of `LeaderUnavailable`.
    /// Used by [`crate::traits::LogOps::append_chunk_and_delta_with_forwarding`]
    /// and through it by [`crate::raft_shard_store::RaftShardStore`].
    pub async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
        new_chunks: Vec<crate::raft_store::NewChunkMeta>,
        inline_payloads: Vec<([u8; 32], Vec<u8>)>,
    ) -> Result<SequenceNumber, LogError> {
        self.precheck_append(req.operation, &req.hashed_key).await?;

        let cmd = LogCommand::ChunkAndDelta {
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: req.operation.code(),
            hashed_key: req.hashed_key,
            chunk_refs: req.chunk_refs.clone(),
            payload: req.payload,
            has_inline_data: req.has_inline_data,
            new_chunks,
            inline_payloads: inline_payloads.into_iter().map(Into::into).collect(),
        };

        let resp = self.propose_as_leader(cmd).await?;

        resp.appended(self.shard_id).map(SequenceNumber)
    }

    /// See [`crate::traits::LogOps::append_once`].
    ///
    /// # Errors
    /// As [`Self::append_chunk_and_delta_with_forwarding`].
    pub async fn append_once(
        &self,
        req: crate::traits::AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<LeaseProof>,
    ) -> Result<Placed, LogError> {
        let (operation, hashed_key) = (req.delta.operation, req.delta.hashed_key);
        self.precheck_append(operation, &hashed_key).await?;
        // The floor waits for the time that a sequence names, and forgets none
        // before. Judged here and not when it is applied: nodes have their own
        // clocks. What the log knows already costs nothing more.
        let (known, above) = (self.with_settled(|s| (s.covers(seq), s.len_above()))).await;
        let (now, most) = (crate::voter::wall_ms(), crate::voter::MAX_AHEAD_MS);
        let ahead = kiseki_common::time::is_too_far_ahead(seq.0.physical_ms, now, most);
        if !known && (ahead || above >= crate::settled::ABOVE_MAX) {
            tracing::error!(shard = %self.shard_id.0, above, "append refused: its clock is ahead, or the settled floor does not move");
            return Err(LogError::Unavailable);
        }
        let append = WriteIntent {
            perspective_seq: seq,
            append: req,
            idempotency_key: None,
        };
        let item = crate::committer_pipeline::intent_to_item(&append);
        let command = if under.is_empty() {
            LogCommand::Once { item }
        } else {
            let proofs = under;
            LogCommand::FencedOnce { item, proofs }
        };
        match self.propose_as_leader(command).await? {
            LogResponse::RuledOut(tip) => Ok(Placed::RuledOut(SequenceNumber(tip))),
            other => other
                .appended(self.shard_id)
                .map(|at| Placed::In(SequenceNumber(at))),
        }
    }

    /// D28k (`I-N5`): propose moving `slot` of a chunk's placement from
    /// `from` to `to`. Returns whether the compare-and-set applied.
    ///
    /// # Errors
    /// `ForwardToLeader` on a follower; `Unavailable` otherwise.
    pub async fn relocate_chunk_fragment(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        chunk_id: kiseki_common::ids::ChunkId,
        slot: u32,
        from: u64,
        to: u64,
    ) -> Result<bool, LogError> {
        let cmd = LogCommand::RelocateChunkFragment {
            tenant_id_bytes: *tenant_id.0.as_bytes(),
            chunk_id: chunk_id.0,
            slot,
            from,
            to,
        };
        let resp = self.propose_as_leader(cmd).await?;
        Ok(matches!(resp, LogResponse::DecrementOutcome(true)))
    }

    /// D28k: attach the node's relocated-placement index to this shard's
    /// state machine, backfilling relocations already applied.
    pub async fn attach_placement_overrides(
        &self,
        overrides: Arc<kiseki_common::placement_overrides::PlacementOverrides>,
    ) {
        self.state().await.attach_placement_overrides(overrides);
    }

    /// Bump a chunk's `cluster_chunk_state` refcount (Phase 16b).
    pub async fn increment_chunk_refcount(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        chunk_id: kiseki_common::ids::ChunkId,
    ) -> Result<(), LogError> {
        let cmd = LogCommand::IncrementChunkRefcount {
            tenant_id_bytes: *tenant_id.0.as_bytes(),
            chunk_id: chunk_id.0,
        };
        self.propose_as_leader(cmd).await?;
        Ok(())
    }

    /// Decrement a chunk's `cluster_chunk_state` refcount (Phase 16b).
    /// Phase 16c: returns `true` iff this apply transitioned the entry
    /// to tombstoned (refcount hit 0); the leader uses that signal to
    /// fan `DeleteFragment` out to the placement list.
    pub async fn decrement_chunk_refcount(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        chunk_id: kiseki_common::ids::ChunkId,
    ) -> Result<bool, LogError> {
        let cmd = LogCommand::DecrementChunkRefcount {
            tenant_id_bytes: *tenant_id.0.as_bytes(),
            chunk_id: chunk_id.0,
        };
        // I-C2: surface `ForwardToLeader` typed (not flattened to
        // `Unavailable`) — a follower-ingress DELETE forwards the
        // decrement to the leader via `AppendForwarder` (#111, delete
        // half). Flattening it silently dropped the cluster-track
        // decrement whenever the DELETE landed on a non-leader node.
        let resp = self.propose_as_leader(cmd).await?;
        match resp {
            LogResponse::DecrementOutcome(tomb) => Ok(tomb),
            LogResponse::CountsElsewhere => Err(LogError::CountsElsewhere(self.shard_id)),
            // Older path / unrelated responses: treat as not-tombstoned;
            // the worst that can happen is a missed fan-out, which the
            // under-replication scrub eventually catches.
            _ => Ok(false),
        }
    }

    /// Phase 16c step 3: read a single `cluster_chunk_state` row.
    pub async fn cluster_chunk_state_get(
        &self,
        tenant_id: kiseki_common::ids::OrgId,
        chunk_id: kiseki_common::ids::ChunkId,
    ) -> Option<crate::raft::state_machine::ClusterChunkStateEntry> {
        let inner = self.state().await;
        inner.chunk_row(&(tenant_id, chunk_id))
    }

    /// See [`crate::traits::LogOps::take_tombstoned_chunks`].
    pub async fn take_tombstoned_chunks(
        &self,
    ) -> Vec<(kiseki_common::ids::OrgId, kiseki_common::ids::ChunkId)> {
        std::mem::take(&mut self.state().await.newly_tombstoned)
    }

    /// The bytes of small objects that this replica has applied since it was opened.
    pub(crate) async fn inline_now(&self) -> crate::shard::InlineNow {
        let state = self.state().await;
        crate::shard::InlineNow {
            bytes: state
                .inline_bytes
                .load(std::sync::atomic::Ordering::Relaxed),
            threshold: state.config.inline_threshold_bytes,
        }
    }

    /// What this replica has taken in since it was opened.
    pub(crate) async fn taken_in(&self) -> crate::shard::TakenIn {
        self.state().await.taken_in()
    }

    /// How many living rows of chunks the shard has, those that a merge hands over. It stops
    /// counting at `most`.
    pub(crate) async fn living_chunk_rows(&self, most: usize) -> usize {
        let inner = self.state().await;
        let rows = inner.cluster_chunk_state.values();
        rows.filter(|row| !row.tombstoned).take(most).count()
    }

    /// Phase 16c step 3: iterate every `cluster_chunk_state` row.
    pub async fn cluster_chunk_state_iter(
        &self,
    ) -> Vec<(
        kiseki_common::ids::OrgId,
        kiseki_common::ids::ChunkId,
        crate::raft::state_machine::ClusterChunkStateEntry,
    )> {
        let inner = self.state().await;
        inner
            .cluster_chunk_state
            .iter()
            .map(|(key, e)| (key.0, key.1, inner.as_needed(key, e)))
            .collect()
    }

    /// See [`crate::traits::LogOps::needed_chunks`].
    pub async fn needed_chunks(&self) -> Vec<kiseki_common::ids::ChunkId> {
        self.state().await.needed_chunks()
    }

    /// Read deltas in `[from, to]` inclusive from the shard.
    ///
    /// For inline deltas (`has_inline_data=true`), reconstructs the
    /// payload from the inline store if the in-memory ciphertext was
    /// cleared by the state machine offload (I-SF5).
    pub async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        if req.from > req.to {
            return Err(LogError::InvalidRange(self.shard_id));
        }

        let inner = self.state().await;
        // `deltas` is appended in strictly increasing sequence order
        // (tip += 1, then push) and the snapshot-install path preserves
        // that order, so it is sorted ascending by `header.sequence`.
        // Binary-search to the range start and stop at `to` instead of
        // scanning the whole vec — O(log N + range), not O(total log).
        // The old O(total) scan ran on every hydrator poll, so hydration
        // degraded as the log grew (the root of #133's ~50 deltas/s) and
        // held the shared SM mutex for the whole scan.
        let start = inner
            .deltas()
            .partition_point(|d| d.header.sequence < req.from);
        let deltas: Vec<Delta> = inner.deltas()[start..]
            .iter()
            .take_while(|d| d.header.sequence <= req.to)
            .map(|d| {
                // Reconstruct inline payload from store if needed.
                // Canonical derivation (must match the apply path).
                if d.header.has_inline_data && d.payload.ciphertext.is_empty() {
                    if let Some(ref store) = inner.inline_store {
                        let inline_key = derive_inline_key(
                            d.header.shard_id,
                            &d.header.hashed_key,
                            d.header.sequence.0,
                        );
                        if let Ok(Some(data)) = store.get(&inline_key) {
                            let mut reconstructed = d.clone();
                            reconstructed.payload.ciphertext = data;
                            return reconstructed;
                        }
                    }
                }
                d.clone()
            })
            .collect();
        Ok(deltas)
    }

    /// Set or clear maintenance mode through Raft consensus.
    pub async fn set_maintenance(&self, enabled: bool) -> Result<(), LogError> {
        self.commit(LogCommand::SetMaintenance { enabled }).await
    }

    /// Update the shard's `[range_start, range_end)` key range
    /// through Raft consensus (ADR-033 §4). Used to tell a new shard its
    /// range, and by the split of a node without a control plane.
    ///
    /// # Errors
    /// `LogError::LeaderUnavailable` if the local replica is not
    /// the leader; `LogError::Unavailable` for other write failures.
    pub async fn set_shard_range(
        &self,
        range_start: [u8; 32],
        range_end: [u8; 32],
    ) -> Result<(), LogError> {
        self.commit(LogCommand::UpdateShardRange {
            range_start,
            range_end,
        })
        .await
    }

    /// Transition the shard's lifecycle state through Raft consensus
    /// (ADR-033 §3 / ADR-034 cutover gates). The W4 maintenance
    /// flag is a separate field — use `set_maintenance` for that.
    ///
    /// # Errors
    /// As `set_shard_range`.
    pub async fn set_shard_state(&self, state: ShardState) -> Result<(), LogError> {
        self.commit(LogCommand::SetShardState {
            state: state.as_u8(),
        })
        .await
    }

    /// Replace the shard's `ShardConfig` through Raft consensus.
    /// Auto-split triggers (`max_delta_count`, `max_byte_size`) read
    /// from this — every replica must agree on the thresholds or
    /// they'll fire on different writes.
    ///
    /// # Errors
    /// As `set_shard_range`.
    pub async fn set_shard_config(
        &self,
        config: crate::shard::ShardConfig,
    ) -> Result<(), LogError> {
        self.commit(LogCommand::SetShardConfig {
            max_delta_count: config.max_delta_count,
            max_byte_size: config.max_byte_size,
            inline_threshold_bytes: config.inline_threshold_bytes,
            inline_floor_bytes: config.inline_floor_bytes,
            inline_ceiling_bytes: config.inline_ceiling_bytes,
        })
        .await
    }

    /// See [`crate::traits::LogOps::raft_log_range`].
    pub(crate) fn log_range(&self) -> (u64, u64) {
        let metrics = self.raft.metrics();
        let metrics = metrics.borrow_watched();
        let purged = metrics.purged.as_ref().map_or(0, |id| id.index);
        (purged, metrics.last_log_index.unwrap_or(0))
    }

    /// The shard's state. Whoever has it may have to wait for the disk (a snapshot, an
    /// entry with inline content). Many ask, so soon after that a caller leaves its
    /// thread to others, or a few writers would stop all that the runtime does, the
    /// heartbeats too.
    async fn state(&self) -> parking_lot::MutexGuard<'_, ShardSmInner> {
        const ON_THE_THREAD: std::time::Duration = std::time::Duration::from_micros(200);
        loop {
            if let Some(state) = self.state.try_lock_for(ON_THE_THREAD) {
                return state;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// Get the current tip sequence number from the state machine.
    pub async fn current_tip(&self) -> SequenceNumber {
        let inner = self.state().await;
        SequenceNumber(inner.tip)
    }

    /// Look at what the state machine has settled (ADR-047 R3-1).
    pub(crate) async fn with_settled<T>(&self, look: impl FnOnce(&Settled) -> T) -> T {
        look(&self.state().await.settled)
    }

    /// As if the log had raised its floor to `floor`.
    #[cfg(test)]
    pub(crate) async fn settle_for_test(&self, floor: PerspectiveSeq) {
        self.state().await.settled.settle(floor);
    }

    /// The position by which this replica's log has decided on `seq`.
    pub(crate) async fn settled_at(&self, seq: PerspectiveSeq) -> Option<SequenceNumber> {
        let inner = self.state().await;
        let settled = inner.settled.covers(seq);
        settled.then_some(SequenceNumber(inner.tip))
    }

    /// Which of the `pending` intents this replica's log has settled.
    pub(crate) async fn settled_of(&self, pending: Vec<PerspectiveSeq>) -> SettledHere {
        let mut inner = self.state().await;
        let passed = inner.take_passed();
        let settled = &inner.settled;
        let lost = |seq: &&PerspectiveSeq| {
            settled.is_below(**seq) && passed.as_ref().is_some_and(|p| !p.contains(*seq))
        };
        SettledHere {
            never_in_the_log: pending.iter().filter(lost).count(),
            applied: inner.for_voter(),
            above: settled.len_above(),
            min_acks: min_acks_of(&inner),
            gone: pending.into_iter().filter(|s| settled.covers(*s)).collect(),
        }
    }

    /// What an acknowledgement is counted by, all of one applied state
    /// (ADR-047 R3-4).
    pub(crate) async fn terms(&self) -> Terms {
        let inner = self.state().await;
        Terms {
            voters: inner.applied_voters(),
            applied: inner.last_applied_log,
            own_disk: inner.applied_disk(self.local_node_id),
            floor: inner.settled.floor(),
            min_acks: min_acks_of(&inner),
            range: (inner.range_start, inner.range_end),
        }
    }

    /// When the shard's voters changed, by this node's Raft log.
    pub(crate) fn voter_changes(&self) -> VoterChanges<C> {
        self.voter_changes.clone()
    }

    /// Whether this node's Raft log of the shard is new: it has neither voted
    /// nor stored an entry.
    pub(crate) async fn is_new(&self) -> Result<bool, LogError> {
        let started = self.raft.is_initialized().await;
        started.map(|s| !s).map_err(|_| LogError::Unavailable)
    }

    /// Commit [`LogCommand::SettleFloor`].
    pub(crate) async fn settle_floor(
        &self,
        floor: PerspectiveSeq,
        membership_index: u64,
    ) -> Result<(), LogError> {
        self.commit(LogCommand::SettleFloor {
            floor: floor.0,
            membership_index,
        })
        .await
    }

    /// Commit [`LogCommand::SetMinAcks`].
    pub(crate) async fn set_min_acks(&self, min_acks: usize) -> Result<(), LogError> {
        let min_acks = u32::try_from(min_acks).unwrap_or(u32::MAX);
        self.commit(LogCommand::SetMinAcks { min_acks }).await
    }

    /// Begin split `number`, which gives the keys from `midpoint` on to `child`
    /// (ADR-033 §3a). The leader then stops the voters for them and cuts, or
    /// gives the split up.
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] if the shard's state does not allow it.
    pub async fn begin_split(
        &self,
        number: u64,
        child: ShardId,
        midpoint: [u8; 32],
    ) -> Result<(), LogError> {
        self.commit(LogCommand::BeginSplit {
            number,
            child,
            midpoint,
        })
        .await
    }

    /// Begin split `number`, which gives the whole range to the shard above
    /// (ADR-034 §2a). It goes on as in [`Self::begin_split`].
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] if the shard's state does not allow it.
    pub async fn begin_merge(&self, number: u64, into: ShardId) -> Result<(), LogError> {
        self.commit(LogCommand::BeginMerge { number, into }).await
    }

    /// Take over the part that the shard below gave away. Its counts follow
    /// ([`Self::take_counts`]).
    pub(crate) async fn join(&self, part: Child, leases: GivenLeases) -> Result<(), LogError> {
        let join = LogCommand::JoinWithCounts { part, leases };
        self.commit(join).await
    }

    /// What this replica's log says of who counts (ADR-034 §2b).
    pub(crate) async fn counts(&self) -> crate::counts::Counts {
        self.state().await.counts.clone()
    }

    /// The shard gives up no reference any more: merge `number` is cut, and the other shard is
    /// to read its counts.
    pub(crate) async fn seal_counts(&self, number: u64) -> Result<(), LogError> {
        self.commit(LogCommand::SealCounts { number }).await
    }

    /// The counts of this replica that come after `after`, in order. `None` before its log has
    /// the seal.
    pub(crate) async fn counts_to_give(
        &self,
        after: Option<crate::counts::RowKey>,
    ) -> Option<Vec<(crate::counts::RowKey, ClusterChunkStateEntry)>> {
        self.state().await.rows_to_give(after)
    }

    /// Take the next counts of the shard below.
    pub(crate) async fn take_counts(
        &self,
        part: crate::counts::CountsPart,
    ) -> Result<(), LogError> {
        self.commit(LogCommand::TakeCounts { part }).await
    }

    /// Take split `number` back, begun or not.
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] if it is cut.
    pub async fn abort_split(&self, number: u64) -> Result<(), LogError> {
        self.commit(LogCommand::AbortSplit { number }).await
    }

    /// Cut split `number`, under the membership at `membership_index`.
    pub(crate) async fn cut_split(
        &self,
        number: u64,
        membership_index: u64,
    ) -> Result<(), LogError> {
        let cut = LogCommand::CutSplit {
            number,
            membership_index,
        };
        self.commit(cut).await
    }

    /// Split `number` is over: the new shard is in the map.
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] if it is not cut, or over already.
    pub async fn end_split(&self, number: u64) -> Result<(), LogError> {
        self.commit(LogCommand::EndSplit { number }).await
    }

    /// Open this shard's log with the part of another shard that a cut gave it.
    pub(crate) async fn birth(&self, part: Child, leases: GivenLeases) -> Result<(), LogError> {
        self.commit_unborn(if leases.is_nothing() {
            LogCommand::Birth { part }
        } else {
            LogCommand::BirthWithLeases { part, leases }
        })
        .await
    }

    /// What this replica's log has cut off for `shard`, and the leases that go with it, while
    /// the split is not over.
    pub(crate) async fn part_for(&self, shard: ShardId) -> Option<(Child, GivenLeases)> {
        let inner = self.state().await;
        let part = inner.splits.to_be_born(shard)?.clone();
        // An older node cut it if there is nothing.
        let leases = inner.leases.given(part.number).cloned();
        Some((part, leases.unwrap_or_default()))
    }

    /// What this replica's log knows of the shard's splits.
    pub async fn splits(&self) -> Splits {
        self.state().await.splits.clone()
    }

    /// The shard was made by a split: its log takes nothing before its birth
    /// (ADR-033 §3a). No effect once it has that.
    pub(crate) async fn await_birth(&self) {
        let mut inner = self.state().await;
        inner.unborn = inner.tip == 0;
    }

    /// Where this shard last took something over from another one. What that
    /// had said before is not in this shard's log.
    pub(crate) async fn newest_birth(&self) -> Option<SequenceNumber> {
        let inner = self.state().await;
        inner.born.iter().map(|b| b.at).max()
    }

    /// Whether this replica has seen the shard take all that `from` had.
    pub(crate) async fn has_joined(&self, from: ShardId) -> bool {
        self.state().await.has_joined(from)
    }

    /// Whether this replica has not seen the shard's birth.
    pub(crate) async fn is_unborn(&self) -> bool {
        self.state().await.unborn
    }

    /// Refuse to propose to a shard that has no birth yet.
    async fn born(&self) -> Result<(), LogError> {
        if self.is_unborn().await {
            return Err(LogError::LeaderUnavailable(self.shard_id));
        }
        Ok(())
    }

    /// Where this node takes read pins while it leads the shard.
    pub(crate) fn pin_desk(&self) -> &Arc<crate::pins::PinDesk> {
        &self.pin_desk
    }

    /// Where it is told to end them.
    pub(crate) fn release_desk(&self) -> &Arc<crate::pins::ReleaseDesk> {
        &self.release_desk
    }

    /// Make read pins, all at one position. `None`: there is no room for that one.
    pub(crate) async fn make_pins(
        &self,
        asked: Vec<crate::pins::AskedPin>,
    ) -> Result<Vec<Option<crate::pins::PinEntry>>, LogError> {
        self.born().await?;
        match self
            .propose_as_leader(LogCommand::MakePins { asked })
            .await?
        {
            LogResponse::Pinned(made) => Ok(made),
            LogResponse::CountsElsewhere => Err(LogError::CountsElsewhere(self.shard_id)),
            _ => Err(LogError::Unavailable),
        }
    }

    /// What this member's copy of the log still has under the system keys up to `up_to`, and a step
    /// that brings it nearer to nothing (ADR-003 Rev 3, "Retiring an epoch", step 5). It makes no
    /// snapshot for that unless there is room for one.
    ///
    /// # Errors
    /// The disk's, or the member is stopping.
    pub(crate) async fn let_go(&self, up_to: u64, has_room: bool) -> Result<StillOld, LogError> {
        let mut looked = self.looked.lock().await;
        if looked.up_to != up_to {
            *looked = Looked {
                up_to,
                ..Looked::default()
            };
        }
        let mut left = StillOld::default();
        let state = self.old_in_state(up_to).await?;
        left.in_state = state.count;
        if state.count == 0 {
            looked.clean_at.get_or_insert(state.applied);
        } else {
            looked.clean_at = None;
            looked.has_seen = true;
            // The last entry stays until another one comes.
            if state.is_last && self.is_leader() {
                self.append_nothing().await?;
            }
        }
        let Some(entries) = &self.entries else {
            return Ok(left);
        };
        let (purged, last, snapshot) = {
            let metrics = self.raft.metrics();
            let metrics = metrics.borrow_watched();
            let index = |id: &Option<LogIdOf<C>>| id.as_ref().map_or(0, |id| id.index);
            let last = metrics.last_log_index.unwrap_or(0);
            (index(&metrics.purged), last, index(&metrics.snapshot))
        };
        if looked.through < purged {
            // It has not seen what was in those that are gone.
            looked.through = purged;
            looked.clean_at = None;
        }
        let mut ahead = None;
        while looked.through < last {
            let (from, up_to, entries) = (looked.through + 1, looked.up_to, entries.clone());
            let read = move || {
                let some = entries.read_apart(from, last, LOOKS_AT)?;
                let old = some.iter().filter(|entry| match &entry.payload {
                    openraft::EntryPayload::Normal(command) => brings_old(command, up_to),
                    _ => false,
                });
                let old: Vec<u64> = old.map(|entry| entry.log_id.index).collect();
                let index = |entry: Option<&<C as openraft::RaftTypeConfig>::Entry>| {
                    entry.map(|entry| entry.log_id.index)
                };
                std::io::Result::Ok((index(some.first()), index(some.last()), old))
            };
            let read = tokio::task::spawn_blocking(read).await;
            let (first, through, old) = read.map_err(|_| LogError::Unavailable)??;
            ahead = looked.found(&old, state.applied).or(ahead);
            if first != Some(from) {
                // Raft has dropped some just now, or all.
                looked.clean_at = None;
            }
            let Some(through) = through else {
                break;
            };
            looked.through = through;
        }
        // Another leader can put others in the place of those that are not applied yet.
        looked.through = looked.through.min(state.applied);
        let last_old = looked.last_old.max(ahead);
        if last_old > looked.clean_at {
            // One has come since, and a snapshot can have it.
            looked.clean_at = None;
        }
        looked.has_seen |= last_old.is_some();
        left.in_log = last_old.is_some_and(|old| old > purged);
        left.in_snapshot = looked.clean_at.is_none_or(|clean| snapshot < clean);
        left.is_guess = left.in_snapshot && !looked.has_seen;
        let Some(clean) = looked.clean_at else {
            return Ok(left);
        };
        let gone = |_| LogError::Unavailable;
        if snapshot < clean || last_old.is_some_and(|old| old > snapshot) {
            if !has_room {
                return Ok(left);
            }
            self.raft.trigger().snapshot().await.map_err(gone)?;
            let after = last_old.max(Some(clean));
            let has_it = |m: &openraft::RaftMetrics<C>| m.snapshot.map(|id| id.index) >= after;
            let waits = self.raft.wait(Some(SNAPSHOT_WAIT));
            if let Err(e) = waits.metrics(has_it, "its snapshot").await {
                tracing::warn!(shard = %self.shard_id.0, error = %e, "the snapshot is not there yet");
            }
        } else if let Some(old) = last_old.filter(|_| left.in_log) {
            self.raft.trigger().purge_log(old).await.map_err(gone)?;
        }
        Ok(left)
    }

    async fn old_in_state(&self, up_to: u64) -> Result<OldInState, LogError> {
        let mut found = OldInState::default();
        let mut apart = Vec::new();
        let store = {
            let state = self.state().await;
            let applied = state.last_applied_log.as_ref();
            found.applied = applied.map_or(0, |id| id.index);
            for delta in state.deltas() {
                let (header, bytes) = (&delta.header, &delta.payload.ciphertext);
                let is_last = header.sequence.0 == state.tip;
                if is_old(bytes, up_to) {
                    found.count += 1;
                    found.is_last |= is_last;
                } else if header.has_inline_data && bytes.is_empty() {
                    let key = (header.shard_id, header.hashed_key, header.sequence.0);
                    apart.push((derive_inline_key(key.0, &key.1, key.2), is_last));
                }
            }
            state.inline_store.clone()
        };
        let Some(store) = store.filter(|_| !apart.is_empty()) else {
            return Ok(found);
        };
        let look = move || {
            for (key, is_last) in apart {
                // One that has left meanwhile is not there any more.
                if store.get(&key)?.is_some_and(|bytes| is_old(&bytes, up_to)) {
                    found.count += 1;
                    found.is_last |= is_last;
                }
            }
            Ok(found)
        };
        let looked = tokio::task::spawn_blocking(look).await;
        looked.map_err(|_| LogError::Unavailable)?
    }

    /// An entry that says nothing. The one before it can leave the log then.
    async fn append_nothing(&self) -> Result<(), LogError> {
        let nothing = LogCommand::AppendDelta {
            tenant_id_bytes: *self.tenant_id.0.as_bytes(),
            operation: OperationType::Nothing.code(),
            hashed_key: [0; 32],
            chunk_refs: Vec::new(),
            payload: Vec::new(),
            has_inline_data: false,
        };
        self.born().await?;
        let answer = tokio::time::timeout(ENTRY_WAIT, self.propose_as_leader(nothing)).await;
        answer
            .map_err(|_| LogError::QuorumLost(self.shard_id))??
            .appended(self.shard_id)
            .map(drop)
    }

    pub(crate) async fn release_pins(
        &self,
        which: Vec<(OrgId, crate::pins::PinId)>,
    ) -> Result<(), LogError> {
        self.commit(LogCommand::ReleasePins { which }).await
    }

    /// Whether the tenant has the pin, as far as this replica has applied the log.
    pub(crate) async fn has_pin(&self, pin: &(OrgId, crate::pins::PinId)) -> bool {
        self.state().await.pins.has(pin)
    }

    pub(crate) async fn age_pins(&self, after: u64, ms: u64) -> Result<(), LogError> {
        self.commit(LogCommand::AgePins { after, ms }).await
    }

    /// The read pins that are there, as far as this replica has applied the log.
    pub async fn pins(&self) -> Vec<crate::pins::PinEntry> {
        self.state().await.pins.iter().cloned().collect()
    }

    /// See [`crate::traits::LogOps::lowest_pin`].
    pub(crate) async fn lowest_pin(&self) -> Option<SequenceNumber> {
        self.state().await.pins.lowest()
    }

    /// The number of the last addition to their age, if there is anything to count.
    pub(crate) async fn pins_counting(&self) -> Option<u64> {
        self.state().await.pins.counting()
    }

    /// Do this with a lease, if the shard was not cut after its cut number `cut`.
    pub(crate) async fn change_lease(
        &self,
        change: LeaseChange,
        cut: Option<u64>,
    ) -> Result<LeaseAnswer, LogError> {
        self.born().await?;
        let command = LogCommand::Lease { change, cut };
        match self.propose_as_leader(command).await? {
            LogResponse::Lease(answer) => Ok(answer),
            _ => Err(LogError::Unavailable),
        }
    }

    /// As [`Self::change_lease`] without the log, if there is nothing to change.
    pub(crate) async fn lease_without_change(
        &self,
        change: &LeaseChange,
        cut: Option<u64>,
    ) -> Option<LeaseAnswer> {
        let inner = self.state().await;
        let same = !inner.has_given_all() && inner.splits.last_cut() == cut;
        same.then(|| inner.leases.without_change(change)).flatten()
    }

    /// Whether a change may be made under these leases, as far as this replica has applied the
    /// log. `None`: the shard was cut after its cut number `cut`.
    pub(crate) async fn judge_leases(
        &self,
        proofs: &[LeaseProof],
        cut: Option<u64>,
    ) -> Option<Judged> {
        let inner = self.state().await;
        let same = !inner.has_given_all() && inner.splits.last_cut() == cut;
        same.then(|| inner.leases.judge(proofs, false))
    }

    /// The number of the shard's last cut, and where its log ends. `None`: it has nothing any
    /// more.
    pub(crate) async fn last_cut(&self) -> Option<(Option<u64>, SequenceNumber)> {
        let inner = self.state().await;
        let there = !inner.has_given_all();
        there.then(|| (inner.splits.last_cut(), SequenceNumber(inner.tip)))
    }

    pub(crate) async fn age_leases(&self, after: u64, ms: u64) -> Result<(), LogError> {
        self.commit(LogCommand::AgeLeases { after, ms }).await
    }

    /// The number of the last addition to the leases' age, if there is anything to count.
    pub(crate) async fn leases_counting(&self) -> Option<u64> {
        self.state().await.leases.counting()
    }

    /// Commit a command that says only whether it was carried out.
    async fn commit(&self, command: LogCommand) -> Result<(), LogError> {
        self.born().await?;
        self.commit_unborn(command).await
    }

    /// [`Self::commit`] for the one command that comes before the birth: it.
    async fn commit_unborn(&self, command: LogCommand) -> Result<(), LogError> {
        use openraft::error::ClientWriteError::ForwardToLeader;
        use openraft::errors::RaftError::APIError;
        let done = self.raft.client_write(command).await;
        let done = done.map_err(|e| match e {
            APIError(ForwardToLeader(_)) => LogError::LeaderUnavailable(self.shard_id),
            _ => LogError::Unavailable,
        })?;
        match done.data {
            crate::raft::types::LogResponse::SplitForbids => Err(LogError::ShardBusy {
                shard_id: self.shard_id,
                reason: "the state of its splits does not allow it",
            }),
            _ => Ok(()),
        }
    }

    /// PART 8 §W — the SM's last-applied Raft log index. Used by the
    /// supervisor's post-promotion wait-for-current: drain does NOT start
    /// until `applied_log_index >= committed_log_index`, so the recent set is
    /// guaranteed to cover the just-promoted leader's incoming log.
    #[must_use]
    pub fn applied_log_index(&self) -> u64 {
        self.raft
            .metrics()
            .borrow_watched()
            .last_applied
            .as_ref()
            .map_or(0, openraft::LogId::index)
    }

    /// PART 8 §W — the SM's last-committed Raft log index. Used as the bar the
    /// applied index must catch up to before draining resumes after promotion.
    #[must_use]
    pub fn committed_log_index(&self) -> u64 {
        self.raft
            .metrics()
            .borrow_watched()
            .committed
            .as_ref()
            .map_or(0, openraft::LogId::index)
    }

    /// Stop this member's Raft group, releasing its log store. Used to
    /// restart a shard in-process (#372's restart test).
    pub async fn shutdown(self) {
        let _ = self.raft.shutdown().await;
    }

    /// Check whether the shard is in maintenance mode.
    pub async fn is_maintenance(&self) -> bool {
        let inner = self.state().await;
        inner.maintenance
    }

    /// Get shard health metadata from the state machine.
    ///
    /// The lowest sequence number still visible in this shard's
    /// delta log. Returns `SequenceNumber(0)` if the delta vec is
    /// empty (no writes yet, or all GC'd). Used by the composition
    /// hydrator's compaction-gap detection per ADR-040 §D6.3
    /// (amended for issue #87) — positive evidence that compaction
    /// has GC'd entries below the returned value.
    pub async fn earliest_visible_seq(&self) -> SequenceNumber {
        let inner = self.state().await;
        if let Some(d) = inner.deltas().first() {
            return d.header.sequence;
        }
        // No delta left. If pruning ran, every sequence below the GC
        // boundary `B` is gone, and nothing above the tip exists yet, so
        // the lowest sequence that can still appear is `min(B, tip + 1)`.
        // A reader at `from` below that wants a delta that existed (it is
        // at most the tip) and was pruned (it is below `B`): positive
        // evidence of a gap (ADR-040 §D6.3), not the tip proxy #87
        // retired. Returning 0 here instead hid a fully pruned log from a
        // replica that lost its composition store (§D6.2, #370).
        match inner.gc_boundary() {
            Some(b) if b.0 > 1 => SequenceNumber(b.0.min(inner.tip.saturating_add(1))),
            _ => SequenceNumber(0),
        }
    }

    /// The shard's consumer GC boundary (I-L4): deltas with
    /// `sequence < boundary` may have been pruned by the state
    /// machine's watermark-advance GC (P3a). `0` when no consumer is
    /// registered (an un-consumed shard never prunes). Full-history
    /// replay operations (split redistribution, merge copy) refuse
    /// when this exceeds 1 — see [`crate::error::LogError::DeltaLogPruned`].
    pub async fn gc_boundary(&self) -> SequenceNumber {
        let inner = self.state().await;
        inner.gc_boundary().unwrap_or(SequenceNumber(0))
    }

    /// One consumer's SM watermark, `None` if it never registered.
    /// The shard leader's watermark-advance round (P3 / I-L4) reads
    /// this to skip `AdvanceWatermark` proposals that wouldn't move
    /// the boundary.
    pub async fn consumer_watermark(&self, consumer: &str) -> Option<SequenceNumber> {
        let inner = self.state().await;
        inner.watermarks.get(consumer)
    }

    /// Membership-add gate (P3 adversary BLOCKER): refuse to add a
    /// NEW replica to this shard's Raft group once the consumer GC
    /// boundary has advanced past 1.
    ///
    /// A fresh / wiped / replacement replica boots with composition
    /// `last_applied = 0` and replays deltas from sequence 1; with
    /// `earliest_visible_seq == boundary > 1` it sees the gap
    /// evidence and its hydrator enters PERMANENT halt (ADR-040
    /// §D6.3). A halted voter then reports hydrator position 0
    /// forever, stalling watermark advance for the whole shard.
    /// Refusal over silent wedge — same idiom as the split/merge
    /// [`LogError::DeltaLogPruned`] gates.
    ///
    /// Every path that initiates an `add_learner` or a
    /// `change_membership` voter-add against an EXISTING group MUST
    /// call this first (the in-process cluster's add paths in
    /// `test_cluster.rs` enforce the same gate against the leader's
    /// SM directly). Cluster bootstrap
    /// ([`Self::initialize_membership`]) is unaffected: a brand-new
    /// group has no registered consumers, so the boundary is 0.
    ///
    /// # Errors
    /// [`LogError::DeltaLogPruned`] when the boundary exceeds 1.
    ///
    /// TODO(composition-bootstrap): hydrate a fresh replica's
    /// composition from a peer snapshot instead of full delta replay,
    /// then lift this refusal.
    pub async fn guard_replica_add(&self) -> Result<(), LogError> {
        let boundary = self.gc_boundary().await;
        if !can_replay_unpruned_delta_log(boundary.0) {
            tracing::error!(
                shard_id = %self.shard_id.0,
                gc_boundary = boundary.0,
                "membership-add refused: delta log pruned past the consumer \
                 GC boundary — a fresh replica's hydrator would halt \
                 permanently (ADR-040 §D6.3) and stall watermark advance; \
                 follow-up: composition bootstrap under delta GC (see GH issue)",
            );
            return Err(LogError::DeltaLogPruned {
                shard_id: self.shard_id,
                gc_boundary: boundary.0,
            });
        }
        Ok(())
    }

    /// Includes Raft leader and membership info from metrics.
    pub async fn shard_health(&self) -> ShardInfo {
        // Read leader from Raft metrics.
        let leader = self
            .raft
            .current_leader()
            .await
            .map(kiseki_common::ids::NodeId);

        // Read membership from Raft metrics.
        let metrics = self.raft.metrics().borrow_watched().clone();
        let raft_members: Vec<kiseki_common::ids::NodeId> = metrics
            .membership_config
            .membership()
            .nodes()
            .map(|(id, _)| kiseki_common::ids::NodeId(*id))
            .collect();
        let voters: Vec<kiseki_common::ids::NodeId> = metrics
            .membership_config
            .membership()
            .voter_ids()
            .map(kiseki_common::ids::NodeId)
            .collect();

        let inner = self.state().await;
        ShardInfo {
            shard_id: self.shard_id,
            tenant_id: self.tenant_id,
            raft_members,
            voters,
            leader,
            tip: SequenceNumber(inner.tip),
            delta_count: inner.delta_count,
            byte_size: inner.byte_size(),
            // W4 maintenance overrides the lifecycle state in the
            // health report — it's the operator's "drain in
            // progress" signal and must be visible regardless of
            // whether the shard happens to be Splitting/Merging.
            state: inner.effective_state(),
            config: inner.config.clone(),
            range_start: inner.range_start,
            range_end: inner.range_end,
            born: inner.born.clone(),
            children: inner.splits.children().iter().map(|c| c.shard).collect(),
        }
    }

    /// Advance a consumer watermark through Raft consensus.
    pub async fn advance_watermark(
        &self,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.commit(LogCommand::AdvanceWatermark {
            consumer: consumer.to_owned(),
            position: position.0,
        })
        .await
    }

    /// Register a consumer watermark (delegates to `advance_watermark`
    /// since the state machine's `advance` handles initial registration).
    pub async fn register_consumer(
        &self,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.advance_watermark(consumer, position).await
    }

    /// Truncate deltas below the minimum consumer watermark (GC).
    ///
    /// This is a local operation — GC does not require consensus
    /// because it only removes data that all consumers have already
    /// processed.
    pub async fn truncate_log(&self) -> Result<SequenceNumber, LogError> {
        let mut inner = self.state().await;
        let gc_boundary = inner.gc_boundary().unwrap_or(SequenceNumber(0));
        let cut = inner.may_go();
        // Delete inline store entries for GC'd inline deltas (I-SF6).
        if let Some(ref store) = inner.inline_store {
            for d in &inner.deltas()[..cut] {
                if d.header.has_inline_data {
                    let _ = store.delete(&derive_inline_key(
                        d.header.shard_id,
                        &d.header.hashed_key,
                        d.header.sequence.0,
                    ));
                }
            }
        }
        inner.forget_first(cut);
        Ok(gc_boundary)
    }

    /// Compact deltas: keep only the latest delta per `hashed_key`,
    /// remove tombstones below the GC boundary.
    ///
    /// Not for production in this form, and nothing calls it there: a key
    /// stands for a name (ADR-033 §6), and the deltas about a name are not
    /// each a newer version of the one before (I-V2).
    ///
    /// Returns the number of deltas removed.
    pub async fn compact_shard(&self) -> Result<u64, LogError> {
        use std::collections::HashMap;

        let mut inner = self.state().await;
        let before = inner.deltas().len() as u64;
        let gc_boundary = inner.gc_boundary().unwrap_or(SequenceNumber(0));

        let mut latest: HashMap<[u8; 32], &Delta> = HashMap::new();
        for delta in inner.deltas() {
            let entry = latest.entry(delta.header.hashed_key).or_insert(delta);
            if delta.header.sequence > entry.header.sequence {
                *entry = delta;
            }
        }

        let mut surviving: Vec<Delta> = latest
            .into_values()
            .filter(|d| !(d.header.tombstone && d.header.sequence < gc_boundary))
            .cloned()
            .collect();

        // Delete inline store entries for compacted inline deltas (I-SF6).
        if let Some(ref store) = inner.inline_store {
            let surviving_seqs: std::collections::HashSet<u64> =
                surviving.iter().map(|d| d.header.sequence.0).collect();
            for d in inner.deltas() {
                if d.header.has_inline_data && !surviving_seqs.contains(&d.header.sequence.0) {
                    let _ = store.delete(&derive_inline_key(
                        d.header.shard_id,
                        &d.header.hashed_key,
                        d.header.sequence.0,
                    ));
                }
            }
        }

        let after = surviving.len() as u64;
        surviving.sort_by_key(|d| d.header.sequence);
        inner.set_deltas(surviving);
        inner.delta_count = after;
        inner.last_about = LastAbout::up_to(inner.tip);

        Ok(before.saturating_sub(after))
    }

    /// Get the shard ID this store manages.
    #[must_use]
    pub fn shard_id(&self) -> ShardId {
        self.shard_id
    }

    /// Get the tenant ID this store belongs to.
    #[must_use]
    pub fn tenant_id(&self) -> OrgId {
        self.tenant_id
    }

    /// The raft node id this store's local replica owns.
    #[must_use]
    pub fn node_id(&self) -> u64 {
        // The raft handle keeps this internally; openraft 0.10 exposes
        // it via the metrics watch. Avoid pulling metrics on the hot
        // path — instead we stash the value at construction time.
        self.local_node_id
    }
}

#[cfg(test)]
mod old_keys_tests;

#[cfg(test)]
mod adr044_tests {
    //! ADR-042 §4: when a write is for the leader.

    use super::*;
    use kiseki_common::ids::NodeId;
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    const SOON: Option<std::time::Duration> = Some(std::time::Duration::from_secs(20));

    fn dummy_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(
            0x044_0000_0000_0000_0000_0000_0000_0001,
        ))
    }

    #[test]
    fn who_does_not_lead_names_the_leader() {
        let known = led_by(Some(7), dummy_shard());
        let LogError::ForwardToLeader {
            shard_id,
            leader_node_id,
        } = known
        else {
            panic!("expected ForwardToLeader, got {known:?}");
        };
        assert_eq!((shard_id, leader_node_id), (dummy_shard(), NodeId(7)));
        let unknown = led_by(None, dummy_shard());
        assert!(matches!(unknown, LogError::LeaderUnavailable(id) if id == dummy_shard()));
    }

    fn request(tenant_id: OrgId) -> AppendDeltaRequest {
        AppendDeltaRequest {
            shard_id: dummy_shard(),
            tenant_id,
            operation: crate::delta::OperationType::Create,
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock::zero(NodeId(1)),
                wall: WallTime {
                    millis_since_epoch: 0,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            hashed_key: [1; 32],
            chunk_refs: Vec::new(),
            payload: vec![1],
            has_inline_data: false,
        }
    }

    /// `I-L2`: who is told to lead without a vote does not stand, whoever tells it. The one
    /// that is told is a learner here; a voter whose disk is not that of its membership is
    /// refused by the same question.
    #[tokio::test]
    async fn a_member_without_a_vote_does_not_stand_when_told_to_lead() {
        use openraft::network::v2::RaftNetworkV2 as _;
        use openraft::RaftNetworkFactory;

        let (shard, tenant) = (dummy_shard(), OrgId(uuid::Uuid::from_u128(1)));
        let ports = [(); 2].map(|()| std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let addrs = ports.map(|l| l.local_addr().unwrap().to_string());
        let peers: BTreeMap<u64, String> = (1..).zip(addrs).collect();
        let up = [1, 2].map(|id| {
            let store = crate::RaftShardStore::new(id, peers.clone(), None);
            store.set_shard_voters(shard, [1].into());
            let config = crate::shard::ShardConfig::default();
            let addr = Some(peers[&id].as_str());
            store.create_shard(shard, tenant, NodeId(id), config, addr);
            store
        });
        up[0].initialize_shard_async(shard).await.unwrap();
        let [leader, learner] = [0, 1].map(|n: usize| up[n].get_shard(shard).unwrap());
        let elected = leader.raft.wait(SOON);
        elected.current_leader(1, "elected").await.unwrap();
        // As in `single`: no other change is taken before this.
        let led = leader.raft.wait(SOON);
        led.applied_index_at_least(Some(1), "led").await.unwrap();
        let joins = KisekiNode::new(&peers[&2]);
        leader.raft.add_learner(2, joins, true).await.unwrap();

        let before = leader.raft.metrics().borrow_watched().clone();
        let me = before.membership_config.membership().get_node(&2).unwrap();
        let mut network = kiseki_raft::TcpNetworkFactory::<C>::new(shard);
        let mut network = RaftNetworkFactory::<C>::new_client(&mut network, 2, me).await;
        let last = learner.raft.metrics().borrow_watched().last_applied;
        let told = openraft::raft::TransferLeaderRequest::<C>::new(before.vote, 2, last);
        let option = openraft::network::RPCOption::new(std::time::Duration::from_secs(5));
        network.transfer_leader(told, option).await.unwrap();
        let stands = learner.raft.wait(Some(std::time::Duration::from_secs(1)));
        let stands = stands.metrics(|m| m.current_term > before.current_term, "it stands");
        assert!(stands.await.is_err(), "a term of its own");
        // openraft panics if it lets one stand that the members do not know as a voter.
        let goes_on = learner.raft.with_raft_state(|_| ()).await;
        assert!(goes_on.is_ok(), "{goes_on:?}");
        // Their runtimes must not end in async code.
        up.into_iter().for_each(std::mem::forget);
    }

    /// The only node that is up of a shard, which it leads. The other voter
    /// never answers, so nothing is committed any more.
    async fn alone(tenant: OrgId) -> Arc<OpenRaftLogStore> {
        let store = single(tenant).await;
        let silent = KisekiNode::new("127.0.0.1:2");
        store.raft.add_learner(2, silent, false).await.unwrap();
        let raft = store.raft.clone();
        tokio::spawn(async move { raft.change_membership([1, 2], false).await });
        let two = store.raft.wait(SOON);
        let two = two.metrics(|m| m.membership_config.voter_ids().count() == 2, "two");
        two.await.unwrap();
        store
    }

    async fn single(tenant: OrgId) -> Arc<OpenRaftLogStore> {
        let peers = BTreeMap::from([(1, "127.0.0.1:1".to_owned())]);
        let store = OpenRaftLogStore::new(1, dummy_shard(), tenant, &peers, None, None);
        let store = Arc::new(store.await.unwrap());
        store.initialize_membership(&peers).await.unwrap();
        let elected = store.raft.wait(SOON);
        elected.current_leader(1, "elected").await.unwrap();
        // The entry of its term, and with it the membership before that. As
        // long as this is not committed, no other one is taken.
        let led = store.raft.wait(SOON);
        led.applied_index_at_least(Some(1), "led").await.unwrap();
        store
    }

    /// The state machine may keep the state while it waits for the disk. The one
    /// thread of this runtime must not wait with those who ask for it meanwhile.
    #[tokio::test]
    async fn who_waits_for_the_state_leaves_its_thread_to_others() {
        let store = single(OrgId(uuid::Uuid::from_u128(7))).await;
        let state = Arc::clone(&store.state);
        let (has_it, held) = tokio::sync::oneshot::channel();
        let (let_go, told) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _state = state.lock();
            has_it.send(()).unwrap();
            // It ends by itself, so that a blocked thread fails the test.
            told.recv_timeout(std::time::Duration::from_secs(5)).is_ok()
        });
        held.await.unwrap();
        let asks = tokio::spawn(async move { store.current_tip().await });
        // The other task has begun to wait by the time that this one goes on.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!asks.is_finished());
        // Nobody listens any more if the holder gave up first.
        let _ = let_go.send(());
        assert!(asks.await.is_ok());
        assert!(holder.join().unwrap(), "nothing else ran meanwhile");
    }

    fn once(tenant: OrgId) -> crate::traits::AppendChunkAndDeltaRequest {
        crate::traits::AppendChunkAndDeltaRequest {
            delta: request(tenant),
            new_chunks: Vec::new(),
            inline_payloads: Vec::new(),
        }
    }

    /// `I-L16`: the leader takes no sequence that the floor would not reach for
    /// a long time, and says when the floor has passed one.
    #[tokio::test]
    async fn the_leader_judges_the_sequence_of_an_append_that_enters_once() {
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let store = single(tenant).await;
        let at = |physical_ms| {
            PerspectiveSeq(HybridLogicalClock {
                physical_ms,
                logical: 0,
                node_id: NodeId(1),
            })
        };
        let now = crate::voter::wall_ms();
        let far = at(now + 60_000 + crate::voter::MAX_AHEAD_MS);
        let answer = store.append_once(once(tenant), far, Vec::new()).await;
        assert!(matches!(answer, Err(LogError::Unavailable)), "{answer:?}");
        assert_eq!(store.with_settled(Settled::len_above).await, 0);

        let first = store
            .append_once(once(tenant), at(now), Vec::new())
            .await
            .unwrap();
        store.append_delta(request(tenant)).await.unwrap();
        let again = store
            .append_once(once(tenant), at(now), Vec::new())
            .await
            .unwrap();
        assert_eq!(first, Placed::In(SequenceNumber(1)));
        assert_eq!(again, Placed::In(SequenceNumber(2)));
        assert_eq!(store.current_tip().await, SequenceNumber(2));

        store.settle_for_test(at(now)).await;
        let late = store
            .append_once(once(tenant), at(now), Vec::new())
            .await
            .unwrap();
        assert_eq!(late, Placed::RuledOut(SequenceNumber(2)));
        assert_eq!(store.current_tip().await, SequenceNumber(2));

        // What is settled is no news: it is answered whatever the clocks say.
        store.settle_for_test(far).await;
        let known = store
            .append_once(once(tenant), far, Vec::new())
            .await
            .unwrap();
        assert_eq!(known, Placed::RuledOut(SequenceNumber(2)));
    }

    /// A leader that hands over takes no write, and has lost none.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_leader_that_hands_over_names_the_next_one() {
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let store = alone(tenant).await;
        store.raft.trigger().transfer_leader(2).await.unwrap();
        let answer = store.append_delta_with_forwarding(request(tenant)).await;
        let next = NodeId(2);
        assert!(
            matches!(answer, Err(LogError::ForwardToLeader { leader_node_id, .. }) if leader_node_id == next),
            "{answer:?}"
        );
    }

    /// A node leads, puts an append into its log and is cut off. The next leader
    /// commits that append, and the node catches up by a snapshot. Openraft then
    /// tells the waiting caller who leads, as if the append were not in the log.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_append_that_may_be_in_the_log_is_not_for_the_leader() {
        use openraft::storage::RaftSnapshotBuilder;
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let store = alone(tenant).await;
        let metrics = store.raft.metrics().borrow_watched().clone();
        let last = metrics.last_log_index.unwrap();
        let sent = {
            let store = Arc::clone(&store);
            tokio::spawn(async move { store.append_delta_with_forwarding(request(tenant)).await })
        };
        let logged = store.raft.wait(SOON);
        let logged = logged.metrics(|m| m.last_log_index > Some(last), "in the log");
        logged.await.unwrap();

        let mut machine = ShardStateMachine::new(Arc::clone(&store.state));
        let mut snapshot = machine.build_snapshot().await.unwrap();
        let committed = store.raft.metrics().borrow_watched().clone();
        let mut at = committed.last_applied.unwrap();
        at.index = committed.last_log_index.unwrap();
        snapshot.meta.last_log_id = Some(at);
        let vote = openraft::vote::Vote::new_committed(committed.current_term + 1, 2);
        let installed = store.raft.install_full_snapshot(vote, snapshot);
        installed.await.unwrap();
        let answer = sent.await.unwrap();
        assert!(matches!(answer, Err(LogError::Unavailable)), "{answer:?}");
        // One that comes now is not in the log: it is for the leader.
        let answer = store.append_delta_with_forwarding(request(tenant)).await;
        assert!(
            matches!(answer, Err(LogError::ForwardToLeader { .. })),
            "{answer:?}"
        );
    }

    /// ADR-047 R3-13: a node that catches up by a snapshot knows of the change of
    /// voters that the snapshot has, which its own log never had.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_that_is_installed_tells_of_the_voters() {
        use openraft::storage::RaftSnapshotBuilder;
        let store = alone(OrgId(uuid::Uuid::from_u128(1))).await;
        let before = store.voter_changes().newest().unwrap();
        let mut machine = ShardStateMachine::new(Arc::clone(&store.state));
        let mut snapshot = machine.build_snapshot().await.unwrap();
        let metrics = store.raft.metrics().borrow_watched().clone();
        let mut at = metrics.last_applied.unwrap();
        at.index = metrics.last_log_index.unwrap() + 5;
        assert!(at > before);
        let voters = snapshot.meta.last_membership.membership().clone();
        snapshot.meta.last_log_id = Some(at);
        snapshot.meta.last_membership = openraft::StoredMembership::new(Some(at), voters);
        let vote = openraft::vote::Vote::new_committed(metrics.current_term + 1, 2);
        let installed = store.raft.install_full_snapshot(vote, snapshot);
        installed.await.unwrap();
        assert_eq!(store.voter_changes().newest(), Some(at));
    }
}
