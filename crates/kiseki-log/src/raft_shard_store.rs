//! Raft-backed shard store for multi-node clusters.
//!
//! Wraps per-shard `OpenRaftLogStore` instances behind the async
//! `LogOps` trait (ADR-032). Each shard gets its own Raft group for
//! independent consensus. Methods are called directly from async
//! context — no sync↔async bridge needed.
//!
//! Phase I2: multi-node Raft consensus with in-memory Raft log
//! (`MemLogStore`). Durability via Raft replication to majority.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_common::cluster_nodes::ClusterNodes;
use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::InlineKey;

use crate::delta::Delta;
use crate::error::LogError;
use crate::fence::{FenceOrder, FenceStamp};
use crate::intent::{
    FjallIntentStore, InMemIntentStore, IntentError, IntentStore, PerspectiveSeq, WriteIntent,
};
use crate::intent_sync::{
    build_shard_aux_dispatcher, fetch_consumer_positions, TransportIntentGatherer,
};
use crate::member_watch::{Answer, MemberWatch, Round, Voters};
use crate::old_keys::{intent_is_old, StillOld};
use crate::raft::openraft_store::SettledHere;
use crate::raft::state_machine::ClusterChunkStateEntry;
use crate::raft::OpenRaftLogStore;
use crate::raft_intent_sink::RaftLogIncorporationSink;
use crate::round::{
    all_others_complete, barred, next_floor, Cutting, Gathered, Settling, Views, LAG_MS,
};
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::shard_committer::{Ask, PeerIntentGatherer, ShardCommitter};
use crate::splitting::Splits;
use crate::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, Placed, ReadDeltasRequest,
    HYDRATOR_CONSUMER,
};
use crate::voter::Bar;
use kiseki_common::locks::LockOrDie;
use kiseki_raft::tcp_transport::DispatchOutcome;
use kiseki_raft::{DiskId, KisekiNode, PeerDisks};

mod forced;
mod leasing;
mod leftovers;
mod pinning;
pub use forced::{Approval, Away, Beside, NotForced};
pub use leasing::{DrainsForFn, FilesHereFn, LeaseCall, LeaseHooks, LeaseSaid};

/// Default min durable copies for an acked decoupled write when
/// `KISEKI_MIN_ACKS` is unset — mirrors the chunk D-5 default (2-of-N).
const DEFAULT_MIN_ACKS: usize = 2;

/// Per-tick interval for a shard's committer supervisor (ADR-047 `LeaderSink`).
/// The supervisor polls leadership + drains (leader) or self-prunes (follower)
/// each tick; short enough that an idle shard's single pending intent is
/// incorporated within ~one hydrator cadence.
const COMMITTER_INTERVAL: Duration = Duration::from_millis(50);

/// How long the leader waits until its own seal is lifted: for its acks that
/// are on their way to the disk.
const SEAL_LIFT_MAX: Duration = Duration::from_secs(1);

/// Per-peer timeout for the `intent_put` fan — bounded like the chunk
/// fan-out so a single slow/dead peer cannot stall the producer's fast-ack.
const INTENT_FAN_PEER_TIMEOUT: Duration = Duration::from_secs(3);

/// A spawned per-shard committer task: its shutdown signal + join handle, so
/// [`RaftShardStore::shutdown`] / `Drop` can stop it cleanly. The loop runs on
/// a dedicated `std::thread` holding the Raft runtime handle (the
/// `raft_intent_sink` threading contract — never a tokio worker).
struct ShardCommitterHandle {
    shutdown: tokio::sync::watch::Sender<bool>,
    join: std::thread::JoinHandle<()>,
}

/// Holds an `Arc<OpenRaftLogStore>` so it can be passed BY VALUE as the
/// committer sink's [`IntentLogAppender`].
///
/// `RaftLogIncorporationSink::new` takes the appender by value, but the shard's
/// `OpenRaftLogStore` lives behind an `Arc` (shared with the `shards` map). The
/// inherent `IntentLogAppender for OpenRaftLogStore` impl in `raft_intent_sink`
/// can't be moved out of the `Arc`; this thin wrapper forwards through the
/// clone instead.
struct OpenRaftAppender {
    store: Arc<OpenRaftLogStore>,
}

impl crate::raft_intent_sink::IntentLogAppender for OpenRaftAppender {
    async fn append_intents(
        &self,
        items: Vec<crate::raft_store::IncorporateItem>,
    ) -> Result<(), LogError> {
        crate::raft_intent_sink::IntentLogAppender::append_intents(&*self.store, items).await
    }
}

/// Raft-backed shard store for multi-node clusters.
///
/// Holds a map of `ShardId → OpenRaftLogStore`. Each shard has its
/// own Raft group with independent leader election. The `LogOps`
/// trait methods are async (ADR-032), so callers await directly
/// without sync↔async bridging.
///
/// When `data_dir` is set, uses `FjallRaftLogStore` for persistent
/// Raft state (Phase 12b; ADR-022 rev-2). When `None`, uses
/// in-memory `MemLogStore`.
///
/// **ADR-041 multiplexed transport.** All shards on this node share
/// a single `RaftRpcListener`, lazily initialized on the first
/// `create_shard(... raft_addr=Some(addr) ...)` call. Subsequent
/// shards register their `Raft` handle with the same listener via
/// the cloned `RegistryHandle`. Pre-ADR-041, each shard tried to
/// `spawn_rpc_server` on its own — the second call hit `EADDRINUSE`
/// silently and that shard's cross-node messages never arrived.
pub struct RaftShardStore {
    shards: SharedShards,
    /// The merged shards that are gone. The control plane has the list.
    closed: Mutex<HashMap<ShardId, crate::counts::ClosedShard>>,
    /// Whether the groups that were told to stop have ended.
    ending: Mutex<HashMap<ShardId, Arc<AtomicBool>>>,
    /// Per-shard ADR-047 [`IntentStore`]s. Populated by `create_shard`
    /// alongside the Raft group so a peer can SERVE its intent state via the
    /// `IntentSync` aux dispatcher. Empty + inert in production this phase (no
    /// producer writes intents, no committer task queries) — the gatherer is
    /// only invoked by the 5c/5d committer task. Durable
    /// ([`FjallIntentStore`]) when `data_dir` is set, else
    /// [`InMemIntentStore`], mirroring the shard log store's persistence
    /// choice.
    intent_stores: Mutex<HashMap<ShardId, Arc<dyn IntentStore>>>,
    /// I-V3: per durable shard (one with a supervisor), the read
    /// barrier's on-demand recovery rounds. Shared with the aux
    /// dispatcher's barrier closure, which looks its shard up per call.
    read_recovery: SharedReadRecovery,
    /// Shards whose per-shard [`IntentStore`] opened DURABLY (a
    /// [`FjallIntentStore`], not the [`InMemIntentStore`] degrade). The
    /// decoupled-ack path (`put_intent_and_fan` + the committer spawn) runs
    /// ONLY for a shard in this set — acking on a non-durable intent loses
    /// data on crash (the F-P5b-rpc-1 obligation). A shard with `data_dir =
    /// None` (in-memory test cluster) is NOT durable and so is absent here.
    durable_intent_shards: Mutex<HashSet<ShardId>>,
    /// Minimum durable copies (local + remote acks) for an acked decoupled
    /// write. From `KISEKI_MIN_ACKS`, else [`DEFAULT_MIN_ACKS`]. Mirrors the
    /// chunk D-5 quorum default.
    min_acks: usize,
    /// Per-shard async committer tasks spawned for each shard whose intent
    /// store opened durably (ADR-047 §F-P5b-rpc-1 — no committer on a
    /// non-durable shard). Stopped in [`Self::shutdown`] / `Drop`.
    committers: Mutex<HashMap<ShardId, ShardCommitterHandle>>,
    /// #261 gate threshold, read from the environment once at construction
    /// — `put_intent_and_fan` is the hot path and must not touch `getenv`
    /// per ack. `0` disables the gate.
    intent_backlog_limit: u64,
    node_id: u64,
    /// Asked each time: a shard store that kept the list of its start would drop the voters
    /// that came later.
    nodes: ClusterNodes,
    /// Dedicated runtime for Raft async operations. Kept separate from
    /// the server's main runtime so NFS/FUSE threads can call `block_on`
    /// without nesting, and for Raft RPC server + bootstrap.
    rt: tokio::runtime::Runtime,
    data_dir: Option<PathBuf>,
    /// ADR-049 phase 5a continued: per-tier-resolved base for
    /// per-shard `IntentStore` keyspaces. When set, `create_shard`
    /// opens the `FjallIntentStore` at
    /// `intent_store_base/<shard_id>/intents/` instead of
    /// `data_dir/<shard_id>/intents/`. Defaults to `None` (legacy
    /// `data_dir`-relative path) so single-host / dev / CI deployments
    /// keep working without operator setup.
    intent_store_base: Option<PathBuf>,
    /// How often this node has started.
    node_starts: u32,
    maintenance: Arc<crate::maintenance::Maintenance>,
    inline_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    /// D28k: the node's relocated-placement index, attached to every shard.
    placement_overrides: Option<Arc<kiseki_common::placement_overrides::PlacementOverrides>>,
    /// Per-node Raft RPC listener registry handle. `None` until the
    /// first `create_shard` with `Some(raft_addr)` lazily binds the
    /// listener; from then on all shards on this node register here.
    listener_registry: Mutex<Option<kiseki_raft::tcp_transport::RegistryHandle>>,
    /// Optional Raft transport metrics. When set via
    /// `with_transport_metrics`, the lazy listener init wires them
    /// in via `RaftRpcListener::with_metrics(...)`.
    transport_metrics: Mutex<Option<Arc<kiseki_raft::transport_metrics::RaftTransportMetrics>>>,
    /// W12 (2026-06-02): per-shard intent-fan coalescer (producer-side).
    /// Spawned in `create_shard` for every shard whose intent store opened
    /// durably (the F-P5b-rpc-1 obligation). `put_intent_and_fan` routes
    /// through this so up to `KISEKI_INTENT_FAN_BATCH_MAX` PUTs share one
    /// local `put_batch` + one `intent_put` RPC per peer, amortising the
    /// fjall WAL sync and dropping the cluster-wide fan RPC volume by 4-8×.
    intent_fan_coalescers: IntentFanCoalescerMap,
    /// P3 / I-L4 — NODE-LOCAL reported consumer positions, keyed by
    /// `(shard, consumer)`, monotonic max. Written by
    /// [`LogOps::report_consumer_position`] (the hydrator's per-poll
    /// report — synchronous, infallible, never touches Raft); read by
    /// the `consumer_positions` aux dispatcher (serving the shard
    /// leader's gather) and by the local supervisor's own gather leg.
    /// Shared (`Arc`) so `create_shard` can hand a clone to the
    /// per-shard dispatcher closure and supervisor task.
    consumer_positions: SharedConsumerPositions,
    /// ADR-040 §D6.2: serves shard-base pages to peers. Set by the runtime
    /// once the composition store exists; until then the tag is refused.
    shard_base_source: crate::intent_sync::SharedShardBaseSource,
    /// How a leader finds out whether its shard has a file. Set by the server.
    lease_hooks: Arc<std::sync::OnceLock<LeaseHooks>>,
    /// D28g: each shard's placed voters (ADR-026). A shard absent here, or
    /// with an empty list, has every configured peer as a voter (the bootstrap
    /// shard, and shards created before placement).
    shard_voters: Mutex<HashMap<ShardId, Vec<u64>>>,
    /// #342 / ADR-035 §2: nodes being drained, from the control plane.
    /// Never added as learners; the drain driver moves their voter slots.
    draining: SharedDraining,
    /// The time the settled floors of this node's shards have reached
    /// ([`LogOps::settled_ms`]).
    settled_ms: Arc<AtomicU64>,
    /// The disks of the other nodes.
    peer_disks: PeerDisks,
    /// The disks that the nodes had when a shard was made
    /// ([`Self::note_new_shard`]).
    made_on: Mutex<HashMap<ShardId, BTreeMap<u64, DiskId>>>,
}

/// How often a node asks the others for their disks.
const PEER_DISKS_EVERY: Duration = Duration::from_secs(1);

/// `KISEKI_INTENT_FLUSH_INTERVAL_MS`; `0` syncs every write.
fn intent_flush_interval_ms() -> u64 {
    std::env::var("KISEKI_INTENT_FLUSH_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_INTENT_FLUSH_INTERVAL_MS)
}

/// The node-local copy of the control plane's draining set (#342).
pub type SharedDraining = Arc<std::sync::RwLock<std::collections::BTreeSet<u64>>>;

/// P3 / I-L4: the node-local `(shard, consumer) → position` report map.
/// See [`RaftShardStore::consumer_positions`].
type SharedConsumerPositions = Arc<Mutex<HashMap<(ShardId, String), SequenceNumber>>>;

/// W12 (2026-06-02): per-shard handle map for the intent-fan coalescer.
/// Aliased so the field declaration on [`RaftShardStore`] stays inside the
/// `type_complexity` clippy budget.
/// Everything `put_intent_and_fan` needs for one shard, behind ONE lock.
///
/// The #261 backlog signal lives here rather than in a map of its own so the
/// ack path's existing coalescer lookup returns both in a single acquisition.
/// A separate map would have added a third `Mutex<HashMap>` acquisition per
/// ack to a path that already takes two — and after the 2026-12-13 barging
/// -lock starvation, adding uninstrumented lock traffic to the hot write
/// path is not a tradeoff worth making for one atomic read.
#[derive(Clone)]
struct ShardAckPath {
    coalescer: crate::intent_fan_coalescer::IntentFanCoalescer,
    /// Acked-but-unincorporated backlog, written by this shard's committer
    /// drain tick and read by the ack gate. Shared with the drain.
    backlog: Arc<AtomicU64>,
    floor: Arc<FloorSignals>,
}

/// What a shard's supervisor tells the ack path about ADR-047 R3-2.
#[derive(Default)]
struct FloorSignals {
    /// The shard's `min_acks`, once it is applied here. 0 before, and nothing
    /// is acknowledged then.
    min_acks: AtomicUsize,
    /// How many sequences the log holds above the floor.
    above: AtomicU64,
}

/// A drain leaves a shard at least this many voters.
pub const DRAINED_VOTERS: usize = 3;

/// The `min_acks` of a new shard with `voters` voters, for good. A majority of
/// more than [`DRAINED_VOTERS`] could be out of reach after a drain.
fn shard_min_acks(configured: usize, voters: usize) -> usize {
    configured.max(voters.min(DRAINED_VOTERS) / 2 + 1)
}

/// Sequences above the floor at which the leader alarms: the floor does not
/// move, because too few voters that lost nothing answer.
const ABOVE_ALARM: usize = 500_000;

/// How long an intent waits for a new shard to have its `min_acks`.
const MIN_ACKS_WAIT: Duration = Duration::from_secs(5);

/// How many counts one entry of the log brings from a shard that was merged into another one: some
/// hundred kilobytes, so that writes come in between.
const COUNTS_AT_ONCE: usize = 1_000;

/// How often [`RaftShardStore::create_shard`] tries to open a shard's log.
const TRIES: u32 = 5;

type IntentFanCoalescerMap = Mutex<HashMap<ShardId, ShardAckPath>>;

/// Default flush cadence for the intent store's group commit (#212).
/// Matches `KISEKI_CHUNK_FLUSH_INTERVAL_MS` / the composition flusher.
const DEFAULT_INTENT_FLUSH_INTERVAL_MS: u64 = 100;

impl RaftShardStore {
    /// Create a new (empty) Raft shard store.
    ///
    /// Spawns a dedicated tokio runtime for Raft async operations.
    /// When `data_dir` is `Some`, Raft log state is persisted to the
    /// fjall keyspace and survives restart. When `None`, uses
    /// in-memory log (volatile).
    ///
    /// ADR-047: decoupled-ack is THE write path for async-eligible surfaces
    /// (no capability gate). `create_shard` spawns a per-shard async
    /// committer for every shard whose intent store opens durably (the
    /// F-P5b-rpc-1 obligation — incorporating from a non-durable store
    /// could surface an intent a crash would lose). `put_intent_and_fan`
    /// performs the quorum intent-write. `min_acks` is read from
    /// `KISEKI_MIN_ACKS` (else [`DEFAULT_MIN_ACKS`]).
    #[must_use]
    pub fn new(node_id: u64, nodes: impl Into<ClusterNodes>, data_dir: Option<PathBuf>) -> Self {
        let min_acks = std::env::var("KISEKI_MIN_ACKS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n >= 1)
            .unwrap_or(DEFAULT_MIN_ACKS);
        // Build the Raft runtime on a background thread to avoid
        // "cannot start a runtime from within a runtime" when called
        // from an async context (e.g., run_main on the server's tokio runtime).
        // Default to half of available CPUs (min 4). Leaves the other
        // half for the S3/NFS gateway runtime, OS, and other processes.
        // Override with KISEKI_RAFT_THREADS for tuning.
        let raft_threads = std::env::var("KISEKI_RAFT_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(8, |n| (n.get() / 2).max(4))
            });
        tracing::info!(threads = raft_threads, "Raft runtime");
        let rt = std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(raft_threads)
                .thread_name("kiseki-raft")
                .enable_all()
                .build()
                .expect("failed to create Raft runtime")
        })
        .join()
        .expect("Raft runtime thread panicked");
        Self {
            shards: Arc::default(),
            closed: Mutex::default(),
            ending: Mutex::default(),
            intent_stores: Mutex::new(HashMap::new()),
            read_recovery: Arc::new(Mutex::new(HashMap::new())),
            durable_intent_shards: Mutex::new(HashSet::new()),
            intent_backlog_limit: crate::committer_pipeline::intent_backlog_limit_from_env(),
            settled_ms: Arc::default(),
            peer_disks: PeerDisks::default(),
            made_on: Mutex::default(),
            min_acks,
            committers: Mutex::new(HashMap::new()),
            node_id,
            nodes: nodes.into(),
            rt,
            data_dir,
            intent_store_base: None,
            node_starts: 0,
            inline_store: None,
            placement_overrides: None,
            maintenance: Arc::default(),
            listener_registry: Mutex::new(None),
            transport_metrics: Mutex::new(None),
            intent_fan_coalescers: Mutex::new(HashMap::new()),
            consumer_positions: Arc::new(Mutex::new(HashMap::new())),
            shard_base_source: Arc::new(std::sync::OnceLock::new()),
            lease_hooks: Arc::new(std::sync::OnceLock::new()),
            shard_voters: Mutex::new(HashMap::new()),
            draining: Arc::new(std::sync::RwLock::new(std::collections::BTreeSet::new())),
        }
    }

    /// Attach the per-node Raft transport metrics. Must be called
    /// BEFORE the first `create_shard` with `Some(raft_addr)` —
    /// otherwise the lazy-init listener spawns without metrics.
    /// The runtime wires this from `KisekiMetrics::raft_transport`.
    pub fn set_transport_metrics(
        &self,
        metrics: Arc<kiseki_raft::transport_metrics::RaftTransportMetrics>,
    ) {
        let mut guard = self
            .transport_metrics
            .lock()
            .lock_or_die("raft_shard_store.transport_metrics");
        *guard = Some(metrics);
    }

    /// `I-O6`: whether the cluster is in maintenance, as far as this node knows.
    #[must_use]
    pub fn maintenance(&self) -> &Arc<crate::maintenance::Maintenance> {
        &self.maintenance
    }

    /// D28k: attach the node's relocated-placement index. Every shard group
    /// created after this feeds it on apply.
    #[must_use]
    pub fn with_placement_overrides(
        mut self,
        overrides: Arc<kiseki_common::placement_overrides::PlacementOverrides>,
    ) -> Self {
        self.placement_overrides = Some(overrides);
        self
    }

    /// D28k (`I-N5`): propose moving one placement slot of a chunk row in
    /// `shard_id`. Returns whether the compare-and-set applied.
    ///
    /// # Errors
    /// Unknown shard, `ForwardToLeader` on a follower, or `Unavailable`.
    pub async fn relocate_chunk_fragment(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
        slot: u32,
        from: u64,
        to: u64,
    ) -> Result<bool, LogError> {
        let store = self.get_shard(shard_id)?;
        store
            .relocate_chunk_fragment(tenant_id, chunk_id, slot, from, to)
            .await
    }

    /// Set the inline store for small-file content (ADR-030).
    #[must_use]
    pub fn with_inline_store(
        mut self,
        store: Arc<dyn kiseki_common::inline_store::InlineStore>,
    ) -> Self {
        self.inline_store = Some(store);
        self
    }

    /// Tell the store how often this node has started. The number grows by one,
    /// but is drawn anew when it is lost; requests about fences may then be
    /// refused until the next term. MUST be called before the first `create_shard`.
    #[must_use]
    pub fn with_node_starts(mut self, starts: u32) -> Self {
        self.node_starts = starts;
        self
    }

    /// ADR-049 phase 5a continued: override the base directory under
    /// which per-shard `FjallIntentStore` keyspaces open. Each shard
    /// will be created at `base/<shard_id>/intents/` instead of the
    /// pre-ADR-049 `data_dir/<shard_id>/intents/`.
    ///
    /// Set by `runtime.rs` from `BootTierPaths::intent_store_base()`
    /// — falls back to `data_dir` when the pointer file doesn't
    /// supply an `IntentStore` tier (first boot, single-host dev).
    /// MUST be called before the first `create_shard`.
    #[must_use]
    pub fn with_intent_store_base(mut self, base: PathBuf) -> Self {
        self.intent_store_base = Some(base);
        self
    }

    /// Ensure the multiplexed Raft listener (ADR-041) is running on
    /// `addr` and return a clone of its registry handle. Idempotent:
    /// the second call with a different `addr` is ignored — the
    /// existing listener (already-created on first call) wins.
    ///
    /// The runtime calls this BEFORE the first `create_shard` so the
    /// control-plane Raft group can register with the same listener
    /// as the per-shard groups (one port per node, ADR-041 §"Lifecycle").
    ///
    /// Returns the registry handle the runtime needs to call
    /// `register_shard` on for the control-plane group; the per-shard
    /// `create_shard` calls register through the same handle
    /// internally.
    pub fn ensure_listener_started(
        &self,
        addr: &str,
    ) -> kiseki_raft::tcp_transport::RegistryHandle {
        let mut guard = self
            .listener_registry
            .lock()
            .lock_or_die("raft_shard_store.listener_registry");
        if let Some(existing) = guard.as_ref() {
            return existing.clone();
        }
        let mut listener = kiseki_raft::tcp_transport::RaftRpcListener::new(addr.to_owned(), None);
        if let Some(m) = self
            .transport_metrics
            .lock()
            .lock_or_die("raft_shard_store.transport_metrics")
            .as_ref()
        {
            listener = listener.with_metrics(Arc::clone(m));
        }
        let reg = listener.registry();
        if let Some(dir) = &self.data_dir {
            // With a new id this node would count as one that lost its disk.
            let disk = DiskId::of(dir).unwrap_or_else(|e| panic!("the id of this disk: {e}"));
            reg.keep_on(disk);
        }
        self.watch_peer_disks();
        let handle = self.rt.handle().clone();
        handle.spawn(async move {
            if let Err(e) = listener.run().await {
                tracing::warn!(error = %e, "Raft RPC listener exited");
            }
        });
        tracing::info!(addr = %addr, "Raft RPC listener spawned (multiplexed, ADR-041)");
        *guard = Some(reg.clone());
        reg
    }

    /// Ask the other nodes for their disks, for as long as this store lives.
    fn watch_peer_disks(&self) {
        let shards = Arc::downgrade(&self.shards);
        let disks = self.peer_disks.clone();
        let (nodes, me) = (self.nodes.clone(), self.node_id);
        self.rt.handle().spawn(async move {
            for round in 0_usize.. {
                let Some(shards) = shards.upgrade() else {
                    return;
                };
                let mut groups: Vec<ShardId> = {
                    let shards = shards.lock().lock_or_die("raft_shard_store.shards");
                    shards.keys().copied().collect()
                };
                drop(shards);
                // Not every node has every shard open.
                groups.sort_unstable_by_key(|group| group.0);
                if let Some(group) = round.checked_rem(groups.len()).map(|i| groups[i]) {
                    let mut others = nodes.who_can_have().raft().clone();
                    others.remove(&me);
                    disks.ask(&others, group, None).await;
                }
                tokio::time::sleep(PEER_DISKS_EVERY).await;
            }
        });
    }

    /// The disk this node keeps its groups on. `None`: it keeps nothing.
    fn disk(&self) -> Option<DiskId> {
        let registry = self.listener_registry.lock();
        let registry = registry.lock_or_die("raft_shard_store.listener_registry");
        registry.as_ref()?.disk()
    }

    /// `shard_id` was made when the control plane's members had `disks`. For a
    /// node that still has that disk, an empty log means that the shard's group
    /// has not begun, and not that the log is lost.
    pub fn note_new_shard(&self, shard_id: ShardId, disks: &BTreeMap<u64, DiskId>) {
        let mut made_on = self.made_on.lock().lock_or_die("raft_shard_store.made_on");
        made_on.insert(shard_id, disks.clone());
    }

    /// The members of `shard_id` that have another disk than the shard's
    /// membership says. They have lost what they had.
    #[must_use]
    pub fn lost_members(&self, shard_id: ShardId) -> std::collections::BTreeSet<u64> {
        let Ok(store) = self.get_shard(shard_id) else {
            return std::collections::BTreeSet::new();
        };
        self.peer_disks.lost(&store.members())
    }

    /// The members of `shard_id` whose disk is not known now, as they did not say. One of them may
    /// have lost it.
    #[must_use]
    pub fn members_on_unknown_disks(&self, shard_id: ShardId) -> BTreeSet<u64> {
        let members = self.membership_view(shard_id).into_iter();
        let members = members.flat_map(|v| v.voters.into_iter().chain(v.learners));
        let known = self.peer_disks.answered();
        members
            .filter(|n| *n != self.node_id && !known.contains(n))
            .collect()
    }

    /// How many voters `shard_id` was made with.
    #[must_use]
    pub fn placed_voters(&self, shard_id: ShardId) -> usize {
        let placed = self.voters_placed(shard_id).len();
        if placed == 0 {
            return self.nodes.who_can_have().len();
        }
        placed
    }

    /// The Raft address of `node`, if there is such a node.
    fn addr_of(&self, node: u64) -> Option<String> {
        self.nodes.who_can_have().raft().get(&node).cloned()
    }

    /// Borrow the dedicated Raft tokio runtime handle. The
    /// `cluster_control` module needs this so it can run its own
    /// `Raft::new` / `client_write` futures on the same runtime as
    /// the per-shard Raft groups (mixing runtimes deadlocks tokio's
    /// reactor when openraft awaits cross-runtime).
    #[must_use]
    pub fn raft_runtime_handle(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    /// Sync lookup of a shard's tenant. Returns `None` if the shard
    /// is unknown to this node. Used by `cluster_control::ApplyHook`
    /// (sync trait) to find the tenant of a source shard before
    /// locally creating the new (split-target) shard's Raft group on
    /// every replica.
    #[must_use]
    pub fn shard_tenant(&self, shard_id: ShardId) -> Option<OrgId> {
        let store = self.get_shard(shard_id).ok()?;
        self.shard_health_blocking(&store).ok().map(|i| i.tenant_id)
    }

    /// Sync availability check: does this node already host the
    /// shard's Raft group? Used by `cluster_control::ApplyHook` to
    /// stay idempotent — replaying `PrepareSplit` on a node that
    /// already has the new shard must not double-create it.
    #[must_use]
    pub fn has_shard(&self, shard_id: ShardId) -> bool {
        self.shards
            .lock()
            .lock_or_die("raft_shard_store.shards")
            .contains_key(&shard_id)
    }

    /// This node's ADR-047 [`IntentStore`] for `shard_id`, if the shard has
    /// been created here. The 5c producer records intents through this handle;
    /// the 5b-rpc aux dispatcher serves peers from the same one. `None` for a
    /// shard this node does not host.
    #[must_use]
    pub fn intent_store(&self, shard_id: ShardId) -> Option<Arc<dyn IntentStore>> {
        self.intent_stores
            .lock()
            .lock_or_die("raft_shard_store.intent_stores")
            .get(&shard_id)
            .map(Arc::clone)
    }

    /// This node's locally-reported consumer positions for `shard_id`
    /// (P3 / I-L4), as `(consumer, position)` pairs. What the
    /// `consumer_positions` aux dispatcher serves to the shard
    /// leader's watermark-advance gather.
    #[must_use]
    pub fn local_consumer_positions(&self, shard_id: ShardId) -> Vec<(String, u64)> {
        read_local_positions(&self.consumer_positions, shard_id)
    }

    /// ADR-040 §D6.2: register the source that serves this node's shard
    /// bases to peers. First call wins; later calls are ignored.
    pub fn set_shard_base_source(&self, source: crate::intent_sync::ShardBaseSourceFn) {
        let _ = self.shard_base_source.set(source);
    }

    /// ADR-040 §D6.2: transport addresses of `shard_id`'s other members,
    /// the peers a replica may pull the shard base from: voters first, then
    /// learners, which can hold a base that no voter has any more.
    ///
    /// # Errors
    /// The shard is not hosted here.
    pub fn shard_peer_addrs(&self, shard_id: ShardId) -> Result<Vec<String>, LogError> {
        let store = self.get_shard(shard_id)?;
        Ok(round_members(&store.membership_view())
            .into_iter()
            .filter(|v| *v != self.node_id)
            .filter_map(|v| self.addr_of(v))
            .collect())
    }

    /// I-V3: the POSIX read barrier for `shard_id`, the delta position a
    /// store must have applied before a POSIX read on it is answered.
    /// Computed here when this node leads the shard; otherwise asked of
    /// the leader over the [`crate::intent_sync::READ_BARRIER_TAG`] aux
    /// RPC.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`] for a shard not hosted here;
    /// [`LogError::LeaderUnavailable`] when no leader can give a barrier
    /// (unknown or unreachable leader, `ReadIndex` failed);
    /// [`LogError::Unavailable`] when the leader's recovery round or the
    /// drain of its pending intents did not finish in time.
    pub async fn posix_read_barrier(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        if store.is_leader() {
            let intents = self
                .intent_store(shard_id)
                .ok_or(LogError::ShardNotFound(shard_id))?;
            let recovery = read_recovery_of(&self.read_recovery, shard_id);
            return leader_read_barrier(shard_id, &store, intents.as_ref(), recovery.as_deref())
                .await;
        }
        let leader = store
            .current_leader_id()
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        let addr = self
            .addr_of(leader)
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        crate::intent_sync::fetch_read_barrier(&addr, shard_id, None)
            .await
            .map(SequenceNumber)
            .map_err(|_| LogError::LeaderUnavailable(shard_id))
    }

    /// ADR-059 D7: the position that has every change about `keys` that was
    /// acknowledged before this call. As [`Self::posix_read_barrier`], but it
    /// waits only for pending intents about them.
    ///
    /// # Errors
    /// As [`Self::posix_read_barrier`], and [`LogError::KeyOutOfRange`] when
    /// the shard does not have one of the keys: it was split or merged, and
    /// the caller has to route them anew.
    pub async fn rights_barrier_of(
        &self,
        shard_id: ShardId,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        if store.is_leader() {
            let intents = self
                .intent_store(shard_id)
                .ok_or(LogError::ShardNotFound(shard_id))?;
            let leader = LeaderOf {
                shard_id,
                store: &store,
                intents: intents.as_ref(),
                recovery: read_recovery_of(&self.read_recovery, shard_id),
                local: NodeId(self.node_id),
            };
            let voters = self.live_gatherer(shard_id, &store);
            return leader.rights_barrier(&voters, keys).await;
        }
        let leader = store
            .current_leader_id()
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        let addr = self
            .addr_of(leader)
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        crate::intent_sync::fetch_rights_barrier(&addr, shard_id, keys)
            .await
            .map(SequenceNumber)
    }

    /// I-CS2: a shard tip the leader confirmed by `ReadIndex` after this
    /// call began. Computed here when this node leads the shard; otherwise
    /// asked of the leader over the [`crate::intent_sync::READ_INDEX_TAG`]
    /// aux RPC.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`] for a shard not hosted here;
    /// [`LogError::LeaderUnavailable`] when no leader can confirm a tip.
    pub async fn object_read_index(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        if store.is_leader() {
            return read_index_tip(shard_id, &store).await;
        }
        let leader = store
            .current_leader_id()
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        let addr = self
            .addr_of(leader)
            .ok_or(LogError::LeaderUnavailable(shard_id))?;
        crate::intent_sync::fetch_read_index(&addr, shard_id, None)
            .await
            .map(SequenceNumber)
            .map_err(|_| LogError::LeaderUnavailable(shard_id))
    }

    /// The `consumer_positions` aux-dispatcher source for `shard_id`
    /// (P3): a closure over the shared node-local report map, re-read
    /// per request.
    fn positions_fn_for(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
    ) -> crate::intent_sync::ConsumerPositionsFn {
        let positions = Arc::clone(&self.consumer_positions);
        let mark = store.payload_mark.clone();
        Arc::new(move || {
            let mut list = read_local_positions(&positions, shard_id);
            if let Some(upto) = mark.as_ref().and_then(|m| m.owed()) {
                list.push((crate::payloads::PAYLOADS_OWED.to_owned(), upto));
            }
            list
        })
    }

    /// I-SF5: what this node answers from when another member lacks payloads.
    fn payload_source(&self, shard: &Arc<OpenRaftLogStore>) -> Option<crate::payloads::Source> {
        let shard = Arc::clone(shard);
        let positions = Arc::clone(&self.consumer_positions);
        Some(crate::payloads::Source {
            store: self.inline_store.clone()?,
            holds_upto: Arc::new(move || {
                let shard = Arc::clone(&shard);
                let positions = Arc::clone(&positions);
                Box::pin(async move {
                    // The tip first: a snapshot is noted before it moves it.
                    let tip = shard.current_tip().await.0;
                    // What is from before the split is not in this log. Whether
                    // it is missing here is noted when the rows come.
                    let from_a_split = shard.newest_birth().await;
                    let at = local_position(&positions, shard.shard_id(), HYDRATOR_CONSUMER);
                    if from_a_split.is_some_and(|cut| at < Some(cut)) {
                        return None;
                    }
                    let owed = shard.payload_mark.as_ref().and_then(|m| m.owed());
                    owed.is_none().then_some(tip)
                })
            }),
        })
    }

    /// Register this shard's Raft handle + aux dispatcher with the
    /// multiplexed listener so inbound RPCs route here (ADR-041). The
    /// aux dispatcher serves the ADR-047 `IntentSync` tags plus the P3
    /// `consumer_positions` read (the shard leader's watermark-advance
    /// gather reads this node's local hydrator position); the listener
    /// consults it only after the Raft dispatcher returns `UnknownTag`,
    /// so the consensus path is untouched. No-op when no listener is
    /// running (`registry == None`).
    fn register_listener_dispatchers(
        &self,
        registry: Option<kiseki_raft::tcp_transport::RegistryHandle>,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
        intent_store: &Arc<dyn IntentStore>,
    ) {
        let Some(reg) = registry else {
            return;
        };
        reg.register_shard(shard_id, store.raft_handle());
        let barrier_store = Arc::clone(store);
        let barrier_intents = Arc::clone(intent_store);
        let barrier_recovery = Arc::clone(&self.read_recovery);
        let barrier: crate::intent_sync::ReadBarrierFn = Arc::new(move || {
            let store = Arc::clone(&barrier_store);
            let intents = Arc::clone(&barrier_intents);
            let recovery = read_recovery_of(&barrier_recovery, shard_id);
            Box::pin(async move {
                leader_read_barrier(shard_id, &store, intents.as_ref(), recovery.as_deref())
                    .await
                    .ok()
                    .map(|tip| tip.0)
            })
        });
        let rights_store = Arc::clone(store);
        let rights_intents = Arc::clone(intent_store);
        let rights_recovery = Arc::clone(&self.read_recovery);
        let voters = Arc::new(self.live_gatherer(shard_id, store));
        let local = NodeId(self.node_id);
        let rights: crate::intent_sync::RightsBarrierFn = Arc::new(move |keys| {
            let store = Arc::clone(&rights_store);
            let intents = Arc::clone(&rights_intents);
            let recovery = read_recovery_of(&rights_recovery, shard_id);
            let voters = Arc::clone(&voters);
            Box::pin(async move {
                let leader = LeaderOf {
                    shard_id,
                    store: &store,
                    intents: intents.as_ref(),
                    recovery,
                    local,
                };
                let tip = leader.rights_barrier(&*voters, &keys).await?;
                Ok(tip.0)
            })
        });
        let pin_store = Arc::clone(store);
        let pin_intents = Arc::clone(intent_store);
        let pin_recovery = Arc::clone(&self.read_recovery);
        let pins: crate::intent_sync::PinsFn = Arc::new(move |call| {
            let recovery = read_recovery_of(&pin_recovery, shard_id);
            let (store, intents) = (Arc::clone(&pin_store), Arc::clone(&pin_intents));
            Box::pin(pinning::at_leader(shard_id, store, intents, recovery, call))
        });
        let lease_store = Arc::clone(store);
        let lease_recovery = Arc::clone(&self.read_recovery);
        let lease_hooks = Arc::clone(&self.lease_hooks);
        let leases: crate::intent_sync::LeasesFn = Arc::new(move |call| {
            let is_supervised = read_recovery_of(&lease_recovery, shard_id).is_some();
            let (store, look) = (Arc::clone(&lease_store), lease_hooks.get().cloned());
            Box::pin(leasing::at_leader(
                shard_id,
                store,
                is_supervised,
                look,
                call,
            ))
        });
        let index_store = Arc::clone(store);
        let read_index: crate::intent_sync::ReadBarrierFn = Arc::new(move || {
            let store = Arc::clone(&index_store);
            Box::pin(async move { read_index_tip(shard_id, &store).await.ok().map(|tip| tip.0) })
        });
        let leader_store = Arc::clone(store);
        let recovery = Arc::clone(&self.read_recovery);
        let give_up = Arc::new(move |seq| {
            let recovery = read_recovery_of(&recovery, shard_id);
            leader_store.is_leader() && recovery.is_some_and(|r| r.give_up(seq))
        });
        let answers = build_shard_aux_dispatcher(
            Arc::clone(intent_store),
            self.positions_fn_for(shard_id, store),
            shard_id,
            Arc::clone(&self.shard_base_source),
            crate::intent_sync::LeaderCalls {
                barrier,
                read_index,
                rights,
                give_up,
                pins,
                leases,
            },
            self.payload_source(store),
            store.voter_changes(),
        );
        // A node that lost its disk has forgotten which intents it had, and
        // which fences it promised to keep.
        let (member, disk) = (Arc::clone(store), reg.disk());
        reg.register_aux(
            shard_id,
            Arc::new(move |tag, payload| {
                if disk.is_some() && !member.is_member_on(disk) {
                    return Box::pin(async { DispatchOutcome::OtherDisk });
                }
                answers(tag, payload)
            }),
        );
        tracing::info!(shard_id = %shard_id.0, "shard registered with Raft RPC listener");
    }

    /// Build a [`TransportIntentGatherer`] for `shard_id` (ADR-047 phase
    /// 5b-rpc, client side).
    ///
    /// Derives the shard's voter node ids from the live Raft membership,
    /// **drops the local node**, and resolves each remaining voter to its
    /// transport addr via the `peers` map (a voter with no addr entry is
    /// dropped — it cannot be reached). The gatherer fans the two intent tags
    /// to those peers; an unreachable one is skipped, never fabricated.
    ///
    /// Returns `None` for a shard this node does not host. The committer's
    /// `cluster_size` is `gatherer.peer_count() + 1` (the peers plus self).
    ///
    /// Driven by the per-shard committer task spawned in `create_shard` when
    /// the intent store opens durably.
    #[must_use]
    pub fn intent_gatherer(&self, shard_id: ShardId) -> Option<TransportIntentGatherer> {
        let peers = self.resolve_voter_peers(shard_id)?;
        // `None` uses the node's installed Raft TLS
        // (`kiseki_raft::tcp_transport::install_cluster_tls`, #339), or
        // plaintext when none is installed (tests, dev profile).
        Some(TransportIntentGatherer::new(shard_id, peers, None))
    }

    /// A gatherer that reads the shard's voters, without this node, from the
    /// live Raft membership at each gather. One that is made when the shard is
    /// created would otherwise know nobody for ever: there is no membership yet.
    fn live_gatherer(
        &self,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
    ) -> TransportIntentGatherer {
        let (store, nodes, local) = (Arc::clone(store), self.nodes.clone(), self.node_id);
        let voters = move || {
            let nodes = nodes.who_can_have();
            let others = store.voter_ids().into_iter().filter(|id| *id != local);
            others
                .filter_map(|id| Some((NodeId(id), nodes.raft().get(&id)?.clone())))
                .collect()
        };
        TransportIntentGatherer::with_resolver(shard_id, Arc::new(voters), None)
    }

    /// Resolve a shard's voter peers (live Raft voters minus the local node,
    /// each mapped to its transport addr). Shared by [`Self::intent_gatherer`]
    /// (the read-side gather) and [`Self::put_intent_and_fan`] (the write-side
    /// fan), so both fan to exactly the same voter set.
    ///
    /// A voter with no addr in the `peers` map is dropped — it cannot be
    /// reached. Returns `None` for a shard this node does not host.
    fn resolve_voter_peers(&self, shard_id: ShardId) -> Option<Vec<(NodeId, String)>> {
        let store = self.get_shard(shard_id).ok()?;
        let local = self.node_id;
        Some(
            store
                .voter_ids()
                .into_iter()
                .filter(|id| *id != local)
                .filter_map(|id| Some((NodeId(id), self.addr_of(id)?)))
                .collect(),
        )
    }

    /// ADR-047 `LeaderSink` — the quorum intent-write (NO-LOSS CRITICAL).
    ///
    /// Durably records `intent` on a quorum so the gateway can fast-ack a write
    /// BEFORE the synchronous Raft round. Writes the LOCAL per-shard
    /// [`IntentStore`] (one durable copy) and fans the intent to the shard's
    /// voter peers via the W12 intent-fan coalescer; returns `Ok` ONLY once total durable
    /// copies (`1 local + remote acks`) reach `self.min_acks`. Otherwise `Err`
    /// — the caller MUST NOT ack (an acked write is guaranteed on `≥ min_acks`
    /// replicas, I-L2/I-CS1).
    ///
    /// # The fan tries the leader first (MF-3)
    /// The leader is the sole incorporator (`LeaderSink`) and drains its own
    /// store. Its ack is preferred, not required: when its hop fails, the other
    /// voters can fill the quorum, and the leader's periodic pull (I-L2)
    /// fetches the intent. So:
    /// - if THIS node is the leader, the local put already covers it — fan the
    ///   rest to reach `min_acks`;
    /// - else, fan the leader FIRST (awaiting its ack), then fan the remaining
    ///   voters to top up to `min_acks`. The leader counts toward `min_acks`.
    /// - if the leader is unknown (election in progress), fall back to fanning
    ///   to `min_acks` voters — the new leader's election recovery (`recover`)
    ///   backstops, re-deriving the intent from the durability quorum.
    ///
    /// # Non-durable-store guard (F-P5b-rpc-1)
    /// If the shard's intent store is the [`InMemIntentStore`] degrade (its
    /// durable open failed), this returns [`LogError::Unavailable`] WITHOUT
    /// writing — acking on a non-durable intent loses the write on crash.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`] for a shard not hosted here;
    /// [`LogError::MaintenanceMode`] for a shard in maintenance or retiring
    /// (I-O6);
    /// [`LogError::Unavailable`] on a non-durable intent store or a local-store
    /// write failure; [`LogError::QuorumLost`] when the durable copies fall
    /// short of `min_acks`.
    pub async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        // ADR-047 hot-path timer (pif.total) — covers the whole body,
        // including the non-durable refuse path so a degraded shard's
        // refusal time is observable. Post-W12 this measures the
        // submitter's wall time: submission + coalesce wait + flush wall.
        // Attributed by the coalescer sub-spans (intent_fan_coalescer.rs):
        // pif.enqueue_wait (submit → batch taken), then pif.flush_total
        // = pif.local_put + pif.leader_first_hop + pif.topup.
        kiseki_tracing::hot_timer_guard!(_ht_pif_total = "pif.total");

        // Non-durable guard FIRST: refuse before any write so an in-memory
        // degrade can never produce an acked-but-volatile intent.
        let is_durable = self
            .durable_intent_shards
            .lock()
            .lock_or_die("raft_shard_store.durable_intent_shards")
            .contains(&shard_id);
        if !is_durable {
            tracing::warn!(
                shard_id = %shard_id.0,
                "put_intent_and_fan refused: intent store is non-durable (decoupled-ack would lose data on crash)",
            );
            return Err(LogError::Unavailable);
        }

        // I-O6: admit against the shard's state before anything is stored,
        // fanned or acknowledged. Before 2026-12-20 this path checked only
        // durability and backpressure, so a PUT to a shard in maintenance
        // was acked (adversary review of #470, F2a).
        // Its key range too: a writer with an old shard map would put the
        // name's entry in a shard that no longer has the name (I-V2).
        let shard = self.get_shard(shard_id)?;
        let delta = &intent.append.delta;
        shard.await_cut(&delta.hashed_key).await;
        shard
            .precheck_append(delta.operation, &delta.hashed_key)
            .await?;

        // W12: the per-shard coalescer owns the local `put_batch` and the
        // fan, both shared by the PUTs of one batch.
        let ack_path = self.ack_path(shard_id)?;
        if ack_path.floor.above.load(Ordering::Acquire) >= crate::settled::ABOVE_MAX as u64 {
            tracing::error!(shard_id = %shard_id.0, "intent refused: the settled floor does not move");
            return Err(LogError::Unavailable);
        }
        let began = std::time::Instant::now();
        while ack_path.floor.min_acks.load(Ordering::Acquire) == 0 {
            if began.elapsed() >= MIN_ACKS_WAIT {
                return Err(LogError::Unavailable);
            }
            tokio::time::sleep(COMMITTER_INTERVAL).await;
        }
        ack_path.coalescer.submit(intent).await
    }

    /// ONE acquisition yields the coalescer and the signals of the shard's
    /// supervisor (see [`ShardAckPath`]).
    fn ack_path(&self, shard_id: ShardId) -> Result<ShardAckPath, LogError> {
        self.intent_fan_coalescers
            .lock()
            .lock_or_die("raft_shard_store.intent_fan_coalescers")
            .get(&shard_id)
            .cloned()
            .ok_or(LogError::ShardNotFound(shard_id))
    }

    /// #261 ACK BACKPRESSURE: wait while this shard's acknowledged but not
    /// incorporated backlog is over the limit. Without it PUTs can outrun the
    /// committer without bound. It waits and never fails, see
    /// `ACK_BACKPRESSURE_MAX_WAIT`.
    ///
    /// The caller waits *before* it gives the write its sequence (ADR-047
    /// R3-4): one that waited under its sequence could find the floor above
    /// it.
    async fn await_backlog(&self, shard_id: ShardId) {
        let Ok(ack_path) = self.ack_path(shard_id) else {
            return;
        };
        crate::committer_pipeline::await_backlog_headroom(
            &ack_path.backlog,
            self.intent_backlog_limit,
            &shard_id.0.to_string(),
            crate::committer_pipeline::ACK_BACKPRESSURE_MAX_WAIT,
        )
        .await;
    }

    /// ADR-047 R3-3: acknowledge no intent any more, and note for each shard
    /// that everything acknowledged is on disk, so that a reboot of the
    /// machine is not taken for a loss. The committers go on: this node leads
    /// its shards until the process ends, and the other voters still
    /// acknowledge writes.
    pub fn stop_acks(&self) {
        let stores = self.intent_stores.lock();
        for (shard_id, store) in stores.lock_or_die("raft_shard_store.intent_stores").iter() {
            if let Err(e) = store.stop() {
                tracing::warn!(shard_id = %shard_id.0, error = %e, "intent store not stopped cleanly");
            }
        }
    }

    /// Stop every spawned per-shard committer task cleanly: signal shutdown on
    /// each watch channel, then join the dedicated thread. Idempotent — a
    /// second call finds the map empty. Called by `Drop` and available for an
    /// explicit graceful shutdown.
    pub fn shutdown(&self) {
        let handles: Vec<(ShardId, ShardCommitterHandle)> = {
            let mut guard = self
                .committers
                .lock()
                .lock_or_die("raft_shard_store.committers");
            guard.drain().collect()
        };
        for (_, handle) in &handles {
            // Best-effort: a closed channel (receiver already gone) just means
            // the loop already exited.
            let _ = handle.shutdown.send(true);
        }
        for (shard_id, handle) in handles {
            if handle.join.join().is_err() {
                tracing::warn!(shard_id = %shard_id.0, "shard committer thread panicked on shutdown");
            }
        }
        self.stop_acks();
    }

    /// Stop and join a single shard's committer supervisor, removing it from the
    /// `committers` map (ADR-047 `LeaderSink`, MF-10). Idempotent — a no-op if the
    /// shard never spawned one (gate off / non-durable) or was already stopped.
    ///
    /// This is the teardown half of the leader-only lifecycle: the supervisor
    /// thread must NOT outlive its shard. Called by [`Self::retire_shard`].
    fn stop_committer(&self, shard_id: ShardId) {
        let handle = self
            .committers
            .lock()
            .lock_or_die("raft_shard_store.committers")
            .remove(&shard_id);
        if let Some(handle) = handle {
            let _ = handle.shutdown.send(true);
            if handle.join.join().is_err() {
                tracing::warn!(shard_id = %shard_id.0, "shard committer thread panicked on retire");
            }
        }
    }

    /// The merged shard `shard_id` is gone from every node, and this is what is left of it. To
    /// be told before its log ends here, and at each start.
    pub fn is_closed(&self, shard_id: ShardId, record: crate::counts::ClosedShard) {
        let mut closed = self.closed.lock().lock_or_die("raft_shard_store.closed");
        closed.insert(shard_id, record);
    }

    /// Retire a shard hosted on this node (ADR-047 `LeaderSink`, MF-10): stop its
    /// committer supervisor, unregister its Raft handle + `IntentSync` aux
    /// dispatcher from the multiplexed listener, and drop its per-shard state
    /// (intent store + durable flag + shard handle). Idempotent.
    ///
    /// Wired so the leader-only committer can never outlive its shard. Split /
    /// merge production wiring is not exercised single-shard today (MF-10 is
    /// forward-looking), but the teardown is in place so a future retire path
    /// only has to call this.
    ///
    /// Returns whether the group has ended. If not, ask again.
    pub fn retire_shard(&self, shard_id: ShardId) -> bool {
        // Stop the committer FIRST so it cannot incorporate against a
        // half-torn-down shard.
        self.stop_committer(shard_id);

        // Unregister the Raft handle + aux dispatcher from the listener.
        if let Some(reg) = self
            .listener_registry
            .lock()
            .lock_or_die("raft_shard_store.listener_registry")
            .as_ref()
        {
            reg.unregister_aux(shard_id);
            reg.unregister_shard(shard_id);
        }

        // Drop per-shard state.
        self.intent_stores
            .lock()
            .lock_or_die("raft_shard_store.intent_stores")
            .remove(&shard_id);
        self.durable_intent_shards
            .lock()
            .lock_or_die("raft_shard_store.durable_intent_shards")
            .remove(&shard_id);
        // I-V3: a re-created shard id must not inherit served rounds.
        self.read_recovery
            .lock()
            .lock_or_die("raft_shard_store.read_recovery")
            .remove(&shard_id);
        // W12: drop the coalescer handle — closes the mpsc channel, the
        // background task observes the closure and exits cleanly.
        self.intent_fan_coalescers
            .lock()
            .lock_or_die("raft_shard_store.intent_fan_coalescers")
            .remove(&shard_id);
        // P3: drop the shard's node-local consumer position reports.
        self.consumer_positions
            .lock()
            .lock_or_die("raft_shard_store.consumer_positions")
            .retain(|(s, _), _| *s != shard_id);
        let gone = self
            .shards
            .lock()
            .lock_or_die("raft_shard_store.shards")
            .remove(&shard_id);
        if gone.is_some() {
            tracing::info!(shard_id = %shard_id.0, "shard retired (committer stopped, registry + state dropped)");
        }
        // Whoever still has a handle would keep the group at work on its files.
        if let Some(store) = gone {
            self.end_group(shard_id, &store);
        }
        self.has_ended(shard_id)
    }

    /// Stop a Raft group, and wait a while for its end. [`Self::has_ended`] says whether it came.
    fn end_group(&self, shard_id: ShardId, store: &OpenRaftLogStore) {
        const WITHIN: Duration = Duration::from_secs(10);
        let group = store.raft_handle();
        let (tell, ended) = std::sync::mpsc::channel::<()>();
        // One that is dropped midway leaves the group at work, and the next one would say at once
        // that it has ended.
        let has_ended = Arc::new(AtomicBool::new(false));
        let ends = Arc::clone(&has_ended);
        self.rt.handle().spawn(async move {
            let _ = group.shutdown().await;
            ends.store(true, Ordering::Release);
            drop(tell);
        });
        self.ending
            .lock()
            .lock_or_die("raft_shard_store.ending")
            .insert(shard_id, has_ended);
        if ended.recv_timeout(WITHIN) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!(shard_id = %shard_id.0, "the shard's Raft group did not stop in time");
        }
    }

    /// Whether no Raft group of a shard that is not open here is still at work. A snapshot that it
    /// began before can appear a moment later.
    fn has_ended(&self, shard_id: ShardId) -> bool {
        let mut ending = self.ending.lock().lock_or_die("raft_shard_store.ending");
        let at_work = ending.get(&shard_id);
        let at_work = at_work.is_some_and(|ended| !ended.load(Ordering::Acquire));
        if !at_work {
            ending.remove(&shard_id);
        }
        !at_work
    }

    /// Create a shard's Raft group on this node.
    ///
    /// **Does not call `Raft::initialize()`** — the per-shard handle
    /// is registered with the multiplexed listener immediately so
    /// inbound RPCs can dispatch, but membership setup is a separate
    /// step ([`Self::initialize_shard`]). This decoupling is what
    /// makes ADR-033 §4 cluster-wide split safe: every node's apply
    /// hook calls `create_shard` for the new shard without blocking
    /// on votes from peers that haven't yet applied the same
    /// command. Once every replica has the shard registered,
    /// the leader of the new shard explicitly calls
    /// `initialize_shard`.
    ///
    /// Optionally spawns the Raft RPC server on `raft_addr`.
    ///
    /// # Panics
    ///
    /// Panics if the Raft instance fails to construct (out of memory
    /// or unrecoverable openraft config error — both fatal at boot).
    #[allow(
        clippy::too_many_lines,
        reason = "the bounded construction retry and the D28k overrides attach share one blocking thread"
    )]
    pub fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        _node_id: NodeId,
        _config: ShardConfig,
        raft_addr: Option<&str>,
    ) {
        let opened = self.open_shard(shard_id, tenant_id, None, raft_addr, TRIES);
        // Fail-stop with the real error in the message, so operators don't need to dig
        // through container logs.
        opened.unwrap_or_else(|e| panic!("shard {} cannot be opened: {e}", shard_id.0));
    }

    /// Open the shard that a split makes out of `parent` (ADR-033 §3a). It
    /// takes no writes before its birth, also after a restart. The parent has
    /// to be open on this node.
    ///
    /// # Errors
    /// It cannot be opened now, and nothing of it is left open. It can be tried again.
    pub fn create_child_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        parent: ShardId,
        raft_addr: Option<&str>,
    ) -> Result<(), String> {
        self.open_shard(shard_id, tenant_id, Some(parent), raft_addr, 1)
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one shard's stores, listener and tasks in the order they depend on each other"
    )]
    fn open_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        child_of: Option<ShardId>,
        raft_addr: Option<&str>,
        tries: u32,
    ) -> Result<(), String> {
        let nodes = self.nodes.who_can_have();
        let node_id = self.node_id;
        let data_dir = self.data_dir.clone();
        let inline_store = self.inline_store.clone();
        let placement_overrides = self.placement_overrides.clone();

        // Lazy-init the per-node Raft RPC listener on the first call
        // with `raft_addr=Some(...)`. Subsequent shards register
        // through the same listener via the cloned `RegistryHandle`
        // — ADR-041 §"Lifecycle".
        let registry = if let Some(addr) = raft_addr {
            Some(self.ensure_listener_started(addr))
        } else {
            self.listener_registry
                .lock()
                .lock_or_die("raft_shard_store.listener_registry")
                .as_ref()
                .cloned()
        };
        let disk = registry
            .as_ref()
            .and_then(kiseki_raft::RegistryHandle::disk);

        let handle = self.rt.handle().clone();
        let store = std::thread::spawn(move || {
            handle.block_on(async {
                // Bounded retry on `StoreConstruction` errors. The
                // failure modes we've actually seen in CI / e2e are
                // transient: fjall's open() can race against a
                // sibling process tearing down a stale lock; openraft's
                // multi-node `Raft::new` can race against the
                // multiplexed listener's binding when 3 nodes spawn at
                // once in docker compose. A small retry budget (5
                // attempts × 500 ms = 2.5 s) covers both without
                // masking a genuinely broken on-disk state, which
                // would still fail every attempt and surface the
                // underlying error.
                const RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
                let mut last_err: Option<LogError> = None;
                for attempt in 1..=tries {
                    match OpenRaftLogStore::open(
                        (node_id, disk),
                        shard_id,
                        tenant_id,
                        nodes.raft(),
                        data_dir.as_deref(),
                        inline_store.clone(),
                    )
                    .await
                    {
                        Ok(s) => {
                            if let Some(o) = placement_overrides.clone() {
                                s.attach_placement_overrides(o).await;
                            }
                            return Ok(Arc::new(s));
                        }
                        Err(e) => {
                            tracing::warn!(
                                shard_id = %shard_id.0,
                                attempt,
                                max = tries,
                                error = %e,
                                "OpenRaftLogStore::new failed",
                            );
                            last_err = Some(e);
                            if attempt < tries {
                                tokio::time::sleep(RETRY_INTERVAL).await;
                            }
                        }
                    }
                }
                Err(format!(
                    "its Raft log failed {tries} times, the last time with: {}",
                    last_err.map_or_else(|| "no error recorded".to_string(), |e| e.to_string()),
                ))
            })
        })
        .join()
        .expect("Raft shard creation thread panicked (system failure — see prior panic)")?;

        let intents = self.open_intents(shard_id, child_of, &store);
        let (intent_store, intent_store_durable) = match intents {
            Ok(opened) => opened,
            Err(why) => {
                // Its files are locked for as long as the group runs, and it is tried again.
                self.end_group(shard_id, &store);
                return Err(why);
            }
        };
        if intent_store_durable {
            // Group commit is THE default (#212, ADR-047 rev-2 O4 /
            // I-L5): the ack durability point is page-cache on
            // `min_acks` replicas; the periodic flusher bounds the
            // power-loss window. `KISEKI_INTENT_FLUSH_INTERVAL_MS=0`
            // opts back into strict per-write fsync.
            self.spawn_intent_flusher(&intent_store);
        }
        self.host(
            shard_id,
            child_of,
            registry,
            &store,
            intent_store,
            intent_store_durable,
        );
        Ok(())
    }

    /// The writes of the shard that wait for its log, and whether they are on a disk.
    fn open_intents(
        &self,
        shard_id: ShardId,
        child_of: Option<ShardId>,
        store: &Arc<OpenRaftLogStore>,
    ) -> Result<(Arc<dyn IntentStore>, bool), String> {
        // ADR-047: create this shard's IntentStore so peers can SERVE their
        // intent state via the IntentSync aux dispatcher AND the local
        // producer can record + fan intents for fast-ack. Durable
        // (FjallIntentStore at `<data_dir>/<shard_id>/intents`) when a data
        // dir is set, else in-memory — mirroring the shard log store's
        // persistence choice above.
        //
        // F-P5b-rpc-1 obligation (no-loss / O3): once the producer fast-acks
        // a write on its intent being quorum-DURABLE, an in-memory intent
        // store would lose acked writes on crash — violating ADR-047's core
        // guarantee. With the capability gate removed, decoupled-ack is THE
        // write path for async-eligible surfaces, so a durable-open failure
        // is a HARD ERROR for the shard (no silent degrade-to-volatile).
        //
        // `data_dir = None` is the explicit "in-memory test cluster" knob —
        // the shard is intentionally non-durable; the supervisor below
        // simply does not spawn and `put_intent_and_fan` refuses with
        // `LogError::Unavailable`.
        match &self.data_dir {
            Some(dir) => {
                // ADR-049 phase 5a continued: prefer the
                // pointer-resolved intent-store base when set
                // via `with_intent_store_base` — that's the
                // fast-tier mount the resolver picked. Falls
                // back to `data_dir`-relative when no override
                // exists (first boot / dev / CI).
                let base = self.intent_store_base.as_ref().unwrap_or(dir);
                let path = base.join(shard_id.0.to_string()).join("intents");
                if let Some(parent) = path.parent() {
                    // Ensure the parent exists; the resolved
                    // mount may not have the kiseki/intent-store
                    // subdir created yet on first boot at that
                    // mount.
                    let _ = std::fs::create_dir_all(parent);
                }
                let intents = FjallIntentStore::open(&path).map_err(|e| {
                    format!(
                        "durable IntentStore open failed at {}: {e} \
                             (ADR-047 F-P5b-rpc-1: cannot host a shard whose intent \
                              store is non-durable — decoupled-ack is the write path)",
                        path.display(),
                    )
                });
                let intents = Arc::new(intents?);
                let synced_puts = intent_flush_interval_ms() == 0;
                intents.set_sync_per_write(synced_puts);
                let new_log = {
                    let (rt, log) = (self.rt.handle().clone(), Arc::clone(store));
                    std::thread::spawn(move || rt.block_on(log.is_new())).join()
                };
                let opening = crate::voter::Opening {
                    boot: crate::voter::boot_id(),
                    new_log: matches!(new_log, Ok(Ok(true))),
                    synced_puts,
                    child_of,
                };
                let intents: Arc<dyn IntentStore> = Arc::new(
                    crate::intent_seal::SealableIntentStore::open(
                        intents,
                        &path,
                        opening,
                        Arc::clone(&self.settled_ms),
                    )
                    .and_then(|s| {
                        s.with_fences_at(
                            dir.join("raft")
                                .join(format!("shard-{}.fenced", shard_id.0)),
                        )
                    })
                    .map_err(|e| format!("its voter files: {e}"))?,
                );
                if let Some(loss) = intents.loss() {
                    tracing::warn!(shard_id = %shard_id.0, loss, "this voter may have lost intents; it does not vouch for them until the others have answered");
                }
                Ok((intents, true))
            }
            // `data_dir = None` (in-memory test cluster) is volatile, so it is
            // NOT durable for decoupled-ack purposes.
            None => Ok((
                Arc::new(crate::intent_seal::SealableIntentStore::volatile(Arc::new(
                    InMemIntentStore::new(),
                ))) as Arc<dyn IntentStore>,
                false,
            )),
        }
    }

    /// From here on the shard is open on this node, and others find it.
    fn host(
        &self,
        shard_id: ShardId,
        child_of: Option<ShardId>,
        registry: Option<kiseki_raft::tcp_transport::RegistryHandle>,
        store: &Arc<OpenRaftLogStore>,
        intent_store: Arc<dyn IntentStore>,
        intent_store_durable: bool,
    ) {
        self.intent_stores
            .lock()
            .lock_or_die("raft_shard_store.intent_stores")
            .insert(shard_id, Arc::clone(&intent_store));
        if intent_store_durable {
            self.durable_intent_shards
                .lock()
                .lock_or_die("raft_shard_store.durable_intent_shards")
                .insert(shard_id);
        }

        if child_of.or(intent_store.awaits_birth()).is_some() {
            let (rt, log) = (self.rt.handle().clone(), Arc::clone(store));
            let waits = std::thread::spawn(move || rt.block_on(log.await_birth()));
            waits.join().expect("shard state");
        }

        self.register_listener_dispatchers(registry, shard_id, store, &intent_store);

        {
            let mut shards = self.shards.lock().lock_or_die("raft_shard_store.shards");
            shards.insert(shard_id, Arc::clone(store));
        }

        // ADR-047 `LeaderSink`: spawn this shard's committer SUPERVISOR when
        // the intent store is durable (F-P5b-rpc-1 — incorporating from a
        // non-durable store could surface an intent a crash would lose). For
        // an in-memory test shard (`data_dir = None`) the supervisor does
        // not spawn — `put_intent_and_fan` refuses with `Unavailable` and
        // tests stay on the synchronous append path.
        //
        // The supervisor runs on EVERY node hosting the shard: it drains the
        // log only while this node is the Raft leader (running recover() once
        // on becoming leader), and self-prunes the local intent store on every
        // node (leader or follower) keyed on what its SM has settled
        // (ADR-047 R3-5) — removing exactly the intents this replica
        // has already applied.
        if intent_store_durable {
            let (backlog, floor) =
                self.spawn_supervisor(shard_id, child_of, store, Arc::clone(&intent_store));
            // W12 (2026-06-02): producer-side intent-fan coalescer. Same
            // F-P5b-rpc-1 gate as the supervisor — only durable intent
            // stores get batching (a non-durable store refuses
            // `put_intent_and_fan` outright in the public API).
            self.spawn_intent_fan_coalescer(shard_id, store, intent_store, backlog, floor);
        }
    }

    /// Group commit for the durable intent store (#212). Relaxes the
    /// per-write fsync to `PersistMode::Buffer` (OS page cache — the
    /// ADR-047 rev-2 O4 / I-L5 ack durability point given `min_acks`
    /// replication) and spawns a periodic `SyncAll` flusher on the Raft
    /// runtime that bounds the power-loss window to the interval.
    ///
    /// `KISEKI_INTENT_FLUSH_INTERVAL_MS` tunes the cadence (default
    /// [`DEFAULT_INTENT_FLUSH_INTERVAL_MS`]); `0` opts back into strict
    /// per-write fsync for operators with single-node power-loss
    /// requirements (the I-L5 escape hatch). POSIX `fsync(2)` stays
    /// exact either way: the gateway's `fsync_pending` hook chain calls
    /// [`RaftShardStore::flush_intent_stores`].
    fn spawn_intent_flusher(&self, store: &Arc<dyn IntentStore>) {
        let ms = intent_flush_interval_ms();
        if ms == 0 {
            tracing::info!(
                "intent store: strict per-write fsync (KISEKI_INTENT_FLUSH_INTERVAL_MS=0)"
            );
            return;
        }
        tracing::info!(
            interval_ms = ms,
            "intent store: group commit (page-cache per write + periodic fsync, #212)"
        );
        // It ends with the store, when the shard is retired.
        let flush_store = Arc::downgrade(store);
        self.rt.handle().spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(ms));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let Some(s) = flush_store.upgrade() else {
                    return;
                };
                if tokio::task::spawn_blocking(move || s.flush())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .is_none()
                {
                    tracing::warn!("intent store group-commit flush failed; retry next tick");
                }
            }
        });
    }

    /// Durability barrier across every hosted shard's intent store —
    /// the gateway `fsync_pending` hook target (#212). Forces buffered
    /// intent writes to stable storage so explicit POSIX `fsync(2)`
    /// keeps its contract while the per-write path runs at the I-L5
    /// group-commit point.
    ///
    /// # Errors
    /// First flush failure encountered (remaining stores are still
    /// attempted).
    pub fn flush_intent_stores(&self) -> Result<(), crate::intent::IntentError> {
        let stores: Vec<Arc<dyn IntentStore>> = self
            .intent_stores
            .lock()
            .lock_or_die("raft_shard_store.intent_stores")
            .values()
            .cloned()
            .collect();
        let mut first_err = None;
        for store in stores {
            if let Err(e) = store.flush() {
                tracing::warn!(error = %e, "intent store fsync hook flush failed");
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    /// W12 (2026-06-02): spawn the per-shard intent-fan coalescer task on
    /// the Raft runtime. The submission handle lives in
    /// `self.intent_fan_coalescers` for `put_intent_and_fan` to look up
    /// per call.
    ///
    /// The resolver closure re-reads voter membership + current leader on
    /// every batch flush so a recent membership change or leadership move
    /// is honoured without restart.
    fn spawn_intent_fan_coalescer(
        &self,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
        intent_store: Arc<dyn IntentStore>,
        backlog: Arc<AtomicU64>,
        floor: Arc<FloorSignals>,
    ) {
        let resolver_store = Arc::clone(store);
        let resolver_nodes = self.nodes.clone();
        let local = self.node_id;
        let disk = self.disk();
        let resolver: crate::intent_fan_coalescer::QuorumResolver = Arc::new(move || {
            let (store, nodes) = (Arc::clone(&resolver_store), resolver_nodes.who_can_have());
            Box::pin(async move {
                let terms = store.terms().await;
                let others = terms.voters.ids.iter().filter(|id| **id != local);
                crate::intent_fan_coalescer::Quorum {
                    voters: terms.voters.ids.len(),
                    applied: terms.applied,
                    // While it reads the log from the beginning, a node that
                    // lost its disk finds itself a voter, with the old one.
                    local: (terms.voters.ids.contains(&local) && terms.own_disk == disk)
                        .then_some(NodeId(local)),
                    peers: others
                        .filter_map(|id| Some((NodeId(*id), nodes.raft().get(id)?.clone())))
                        .collect(),
                    leader: store.current_leader_id(),
                    min_acks: terms.min_acks,
                    floor: terms.floor,
                    range: Some(terms.range),
                }
            })
        });
        let coalescer = crate::intent_fan_coalescer::spawn(
            self.rt.handle(),
            crate::intent_fan_coalescer::CoalescerConfig {
                shard_id,
                store: intent_store,
                voter_changes: store.voter_changes(),
                resolver,
                cap_max: crate::intent_fan_coalescer::batch_max_from_env(),
                cap_timeout: crate::intent_fan_coalescer::batch_timeout_from_env(),
                peer_rpc_timeout: INTENT_FAN_PEER_TIMEOUT,
                topup_rpc_timeout: crate::intent_fan_coalescer::topup_timeout_from_env(),
            },
        );
        self.intent_fan_coalescers
            .lock()
            .lock_or_die("raft_shard_store.intent_fan_coalescers")
            .insert(
                shard_id,
                ShardAckPath {
                    coalescer,
                    backlog,
                    floor,
                },
            );
    }

    /// Spawn the per-shard committer **supervisor** (ADR-047 `LeaderSink`, MF-2 +
    /// MF-5) on a DEDICATED `std::thread` holding the Raft runtime handle. The
    /// supervisor drives the synchronous [`RaftLogIncorporationSink`], whose
    /// [`Handle::block_on`](tokio::runtime::Handle::block_on) MUST NOT run on a
    /// tokio worker (the `raft_intent_sink` threading contract) — hence the
    /// dedicated thread. Its shutdown sender + join handle are kept in
    /// `committers` so [`Self::shutdown`] / `Drop` (and shard retire) can stop
    /// it cleanly.
    ///
    /// **The supervisor runs on every node hosting the shard** and tracks Raft
    /// leadership each tick (polling `OpenRaftLogStore::is_leader` off the live
    /// metrics watch):
    ///
    /// - **On becoming leader** (`was_leader == false → is_leader == true`): run
    ///   `recover()` ONCE — gather pending intents from peers via
    ///   [`PeerIntentGatherer::gather_pending`], union with local, restore into
    ///   the local store — BEFORE resuming steady-state draining, so the new
    ///   leader holds every acked intent (R1/R5 no-loss). If recovery is
    ///   sub-threshold ([`IntentError::InsufficientQuorum`]) it is retried each
    ///   tick until it succeeds; draining does NOT start until recovery lands.
    /// - **While leader**: `drain_local()` each tick (`LeaderSink` steady state).
    /// - **On losing leadership**: stop draining (idle). A deposed leader's
    ///   `client_write` is fenced by openraft anyway; we simply stop trying.
    /// - **On every node, every tick (MF-5 follower self-prune)**: prune the
    ///   local intent store keyed on what its SM has settled
    ///   (ADR-047 R3-5) — exactly the seqs this replica has applied. Once a seq is
    ///   incorporated and replicated to this node, its intent copy is redundant
    ///   — pruning is safe everywhere and bounds follower-store growth under
    ///   sustained load.
    ///
    /// `cluster_size` is the configured voter count (the nodes, or those placed, incl.
    /// self): the authoritative membership size, stable even before the shard's
    /// Raft membership is initialized. `min_acks` sets the recovery threshold.
    #[allow(
        clippy::too_many_lines,
        reason = "what the supervisor's thread takes with it, one by one"
    )]
    fn spawn_supervisor(
        &self,
        shard_id: ShardId,
        child_of: Option<ShardId>,
        store: &Arc<OpenRaftLogStore>,
        intent_store: Arc<dyn IntentStore>,
    ) -> (Arc<AtomicU64>, Arc<FloorSignals>) {
        // D28g: the shard's voters, not every node (a learner holds no
        // intents the recovery gather counts).
        let cluster_size = self.placed_voters(shard_id).max(1);
        let min_acks = shard_min_acks(self.min_acks, cluster_size);
        let gatherer = self.live_gatherer(shard_id, store);
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        // #261: the cell this shard's drain publishes its backlog into.
        // Created HERE, before the supervisor thread is spawned, because
        // inside that `move` closure `self` is gone. Returned to the caller,
        // which hands it to the coalescer registration so the ack gate and
        // the drain share one cell.
        let backlog_signal = Arc::new(AtomicU64::new(0));
        let signals = Arc::new(FloorSignals::default());
        let rounds = FloorRounds {
            local: NodeId(self.node_id),
            nodes: self.nodes.clone(),
            new_min_acks: min_acks,
            signals: Arc::clone(&signals),
            settled_ms: Arc::clone(&self.settled_ms),
            ..FloorRounds::default()
        };
        let parent = child_of.or(intent_store.awaits_birth());
        let parent = parent.map(|id| (id, Arc::clone(&self.shards)));
        // The drain thread takes one handle; the other is returned to the
        // caller for the ack gate. Same cell, two owners — that sharing IS
        // the mechanism.
        let backlog_for_drain = Arc::clone(&backlog_signal);
        let raft_handle = self.rt.handle().clone();
        let appender = Arc::clone(store);
        let leadership_store = Arc::clone(store);
        // A separate handle to the SAME intent store, for the per-node
        // self-prune (the committer owns its own clone for incorporation).
        let prune_store = Arc::clone(&intent_store);
        let read_recovery = Arc::new(ReadRecovery {
            fence_requests: AtomicU64::new(u64::from(self.node_starts) << 32),
            ..ReadRecovery::default()
        });
        self.read_recovery
            .lock()
            .lock_or_die("raft_shard_store.read_recovery")
            .insert(shard_id, Arc::clone(&read_recovery));
        // P3 / I-L4 — the leader-side watermark-advance round: every
        // `every_ticks` ticks (≈5 s), gather every voter's node-local
        // hydrator position and propose `min` as ONE replicated
        // `AdvanceWatermark` (whose apply prunes deltas on every
        // replica, state_machine.rs P3a).
        let watermark = WatermarkAdvanceCtx {
            positions: Arc::clone(&self.consumer_positions),
            nodes: self.nodes.clone(),
            local_node: self.node_id,
            every_ticks: watermark_advance_every_ticks(COMMITTER_INTERVAL),
            draining: Arc::clone(&self.draining),
            disks: self.peer_disks.clone(),
            member_wait: crate::member_watch::member_wait(),
        };
        // GH #230 — pipelined drain depth. Default 2 rounds in flight
        // per shard; `KISEKI_COMMITTER_PIPELINE_DEPTH=0` opts back into
        // the legacy serial drain (the revert lever).
        let pipeline_depth = crate::committer_pipeline::pipeline_depth_from_env();
        let join = std::thread::Builder::new()
            .name(format!("kiseki-committer-{}", shard_id.0))
            .spawn(move || {
                raft_handle.clone().block_on(async move {
                    // The sink bridges the sync committer to the async Raft log;
                    // `new` seeds the F-2 recovery floor via block_on, safe here
                    // because this is a dedicated std::thread, not a tokio
                    // worker (the threading contract).
                    let sink = RaftLogIncorporationSink::new(
                        OpenRaftAppender {
                            store: Arc::clone(&appender),
                        },
                        raft_handle.clone(),
                    );
                    let committer = ShardCommitter::new(Arc::clone(&intent_store), sink);
                    // GH #230 — the pipelined drain (depth >= 1). `None`
                    // keeps the legacy serial `drain_local` path.
                    let pipelined = (pipeline_depth >= 1).then(|| {
                        crate::committer_pipeline::PipelinedCommitter::new(
                            intent_store,
                            appender,
                            pipeline_depth,
                            shard_id.0.to_string(),
                        )
                        .with_backlog_signal(backlog_for_drain)
                    });
                    run_supervisor_loop(
                        shard_id,
                        committer,
                        pipelined,
                        gatherer,
                        leadership_store,
                        prune_store,
                        watermark,
                        read_recovery,
                        rounds,
                        parent,
                        COMMITTER_INTERVAL,
                        shutdown_rx,
                    )
                    .await;
                });
            })
            .expect("failed to spawn `LeaderSink` committer supervisor thread");
        self.committers
            .lock()
            .lock_or_die("raft_shard_store.committers")
            .insert(
                shard_id,
                ShardCommitterHandle {
                    shutdown: shutdown_tx,
                    join,
                },
            );
        tracing::info!(shard_id = %shard_id.0, cluster_size, min_acks, "LeaderSink committer supervisor spawned (ADR-047)");
        (backlog_signal, signals)
    }

    /// #342: `shard_id`'s membership view, if hosted here.
    #[must_use]
    pub fn membership_view(&self, shard_id: ShardId) -> Option<crate::raft::MembershipView> {
        self.get_shard(shard_id).ok().map(|s| s.membership_view())
    }

    /// The other members of `shard_id` that have answered this node, its leader, within the
    /// last `within`.
    #[must_use]
    pub fn members_that_answer(&self, shard_id: ShardId, within: Duration) -> BTreeSet<u64> {
        let Ok(shard) = self.get_shard(shard_id) else {
            return BTreeSet::new();
        };
        let answered = shard.acknowledged_at().into_iter();
        let lately = answered.filter(|(_, at)| at.elapsed() < within);
        lately.map(|(node, _)| node).collect()
    }

    /// How many copies an acknowledged write of `shard_id` has: `None` as long
    /// as that is not known here, 0 for a shard that takes no intents. With
    /// fewer voters than this the shard takes no writes.
    #[must_use]
    pub fn shard_min_acks(&self, shard_id: ShardId) -> Option<usize> {
        let Ok(ack_path) = self.ack_path(shard_id) else {
            return Some(0);
        };
        let min_acks = ack_path.floor.min_acks.load(Ordering::Acquire);
        (min_acks > 0).then_some(min_acks)
    }

    /// Nothing up to `upto`, as [`Self::payloads_owed`] gave it, is missing.
    ///
    /// # Errors
    /// The shard is not hosted here, or the note cannot be removed.
    pub fn payloads_settled(&self, shard_id: ShardId, upto: u64) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        let Some(mark) = &store.payload_mark else {
            return Ok(());
        };
        mark.settle(upto).map_err(|e| {
            tracing::warn!(shard_id = %shard_id.0, error = %e, "payload mark not removed");
            LogError::Unavailable
        })
    }

    /// I-SF5: get the bytes of the small objects in `missing` from the shard's
    /// other members and put them in this node's store. `upto` is what
    /// [`LogOps::payloads_owed`] gave.
    ///
    /// # Errors
    /// The shard is not hosted here, or the bytes cannot be stored.
    pub async fn fetch_missing_payloads(
        &self,
        shard_id: ShardId,
        missing: Vec<[u8; 32]>,
        upto: u64,
    ) -> Result<crate::payloads::Fetched, LogError> {
        use crate::payloads::{ask_member, Fetched, Heard, Payload};
        let shard = self.get_shard(shard_id)?;
        let store = self.inline_store.clone().ok_or(LogError::Unavailable)?;
        let mark = shard.payload_mark.clone();
        let keep =
            move |found: Vec<Payload>| -> futures::future::BoxFuture<'static, std::io::Result<()>> {
                let (store, mark) = (Arc::clone(&store), mark.clone());
                Box::pin(async move {
                    let count = found.len() as u64;
                    let put = tokio::task::spawn_blocking(move || {
                        let object = InlineKey::Object;
                        let items = found.iter().map(|(k, b)| (object(*k), b.as_slice()));
                        let items: Vec<_> = items.collect();
                        store.put_many(&items)
                    });
                    put.await.map_err(std::io::Error::other)??;
                    if let Some(mark) = mark {
                        mark.fetched
                            .fetch_add(count, std::sync::atomic::Ordering::Relaxed);
                    }
                    Ok(())
                })
            };
        let mut silent =
            not_to_be_asked(&shard.membership_view(), self.nodes.who_can_have().raft());
        let mut left = missing;
        let mut one_has_all = false;
        for addr in self.shard_peer_addrs(shard_id)? {
            if left.is_empty() {
                break;
            }
            let (rest, heard) = ask_member(&addr, shard_id, upto, left, &keep)
                .await
                .map_err(|e| {
                    tracing::warn!(shard_id = %shard_id.0, error = %e, "payloads: not stored");
                    LogError::Unavailable
                })?;
            left = rest;
            match heard {
                // The next one is asked all the same: this one may have lost some, and not know.
                Heard::All => one_has_all = true,
                Heard::Some => {}
                Heard::No => {
                    silent.insert(addr);
                }
            }
        }
        Ok(Fetched {
            nowhere: one_has_all || silent.is_empty() || left.is_empty(),
            silent,
            left,
        })
    }

    /// GH #540: which of `nodes` hold `shard_id`'s base, i.e. have applied
    /// everything the log no longer has, and lack no small object's bytes
    /// (I-SF5). One that does not answer does not count. A caught-up Raft log
    /// says nothing about it: a member the pruning did not wait for has the log
    /// and not the base.
    ///
    /// # Errors
    /// The shard is not hosted here.
    pub async fn base_holders(
        &self,
        shard_id: ShardId,
        nodes: &[u64],
    ) -> Result<std::collections::BTreeSet<u64>, LogError> {
        let store = self.get_shard(shard_id)?;
        let positions = &self.consumer_positions;
        let gathered = gather_positions(
            shard_id,
            nodes,
            positions,
            self.nodes.who_can_have().raft(),
            self.node_id,
            base_floor,
        )
        .await;
        let short = self.payloads_owed(shard_id).map(|_| self.node_id);
        // Read after the answers: a position never goes back, the boundary
        // moves on.
        let kept_from = store.consumer_watermark(HYDRATOR_CONSUMER).await;
        // Nor does the log of a shard that comes from a split have what was
        // before that.
        let born = store.newest_birth().await.map_or(0, |cut| cut.0 + 1);
        let kept_from = kept_from.map_or(0, |s| s.0).max(born);
        Ok(gathered
            .into_iter()
            .filter(|(_, a)| matches!(a, Answer::At(p) if p.saturating_add(1) >= kept_from))
            .map(|(node, _)| node)
            .filter(|node| Some(*node) != short)
            .collect())
    }

    /// #342: promote a caught-up learner of `shard_id` (leader only).
    ///
    /// # Errors
    /// [`LogError`] when the shard is unknown or the change is refused, also while the shard takes
    /// the counts of another one that `node` is no member of (ADR-034 §2b): whoever leads this one
    /// reads them from its own replica of that one.
    pub async fn promote_learner(&self, shard_id: ShardId, node: u64) -> Result<(), LogError> {
        let shard = self.get_shard(shard_id)?;
        if let Some(taking) = shard.counts().await.taking() {
            let view = self.membership_view(taking.from);
            let is_there = |v: &crate::raft::MembershipView| {
                v.voters.contains(&node) || v.learners.contains(&node)
            };
            if !view.is_some_and(|v| is_there(&v)) {
                return Err(LogError::ShardBusy {
                    shard_id,
                    reason: "it takes the counts of a shard that the new voter does not have",
                });
            }
        }
        shard.promote_learner(node).await
    }

    /// Finish a change of `shard_id`'s members that was half made. Leader only.
    /// `false`: there was none.
    ///
    /// # Errors
    /// Not committed, or a split or merge holds the members.
    pub async fn finish_change(&self, shard_id: ShardId) -> Result<bool, LogError> {
        self.get_shard(shard_id)?.finish_change().await
    }

    /// I-V3 (adversary F2): remove `node` from `shard_id` (leader only),
    /// first folding into the log every intent it may hold.
    ///
    /// The recovery gather's overlap argument covers only ack quorums inside
    /// the current voters, so a voter cannot simply be removed.
    ///
    /// For a voter, in order:
    /// 1. Seal its intent store with [`crate::intent_sync::seal_and_gather`]:
    ///    it acks nothing from now on, and returns what it holds. If it does
    ///    not answer, the others fence it ([`Self::fence_out`]), and there is
    ///    no set to park.
    /// 2. Park that set in the shard's recovery state, so every later round
    ///    counts it.
    /// 3. Run the read barrier: a recovery round that started after the
    ///    park, then a drain of everything pending.
    /// 4. Only then remove the voter.
    ///
    /// A learner holds no counted intents and is removed directly, as is
    /// any member of a shard without a durable intent store.
    ///
    /// # Errors
    /// - [`LogError::LeaderUnavailable`] when this node does not lead.
    /// - [`LogError::Unavailable`] when the voter was neither sealed nor
    ///   fenced. It is then not removed.
    /// - Any error from the barrier or the membership change.
    pub async fn seal_and_remove_member(
        &self,
        shard_id: ShardId,
        node: u64,
    ) -> Result<(), LogError> {
        self.seal_out(shard_id, node, Goes::Away).await
    }

    /// ADR-030, "votes leave slow disks": as [`Self::seal_and_remove_member`], but `node` goes on
    /// as a learner. Leader only. Nothing is done if it has no vote.
    ///
    /// # Errors
    /// As there; and [`LogError::Unavailable`] also when the voter does not answer, as it is not
    /// fenced then, or when one that stays may have lost intents or is sealed itself.
    pub async fn take_vote(&self, shard_id: ShardId, node: u64) -> Result<(), LogError> {
        self.seal_out(shard_id, node, Goes::OnAsLearner).await
    }

    /// Whether every voter of `shard_id` beside `node` answers, may have lost nothing, and
    /// acknowledges. Else [`Self::take_vote`] does nothing. Leader only.
    pub async fn can_do_without(&self, shard_id: ShardId, node: u64) -> bool {
        let (Ok(store), Some(intents)) = (self.get_shard(shard_id), self.intent_store(shard_id))
        else {
            return false;
        };
        let views = self.views_of_others(shard_id, &store, &*intents, node);
        let ready = views
            .await
            .and_then(|views| crate::round::others_ready(&store.voters(), node, &views));
        if let Err(e) = &ready {
            tracing::debug!(shard_id = %shard_id.0, node, error = %e, "a voter keeps its vote: the others cannot do without it");
        }
        ready.is_ok()
    }

    async fn seal_out(&self, shard_id: ShardId, node: u64, goes: Goes) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        if !store.is_leader() {
            return Err(LogError::LeaderUnavailable(shard_id));
        }
        if goes == Goes::OnAsLearner && !store.voter_ids().contains(&node) {
            return Ok(());
        }
        let leave = || async {
            match goes {
                Goes::Away => store.remove_member(node).await,
                Goes::OnAsLearner => store.demote_voter(node).await,
            }
        };
        let recovery = read_recovery_of(&self.read_recovery, shard_id);
        let Some(recovery) = recovery.filter(|_| store.voter_ids().contains(&node)) else {
            return leave().await;
        };
        if node == self.node_id {
            // The leader is never removed; the drain hands leadership off first.
            return Err(LogError::Unavailable);
        }
        let addr = self.addr_of(node).ok_or(LogError::Unavailable)?;
        let _removal = recovery.remove(node).ok_or(LogError::Unavailable)?;
        let intents = self
            .intent_store(shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        // Until it is lifted a seal costs a copy, so none for a removal that would be refused.
        store.members_may_change().await?;
        if goes == Goes::Away {
            let sealed = self.sealed_ones(shard_id, &store, &*intents, node).await;
            if recovery.waits_for_seals(&sealed, Instant::now()) {
                tracing::info!(shard_id = %shard_id.0, node, ?sealed, "drain: a voter that stays does not acknowledge yet; asking again");
                return Err(LogError::ShardBusy {
                    shard_id,
                    reason: STILL_SEALED,
                });
            }
        } else if !self.can_do_without(shard_id, node).await {
            return Err(LogError::Unavailable);
        }
        let term = store.leading_term().ok_or(LogError::Unavailable)?;
        let stamp = recovery.fence_stamp(term);
        let mut fenced_by = None;
        match crate::intent_sync::seal_and_gather(&addr, shard_id, stamp).await {
            Ok(view) => recovery.keep_view(node, stamp, view),
            Err(e) if goes == Goes::OnAsLearner => {
                tracing::warn!(shard_id = %shard_id.0, node, error = %e, "a voter keeps its vote: it was not sealed");
                return Err(LogError::Unavailable);
            }
            Err(e) => {
                tracing::warn!(shard_id = %shard_id.0, node, error = %e, "drain: voter not sealed; the others fence it");
                let fenced = self
                    .fence_out(shard_id, &store, &recovery, &*intents, node)
                    .await;
                fenced_by = Some(fenced.map_err(|e| {
                    tracing::warn!(shard_id = %shard_id.0, node, error = %e, "drain: voter not fenced; not removed");
                    LogError::Unavailable
                })?);
            }
        }
        leader_read_barrier(shard_id, &store, intents.as_ref(), Some(&recovery)).await?;
        if fenced_by.is_some_and(|voters| voters != store.voters()) {
            tracing::warn!(shard_id = %shard_id.0, node, "drain: the voters changed since the fence; asking again");
            return Err(LogError::Unavailable);
        }
        still_in(term, store.leading_term(), shard_id)?;
        let removed = leave().await;
        // Adversary F-A: the change can commit even when the call errs (a
        // leadership loss mid-change), so drop the parked view whenever the
        // node is no longer a voter. Rounds count a parked view only for a
        // voter in any case.
        if !store.voter_ids().contains(&node) {
            recovery.sealed_views().remove(&NodeId(node));
        }
        removed
    }

    /// The voters beside `gone` that are sealed and do not drain. This leader lifts the seal of
    /// one that has just got its vote back, and a removal meanwhile could leave too few that
    /// acknowledge. One that does not answer is none of them, so nothing waits for it.
    async fn sealed_ones(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
        intents: &dyn IntentStore,
        gone: u64,
    ) -> Vec<u64> {
        let draining = self.draining_nodes();
        let voters = store.voters();
        let others = voters.ids.iter().copied();
        let others = others.filter(|n| *n != gone && !draining.contains(n));
        let sealed = futures::future::join_all(others.map(|node| async move {
            // One that is silent does not hold up the removal, and is not waited for.
            let view = self.view_of(shard_id, intents, node);
            let view = tokio::time::timeout(SAYS_WHETHER_SEALED, view).await;
            let view = view.ok().and_then(Result::ok);
            view.is_some_and(|view| view.sealed).then_some(node)
        }));
        sealed.await.into_iter().flatten().collect()
    }

    /// What voter `node` holds.
    async fn view_of(
        &self,
        shard_id: ShardId,
        intents: &dyn IntentStore,
        node: u64,
    ) -> Result<crate::voter::VoterView, IntentError> {
        if node == self.node_id {
            return intents.view(None).await;
        }
        let addr = self.addr_of(node).ok_or(IntentError::NotSealable)?;
        crate::intent_sync::fetch_view(&addr, shard_id, None).await
    }

    /// What every voter but `gone` holds.
    ///
    /// # Errors
    /// One of them does not answer.
    async fn views_of_others(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
        intents: &dyn IntentStore,
        gone: u64,
    ) -> Result<crate::round::Views, IntentError> {
        let voters = store.voters();
        let others = voters.ids.iter().copied().filter(|n| *n != gone);
        let views = futures::future::try_join_all(others.map(|node| async move {
            let view = self.view_of(shard_id, intents, node).await?;
            Ok::<_, IntentError>((NodeId(node), view))
        }));
        Ok(views.await?.into_iter().collect())
    }

    /// ADR-047 R3-9: let no acknowledgement of `shard_id` count voter `gone`
    /// any more, which does not answer. Every other voter fences it. Answers
    /// the voters it asked.
    ///
    /// An acknowledgement that still counted `gone` has another voter that
    /// stored the intent before it noted the fence. So a barrier that begins
    /// after this finds it, as it finds any other.
    ///
    /// All are asked for their views first: with one of them away or not
    /// complete the barrier could fail, and a fence without a removal only
    /// takes away the copies that `gone` may still give.
    async fn fence_out(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
        recovery: &ReadRecovery,
        intents: &dyn IntentStore,
        gone: u64,
    ) -> Result<crate::round::Voters, IntentError> {
        let voters = store.voters();
        let others = || voters.ids.iter().copied().filter(|n| *n != gone);
        let views = self.views_of_others(shard_id, store, intents, gone).await?;
        all_others_complete(&voters, gone, &views)?;
        let term = store.leading_term().ok_or(IntentError::NotSealable)?;
        let order = FenceOrder {
            node: gone,
            stamp: recovery.fence_stamp(term),
            fenced: true,
        };
        let others = others().collect();
        self.fence_at(shard_id, intents, &others, order).await?;
        Ok(voters)
    }

    /// Have all `nodes` note this fence.
    async fn fence_at(
        &self,
        shard_id: ShardId,
        intents: &dyn IntentStore,
        nodes: &BTreeSet<u64>,
        order: FenceOrder,
    ) -> Result<(), IntentError> {
        let noted = nodes.iter().map(|node| async move {
            if *node == self.node_id {
                return intents.set_fence(order);
            }
            let addr = self.addr_of(*node).ok_or(IntentError::NotSealable)?;
            crate::intent_sync::set_fence(&addr, shard_id, order).await
        });
        futures::future::try_join_all(noted).await?;
        Ok(())
    }

    /// #342 (I-N2): hand `shard_id`'s leadership to `to`.
    ///
    /// # Errors
    /// [`LogError`] when the shard is unknown or openraft refuses.
    pub async fn transfer_leader(&self, shard_id: ShardId, to: u64) -> Result<(), LogError> {
        self.get_shard(shard_id)?.transfer_leader(to).await
    }

    /// #342: replace the draining set (control-plane snapshot install).
    pub fn set_draining_nodes(&self, nodes: std::collections::BTreeSet<u64>) {
        *self
            .draining
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = nodes;
    }

    /// #342: one node's drain started (`true`) or was cancelled.
    pub fn set_node_draining(&self, node: u64, draining: bool) {
        let mut set = self
            .draining
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if draining {
            set.insert(node);
        } else {
            set.remove(&node);
        }
    }

    /// #342: the nodes currently draining.
    #[must_use]
    pub fn draining_nodes(&self) -> std::collections::BTreeSet<u64> {
        self.draining
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// D28g: record `shard_id`'s placed voters. Call before
    /// [`Self::create_shard`] (the committer's recovery threshold is sized from
    /// it) and before [`Self::initialize_shard`]. Numbers of which there is no node
    /// now are dropped; an empty result means every node votes.
    pub fn set_shard_voters(&self, shard_id: ShardId, voters: Vec<u64>) {
        let nodes = self.nodes.who_can_have();
        let voters: Vec<u64> = voters
            .into_iter()
            .filter(|id| nodes.contains(*id))
            .collect();
        self.shard_voters
            .lock()
            .lock_or_die("raft_shard_store.shard_voters")
            .insert(shard_id, voters);
    }

    /// The voters that `shard_id` was made with (D28g). None: every node votes.
    fn voters_placed(&self, shard_id: ShardId) -> Vec<u64> {
        let voters = self.shard_voters.lock();
        let voters = voters.lock_or_die("raft_shard_store.shard_voters");
        voters.get(&shard_id).cloned().unwrap_or_default()
    }

    /// The `id → addr` map of `shard_id`'s voters (D28g): its placed voters,
    /// or every node when none are placed.
    fn voter_peers(&self, shard_id: ShardId) -> BTreeMap<u64, String> {
        let placed = self.voters_placed(shard_id);
        let nodes = self.nodes.who_can_have();
        if placed.is_empty() {
            return nodes.raft().clone();
        }
        nodes
            .raft()
            .iter()
            .filter(|(id, _)| placed.contains(id))
            .map(|(id, a)| (*id, a.clone()))
            .collect()
    }

    /// Initialize the Raft membership for a shard's group. Must be
    /// called only on the seed node, only after every replica has
    /// registered the shard via `create_shard` (otherwise the seed's
    /// vote requests race against peer registration and time out).
    ///
    /// Idempotent: openraft returns `NotAllowed` once a group is
    /// initialized, which we map to `Ok(())` in
    /// `OpenRaftLogStore::initialize_membership`. Voters are the shard's
    /// placed voters (D28g), every peer when none are placed.
    pub fn initialize_shard(&self, shard_id: ShardId) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        let peers = self.voter_peers(shard_id);
        let (disk, made_on) = self.beginning(shard_id);
        let res = self.run_blocking(&store, move |s| {
            Box::pin(async move { s.begin(&peers, disk, made_on.as_ref()).await })
        })?;
        if res.is_ok() {
            tracing::info!(
                shard_id = %shard_id.0,
                "shard membership initialized",
            );
        }
        res
    }

    /// Async variant of [`Self::initialize_shard`] for callers that
    /// already run on the Raft runtime. Avoids the
    /// `thread::spawn + join` blocking dance.
    pub async fn initialize_shard_async(&self, shard_id: ShardId) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        let (disk, made_on) = self.beginning(shard_id);
        let peers = self.voter_peers(shard_id);
        store.begin(&peers, disk, made_on.as_ref()).await
    }

    /// Begin `shard_id`'s group in the background, and try until it has begun
    /// or this node no longer has the shard.
    pub fn begin_shard_when_safe(&self, shard_id: ShardId) {
        let shards = Arc::downgrade(&self.shards);
        let voters = self.voter_peers(shard_id);
        let (disk, made_on) = self.beginning(shard_id);
        self.rt.handle().spawn(async move {
            for attempt in 0_u32.. {
                let store = shards.upgrade().and_then(|shards| {
                    let shards = shards.lock().lock_or_die("raft_shard_store.shards");
                    shards.get(&shard_id).cloned()
                });
                let Some(store) = store else {
                    return;
                };
                match store.begin(&voters, disk, made_on.as_ref()).await {
                    Ok(()) => return,
                    Err(_) if attempt == 10 => {
                        tracing::warn!(shard_id = %shard_id.0, "the shard's group has not begun: not every other node has answered, or one of them has it");
                    }
                    Err(_) => {}
                }
                drop(store);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        });
    }

    /// This node's disk, and those that the nodes had when `shard_id` was made.
    fn beginning(&self, shard_id: ShardId) -> (Option<DiskId>, Option<BTreeMap<u64, DiskId>>) {
        let made_on = self.made_on.lock().lock_or_die("raft_shard_store.made_on");
        (self.disk(), made_on.get(&shard_id).cloned())
    }

    /// Snapshot the current set of shard ids the store knows about.
    /// Used by the runtime's periodic ADR-030 inline-threshold
    /// recompute loop so it can iterate without holding any locks
    /// across the recompute work.
    #[must_use]
    pub fn shard_ids(&self) -> Vec<ShardId> {
        self.shards
            .lock()
            .lock_or_die("raft_shard_store.shards")
            .keys()
            .copied()
            .collect()
    }

    /// `true` when this node is the elected leader of `shard_id`.
    /// Returns `false` for unknown shards instead of erroring so the
    /// recompute loop can no-op cleanly on a shard that has not yet
    /// completed bootstrap.
    #[must_use]
    pub fn is_shard_leader(&self, shard_id: ShardId) -> bool {
        let Ok(store) = self.get_shard(shard_id) else {
            return false;
        };
        store.is_leader()
    }

    /// What this node's replica of the shard says about small objects. `None` for a shard
    /// that is not here.
    pub async fn inline_now(&self, shard_id: ShardId) -> Option<crate::shard::InlineNow> {
        let store = self.get_shard(shard_id).ok()?;
        Some(store.inline_now().await)
    }

    /// What this node's replica of the shard has taken in. `None` for a shard that is not here.
    pub async fn taken_in(&self, shard_id: ShardId) -> Option<crate::shard::TakenIn> {
        let store = self.get_shard(shard_id).ok()?;
        Some(store.taken_in().await)
    }

    /// How many living rows of chunks the replica of `shard_id` has, which a merge of it would hand
    /// over (ADR-034 §4a). It stops counting at `most`. `None`: this node has no replica.
    pub async fn living_chunk_rows(&self, shard_id: ShardId, most: usize) -> Option<usize> {
        let store = self.get_shard(shard_id).ok()?;
        Some(store.living_chunk_rows(most).await)
    }

    /// ADR-030 leader-side recompute helper — Raft-commit a new
    /// `ShardConfig` for `shard_id`, awaiting consensus on the Raft
    /// runtime. Returns `Err` if this node isn't the leader (caller
    /// should have gated by `is_shard_leader` first) or if the commit
    /// fails. The committed config replicates to followers via the
    /// existing apply hook in the state machine.
    pub async fn submit_shard_config(
        &self,
        shard_id: ShardId,
        config: ShardConfig,
    ) -> Result<(), LogError> {
        self.get_shard(shard_id)?.set_shard_config(config).await
    }

    /// Tell `shard_id` which keys are its own, on its leader. Its log believes
    /// that it has them all until then.
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] once a split or a merge has made the range what
    /// it is; else as for any write.
    pub async fn tell_range(
        &self,
        shard_id: ShardId,
        range_start: [u8; 32],
        range_end: [u8; 32],
    ) -> Result<(), LogError> {
        let shard = self.get_shard(shard_id)?;
        shard.set_shard_range(range_start, range_end).await
    }

    /// Begin split `number` of `shard_id` ([`OpenRaftLogStore::begin_split`]),
    /// on its leader (`I-L17`).
    ///
    /// # Errors
    /// As there.
    pub async fn begin_split(
        &self,
        shard_id: ShardId,
        number: u64,
        child: ShardId,
        midpoint: [u8; 32],
    ) -> Result<(), LogError> {
        let shard = self.get_shard(shard_id)?;
        shard.begin_split(number, child, midpoint).await
    }

    /// Begin split `number` of `shard_id`, which gives all it has to `into`
    /// ([`OpenRaftLogStore::begin_merge`]), on its leader (`I-L14`).
    ///
    /// # Errors
    /// As there.
    pub async fn begin_merge(
        &self,
        shard_id: ShardId,
        number: u64,
        into: ShardId,
    ) -> Result<(), LogError> {
        self.get_shard(shard_id)?.begin_merge(number, into).await
    }

    /// Give `into` what `from` has cut off for it, as this node's replica of
    /// `from` has it, on the leader of `into`. Once it is done it changes
    /// nothing.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] while there is nothing to give here, or while
    /// the settled floor of `into` is behind: the leader is asked to raise it.
    pub async fn join(&self, into: ShardId, from: ShardId) -> Result<(), LogError> {
        let part = self.get_shard(from)?.part_for(into).await;
        let (part, leases) = part.ok_or(LogError::Unavailable)?;
        let shard = self.get_shard(into)?;
        let floor = part.settled.floor();
        if floor > shard.with_settled(crate::settled::Settled::floor).await {
            let recovery = read_recovery_of(&self.read_recovery, into);
            if let Some((recovery, floor)) = recovery.zip(floor) {
                recovery.give_up(floor);
            }
            return Err(LogError::Unavailable);
        }
        shard.join(part, leases).await
    }

    /// What this node's replica of `shard_id` says of who counts its references.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`].
    pub async fn counts(&self, shard_id: ShardId) -> Result<crate::counts::Counts, LogError> {
        Ok(self.get_shard(shard_id)?.counts().await)
    }

    /// Merge `number` of `shard_id` is in the map: the shard gives up no reference any more, so
    /// that the other one can take its counts.
    ///
    /// # Errors
    /// [`LogError::ShardBusy`] unless that merge is cut and not over.
    pub async fn seal_counts(&self, shard_id: ShardId, number: u64) -> Result<(), LogError> {
        self.get_shard(shard_id)?.seal_counts(number).await
    }

    /// If `into`, which this node leads, still has to take the counts of a shard that was merged
    /// into it, take them all, as this node's replica of that one has them. Whether there were any
    /// to take. What it has when this ends early stays: it goes on from there.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] while the replica here is not sealed.
    pub async fn take_counts(&self, into: ShardId) -> Result<bool, LogError> {
        let shard = self.get_shard(into)?;
        let counts = shard.counts().await;
        let Some(crate::counts::Taking { from, mut after }) = counts.taking().copied() else {
            return Ok(false);
        };
        let rows = self.get_shard(from)?.counts_to_give(after).await;
        let mut rows = rows.ok_or(LogError::Unavailable)?;
        loop {
            let rest = rows.split_off(rows.len().min(COUNTS_AT_ONCE));
            let part = crate::counts::CountsPart {
                from,
                after,
                last: rest.is_empty(),
                rows,
            };
            after = part.rows.last().map(|(key, _)| *key);
            let last = part.last;
            shard.take_counts(part).await?;
            if last {
                return Ok(true);
            }
            rows = rest;
        }
    }

    /// Rule split `number` of `shard_id` out ([`OpenRaftLogStore::abort_split`]).
    ///
    /// # Errors
    /// As there.
    pub async fn abort_split(&self, shard_id: ShardId, number: u64) -> Result<(), LogError> {
        self.get_shard(shard_id)?.abort_split(number).await
    }

    /// Split `number` of `shard_id` is in the map ([`OpenRaftLogStore::end_split`]).
    ///
    /// # Errors
    /// As there.
    pub async fn end_split(&self, shard_id: ShardId, number: u64) -> Result<(), LogError> {
        self.get_shard(shard_id)?.end_split(number).await
    }

    /// Whether this node's replica of a shard that a split made has seen its
    /// birth.
    pub async fn is_born(&self, shard_id: ShardId) -> bool {
        match self.get_shard(shard_id) {
            Ok(shard) => shard.newest_birth().await.is_some(),
            Err(_) => false,
        }
    }

    /// Whether this node's replica of `into` has taken all that `from` had.
    pub async fn has_joined(&self, into: ShardId, from: ShardId) -> bool {
        match self.get_shard(into) {
            Ok(shard) => shard.has_joined(from).await,
            Err(_) => false,
        }
    }

    /// Whether this node's replica of `into` has all counts of `from`, which says that they went
    /// there (ADR-034 §2b). It can be behind the one of `from`.
    pub async fn has_counts_of(&self, into: ShardId, from: ShardId) -> bool {
        if crate::traits::LogOps::closed(self, into).is_some() {
            return true;
        }
        let Ok(shard) = self.get_shard(into) else {
            return false;
        }; // In this order: the entry that joins them is also the one that begins the taking.
        shard.has_joined(from).await
            && !shard
                .counts()
                .await
                .taking()
                .is_some_and(|t| t.from == from)
    }

    /// Whether every read pin that `lower` has from before it gave its keys away is in `upper` too,
    /// by this node's replicas.
    ///
    /// # Errors
    /// One of them is not here.
    pub async fn has_pins_of(&self, upper: ShardId, lower: ShardId) -> Result<bool, LogError> {
        let above = self.get_shard(upper)?.pins().await;
        let below = self.get_shard(lower)?.pins().await;
        let is_above = |id| above.iter().any(|pin| pin.asked.id == id);
        // Of a later one the other shard's entry decides, and there is always a new one.
        let mut before = below.iter().filter(|pin| pin.range.0 < pin.range.1);
        Ok(before.all(|pin| is_above(pin.asked.id)))
    }

    /// The leader of `shard_id`, as far as this node knows.
    #[must_use]
    pub fn shard_leader(&self, shard_id: ShardId) -> Option<u64> {
        use openraft::type_config::async_runtime::WatchReceiver;
        let metrics = self.get_shard(shard_id).ok()?.raft_handle().metrics();
        let leader = metrics.borrow_watched().current_leader;
        leader
    }

    /// What this node's replica knows of the splits of `shard_id`.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`].
    pub async fn splits(&self, shard_id: ShardId) -> Result<Splits, LogError> {
        Ok(self.get_shard(shard_id)?.splits().await)
    }

    /// Look up a shard's Raft store.
    pub(crate) fn get_shard(&self, shard_id: ShardId) -> Result<Arc<OpenRaftLogStore>, LogError> {
        let shards = self.shards.lock().lock_or_die("raft_shard_store.shards");
        shards
            .get(&shard_id)
            .cloned()
            .ok_or(LogError::ShardNotFound(shard_id))
    }

    /// Run an async store call on the Raft runtime from a sync trait
    /// method. Spawns a transient OS thread + `block_on` so the call
    /// neither nests inside the calling tokio runtime nor borrows
    /// `&self` past the closure body.
    fn run_blocking<F, T>(&self, store: &Arc<OpenRaftLogStore>, f: F) -> Result<T, LogError>
    where
        F: FnOnce(Arc<OpenRaftLogStore>) -> std::pin::Pin<Box<dyn Future<Output = T> + Send>>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let s = Arc::clone(store);
        let handle = self.rt.handle().clone();
        let call = move || {
            std::thread::spawn(move || handle.block_on(f(s)))
                .join()
                .map_err(|_| LogError::Unavailable)
        };
        // The call may wait for the task that this worker would run next, and no
        // other worker takes that one over unless this one says that it blocks.
        let caller = tokio::runtime::Handle::try_current();
        let on_workers = |h: tokio::runtime::Handle| {
            h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        };
        if caller.is_ok_and(on_workers) {
            tokio::task::block_in_place(call)
        } else {
            call()
        }
    }

    /// Sync helper for `OpenRaftLogStore::shard_health` from sync
    /// trait methods.
    fn shard_health_blocking(&self, store: &Arc<OpenRaftLogStore>) -> Result<ShardInfo, LogError> {
        self.run_blocking(store, |s| Box::pin(async move { s.shard_health().await }))
    }

    /// Sync helper for `OpenRaftLogStore::set_shard_range`. A failed Raft
    /// write is returned, not swallowed: until 2026-12-15 it was logged
    /// and turned into `Ok`, so `split_shard` reported success while the
    /// source kept its full range on any node that did not lead the
    /// source's group (Phase 24 step 0; ADR-033 §5a). The trait methods
    /// with no error channel log it at their call site.
    fn set_shard_range_blocking(
        &self,
        store: &Arc<OpenRaftLogStore>,
        range_start: [u8; 32],
        range_end: [u8; 32],
    ) -> Result<(), LogError> {
        self.run_blocking(store, move |s| {
            Box::pin(async move { s.set_shard_range(range_start, range_end).await })
        })?
    }

    /// Sync helper for `OpenRaftLogStore::set_shard_state`. Returns a
    /// failed Raft write; see [`Self::set_shard_range_blocking`].
    fn set_shard_state_blocking(
        &self,
        store: &Arc<OpenRaftLogStore>,
        state: ShardState,
    ) -> Result<(), LogError> {
        self.run_blocking(store, move |s| {
            Box::pin(async move { s.set_shard_state(state).await })
        })?
    }
}

/// PART 8 §W — bounded post-promotion wait. After a false→true leadership
/// edge, the supervisor polls `applied_log_index >= committed_log_index` for
/// up to this duration before resuming drain. On timeout it logs a warn and
/// proceeds (do NOT deadlock — the SM gate still catches duplicates).
const POST_PROMOTION_WAIT_MAX: Duration = Duration::from_secs(5);

/// PART 8 §W — poll cadence for the post-promotion wait.
const POST_PROMOTION_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// P3 / I-L4 — default cadence for the leader's watermark-advance
/// round. Overridable via `KISEKI_WATERMARK_ADVANCE_INTERVAL_MS`
/// (integration tests shrink it); converted to supervisor ticks by
/// [`watermark_advance_every_ticks`].
const WATERMARK_ADVANCE_DEFAULT_INTERVAL_MS: u64 = 5_000;

/// P3 — per-peer timeout for the `consumer_positions` gather, bounded
/// like the intent fan so one dead peer delays a round by at most
/// this (the round is then skipped — safety first). The per-peer
/// fetches run CONCURRENTLY (`join_all`), so the worst-case round is
/// ~one timeout regardless of how many voters are blackholed.
const WATERMARK_GATHER_PEER_TIMEOUT: Duration = Duration::from_secs(3);

/// P3 observability — throttle for the skipped-round WARN: at most
/// one per shard per this interval. Per-voter detail stays at DEBUG;
/// the WARN names the missing voter ids so a permanently-stalled
/// prune (e.g. a halted hydrator reporting nothing) is visible
/// without debug logging.
const WATERMARK_SKIP_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// I-L2 (ADR-047 Finding D) — default time between the leader's intent
/// pulls, and so between two moves of the settled floor (R3-2).
const INTENT_PULL_DEFAULT_INTERVAL_MS: u64 = 5_000;

/// How long a split may take to stop the voters for its upper half before it
/// is given up (ADR-033 §3a).
const SPLIT_STOP_MAX: Duration = Duration::from_secs(2);

/// `KISEKI_INTENT_PULL_INTERVAL_MS`, else the default. A duration, not a
/// tick count: under load one supervisor tick can take seconds, and a
/// counted interval would outgrow the dedup window.
fn intent_pull_interval() -> Duration {
    Duration::from_millis(
        std::env::var("KISEKI_INTENT_PULL_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(INTENT_PULL_DEFAULT_INTERVAL_MS),
    )
}

/// Prometheus counter for skipped watermark-advance rounds (P3
/// observability). `OnceLock` so multi-shard processes register the
/// metric once — same idiom as `state_machine.rs`.
fn watermark_round_skipped_counter() -> &'static prometheus::IntCounterVec {
    static C: std::sync::OnceLock<prometheus::IntCounterVec> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            prometheus::Opts::new(
                "kiseki_log_watermark_round_skipped_total",
                "Per-shard count of watermark-advance rounds skipped because \
                 a member was unreachable, had no transport addr, or has not \
                 reported a hydrator position (P3 / I-L4). A persistently \
                 increasing count means delta pruning is stalled — find the \
                 member named in the throttled WARN and investigate."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register watermark_round_skipped counter")
    })
}

/// Prometheus counter for members a round did not wait for (GH #540).
fn member_left_out_counter() -> &'static prometheus::IntCounterVec {
    static C: std::sync::OnceLock<prometheus::IntCounterVec> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter_vec!(
            prometheus::Opts::new(
                "kiseki_log_prune_member_left_out_total",
                "Pruning rounds of a shard that did not wait for this member, \
                 because it has been unreachable for KISEKI_PRUNE_MEMBER_WAIT_S. \
                 When it comes back it installs a shard base. Drain or replace \
                 the node if it will not come back."
            ),
            &["shard", "member"],
        )
        .expect("kiseki-log: failed to register prune_member_left_out counter")
    })
}

/// How many supervisor ticks between watermark-advance rounds:
/// `KISEKI_WATERMARK_ADVANCE_INTERVAL_MS` (default
/// [`WATERMARK_ADVANCE_DEFAULT_INTERVAL_MS`]) divided by the tick
/// interval, floor 1.
fn watermark_advance_every_ticks(tick_interval: Duration) -> u64 {
    let ms = std::env::var("KISEKI_WATERMARK_ADVANCE_INTERVAL_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(WATERMARK_ADVANCE_DEFAULT_INTERVAL_MS);
    let tick_ms = u64::try_from(tick_interval.as_millis())
        .unwrap_or(u64::MAX)
        .max(1);
    (ms / tick_ms).max(1)
}

/// Context for the supervisor's periodic watermark-advance round
/// (P3 / I-L4). Bundled so `run_supervisor_loop`'s signature stays
/// readable.
struct WatermarkAdvanceCtx {
    /// This node's local report map (shared with
    /// `report_consumer_position` and the aux dispatcher).
    positions: SharedConsumerPositions,
    /// Where the members are, and who becomes a learner.
    nodes: ClusterNodes,
    /// This node's Raft id (its own leg of the gather reads the local
    /// map instead of dialing itself).
    local_node: u64,
    /// Ticks between rounds (see [`watermark_advance_every_ticks`]).
    every_ticks: u64,
    /// #342: draining nodes are never (re-)added as learners.
    draining: SharedDraining,
    /// Which disk a node is added with.
    disks: PeerDisks,
    /// GH #540: how long a round waits for a member it cannot reach.
    member_wait: Option<Duration>,
}

impl WatermarkAdvanceCtx {
    fn draining_now(&self) -> BTreeSet<u64> {
        let draining = self.draining.read();
        draining
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Starts one watermark round as its own task and returns at once (I-L4,
/// 2026-12-22). Since the round gathers learners too, every shard's round
/// waits on an unreachable node; inline, that wait (one gather timeout)
/// held up the supervisor's committer drain, and with it the POSIX read
/// barrier, on every shard. A skipped round is always safe, so running it
/// beside the drain changes no decision. Resolves to the updated record of
/// the members.
fn spawn_watermark_round(
    shard_id: ShardId,
    store: &Arc<OpenRaftLogStore>,
    ctx: &WatermarkAdvanceCtx,
    mut watch: MemberWatch,
) -> tokio::task::JoinHandle<MemberWatch> {
    let store = Arc::clone(store);
    let positions = Arc::clone(&ctx.positions);
    let nodes = ctx.nodes.who_can_have();
    let local = ctx.local_node;
    tokio::spawn(async move {
        let peers = nodes.raft();
        advance_hydrator_watermark_round(shard_id, &store, &positions, peers, local, &mut watch)
            .await;
        watch
    })
}

/// P3 / I-L4 — the leader's watermark-advance decision, pure for
/// testability. `positions` are those the boundary must not pass
/// ([`Round::Bounds`]); `current` is the SM's current `hydrator` watermark.
///
/// The proposal is their `min`, so the boundary never outruns the slowest
/// of them, and only a strictly-forward move is proposed.
fn watermark_advance_decision(positions: &[u64], current: u64) -> Option<u64> {
    let min = *positions.iter().min()?;
    // I-X3: the verified kernel admits the boundary against every position
    // (forward only, never past it).
    positions
        .iter()
        .all(|p| crate::shard_kernel::watermark_admits(min, current, *p))
        .then_some(min)
}

/// Record a node-local consumer position report (P3 / I-L4):
/// monotonic max per `(shard, consumer)`. The buffered-write sentinel
/// (`SequenceNumber::BUFFERED`) is ignored — advancing a watermark
/// with it would collapse the GC boundary to `u64::MAX` and discard
/// everything (same guard as `MemShardStore::advance_watermark`).
fn record_local_position(
    map: &SharedConsumerPositions,
    shard_id: ShardId,
    consumer: &str,
    position: SequenceNumber,
) {
    if position.is_buffered_sentinel() {
        return;
    }
    let mut guard = map
        .lock()
        .lock_or_die("raft_shard_store.consumer_positions");
    let entry = guard
        .entry((shard_id, consumer.to_owned()))
        .or_insert(position);
    if position > *entry {
        *entry = position;
    }
}

/// Where `consumer` of the shard is on this node, as it last said.
fn local_position(
    map: &SharedConsumerPositions,
    shard_id: ShardId,
    consumer: &str,
) -> Option<SequenceNumber> {
    let map = map
        .lock()
        .lock_or_die("raft_shard_store.consumer_positions");
    map.get(&(shard_id, consumer.to_owned())).copied()
}

/// Snapshot one shard's node-local reported positions as
/// `(consumer, position)` pairs (P3 / I-L4).
fn read_local_positions(map: &SharedConsumerPositions, shard_id: ShardId) -> Vec<(String, u64)> {
    map.lock()
        .lock_or_die("raft_shard_store.consumer_positions")
        .iter()
        .filter(|((s, _), _)| *s == shard_id)
        .map(|((_, c), p)| (c.clone(), p.0))
        .collect()
}

/// One watermark-advance round (P3 / I-L4), leader side. Gathers
/// every CURRENT MEMBER's (voters and, since 2026-12-22, learners:
/// [`round_members`]) node-local `hydrator` position — self from
/// the local report map, peers via the `consumer_positions` aux RPC —
/// and, when none of them has to be waited for and the `min` exceeds the
/// SM's current `hydrator` watermark, proposes ONE replicated
/// `AdvanceWatermark`. Its apply prunes deltas below the new boundary
/// on every replica deterministically (`state_machine.rs` P3a).
///
/// Skips the round (no advance — safety first) when any member is
/// missing: no transport addr, unreachable/timed out, or no
/// `hydrator` entry reported yet. Only a member unreachable for the whole
/// `KISEKI_PRUNE_MEMBER_WAIT_S` is not waited for ([`MemberWatch`]).
/// Skips bump `kiseki_log_watermark_round_skipped_total`, members left out
/// `kiseki_log_prune_member_left_out_total`; both WARN at most once per
/// [`WATERMARK_SKIP_WARN_INTERVAL`] per shard.
///
/// Whatever the round does, it says which members are far behind
/// ([`crate::member_behind`]).
///
/// The per-member fetches run CONCURRENTLY (one `join_all`, same
/// per-peer timeout) so a blackholed member costs the round ~one
/// timeout total instead of one timeout per dead peer in sequence.
async fn advance_hydrator_watermark_round(
    shard_id: ShardId,
    store: &Arc<OpenRaftLogStore>,
    local_positions: &SharedConsumerPositions,
    peers: &BTreeMap<u64, String>,
    local_node: u64,
    watch: &mut MemberWatch,
) {
    let membership = store.membership_view();
    if membership.voters.is_empty() {
        // Membership not initialized yet — nothing to advance.
        return;
    }
    // I-L4 (D4): every member holding a replica, learners included.
    let members = round_members(&membership);
    let gathered =
        gather_hydrator_positions(shard_id, &members, local_positions, peers, local_node).await;

    let now = std::time::Instant::now();
    let tip = store.current_tip().await.0;
    let is_due = |last: Option<std::time::Instant>| {
        last.is_none_or(|t| now.duration_since(t) >= WATERMARK_SKIP_WARN_INTERVAL)
    };
    watch.behind.look(&gathered, tip, now);
    let round = watch.judge(
        now,
        &gathered,
        &store.acknowledged_at(),
        &Voters {
            ids: &membership.voters,
            changing: store.voters_changing(),
        },
        tip,
    );
    let warn = is_due(watch.warned);
    let positions = match round {
        Round::Wait(missing) => {
            watermark_round_skipped_counter()
                .with_label_values(&[&shard_id.0.to_string()])
                .inc();
            if warn {
                watch.warned = Some(now);
                tracing::warn!(
                    shard_id = %shard_id.0,
                    missing_members = ?missing,
                    wait_s = watch.wait_secs(),
                    "watermark advance: round skipped — member(s) unreachable or \
                     not reporting a hydrator position; delta pruning (I-L4) is \
                     stalled. A member is not waited for once it was unreachable \
                     for KISEKI_PRUNE_MEMBER_WAIT_S (0: always waited for), while \
                     a majority of the voters report and no voter is being changed",
                );
            }
            return;
        }
        Round::Bounds {
            positions,
            left_out,
        } => {
            for member in &left_out {
                member_left_out_counter()
                    .with_label_values(&[&shard_id.0.to_string(), &member.to_string()])
                    .inc();
            }
            if warn && !left_out.is_empty() {
                watch.warned = Some(now);
                tracing::warn!(
                    shard_id = %shard_id.0,
                    ?left_out,
                    "watermark advance: not waiting for member(s) unreachable for \
                     KISEKI_PRUNE_MEMBER_WAIT_S; they install a shard base if they \
                     come back — drain or replace a node that will not",
                );
            }
            positions
        }
    };

    let current = store
        .consumer_watermark(HYDRATOR_CONSUMER)
        .await
        .map_or(0, |s| s.0);
    let Some(min) = watermark_advance_decision(&positions, current) else {
        return;
    };
    match store
        .advance_watermark(HYDRATOR_CONSUMER, SequenceNumber(min))
        .await
    {
        Ok(()) => {
            tracing::debug!(
                shard_id = %shard_id.0,
                boundary = min,
                "watermark advance: hydrator boundary committed (P3)",
            );
        }
        Err(e) => {
            // Lost leadership mid-round (or a transient Raft error) —
            // warn + skip; the next leader's round re-derives the min.
            tracing::warn!(
                shard_id = %shard_id.0,
                boundary = min,
                error = %e,
                "watermark advance proposal failed — skipping round",
            );
        }
    }
}

/// Who of the shard's members cannot be asked: those without an address, and
/// nobody can while this node does not know the members.
fn not_to_be_asked<A>(
    view: &crate::raft::MembershipView,
    peers: &BTreeMap<u64, A>,
) -> std::collections::BTreeSet<String> {
    let members = round_members(view).into_iter();
    let unknown = members.filter(|m| !peers.contains_key(m));
    let mut not_asked: std::collections::BTreeSet<_> =
        unknown.map(|m| format!("node {m}")).collect();
    if view.voters.is_empty() {
        not_asked.insert("the members are not known".into());
    }
    not_asked
}

/// I-L4 (D4, 2026-12-22): the members whose positions bound the round:
/// every member holding a replica, voters and learners. Under D27a = (a) a
/// shard's derived views are the hydrators over its replicas, and a
/// learner runs one too; gathering voters only let the boundary pass a
/// lagging learner's hydrator.
fn round_members(view: &crate::raft::MembershipView) -> Vec<u64> {
    view.voters.iter().chain(&view.learners).copied().collect()
}

/// A node's floor from its reported consumer positions (I-V1, I-L4): the
/// slowest of its hydrator and its derived views. `None` until the
/// hydrator has reported, so a node with no hydrator position never lets
/// the boundary advance.
fn node_floor(positions: &[(String, u64)]) -> Option<u64> {
    let hydrator = positions
        .iter()
        .find_map(|(c, p)| (c == HYDRATOR_CONSUMER).then_some(*p))?;
    Some(
        positions
            .iter()
            .filter(|(c, _)| c.starts_with(crate::traits::VIEW_CONSUMER_PREFIX))
            .map(|(_, p)| *p)
            .fold(hydrator, u64::min),
    )
}

/// [`node_floor`] of a node that holds the shard's data; `None` for one that
/// lacks bytes of small objects.
fn base_floor(positions: &[(String, u64)]) -> Option<u64> {
    let short = |(c, _): &(String, u64)| c == crate::payloads::PAYLOADS_OWED;
    (!positions.iter().any(short)).then(|| node_floor(positions))?
}

/// What becomes of a voter that is sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Goes {
    /// It leaves the shard.
    Away,
    /// It loses its vote, and stays.
    OnAsLearner,
}

/// I-V3: how long the read barrier waits for the leader's pending intents
/// to drain before the read answers unavailable (the client retries).
const READ_BARRIER_DRAIN_MAX: Duration = Duration::from_secs(5);

/// I-V3: poll interval of the read barrier's drain wait.
const READ_BARRIER_POLL: Duration = Duration::from_millis(5);

/// I-V3: the leader's half of the POSIX read barrier.
///
/// 1. Refuse unless this node leads.
/// 2. Ask the supervisor for a recovery round and wait for one that
///    started after the request. An intent can be acked without the
///    leader holding it (a failed leader hop rescued by followers, an
///    unknown or stale leader). The round gathers pending intents from
///    `RF − min_acks + 1` replicas, which meets every ack quorum, and
///    restores them into this store.
/// 3. Snapshot the highest pending intent, then wait until every intent
///    up to it has left the store. Intents leave only once incorporated,
///    so every write acknowledged before the read began is now in the log.
/// 4. Confirm leadership with a `ReadIndex` round, which also waits until
///    the confirmed index is applied here.
/// 5. Return the tip: the position the reading store must reach.
///
/// `recovery` is `None` for a shard without a durable intent store: it has
/// no supervisor, and `put_intent_and_fan` refuses to ack on it, so no
/// intent can be pending; steps 2 and 3 are skipped.
async fn leader_read_barrier(
    shard_id: ShardId,
    store: &OpenRaftLogStore,
    intents: &dyn IntentStore,
    recovery: Option<&ReadRecovery>,
) -> Result<SequenceNumber, LogError> {
    let term = store.leading_term();
    let term = term.ok_or(LogError::LeaderUnavailable(shard_id))?;
    if store.is_unborn().await {
        // Nothing is acknowledged in it yet, and what its parent acknowledged
        // is that one's to answer for (ADR-033 §3a). There is no round to wait
        // for before the birth. If that was committed, it is seen here.
        let tip = read_index_tip(shard_id, store).await?;
        if store.is_unborn().await {
            return Ok(tip);
        }
    }
    let Some(recovery) = recovery else {
        return read_index_tip(shard_id, store).await;
    };
    a_round_from_now(shard_id, store, recovery).await?;
    all_in_the_log(shard_id, || store.is_leader(), intents, recovery).await?;
    let tip = read_index_tip(shard_id, store).await?;
    still_in(term, store.leading_term(), shard_id)?;
    Ok(tip)
}

/// A barrier, or the removal of a voter, that began in `term` ends in it. If
/// another node led in between, it may have lifted a seal or a fence that the
/// round counted on.
fn still_in(term: u64, now: Option<u64>, shard_id: ShardId) -> Result<(), LogError> {
    if now == Some(term) {
        Ok(())
    } else {
        Err(LogError::LeaderUnavailable(shard_id))
    }
}

/// A shard whose leader this node is.
struct LeaderOf<'a> {
    shard_id: ShardId,
    store: &'a OpenRaftLogStore,
    intents: &'a dyn IntentStore,
    /// `None`: the shard has no intents, only its log.
    recovery: Option<Arc<ReadRecovery>>,
    local: NodeId,
}

impl LeaderOf<'_> {
    /// ADR-059 D7: the leader's half of the rights barrier. As
    /// [`leader_read_barrier`], but only of what is about `keys`: it waits for no
    /// other pending write, and its position leaves out what others wrote since. It
    /// refuses keys that the shard does not have.
    ///
    /// Every write asks this. So it does not take the round that brings the
    /// leader all that is pending anywhere: it asks the voters for what they have
    /// about the keys, which is nothing nearly always, and goes on as soon as
    /// enough have answered. Only if there is something, the round follows.
    async fn rights_barrier<G: PeerIntentGatherer>(
        &self,
        voters: &G,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        let (shard_id, store) = (self.shard_id, self.store);
        let term = store.leading_term();
        let term = term.ok_or(LogError::LeaderUnavailable(shard_id))?;
        if keys.len() > crate::intent_sync::RIGHTS_BARRIER_MAX_KEYS {
            return Err(LogError::Unavailable);
        }
        if store.is_unborn().await {
            // It has no rows before its birth: the asker has to wait for that. If
            // it was committed, it is seen here.
            read_index_tip(shard_id, store).await?;
            if store.is_unborn().await {
                return Err(LogError::LeaderUnavailable(shard_id));
            }
        }
        if let Some(recovery) = self.recovery.as_deref() {
            if self.awaits_the_log(voters, keys, recovery).await? {
                a_round_from_now(shard_id, store, recovery).await?;
                let pending = || self.intents.seqs_about(keys);
                in_the_log(shard_id, || store.is_leader(), pending, recovery).await?;
            }
        }
        read_index_tip(shard_id, store).await?;
        still_in(term, store.leading_term(), shard_id)?;
        // Last: what this replica has applied is then as new as the tip. A write
        // in the shard that a split made was acknowledged after the cut, so that
        // is seen, and the range too.
        let about = store.last_about(keys).await;
        about.ok_or(LogError::KeyOutOfRange(shard_id))
    }

    /// Whether something about `keys` can be acknowledged and not be in the log:
    /// a voter has it, or this node's log has not decided on it yet.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] if too few voters answered to tell.
    async fn awaits_the_log<G: PeerIntentGatherer>(
        &self,
        voters: &G,
        keys: &[[u8; 32]],
        recovery: &ReadRecovery,
    ) -> Result<bool, LogError> {
        let min_acks = self.store.terms().await.min_acks;
        let min_acks = min_acks.ok_or(LogError::Unavailable)?;
        let begin = Gathered {
            term: self.store.leading_term(),
            voters: self.store.voters(),
            ..Gathered::default()
        };
        let (own, enough) = (self.intents, Some(min_acks));
        let gather = gather_views(
            voters,
            self.local,
            own,
            recovery,
            enough,
            Some(keys),
            None,
            begin,
        );
        let answers = tokio::time::timeout(READ_BARRIER_DRAIN_MAX, gather).await;
        let answers = answers.map_err(|_| LogError::Unavailable)?;
        let answers = answers.map_err(|_| LogError::Unavailable)?;
        crate::round::require_overlap(&answers.views, &answers.voters.ids, min_acks)
            .map_err(|_| LogError::Unavailable)?;
        let open = unsettled(answers.views, self.store).await;
        let mut pending = open.values().flat_map(|view| &view.pending);
        // The view that a voter gave at its seal has everything.
        Ok(pending.any(|i| keys.contains(&i.append.delta.hashed_key)))
    }
}

/// Wait for a recovery round that started after this call.
async fn a_round_from_now(
    shard_id: ShardId,
    store: &OpenRaftLogStore,
    recovery: &ReadRecovery,
) -> Result<(), LogError> {
    let round = recovery
        .requested
        .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
        + 1;
    let start = std::time::Instant::now();
    recovery.wake.notify_one();
    loop {
        let landed = recovery.landed.notified();
        tokio::pin!(landed);
        // Before the look at `done`: a round that lands from here on is heard.
        landed.as_mut().enable();
        if recovery.done.load(std::sync::atomic::Ordering::Acquire) >= round {
            break;
        }
        if !store.is_leader() {
            return Err(LogError::LeaderUnavailable(shard_id));
        }
        if start.elapsed() >= READ_BARRIER_DRAIN_MAX {
            return Err(LogError::Unavailable);
        }
        // Also now and then: the leadership can end without a round.
        let _ = tokio::time::timeout(READ_BARRIER_POLL, landed).await;
    }
    Ok(())
}

/// I-V3: wait until every write that is acknowledged now is in the log.
async fn all_in_the_log(
    shard_id: ShardId,
    is_leader: impl Fn() -> bool,
    intents: &dyn IntentStore,
    recovery: &ReadRecovery,
) -> Result<(), LogError> {
    let Some(last) = intents
        .last_pending_seq()
        .map_err(|_| LogError::Unavailable)?
    else {
        return Ok(());
    };
    let next = || intents.next_pending_seq();
    let left = || next().map(|next| next.is_some_and(|next| next <= last));
    until_none_left(shard_id, is_leader, left, recovery).await
}

/// ADR-059 D7: wait until what is `pending` now is in the log.
async fn in_the_log(
    shard_id: ShardId,
    is_leader: impl Fn() -> bool,
    pending: impl Fn() -> Result<Vec<PerspectiveSeq>, IntentError>,
    recovery: &ReadRecovery,
) -> Result<(), LogError> {
    let asked = pending().map_err(|_| LogError::Unavailable)?;
    let left = || pending().map(|now| now.iter().any(|seq| asked.contains(seq)));
    if asked.is_empty() {
        return Ok(());
    }
    until_none_left(shard_id, is_leader, left, recovery).await
}

/// Wait until none of the intents that a barrier waits for is `left` in the
/// store. They leave it when they are applied.
async fn until_none_left(
    shard_id: ShardId,
    is_leader: impl Fn() -> bool,
    left: impl Fn() -> Result<bool, IntentError>,
    recovery: &ReadRecovery,
) -> Result<(), LogError> {
    let start = std::time::Instant::now();
    let _waits = recovery.wait_for_the_log();
    loop {
        let pruned = recovery.pruned.notified();
        tokio::pin!(pruned);
        // Before the look at the store: what leaves from here on is heard.
        pruned.as_mut().enable();
        if !left().map_err(|_| LogError::Unavailable)? {
            return Ok(());
        }
        if !is_leader() {
            return Err(LogError::LeaderUnavailable(shard_id));
        }
        if start.elapsed() >= READ_BARRIER_DRAIN_MAX {
            return Err(LogError::Unavailable);
        }
        // The supervisor sends them to the log, and drops them from the
        // store when they are applied.
        let _ = tokio::time::timeout(READ_BARRIER_POLL, pruned).await;
    }
}

/// I-V3: confirm leadership by `ReadIndex` (which waits until the
/// confirmed index is applied here) and return the tip.
async fn read_index_tip(
    shard_id: ShardId,
    store: &OpenRaftLogStore,
) -> Result<SequenceNumber, LogError> {
    store
        .raft_handle()
        .ensure_linearizable(openraft::ReadPolicy::ReadIndex)
        .await
        .map_err(|_| LogError::LeaderUnavailable(shard_id))?;
    Ok(store.current_tip().await)
}

/// What voters gave at their seal, each with the stamp of the request that
/// sealed it. It holds in the term of that request: the next leader may lift the
/// seal, and this node would not know.
type SealedViews = BTreeMap<NodeId, (FenceStamp, crate::voter::VoterView)>;

/// I-V3: a shard's on-demand recovery rounds for the POSIX read barrier.
/// A barrier takes the next round number from `requested`; the supervisor
/// reads `requested` before a recovery gather and, once the round lands,
/// raises `done` to that value. `done ≥ n` therefore means a round that
/// started after request `n` has restored every acked intent.
#[derive(Default)]
struct ReadRecovery {
    requested: std::sync::atomic::AtomicU64,
    done: std::sync::atomic::AtomicU64,
    /// Wakes the supervisor, which else sleeps for [`COMMITTER_INTERVAL`]: a
    /// read would wait that long for its round.
    wake: tokio::sync::Notify,
    /// Wakes the barriers when `done` has moved.
    landed: tokio::sync::Notify,
    /// Barriers that wait until what is pending has got into the log. While
    /// there is one, the supervisor does not sleep on after a batch is applied.
    waiting: std::sync::atomic::AtomicUsize,
    /// Wakes those barriers when what is applied has left the intent store.
    pruned: tokio::sync::Notify,
    /// I-V3 (adversary F2): the pending sets of voters sealed ahead of
    /// their removal, by node id. Every recovery round adds them to its
    /// gather (a sealed voter's set only shrinks, by incorporation) until
    /// the removal is made, so a failed round cannot lose one. Or until this
    /// node lifts the seal, or leads no more: then another leader may.
    sealed_views: Mutex<SealedViews>,
    /// The voter that is being removed. Its fence is not lifted meanwhile.
    removing: Mutex<Option<u64>>,
    /// The voters that a forced removal goes on without (ADR-047 R3-13), while
    /// there is one. What a recovery is without them counts for nobody else.
    excused: Mutex<Option<BTreeSet<u64>>>,
    /// Requests made about fences ([`FenceStamp`]). Begins at a number that
    /// is higher after each start of the node, which can lead again in the
    /// same term.
    fence_requests: AtomicU64,
    /// The highest sequence that a node has given up. The leader's rounds go
    /// on until the floor has passed it.
    given_up: Mutex<Option<PerspectiveSeq>>,
    /// Since when a removal has found these voters sealed, and the last time that it did.
    found_sealed: Mutex<BTreeMap<u64, (Instant, Instant)>>,
}

/// A removal waits so long for the seal of a voter that stays. A seal without a stamp, or on a
/// voter of an older version, is not lifted: a drain must not wait for that for ever.
const SEAL_WAIT: Duration = Duration::from_secs(30);

/// So long a voter may take to say whether it is sealed.
const SAYS_WHETHER_SEALED: Duration = Duration::from_secs(3);

/// Why a removal waits then ([`LogError::ShardBusy`]).
pub(crate) const STILL_SEALED: &str = "a voter that stays is sealed, which is lifted soon";

/// A removal of a voter, from before it is fenced until its outcome is known.
struct Removal<'a>(&'a ReadRecovery);

impl Drop for Removal<'_> {
    fn drop(&mut self) {
        *self.0.removing() = None;
    }
}

/// A forced removal, while it goes on without some voters.
struct Excuse<'a>(&'a ReadRecovery);

impl Drop for Excuse<'_> {
    fn drop(&mut self) {
        *self.0.excused() = None;
    }
}

/// A barrier that waits for the log ([`ReadRecovery::waiting`]).
struct WaitsForTheLog<'a>(&'a ReadRecovery);

impl Drop for WaitsForTheLog<'_> {
    fn drop(&mut self) {
        self.0.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// When the supervisor's loop runs: every `interval`, and between two ticks if
/// it is woken. What is done every so many ticks is not done more often for
/// that, and wakes that never stop do not put a tick off.
struct Pace {
    interval: Duration,
    ticks: u64,
    on_time: bool,
    next: tokio::time::Instant,
}

impl Pace {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            ticks: 1,
            on_time: true,
            next: tokio::time::Instant::now() + interval,
        }
    }

    /// Whether this is the time for what is done every so many ticks.
    fn every(&self, ticks: u64) -> bool {
        self.on_time && self.ticks % ticks == 0
    }

    /// The loop has done its work. When the next tick is.
    fn next(&mut self) -> tokio::time::Instant {
        if self.on_time {
            self.next = tokio::time::Instant::now() + self.interval;
        }
        self.next
    }

    fn tick(&mut self) {
        self.on_time = true;
        self.ticks = self.ticks.wrapping_add(1);
    }

    fn woken(&mut self) {
        self.on_time = false;
    }
}

impl ReadRecovery {
    fn wait_for_the_log(&self) -> WaitsForTheLog<'_> {
        self.waiting.fetch_add(1, Ordering::SeqCst);
        // Once: it can have gone to sleep before it was told.
        self.wake.notify_one();
        WaitsForTheLog(self)
    }

    fn removing(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        let removing = self.removing.lock();
        removing.lock_or_die("raft_shard_store.removing")
    }

    /// `None` while another voter is being removed.
    fn remove(&self, node: u64) -> Option<Removal<'_>> {
        let mut removing = self.removing();
        if removing.is_some() {
            return None;
        }
        *removing = Some(node);
        Some(Removal(self))
    }

    fn excused(&self) -> std::sync::MutexGuard<'_, Option<BTreeSet<u64>>> {
        let excused = self.excused.lock();
        excused.lock_or_die("raft_shard_store.excused")
    }

    /// Go on without these `voters` until the answer is dropped. Only within a
    /// [`Self::remove`], so there is one at a time.
    fn excuse(&self, voters: BTreeSet<u64>) -> Excuse<'_> {
        *self.excused() = Some(voters);
        Excuse(self)
    }

    fn sealed_views(&self) -> std::sync::MutexGuard<'_, SealedViews> {
        let sealed = self.sealed_views.lock();
        sealed.lock_or_die("raft_shard_store.sealed_views")
    }

    /// Voter `node` has sealed itself as the request with this `stamp` asked, and
    /// gave this `view`.
    fn keep_view(&self, node: u64, stamp: FenceStamp, view: crate::voter::VoterView) {
        self.sealed_views().insert(NodeId(node), (stamp, view));
    }

    fn gave_its_view(&self, node: u64, term: u64) -> bool {
        let sealed = self.sealed_views();
        let view = sealed.get(&NodeId(node));
        view.is_some_and(|(stamp, _)| stamp.term == term)
    }

    /// The stamp to lift the seal of `node` with, as [`Self::lift_stamp`]. What
    /// it gave at its seal counts no more: it is about to acknowledge again.
    fn lift_seal_stamp(&self, node: u64, term: u64) -> Option<FenceStamp> {
        let removing = self.removing();
        if *removing == Some(node) {
            return None;
        }
        self.sealed_views().remove(&NodeId(node));
        Some(self.fence_stamp(term))
    }

    /// Whether a removal waits, now that it has found these voters `sealed`.
    fn waits_for_seals(&self, sealed: &[u64], now: Instant) -> bool {
        let found = self.found_sealed.lock();
        let mut found = found.lock_or_die("raft_shard_store.found_sealed");
        // What was found long ago was another seal. Between two tries for one shard there can be
        // those for many others.
        found.retain(|node, (_, last)| {
            sealed.contains(node) && now.duration_since(*last) < SEAL_WAIT * 20
        });
        let mut waits = false;
        for node in sealed {
            let (since, last) = found.entry(*node).or_insert((now, now));
            *last = now;
            waits |= now.duration_since(*since) < SEAL_WAIT;
        }
        waits
    }

    fn given_up(&self) -> std::sync::MutexGuard<'_, Option<PerspectiveSeq>> {
        let given_up = self.given_up.lock();
        given_up.lock_or_die("raft_shard_store.given_up")
    }

    /// Whether `seq` is noted. It is not while the floor could not pass it yet
    /// by this node's clock: the clock that made it may be far ahead.
    fn give_up(&self, seq: PerspectiveSeq) -> bool {
        let old = Self::may_be_settled(&seq);
        if old {
            let mut given_up = self.given_up();
            *given_up = (*given_up).max(Some(seq));
        }
        old
    }

    fn may_be_settled(seq: &PerspectiveSeq) -> bool {
        seq.0.physical_ms.saturating_add(LAG_MS) <= crate::voter::wall_ms()
    }

    /// Whether the floor still has to pass what was given up. Not, if this
    /// node's clock was set back meanwhile.
    fn wants_more_than(&self, floor: Option<PerspectiveSeq>) -> bool {
        self.given_up().filter(Self::may_be_settled) > floor
    }

    fn fence_stamp(&self, term: u64) -> FenceStamp {
        let request = self.fence_requests.fetch_add(1, Ordering::AcqRel);
        FenceStamp { term, request }
    }

    /// The stamp to lift the fence of `node` with, unless it is being
    /// removed. A removal that begins later has a later stamp.
    fn lift_stamp(&self, node: u64, term: u64) -> Option<FenceStamp> {
        let removing = self.removing();
        (*removing != Some(node)).then(|| self.fence_stamp(term))
    }
}

/// I-V3 (adversary F2): add to a recovery gather the view of every voter
/// sealed for removal that the gather did not reach. A sealed store's
/// pending set only shrinks, so the view it gave at its seal still covers
/// it, and it counts toward the threshold as that voter's view.
///
/// Only a node that is still a voter counts (adversary F-A): a parked entry
/// can outlive its node's removal, and a non-voter's view counted toward
/// the threshold would let a round miss an intent acked on the voters.
///
/// And only if its seal was asked for in the `term` that the round is in: a
/// leader in between may have lifted it.
///
/// Answers whose views it added, and which.
fn add_sealed_views(
    views: &mut Views,
    sealed: &SealedViews,
    voters: &BTreeSet<u64>,
    term: Option<u64>,
) -> BTreeMap<NodeId, FenceStamp> {
    let mut added = BTreeMap::new();
    for (node, (stamp, view)) in sealed {
        let holds = Some(stamp.term) == term && voters.contains(&node.0);
        if holds && !views.contains_key(node) {
            views.insert(*node, view.clone());
            added.insert(*node, *stamp);
        }
    }
    added
}

/// Ask every voter for its view, this node included, and wait for those that
/// answer, or, with an `enough` (the shard's `min_acks`), for as many as cover
/// every acknowledged intent. With `about`, only for what is pending about these
/// keys. `begin` has what the leader knows before. While a voter is forced out, those
/// that are `excused` are not waited for.
///
/// A voter that is being removed counts only with the view it gave at its
/// seal. One that is fenced instead may still store a copy after its answer,
/// so that answer would vouch for too much (ADR-047 R3-9).
#[allow(clippy::too_many_arguments)]
async fn gather_views<G: PeerIntentGatherer>(
    gatherer: &G,
    local: NodeId,
    intents: &dyn IntentStore,
    read_recovery: &ReadRecovery,
    enough: Option<usize>,
    about: Option<&[[u8; 32]]>,
    excused: Option<&BTreeSet<u64>>,
    mut begin: Gathered,
) -> Result<Gathered, IntentError> {
    let removing = *read_recovery.removing();
    let (ask, own) = match about {
        Some(keys) => (Ask::About(keys), intents.view_about(keys)),
        None => (Ask::All(begin.asked), intents.view(begin.asked).await),
    };
    match own {
        Ok(own) => drop(begin.views.insert(local, own)),
        // As a voter that did not answer.
        Err(e) => tracing::warn!(error = %e, "this node's own intents left out of a round"),
    }
    // I-V3 (adversary F2): a voter sealed for removal counts with the view
    // it gave at its seal.
    begin.parked = add_sealed_views(
        &mut begin.views,
        &read_recovery.sealed_views(),
        &begin.voters.ids,
        begin.term,
    );
    let voters = &begin.voters.ids;
    let counts = |node: &NodeId| Some(node.0) != removing;
    let covered = |peers: &Views| {
        let answered = |n: &u64| {
            let node = &NodeId(*n);
            begin.views.contains_key(node) || peers.contains_key(node)
        };
        // All that a forced removal waits for.
        if excused.is_some_and(|e| voters.difference(e).all(answered)) {
            return true;
        }
        let peers = peers.iter().filter(|(node, _)| counts(node));
        let have = crate::round::complete(begin.views.iter().chain(peers), voters);
        enough.is_some_and(|min_acks| have >= crate::round::overlap(voters.len(), min_acks))
    };
    let mut peers = gatherer.gather(ask, &covered).await?;
    peers.retain(|node, _| counts(node));
    // Its own answer is newer. If it is not sealed, its store is another one.
    begin.parked.retain(|node, stamp| {
        let answer = peers.get(node);
        if answer.is_some_and(|view| !view.sealed) {
            let mut sealed = read_recovery.sealed_views();
            if sealed.get(node).is_some_and(|(of, _)| of == stamp) {
                sealed.remove(node);
            }
        }
        answer.is_none()
    });
    begin.views.extend(peers);
    Ok(begin)
}

/// Whether all voters answered but those that are `excused`, if any may be.
fn all_but(excused: Option<&BTreeSet<u64>>, views: &Views, voters: &crate::round::Voters) -> bool {
    let answers = |n: &u64| views.contains_key(&NodeId(*n));
    excused.is_some_and(|excused| !voters.joint && voters.ids.difference(excused).all(answers))
}

/// Drop from `views` what this replica's log has settled: there is nothing to
/// restore.
async fn unsettled(mut views: Views, store: &OpenRaftLogStore) -> Views {
    let open = |settled: &crate::settled::Settled| {
        for view in views.values_mut() {
            view.pending.retain(|i| !settled.covers(i.perspective_seq));
        }
    };
    store.with_settled(open).await;
    views
}

fn lost_counter() -> &'static prometheus::IntCounter {
    static C: std::sync::OnceLock<prometheus::IntCounter> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        prometheus::register_int_counter!(
            "kiseki_log_intent_settled_unseen_total",
            "Intents this node held that the settled floor passed though the log never had them"
        )
        .expect("kiseki-log: failed to register settled_unseen counter")
    })
}

/// A shard's settled floor, seen from its supervisor (ADR-047 R3-2). All but
/// the first five fields is what a leader has learned; it ends with its
/// leadership.
#[derive(Default)]
struct FloorRounds {
    local: NodeId,
    nodes: ClusterNodes,
    /// The `min_acks` to propose if the shard has none.
    new_min_acks: usize,
    signals: Arc<FloorSignals>,
    settled_ms: Arc<AtomicU64>,

    clocks: BTreeMap<NodeId, u64>,
    losses: BTreeMap<NodeId, u64>,
    promises: BTreeMap<NodeId, PerspectiveSeq>,
    /// The voters that said last that they are sealed.
    sealed: BTreeSet<u64>,
    /// Nodes that are fenced, or sealed, and have answered since.
    held_out: BTreeSet<u64>,
    settling: Settling,
    /// The split in progress, and when this leader first saw it.
    split: Option<(u64, std::time::Instant)>,
    cutting: Option<Cutting>,
    proposal: Option<tokio::task::JoinHandle<()>>,
    pin_clock: pinning::AgeClock,
    lease_clock: pinning::AgeClock,
}

impl FloorRounds {
    fn addr_of(&self, node: u64) -> Option<String> {
        self.nodes.who_can_have().raft().get(&node).cloned()
    }

    /// Every node, every tick: drop the intents that this replica's log has
    /// settled (R3-5), and pass on how far the floor is.
    async fn prune(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
        intents: &dyn IntentStore,
    ) -> Result<SettledHere, IntentError> {
        let here = store.settled_of(intents.pending_seqs()?).await;
        if here.never_in_the_log > 0 {
            lost_counter().inc_by(u64::try_from(here.never_in_the_log).unwrap_or(u64::MAX));
            tracing::error!(
                shard_id = %shard_id.0,
                intents = here.never_in_the_log,
                "the settled floor passed intents the log never had; if one of them was acknowledged, it is lost",
            );
        }
        if let Err(e) = intents.applied(&here.applied).await {
            // The voter does not count for a split then, and if its record
            // cannot be stored, it acknowledges nothing. The shard goes on.
            tracing::warn!(shard_id = %shard_id.0, error = %e, "this voter has not noted the shard's state; trying again");
        }
        if !here.gone.is_empty() {
            intents.remove_seqs(&here.gone)?;
        }
        if let Some(floor) = here.applied.floor {
            let reached = floor.0.physical_ms.saturating_add(LAG_MS);
            self.settled_ms.fetch_max(reached, Ordering::AcqRel);
        }
        let above = u64::try_from(here.above).unwrap_or(u64::MAX);
        self.signals.above.store(above, Ordering::Release);
        let min_acks = here.min_acks.unwrap_or(0);
        self.signals.min_acks.store(min_acks, Ordering::Release);
        Ok(here)
    }

    /// What the next gather asks for. Nothing, if there is nothing to settle
    /// or the last round is not finished.
    fn begin(&self, store: &OpenRaftLogStore, here: &SettledHere, idle: bool) -> Gathered {
        let voters = store.voters();
        let promised = self.promises.values().max().copied();
        let owed = self.awaits_a_promise(&voters.ids, here.applied.floor);
        let work = !idle || here.above > 0 || promised > here.applied.floor || owed;
        let barred = barred(&self.promises, &voters.ids, here.min_acks.unwrap_or(0));
        let asked = (work && !voters.joint && self.settling.is_done())
            .then(|| next_floor(&self.clocks, &voters.ids, here.applied.floor, barred))
            .flatten();
        Gathered {
            term: store.leading_term(),
            voters,
            asked,
            losses: self.losses.clone(),
            ..Gathered::default()
        }
    }

    /// Whether a voter has to promise the floor before its fence or seal is
    /// lifted. Only a new floor asks for a promise. One is enough for a voter that
    /// answers, also if its seal stays.
    fn awaits_a_promise(&self, voters: &BTreeSet<u64>, floor: Option<PerspectiveSeq>) -> bool {
        let owes = |n: &u64| self.promises.get(&NodeId(*n)).copied() < floor;
        self.held_out.intersection(voters).any(owes)
    }

    /// Keep what the answers say of the voters themselves. What is known of a
    /// voter that did not answer stays: a round for a barrier does not wait
    /// for a slow one, and its loss is made good only if it was known before
    /// the next pull.
    ///
    /// `of_all`: the round waited for all. Who did not answer is not there then,
    /// and can promise nothing.
    fn learn(&mut self, answers: &Gathered, of_all: bool) {
        let views = &answers.views;
        self.clocks = views.iter().map(|(n, v)| (*n, v.wall_ms)).collect();
        let own = |n: &u64| {
            let node = NodeId(*n);
            let view = views.get(&node);
            view.filter(|_| !answers.parked.contains_key(&node))
        };
        let fenced = views.values().flat_map(|v| v.fenced.iter().copied());
        let fenced: BTreeSet<u64> = fenced.collect();
        // One that has answered before counts, too, if this round did not wait.
        let was = |n: &u64| !of_all && self.held_out.contains(n);
        let all = fenced.iter().chain(&self.held_out).copied();
        let all = all.chain(views.keys().map(|n| n.0));
        let held_out = |n: &u64| match own(n) {
            Some(view) => view.sealed || fenced.contains(n),
            // Whether it is sealed only it can say.
            None => was(n) && (fenced.contains(n) || self.sealed.contains(n)),
        };
        let held_out = all.filter(held_out).collect::<BTreeSet<u64>>();
        let sealed = |n: &u64| own(n).map_or(self.sealed.contains(n), |view| view.sealed);
        self.sealed = held_out.iter().copied().filter(sealed).collect();
        self.held_out = held_out;
        self.losses.retain(|n, _| !views.contains_key(n));
        self.promises.retain(|n, _| !views.contains_key(n));
        for (node, view) in views {
            self.losses.extend(view.loss.map(|loss| (*node, loss)));
            self.promises.extend(view.promise.map(|seq| (*node, seq)));
        }
    }

    /// Leader, every tick: propose the floor and tell the voters their loss
    /// is made good, once the log has what the answers held.
    async fn settle(
        &mut self,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
        intents: &dyn IntentStore,
    ) {
        if self.settling.is_done() {
            return;
        }
        let settling = &mut self.settling;
        let due =
            |log: &crate::settled::Settled| (settling.floor_due(log), settling.losses_due(log));
        let (floor, losses) = store.with_settled(due).await;
        if let Some((floor, membership)) = floor {
            let store = Arc::clone(store);
            self.propose(async move {
                if let Err(e) = store.settle_floor(floor, membership).await {
                    tracing::debug!(shard_id = %shard_id.0, error = %e, "floor not settled; the next round tries again");
                }
            });
        }
        for (node, loss) in losses {
            tracing::info!(shard_id = %shard_id.0, node = node.0, loss, "the log has what this voter may have lost");
            if node == self.local {
                if let Err(e) = intents.restored(loss) {
                    tracing::warn!(shard_id = %shard_id.0, error = %e, "intent voter record not stored");
                }
            } else if let Some(addr) = self.addr_of(node.0) {
                tokio::spawn(async move {
                    if let Err(e) = crate::intent_sync::tell_restored(&addr, shard_id, loss).await {
                        tracing::debug!(shard_id = %shard_id.0, error = %e, "the next round tells it again");
                    }
                });
            }
        }
    }

    /// Leader: lift the fences of voters that it is not removing. The removal
    /// failed, or the node was removed and is a voter again. That must be
    /// applied: with a promotion that is not committed the shard could go on
    /// without the node, and would miss what it acknowledges. And the node
    /// must have promised the floor, which may have moved without it.
    ///
    /// The same for the seal of a voter, but for one that drains: it is about to
    /// be sealed again.
    async fn lift_fences(
        &self,
        shard_id: ShardId,
        store: &OpenRaftLogStore,
        intents: &dyn IntentStore,
        recovery: &ReadRecovery,
        answers: &Gathered,
        draining: &BTreeSet<u64>,
    ) {
        let views = &answers.views;
        if views.values().all(|v| v.fenced.is_empty() && !v.sealed) {
            return;
        }
        let crate::raft::openraft_store::Terms { voters, floor, .. } = store.terms().await;
        let Some(term) = store.leading_term() else {
            return;
        };
        if voters.joint || voters != store.voters() {
            return;
        }
        for node in crate::round::sealed_and_promised(answers, &voters.ids, floor) {
            if draining.contains(&node) {
                continue;
            }
            let Some(stamp) = recovery.lift_seal_stamp(node, term) else {
                continue;
            };
            // One without a stamp is refused each time.
            let said = move |lifted: bool| {
                if lifted {
                    tracing::info!(shard_id = %shard_id.0, node, "lifted the seal of a voter that stays");
                } else {
                    tracing::debug!(shard_id = %shard_id.0, node, "seal not lifted; the next round asks again");
                }
            };
            if node == self.local.0 {
                let lifted = tokio::time::timeout(SEAL_LIFT_MAX, intents.lift_seal(stamp));
                said(matches!(lifted.await, Ok(Ok(()))));
            } else if let Some(addr) = self.addr_of(node) {
                tokio::spawn(async move {
                    let lifted = crate::intent_sync::lift_seal(&addr, shard_id, stamp).await;
                    said(lifted.is_ok());
                });
            }
        }
        for (by, node) in crate::round::liftable(views, &voters.ids, floor) {
            let Some(stamp) = recovery.lift_stamp(node, term) else {
                continue;
            };
            let order = FenceOrder {
                node,
                stamp,
                fenced: false,
            };
            tracing::info!(shard_id = %shard_id.0, node, by = by.0, "lifting the fence of a voter that stays");
            if by == self.local {
                if let Err(e) = intents.set_fence(order) {
                    tracing::warn!(shard_id = %shard_id.0, error = %e, "fence not lifted");
                }
            } else if let Some(addr) = self.addr_of(by.0) {
                tokio::spawn(async move {
                    let lifted = crate::intent_sync::set_fence(&addr, shard_id, order).await;
                    if let Err(e) = lifted {
                        tracing::debug!(shard_id = %shard_id.0, error = %e, "the next round tells it again");
                    }
                });
            }
        }
    }

    /// Leader of a shard without a `min_acks`: propose one, unless it has
    /// fewer voters than that. Then it takes no writes, as it could not once
    /// the value is set, but `KISEKI_MIN_ACKS` can still be corrected. A voter
    /// that is about to leave does not count.
    fn propose_min_acks(&mut self, store: &Arc<OpenRaftLogStore>, draining: &BTreeSet<u64>) {
        if !store.voters().can_give(self.new_min_acks, draining) {
            return;
        }
        let (store, min_acks) = (Arc::clone(store), self.new_min_acks);
        self.propose(async move {
            if let Err(e) = store.set_min_acks(min_acks).await {
                tracing::debug!(error = %e, "min_acks not set; trying again");
            }
        });
    }

    /// Run `proposal` beside the loop, one at a time.
    fn propose(&mut self, proposal: impl Future<Output = ()> + Send + 'static) {
        if self
            .proposal
            .as_ref()
            .is_none_or(tokio::task::JoinHandle::is_finished)
        {
            self.proposal = Some(tokio::spawn(proposal));
        }
    }

    /// Leadership is lost.
    fn forget(&mut self) {
        self.clocks.clear();
        self.losses.clear();
        self.promises.clear();
        self.settling = Settling::default();
        self.split = None;
        self.cutting = None;
        self.pin_clock = pinning::AgeClock::default();
        self.lease_clock = pinning::AgeClock::default();
    }

    /// Leader, every tick: cut the split in progress once the log has all that
    /// the voters acknowledged for its upper half, or give it up after
    /// [`SPLIT_STOP_MAX`]: writes to that half wait meanwhile.
    async fn cut_or_abort(
        &mut self,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
        to_cut: Option<&Bar>,
    ) {
        let Some(number) = to_cut.map(|b| b.number) else {
            self.split = None;
            self.cutting = None;
            return;
        };
        let since = match self.split {
            Some((known, since)) if known == number => since,
            _ => {
                let now = std::time::Instant::now();
                self.split = Some((number, now));
                now
            }
        };
        let membership = store.voters().index;
        self.cutting.take_if(|c| !c.is_for(number, membership));
        let store = Arc::clone(store);
        if since.elapsed() > SPLIT_STOP_MAX {
            tracing::warn!(shard_id = %shard_id.0, split = number, "the voters did not stop in time; the split is given up");
            self.propose(async move {
                if let Err(e) = store.abort_split(number).await {
                    tracing::debug!(shard_id = %shard_id.0, error = %e, "split not aborted; trying again");
                }
            });
            return;
        }
        let Some(cutting) = &mut self.cutting else {
            return;
        };
        let due = store.with_settled(|log| cutting.due(log)).await;
        if let Some((number, membership)) = due {
            self.propose(async move {
                if let Err(e) = store.cut_split(number, membership).await {
                    tracing::warn!(shard_id = %shard_id.0, split = number, error = %e, "split not cut; trying again");
                }
            });
        }
    }

    /// Leader of a shard without a birth: give it the part that its parent's
    /// log, as this node has it, has cut off.
    async fn birth(
        &mut self,
        shard_id: ShardId,
        store: &Arc<OpenRaftLogStore>,
        parent: &OpenRaftLogStore,
    ) {
        let Some((part, leases)) = parent.part_for(shard_id).await else {
            return;
        };
        let store = Arc::clone(store);
        self.propose(async move {
            if let Err(e) = store.birth(part, leases).await {
                tracing::debug!(shard_id = %shard_id.0, error = %e, "shard not born; trying again");
            }
        });
    }
}

/// The shards this node hosts.
type SharedShards = Arc<Mutex<HashMap<ShardId, Arc<OpenRaftLogStore>>>>;

/// I-V3: the per-shard [`ReadRecovery`] map (durable shards only).
type SharedReadRecovery = Arc<Mutex<HashMap<ShardId, Arc<ReadRecovery>>>>;

/// I-V3: `shard_id`'s [`ReadRecovery`], or `None` when it has no
/// supervisor (non-durable intent store).
fn read_recovery_of(map: &SharedReadRecovery, shard_id: ShardId) -> Option<Arc<ReadRecovery>> {
    map.lock()
        .lock_or_die("raft_shard_store.read_recovery")
        .get(&shard_id)
        .map(Arc::clone)
}

/// The gather leg of [`advance_hydrator_watermark_round`]: every
/// member's floor ([`node_floor`]: the slowest of its `hydrator` and its
/// derived views, I-V1) as `(member, answer)` —
/// self from the local report map, peers via the `consumer_positions`
/// aux RPC. All legs run CONCURRENTLY with the same per-peer timeout,
/// so the worst case is ~one [`WATERMARK_GATHER_PEER_TIMEOUT`]
/// regardless of how many members are dark.
async fn gather_hydrator_positions(
    shard_id: ShardId,
    members: &[u64],
    local_positions: &SharedConsumerPositions,
    peers: &BTreeMap<u64, String>,
    local_node: u64,
) -> Vec<(u64, Answer)> {
    gather_positions(
        shard_id,
        members,
        local_positions,
        peers,
        local_node,
        node_floor,
    )
    .await
}

/// Ask every member for its positions, and take `floor_of` each answer.
async fn gather_positions(
    shard_id: ShardId,
    members: &[u64],
    local_positions: &SharedConsumerPositions,
    peers: &BTreeMap<u64, String>,
    local_node: u64,
    floor_of: fn(&[(String, u64)]) -> Option<u64>,
) -> Vec<(u64, Answer)> {
    let floor = |list: &[_]| floor_of(list).map_or(Answer::NoPosition, Answer::At);
    let gathers = members.iter().map(|member| {
        let member = *member;
        async move {
            let pos = if member == local_node {
                floor(&read_local_positions(local_positions, shard_id))
            } else if let Some(addr) = peers.get(&member) {
                match tokio::time::timeout(
                    WATERMARK_GATHER_PEER_TIMEOUT,
                    fetch_consumer_positions(addr, shard_id, None),
                )
                .await
                {
                    Ok(Ok(list)) => floor(&list),
                    Ok(Err(e)) => {
                        tracing::debug!(
                            shard_id = %shard_id.0,
                            member,
                            error = %e,
                            "watermark gather: member unreachable — skipping round",
                        );
                        Answer::Silent
                    }
                    Err(_) => {
                        tracing::debug!(
                            shard_id = %shard_id.0,
                            member,
                            "watermark gather: member timed out — skipping round",
                        );
                        Answer::Silent
                    }
                }
            } else {
                tracing::debug!(
                    shard_id = %shard_id.0,
                    member,
                    "watermark gather: member has no transport addr — skipping round",
                );
                Answer::NoPosition
            };
            (member, pos)
        }
    });
    futures::future::join_all(gathers).await
}

/// Whether the oldest batch under way got into the log, once that is known.
async fn batch_applied<A>(
    committer: Option<&mut crate::committer_pipeline::PipelinedCommitter<A>>,
) -> bool
where
    A: crate::committer_pipeline::PipelinedIntentAppender,
{
    match committer {
        Some(p) => p.oldest_applied().await,
        None => std::future::pending().await,
    }
}

/// The per-shard committer supervisor loop (ADR-047 `LeaderSink`, PART 8).
///
/// Runs on a dedicated thread (the threading contract — drives a synchronous
/// [`RaftLogIncorporationSink`] that `block_on`s the async log). Each tick:
///
/// 1. **Self-prune (every node):** drop the local intents that this replica's
///    state machine has settled ([`FloorRounds::prune`]).
/// 2. **Leadership transition + post-promotion wait-for-current (§W):** read
///    `is_leader()`. On the false→true edge, BEFORE running `recover()`, poll
///    `applied_log_index >= committed_log_index` for up to
///    [`POST_PROMOTION_WAIT_MAX`] so that what is settled covers the whole
///    log before draining gates new appends. On the true→false edge, stop
///    draining (idle until re-elected).
/// 3. **Election recovery:** gather the voters' views and restore what the
///    log does not have.
/// 4. **Drain (leader only, after recovery succeeded):** the GH #230 pipelined
///    [`crate::committer_pipeline::PipelinedCommitter::drain_tick`] — submits
///    pending intents in `DRAIN_BATCH_CAP` rounds, keeping up to
///    `KISEKI_COMMITTER_PIPELINE_DEPTH` (default 2) rounds in flight across
///    the tick sleep so a round's replication/apply wait overlaps the next
///    round's append. `KISEKI_COMMITTER_PIPELINE_DEPTH=0` opts back into the
///    legacy serial `drain_local()`. Submission is batch-aware (GH #253):
///    with a round already in flight, sub-`KISEKI_COMMITTER_MIN_PIPELINE_BATCH`
///    leftovers hold and accumulate instead of flooding sub-batch rounds.
/// 5. **Intent pull (leader only, every `KISEKI_INTENT_PULL_INTERVAL_MS`):**
///    the election-recovery gather again, in steady state (I-L2, ADR-047
///    Finding D). An ack needs `min_acks` replicas, not the leader; without
///    this, a write the leader missed waits for the next election. The same
///    gather asks for the next settled floor, and [`FloorRounds::settle`]
///    proposes it once the log has what the answers held (ADR-047 R3-2).
/// 6. **Watermark-advance round (leader only, every
///    `watermark.every_ticks` ticks — P3 / I-L4):** gather every
///    voter's node-local `hydrator` position and propose `min` as ONE
///    replicated `AdvanceWatermark`; see
///    [`advance_hydrator_watermark_round`].
///
/// Per-tick errors are logged and swallowed so one bad pass never kills the
/// loop. Shutdown is via the `shutdown` watch (set by `Self::shutdown` / `Drop`
/// / shard retire).
#[allow(clippy::too_many_lines)] // supervisor cohesion > arbitrary line cap
#[allow(clippy::too_many_arguments)] // the spawn site is the only caller
async fn run_supervisor_loop<S, G, A>(
    shard_id: ShardId,
    mut committer: ShardCommitter<S>,
    mut pipelined: Option<crate::committer_pipeline::PipelinedCommitter<A>>,
    gatherer: G,
    leadership_store: Arc<OpenRaftLogStore>,
    prune_store: Arc<dyn IntentStore>,
    watermark: WatermarkAdvanceCtx,
    read_recovery: Arc<ReadRecovery>,
    mut rounds: FloorRounds,
    parent: Option<(ShardId, SharedShards)>,
    interval: Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) where
    S: crate::intent_committer::IncorporationSink,
    G: PeerIntentGatherer + 'static,
    A: crate::committer_pipeline::PipelinedIntentAppender,
{
    if *shutdown.borrow() {
        return;
    }
    let mut was_leader = false;
    let mut recovered_this_term = false;
    // ADR-047 R3-13: only as far as a forced removal needs it, and until it ends.
    let mut recovered_for_removal = false;
    let mut pace = Pace::new(interval);
    // I-L4 (2026-12-22): the round runs as its own task, at most one in
    // flight per shard, so an unreachable member's gather timeout does not
    // hold up this loop's committer drain.
    let mut watermark_round: Option<tokio::task::JoinHandle<MemberWatch>> = None;
    // I-L2: the pull's gather, off this loop for the same reason.
    let gatherer = Arc::new(gatherer);
    let pull_interval = intent_pull_interval();
    let mut last_pull = std::time::Instant::now();
    let mut pull: Option<tokio::task::JoinHandle<Result<Gathered, IntentError>>> = None;
    let mut pull_for_split = false;

    loop {
        // --- (1) Self-prune on every node ---------------------------------
        // `None` when the store cannot be read: no round then.
        let here = match rounds
            .prune(shard_id, &leadership_store, &*prune_store)
            .await
        {
            Ok(here) => Some(here),
            Err(e) => {
                tracing::warn!(shard_id = %shard_id.0, error = %e, "intent self-prune failed; retry next tick");
                None
            }
        };
        read_recovery.pruned.notify_waiters();
        let min_acks = here.as_ref().and_then(|h| h.min_acks);
        let unborn = here.as_ref().is_some_and(|h| h.applied.unborn);

        // --- (2) Leadership transition ------------------------------------
        let is_leader = leadership_store.is_leader();
        if is_leader && !was_leader {
            recovered_this_term = false;
            recovered_for_removal = false;
            tracing::info!(shard_id = %shard_id.0, "LeaderSink: became shard leader — waiting for applied catch-up");
            // §W — bounded wait for the SM to apply the inherited log so the
            // settled set covers it before we gate new appends.
            let start = std::time::Instant::now();
            loop {
                let applied_idx = leadership_store.applied_log_index();
                let highest_committed = leadership_store.committed_log_index();
                if applied_idx >= highest_committed {
                    break;
                }
                if start.elapsed() >= POST_PROMOTION_WAIT_MAX {
                    tracing::warn!(
                        shard_id = %shard_id.0,
                        applied = applied_idx, committed = highest_committed,
                        "LeaderSink: post-promotion wait timeout — proceeding (SM gate still catches duplicates)",
                    );
                    break;
                }
                tokio::time::sleep(POST_PROMOTION_POLL_INTERVAL).await;
            }
        } else if !is_leader && was_leader {
            tracing::info!(shard_id = %shard_id.0, "LeaderSink: lost shard leadership — parking committer");
            // GH #230 — drop the pipelined in-flight bookkeeping: a
            // deposed leader's submitted rounds either commit (SM gate
            // dedups any later resubmission) or are fenced by openraft.
            if let Some(p) = pipelined.as_mut() {
                p.clear_in_flight();
            }
            // GH #540: what it knew of the members ends with its leadership.
            watermark_round = None;
            // Its successor recovers from its own gather.
            if let Some(p) = pull.take() {
                p.abort();
            }
            rounds.forget();
        }
        was_leader = is_leader;
        if is_leader {
            rounds.age_pins(&leadership_store).await;
            rounds.age_leases(&leadership_store).await;
        }

        // Also before the recovery of this term: a leader that cannot count its
        // voters has to give the split up.
        if let (true, Some(here)) = (is_leader, &here) {
            rounds
                .cut_or_abort(shard_id, &leadership_store, here.applied.to_cut.as_ref())
                .await;
        }
        if let (true, true, Some((parent, shards))) = (is_leader, unborn, &parent) {
            let shards = shards.lock().lock_or_die("raft_shard_store.shards").clone();
            if let Some(parent) = shards.get(parent) {
                rounds.birth(shard_id, &leadership_store, parent).await;
            }
        }
        if let (true, false, Some(here), None) = (is_leader, unborn, &here, min_acks) {
            if pace.every(200) {
                tracing::warn!(shard_id = %shard_id.0, floor = ?here.applied.floor, min_acks = rounds.new_min_acks,
                    "the shard has no min_acks yet; with fewer voters than KISEKI_MIN_ACKS, not counting draining ones, it takes no S3 or native writes, and refuses deletes and reads that must see the latest write");
            }
            rounds.propose_min_acks(&leadership_store, &watermark.draining_now());
        }
        if let (true, Some(here), Some(min_acks)) = (is_leader, here, min_acks) {
            if here.above >= ABOVE_ALARM && pace.every(200) {
                tracing::error!(
                    shard_id = %shard_id.0,
                    above = here.above,
                    losses = ?rounds.losses,
                    answered = ?rounds.clocks.keys(),
                    "the settled floor does not move: a voter is away and another one may have lost intents; bring back the missing voter",
                );
            }
            // (2a) Election recovery — once per term, retried until it lands.
            // I-V3: also on demand, when a read barrier has asked for a
            // round newer than the last one served. `wanted` is read before
            // the gather, so a round covers only requests made before it
            // started: its gather then sees every intent acked before them.
            let wanted = read_recovery
                .requested
                .load(std::sync::atomic::Ordering::Acquire);
            let barrier_waiting = wanted
                > read_recovery
                    .done
                    .load(std::sync::atomic::Ordering::Acquire);
            let excused = read_recovery.excused().clone();
            recovered_for_removal &= excused.is_some();
            let recovered = recovered_this_term || recovered_for_removal;
            if !recovered || barrier_waiting {
                let begin = Gathered {
                    term: leadership_store.leading_term(),
                    voters: leadership_store.voters(),
                    ..Gathered::default()
                };
                match gather_views(
                    &*gatherer,
                    rounds.local,
                    &*prune_store,
                    &read_recovery,
                    Some(min_acks),
                    None,
                    // A barrier in a term that has recovered waits as always.
                    excused.as_ref().filter(|_| !recovered_this_term),
                    begin,
                )
                .await
                {
                    Ok(answers) => {
                        rounds.learn(&answers, false);
                        let views = unsettled(answers.views, &leadership_store).await;
                        match committer.recover(&views, &answers.voters.ids, min_acks) {
                            Ok(restored) => {
                                if !recovered_this_term {
                                    tracing::info!(
                                        shard_id = %shard_id.0,
                                        restored,
                                        "LeaderSink: election recovery complete — resuming drain",
                                    );
                                } else if restored > 0 {
                                    tracing::info!(
                                        shard_id = %shard_id.0,
                                        restored,
                                        "LeaderSink: a read's round found intents this leader did not hold",
                                    );
                                }
                                recovered_this_term = true;
                                read_recovery.done.fetch_max(wanted, Ordering::AcqRel);
                                read_recovery.landed.notify_waiters();
                            }
                            Err(IntentError::InsufficientQuorum { .. })
                                if all_but(excused.as_ref(), &views, &answers.voters) =>
                            {
                                match committer.restore_available(&views) {
                                    Ok(_) => recovered_for_removal = true,
                                    Err(e) => {
                                        tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: recovery restore failed — retrying");
                                    }
                                }
                            }
                            Err(IntentError::InsufficientQuorum { have, need }) => {
                                tracing::warn!(
                                    shard_id = %shard_id.0, have, need, losses = ?rounds.losses,
                                    "LeaderSink: recovery gather below threshold — retrying, NOT draining",
                                );
                            }
                            Err(e) => {
                                tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: recovery restore failed — retrying");
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: recovery gather failed — retrying");
                    }
                }
            }

            // (2c) I-L2: the steady-state pull. It restores what a voter
            // holds and the leader missed; the drain below incorporates it.
            let recovered = recovered_this_term || recovered_for_removal;
            if recovered {
                let landed = match pull.take_if(|p| p.is_finished()) {
                    Some(done) => match done.await {
                        Ok(Ok(answers)) => Some(answers),
                        Ok(Err(e)) => {
                            tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: intent pull failed; retrying");
                            None
                        }
                        Err(e) => {
                            tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: intent pull task died; retrying");
                            None
                        }
                    },
                    None => None,
                };
                if let Some(answers) = landed {
                    rounds.learn(&answers, !pull_for_split);
                    if let Some(bar) = here.applied.to_cut.as_ref() {
                        rounds.cutting = Cutting::of(&answers, bar, min_acks);
                    }
                    let (store, intents) = (&leadership_store, &*prune_store);
                    let recovery = &*read_recovery;
                    let draining = watermark.draining_now();
                    rounds
                        .lift_fences(shard_id, store, intents, recovery, &answers, &draining)
                        .await;
                    if rounds.settling.is_done() {
                        rounds.settling = Settling::of(&answers, min_acks);
                    }
                    let views = unsettled(answers.views, &leadership_store).await;
                    match committer.restore_available(&views) {
                        Ok(0) => {}
                        Ok(restored) => tracing::info!(
                            shard_id = %shard_id.0,
                            restored,
                            "LeaderSink: pulled intents this leader did not hold",
                        ),
                        Err(e) => {
                            tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: intent pull could not restore; retrying");
                        }
                    }
                }
                // A split waits for no more answers than it needs, nor for a
                // round that does: a voter that hangs would end every split.
                let for_split = here.applied.to_cut.is_some() && rounds.cutting.is_none();
                if let Some(other) = pull.take_if(|_| for_split && !pull_for_split) {
                    other.abort();
                }
                if pull.is_none() && (for_split || last_pull.elapsed() >= pull_interval) {
                    last_pull = std::time::Instant::now();
                    let idle = prune_store.pending_len().is_ok_and(|n| n == 0)
                        && !read_recovery.wants_more_than(here.applied.floor);
                    let begin = rounds.begin(&leadership_store, &here, idle);
                    let (gatherer, intents) = (Arc::clone(&gatherer), Arc::clone(&prune_store));
                    let (local, recovery) = (rounds.local, Arc::clone(&read_recovery));
                    pull_for_split = for_split;
                    let enough = for_split.then_some(min_acks);
                    let excused = excused.clone().filter(|_| !for_split);
                    pull = Some(tokio::spawn(async move {
                        let excused = excused.as_ref();
                        gather_views(
                            &*gatherer, local, &*intents, &recovery, enough, None, excused, begin,
                        )
                        .await
                    }));
                }
                rounds
                    .settle(shard_id, &leadership_store, &*prune_store)
                    .await;
            }

            // (2b/3) Steady-state drain — only after recovery for this term.
            // GH #230: pipelined (submit up to `depth` rounds, leave them
            // in flight across the tick sleep) unless
            // KISEKI_COMMITTER_PIPELINE_DEPTH=0 opted back into the
            // legacy serial drain.
            if recovered {
                let drained = match pipelined.as_mut() {
                    Some(p) => p.drain(pace.on_time).await,
                    None => committer.drain_local(),
                };
                // If it fails between two ticks, the next one tells.
                if let (Err(e), true) = (drained, pace.on_time) {
                    tracing::warn!(shard_id = %shard_id.0, error = %e, "LeaderSink: drain failed; retrying next tick");
                }
            }

            // (5) P3 / I-L4 — periodic watermark-advance round. Leader
            // only: the proposal is a Raft `client_write`, and one
            // gatherer per shard keeps the aux fan bounded. Lost
            // leadership mid-round is handled inside (warn + skip).
            if pace.every(watermark.every_ticks)
                && watermark_round
                    .as_ref()
                    .is_none_or(tokio::task::JoinHandle::is_finished)
            {
                let last = match watermark_round.take() {
                    Some(done) => done.await.ok(),
                    None => None,
                };
                watermark_round = Some(spawn_watermark_round(
                    shard_id,
                    &leadership_store,
                    &watermark,
                    last.unwrap_or_else(|| MemberWatch::new(shard_id, watermark.member_wait)),
                ));
            }

            // (6) D28g stage 1: on the leader, every configured node that is
            // not a voter becomes a learner, so it can read, hydrate and
            // forward. Every 10 ticks (~500 ms): a new namespace's
            // non-members must learn the leader quickly.
            if pace.every(10) {
                let draining = watermark.draining_now();
                let nodes = watermark.nodes.who_can_have();
                let staying = nodes.raft().iter();
                let staying = staying.filter(|(id, _)| !draining.contains(id));
                let learners: BTreeMap<u64, KisekiNode> = staying
                    .filter_map(|(id, addr)| Some((*id, watermark.disks.member(*id, addr)?)))
                    .collect();
                leadership_store.ensure_learners(&learners).await;
            }
        }

        // Until the next tick, waking immediately on shutdown and for a read
        // that waits. Reads that never stop do not put the tick off.
        let next = pace.next();
        loop {
            let for_reads = read_recovery.waiting.load(Ordering::SeqCst) > 0;
            tokio::select! {
                biased;
                res = shutdown.changed() => {
                    if res.is_err() || *shutdown.borrow() {
                        return;
                    }
                    pace.woken();
                }
                () = tokio::time::sleep_until(next) => pace.tick(),
                () = read_recovery.wake.notified() => pace.woken(),
                // A batch that did not get into the log waits for the tick.
                applied = batch_applied(pipelined.as_mut()), if for_reads => {
                    if !applied {
                        continue;
                    }
                    pace.woken();
                }
            }
            break;
        }
    }
}

impl Drop for RaftShardStore {
    /// Stop every spawned per-shard committer on drop so no dedicated thread
    /// outlives the store. `shutdown` is idempotent with an explicit call.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// #123 — log `ForwardToLeader` / `LeaderUnavailable` returns from the
/// per-shard append paths at DEBUG, not WARN.
///
/// Both variants are routine control flow on the #111 forwarding write
/// path: when a write reaches a follower, the openraft store maps the
/// `ClientWriteError::ForwardToLeader` hint onto either
/// [`LogError::ForwardToLeader`] (the `*_with_forwarding` methods —
/// surfaces the leader's node id so the caller can re-issue) or
/// [`LogError::LeaderUnavailable`] (the legacy methods — collapses the
/// hint per back-compat). The gateway's `log_bridge` re-issues against
/// the leader via the `AppendForwarder`; the write then commits cleanly.
/// Emitting WARN for this case produced ~22 k log lines per benchmark on
/// the 2026-05-27 GCP run, polluting signal on the hot path.
///
/// Genuine errors (shard busy, key out of range, quorum lost, I/O, etc.)
/// still emit WARN.
fn log_append_err(e: &LogError, ctx: &str) {
    match e {
        LogError::ForwardToLeader { .. } | LogError::LeaderUnavailable(_) => {
            tracing::debug!(error = %e, ctx, "log append: routine forward to leader");
        }
        _ => {
            tracing::warn!(error = %e, ctx, "log append failed");
        }
    }
}

#[async_trait::async_trait]
impl LogOps for RaftShardStore {
    /// ADR-047 decoupled-ack — the real quorum intent-write. Delegates to the
    /// inherent [`RaftShardStore::put_intent_and_fan`].
    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        RaftShardStore::put_intent_and_fan(self, shard_id, intent).await
    }

    async fn await_intent_room(&self, shard_id: ShardId) {
        self.await_backlog(shard_id).await;
    }

    fn settled_ms(&self) -> u64 {
        self.settled_ms.load(Ordering::Acquire)
    }

    async fn settled_at(
        &self,
        shard_id: ShardId,
        seq: PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        Ok(self.get_shard(shard_id)?.settled_at(seq).await)
    }

    async fn is_decided_up_to(&self, shard_id: ShardId, wall_ms: u64) -> Result<bool, LogError> {
        let shard = self.get_shard(shard_id)?;
        let durable = &self.durable_intent_shards;
        let durable = durable.lock();
        let takes_intents = durable
            .lock_or_die("raft_shard_store.durable_intent_shards")
            .contains(&shard_id);
        if !takes_intents {
            // Each write is an entry of the log at once.
            return Ok(true);
        }
        let last = crate::round::last_of(wall_ms);
        let decided = shard.settled_at(last).await.is_some();
        if !decided {
            self.give_up(shard_id, last).await;
        }
        Ok(decided)
    }

    /// The leader does not move the floor of a shard without writes unless it
    /// is asked to. It keeps that in memory, so a new one has to be asked
    /// again.
    async fn give_up(&self, shard_id: ShardId, seq: PerspectiveSeq) {
        let Ok(store) = self.get_shard(shard_id) else {
            return;
        };
        if store.is_leader() {
            if let Some(recovery) = read_recovery_of(&self.read_recovery, shard_id) {
                recovery.give_up(seq);
            }
            return;
        }
        let leader = store.current_leader_id();
        let Some(addr) = leader.and_then(|id| self.addr_of(id)) else {
            return;
        };
        if let Err(e) = crate::intent_sync::give_up(&addr, shard_id, seq).await {
            tracing::debug!(shard_id = %shard_id.0, error = %e, "intent not given up yet");
        }
    }

    #[tracing::instrument(skip(self, req), fields(shard_id = %req.shard_id.0, tenant_id = %req.tenant_id.0, op = ?req.operation))]
    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(req.shard_id).inspect_err(|e| {
            tracing::warn!(error = %e, "log append_delta: shard lookup failed");
        })?;
        store.append_delta(req).await.inspect_err(|e| {
            log_append_err(e, "log append_delta");
        })
    }

    /// ADR-042 §4 override: surfaces `LogError::ForwardToLeader` with
    /// the leader's node id instead of collapsing onto
    /// `LeaderUnavailable`.
    #[tracing::instrument(skip(self, req), fields(shard_id = %req.shard_id.0, tenant_id = %req.tenant_id.0, op = ?req.operation))]
    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(req.shard_id).inspect_err(|e| {
            tracing::warn!(error = %e, "log append_delta_with_forwarding: shard lookup failed");
        })?;
        store
            .append_delta_with_forwarding(req)
            .await
            .inspect_err(|e| {
                log_append_err(e, "log append_delta_with_forwarding");
            })
    }

    #[tracing::instrument(skip(self, req), fields(shard_id = %req.delta.shard_id.0, tenant_id = %req.delta.tenant_id.0, op = ?req.delta.operation, new_chunks = req.new_chunks.len()))]
    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(req.delta.shard_id).inspect_err(|e| {
            tracing::warn!(error = %e, "log append_chunk_and_delta: shard lookup failed");
        })?;
        store
            .append_chunk_and_delta(
                req.delta,
                req.new_chunks,
                req.inline_payloads
                    .into_iter()
                    .map(|(c, b)| (c.0, b))
                    .collect(),
            )
            .await
            .inspect_err(|e| {
                log_append_err(e, "log append_chunk_and_delta");
            })
    }

    /// ADR-042 §4 override: same as `append_chunk_and_delta` but
    /// surfaces `LogError::ForwardToLeader` with the leader's node id.
    #[tracing::instrument(skip(self, req), fields(shard_id = %req.delta.shard_id.0, tenant_id = %req.delta.tenant_id.0, op = ?req.delta.operation, new_chunks = req.new_chunks.len()))]
    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(req.delta.shard_id).inspect_err(|e| {
            tracing::warn!(
                error = %e,
                "log append_chunk_and_delta_with_forwarding: shard lookup failed",
            );
        })?;
        store
            .append_chunk_and_delta_with_forwarding(
                req.delta,
                req.new_chunks,
                req.inline_payloads
                    .into_iter()
                    .map(|(c, b)| (c.0, b))
                    .collect(),
            )
            .await
            .inspect_err(|e| {
                log_append_err(e, "log append_chunk_and_delta_with_forwarding");
            })
    }

    #[tracing::instrument(skip(self, req, seq, under), fields(shard_id = %req.delta.shard_id.0, op = ?req.delta.operation))]
    async fn append_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<crate::leases::LeaseProof>,
    ) -> Result<Placed, LogError> {
        let store = self.get_shard(req.delta.shard_id)?;
        let done = store.append_once(req, seq, under).await;
        done.inspect_err(|e| log_append_err(e, "log append_once"))
    }

    async fn increment_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        store.increment_chunk_refcount(tenant_id, chunk_id).await
    }

    async fn decrement_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        let store = self.get_shard(shard_id)?;
        store.decrement_chunk_refcount(tenant_id, chunk_id).await
    }

    async fn counts_went_to(&self, shard_id: ShardId) -> Result<Option<ShardId>, LogError> {
        if let Some(closed) = self.closed(shard_id) {
            return Ok(closed.counts_in());
        }
        Ok(self.get_shard(shard_id)?.counts().await.gone_to())
    }

    fn closed(&self, shard_id: ShardId) -> Option<crate::counts::ClosedShard> {
        let closed = self.closed.lock().lock_or_die("raft_shard_store.closed");
        closed.get(&shard_id).cloned()
    }

    async fn cluster_chunk_state_get(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<Option<ClusterChunkStateEntry>, LogError> {
        let store = self.get_shard(shard_id)?;
        Ok(store.cluster_chunk_state_get(tenant_id, chunk_id).await)
    }

    fn counts_chunk_references(&self) -> bool {
        true
    }

    fn maintenance(&self) -> Option<Arc<crate::maintenance::Maintenance>> {
        Some(Arc::clone(&self.maintenance))
    }

    fn keeps_pins(&self) -> bool {
        true
    }

    async fn take_tombstoned_chunks(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId)>, LogError> {
        Ok(self.get_shard(shard_id)?.take_tombstoned_chunks().await)
    }

    async fn cluster_chunk_state_iter(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        let store = self.get_shard(shard_id)?;
        Ok(store.cluster_chunk_state_iter().await)
    }

    async fn needed_chunks(&self, shard_id: ShardId) -> Result<Vec<ChunkId>, LogError> {
        Ok(self.get_shard(shard_id)?.needed_chunks().await)
    }

    fn raft_log_range(&self, shard_id: ShardId) -> Option<(u64, u64)> {
        Some(self.get_shard(shard_id).ok()?.log_range())
    }

    fn voters_change(&self, shard_id: ShardId) -> bool {
        let disk = self.disk();
        self.get_shard(shard_id)
            .is_ok_and(|s| s.voters_change(disk))
    }

    async fn let_go(
        &self,
        shard_id: ShardId,
        up_to: u64,
        has_room: bool,
    ) -> Result<StillOld, LogError> {
        // First: what waits now is in the log later.
        let waiting = match self.intent_store(shard_id) {
            Some(intents) => intents.pending().map_err(|e| {
                tracing::warn!(shard_id = %shard_id.0, error = %e, "the writes that wait cannot be read");
                LogError::Unavailable
            })?,
            None => Vec::new(),
        };
        let waiting = waiting.iter().filter(|i| intent_is_old(i, up_to)).count();
        let mut left = self.get_shard(shard_id)?.let_go(up_to, has_room).await?;
        left.waiting = u64::try_from(waiting).unwrap_or(u64::MAX);
        Ok(left)
    }

    fn payloads_owed(&self, shard_id: ShardId) -> Option<u64> {
        let store = self.get_shard(shard_id).ok()?;
        store.payload_mark.as_ref()?.owed()
    }

    fn owe_payloads(&self, shard_id: ShardId, upto: SequenceNumber) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        let Some(mark) = &store.payload_mark else {
            return Ok(());
        };
        mark.owe(upto.0).map_err(|e| {
            tracing::warn!(shard_id = %shard_id.0, error = %e, "payload mark not stored");
            LogError::Unavailable
        })
    }

    fn payloads_noted(&self, shard_id: ShardId) -> u64 {
        let shard = self.get_shard(shard_id).ok();
        let mark = shard.and_then(|s| s.payload_mark.clone());
        mark.map_or(0, |m| m.noted.load(std::sync::atomic::Ordering::SeqCst))
    }

    fn payloads_fetched(&self, shard_id: ShardId) -> u64 {
        let shard = self.get_shard(shard_id).ok();
        let mark = shard.and_then(|s| s.payload_mark.clone());
        mark.map_or(0, |m| m.fetched.load(std::sync::atomic::Ordering::Relaxed))
    }

    async fn fetch_inline_payload(
        &self,
        shard_id: ShardId,
        chunk_id: ChunkId,
        lost: bool,
    ) -> Result<Option<Vec<u8>>, LogError> {
        let Some(store) = &self.inline_store else {
            return Ok(None);
        };
        // A node that lacks none does not ask. It may have got the bytes since
        // the caller looked for them.
        let owed = self.payloads_owed(shard_id);
        if owed.is_some() || lost {
            let keys = vec![chunk_id.0];
            let upto = owed.unwrap_or(0);
            let got = self.fetch_missing_payloads(shard_id, keys, upto).await?;
            if owed.is_none() && got.left.is_empty() {
                let tip = self.get_shard(shard_id)?.shard_health().await.tip;
                tracing::error!(shard_id = %shard_id.0, %chunk_id, "a small object's bytes were lost here; looking for more");
                self.owe_payloads(shard_id, tip)?;
            }
        }
        store.get(&InlineKey::Object(chunk_id.0)).map_err(|e| {
            tracing::warn!(shard_id = %shard_id.0, error = %e, "payloads: store not readable");
            LogError::Unavailable
        })
    }

    #[tracing::instrument(skip(self, req), fields(shard_id = %req.shard_id.0, from = req.from.0, to = req.to.0))]
    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        let store = self.get_shard(req.shard_id).inspect_err(|e| {
            tracing::warn!(error = %e, "log read_deltas: shard lookup failed");
        })?;
        store.read_deltas(req).await.inspect_err(|e| {
            tracing::warn!(error = %e, "log read_deltas: shard read failed");
        })
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        let store = self.get_shard(shard_id)?;
        let info = store.shard_health().await;
        Ok(info)
    }

    async fn gc_boundary(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        Ok(store.gc_boundary().await)
    }

    async fn read_barrier(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.posix_read_barrier(shard_id).await
    }

    async fn rights_barrier(
        &self,
        shard_id: ShardId,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        self.rights_barrier_of(shard_id, keys).await
    }

    async fn read_index(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.object_read_index(shard_id).await
    }

    async fn pin_call(
        &self,
        shard_id: ShardId,
        call: crate::pins::PinCall,
    ) -> Result<crate::pins::PinAnswer, LogError> {
        self.ask_for_pins(shard_id, call).await
    }

    async fn lease_call(&self, shard_id: ShardId, call: LeaseCall) -> Result<LeaseSaid, LogError> {
        self.ask_for_lease(shard_id, call).await
    }

    async fn pins_here(&self, shard_id: ShardId) -> Result<Vec<crate::pins::PinEntry>, LogError> {
        Ok(self.get_shard(shard_id)?.pins().await)
    }

    async fn lowest_pin(&self, shard_id: ShardId) -> Result<Option<SequenceNumber>, LogError> {
        Ok(self.get_shard(shard_id)?.lowest_pin().await)
    }

    async fn transfer_shard_leader(&self, shard_id: ShardId, to: u64) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        if !store.is_leader() {
            return Err(LogError::LeaderUnavailable(shard_id));
        }
        store
            .raft_handle()
            .trigger()
            .transfer_leader(to)
            .await
            .map_err(|_| LogError::Unavailable)
    }

    async fn earliest_visible_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        Ok(store.earliest_visible_seq().await)
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        store.set_maintenance(enabled).await
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let store = self.get_shard(shard_id)?;
        store.truncate_log().await
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        let store = self.get_shard(shard_id)?;
        store.compact_shard().await
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        // Delegate to the inherent `create_shard` — registers the
        // per-shard Raft group with the multiplexed listener but
        // does NOT initialize membership. The split-shard flow in
        // `LogOps::split_shard` was the only LogOps caller that
        // needed initialize, and it now goes through the
        // control-plane Raft group's apply hook + an explicit
        // `initialize_shard` after registration converges.
        Self::create_shard(self, shard_id, tenant_id, node_id, config, None);
        // Best-effort: initialize on this node so single-node /
        // legacy paths (in-memory store, persistent store) keep
        // working as a self-contained bootstrap. Multi-node
        // production paths invoke `initialize_shard` explicitly
        // from the `kiseki-server` runtime once every replica is
        // registered.
        if self.nodes.who_can_have().len() <= 1 {
            let _ = self.initialize_shard(shard_id);
        }
    }

    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        // Raft-replicated mutation: every replica converges on the
        // new range so routing stays consistent across follower
        // reads. Errors are logged — the trait is sync and can't
        // surface them. `LogOps::split_shard` wraps this with full error
        // handling.
        let Ok(store) = self.get_shard(shard_id) else {
            tracing::warn!(shard_id = %shard_id.0, "update_shard_range: shard not found");
            return;
        };
        if let Err(e) = self.set_shard_range_blocking(&store, range_start, range_end) {
            tracing::warn!(shard_id = %shard_id.0, error = %e, "update_shard_range: Raft write failed");
        }
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        let Ok(store) = self.get_shard(shard_id) else {
            tracing::warn!(shard_id = %shard_id.0, "set_shard_state: shard not found");
            return;
        };
        if let Err(e) = self.set_shard_state_blocking(&store, state) {
            tracing::warn!(shard_id = %shard_id.0, error = %e, "set_shard_state: Raft write failed");
        }
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        let Ok(store) = self.get_shard(shard_id) else {
            tracing::warn!(shard_id = %shard_id.0, "set_shard_config: shard not found");
            return;
        };
        let _ = self.run_blocking(&store, move |s| {
            Box::pin(async move {
                if let Err(e) = s.set_shard_config(config).await {
                    tracing::warn!(error = %e, "set_shard_config: Raft write failed");
                }
            })
        });
    }

    fn split_shard(
        &self,
        shard_id: ShardId,
        new_shard_id: ShardId,
        node_id: NodeId,
    ) -> Result<ShardId, LogError> {
        // Verify source exists, and admit the split (#374 item 4): only a
        // Healthy shard splits; Maintenance and a busy shard refuse.
        let source = self.get_shard(shard_id)?;
        let info = self.shard_health_blocking(&source)?;
        info.state.admit_split(shard_id)?;
        if new_shard_id == shard_id {
            return Err(LogError::ShardBusy {
                shard_id,
                reason: "split target is the source shard",
            });
        }

        // I-L6 split point. This is the multi-node path — the one a real
        // cluster takes — and it carried the same per-byte defect as the
        // two sites fixed in #303: halving each byte independently
        // (`start[i]/2 + end[i]/2`) drops the carry between bytes, so the
        // error compounds as ranges narrow. Three successive lower-half
        // splits from a default 64-shard topology put the "midpoint"
        // exactly on `range_start`, and the two
        // `set_shard_range_blocking` calls below then hand the source
        // `[start, start)` while the new shard claims the whole range.
        //
        // `compute_midpoint` is the Anneal-verified full-width
        // `(start + end) / 2` with carry propagation, and returns `None`
        // exactly when no interior point exists.
        let midpoint = crate::auto_split::compute_midpoint(&info.range_start, &info.range_end)
            .ok_or(LogError::ShardRangeIndivisible(shard_id))?;

        // Mark the source as `Splitting` BEFORE creating the new
        // shard. The state acts as a cutover gate so concurrent
        // writes can't lose deltas during the redistribution
        // window — `Splitting` is `accepts_writes()` (per
        // ShardState) so writes still land, just with the operator
        // contract that they're being redistributed.
        self.set_shard_state_blocking(&source, ShardState::Splitting)?;

        // #374 item 4: a failure past this point used to leave the source
        // `Splitting` for good. Roll the source back to `Healthy` with its
        // original range. A new shard already created stays, holding no
        // routed keys: the shard map has not changed (atomicity is #338).
        let result = (|| -> Result<ShardId, LogError> {
            // Create the new shard's Raft group (upper half). With
            // ADR-033 §4 wired, the per-shard groups for splits are
            // created cluster-wide via the control-plane apply hook
            // BEFORE `LogOps::split_shard` runs — but for single-node
            // setups (and as a fallback when `has_shard` is false) we
            // create + initialize locally here so this method stays
            // self-contained.
            if !self.has_shard(new_shard_id) {
                Self::create_shard(
                    self,
                    new_shard_id,
                    info.tenant_id,
                    node_id,
                    info.config.clone(),
                    None,
                );
                // Single-node / fallback: initialize membership now so
                // the per-shard Raft has a leader that can accept
                // writes during redistribution. Multi-node clusters
                // initialize the new shard via the admin RPC handler
                // *before* calling `LogOps::split_shard`.
                self.initialize_shard(new_shard_id)?;
            }

            // Set the new shard's range = [midpoint, upper_end).
            let new_store = self.get_shard(new_shard_id)?;
            self.set_shard_range_blocking(&new_store, midpoint, info.range_end)?;

            // ADR-033 §3 step 3 — redistribute upper-half deltas from
            // the source to the new shard. Eager replay (option b in the
            // ADR-041 escalation discussion): read source's full delta
            // stream, filter for `hashed_key >= midpoint`, append each to
            // the new shard via Raft consensus. After this returns, the
            // new shard's log holds every upper-range delta the source
            // had at split time. Sequence numbers DO NOT match across
            // shards — each shard's tip is independent — but the
            // composition-level identity of every delta (chunk_refs,
            // payload, hashed_key) is preserved.
            //
            // Concurrent writes during redistribution: writes for keys
            // in [midpoint, upper_end) routed to source by stale shard
            // map caches will be rejected with `KeyOutOfRange` once
            // source's range was tightened below — but we tighten the
            // source's range AFTER redistribution to avoid the in-flight
            // race where source rejects a write whose redistribution
            // pass already completed. Result: writes for upper-half
            // keys during redistribution land on source's tail (lower
            // range still includes upper-half until cutover); the
            // sweep at the end picks them up via a final delta-tip
            // recheck.
            let upper_end = info.range_end;
            let upper_start = midpoint;
            let source_for_replay = Arc::clone(&source);
            let new_for_replay = Arc::clone(&new_store);
            self.run_blocking::<_, Result<u64, LogError>>(
                &source_for_replay,
                move |source_ref| {
                    let new_store = Arc::clone(&new_for_replay);
                    Box::pin(async move {
                        redistribute_upper_half(&source_ref, &new_store, upper_start, upper_end)
                            .await
                    })
                },
            )??;

            // Shrink the source's range to [old_start, midpoint) NOW
            // that all upper-half deltas have been replayed. Subsequent
            // writes for upper-half keys arriving at source will be
            // rejected with `KeyOutOfRange` so the gateway can refresh
            // its shard-map cache and retry to the new shard.
            self.set_shard_range_blocking(&source, info.range_start, midpoint)?;

            // Cutover complete: source is back to `Healthy`. The
            // upper-half deltas physically remain in source's log
            // (immutable per I-L3); they're outside source's current
            // range so they're inert as far as routing is concerned.
            // GC at compaction time can prune them based on the range
            // membership check.
            self.set_shard_state_blocking(&source, ShardState::Healthy)?;
            Ok(new_shard_id)
        })();
        if result.is_err() {
            let _ = self.set_shard_range_blocking(&source, info.range_start, info.range_end);
            let _ = self.set_shard_state_blocking(&source, ShardState::Healthy);
        }
        result
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        store.register_consumer(consumer, position).await
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let store = self.get_shard(shard_id)?;
        store.advance_watermark(consumer, position).await
    }

    /// P3 / I-L4 — node-local, synchronous, infallible. Records into
    /// the per-node report map (monotonic max); NEVER touches Raft.
    /// The register/advance path forwards to the leader and fails
    /// forever on followers — this seam is what lets every node's
    /// hydrator report its position so the leader's supervisor can
    /// propose `min` over all voters as the replicated watermark.
    fn report_consumer_position(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) {
        record_local_position(&self.consumer_positions, shard_id, consumer, position);
    }
}

/// ADR-033 §3 step 3: replay upper-half deltas from `source` into
/// `new_store`. Reads in batches of `BATCH_SIZE` from the source's
/// log, filters by `hashed_key ∈ [upper_start, upper_end)`, and
/// appends each filtered delta to the new shard via Raft consensus.
///
/// Returns the count of deltas replayed (for the
/// `kiseki_log_split_replayed_total` metric — wired in a follow-up).
///
/// Sequence numbers are NOT preserved across shards: each shard's
/// tip is independent. The replayed delta gets a fresh sequence
/// from the new shard's Raft log. Composition-level identity
/// (`chunk_refs`, `payload`, `hashed_key`, `tenant_id`, `operation`,
/// `timestamp`) is preserved.
async fn redistribute_upper_half(
    source: &Arc<OpenRaftLogStore>,
    new_store: &Arc<OpenRaftLogStore>,
    upper_start: [u8; 32],
    upper_end: [u8; 32],
) -> Result<u64, LogError> {
    use crate::traits::{AppendDeltaRequest, ReadDeltasRequest};

    /// Read up to this many deltas per `read_deltas` call.
    const BATCH_SIZE: u64 = 1024;

    let source_info = source.shard_health().await;
    let source_id = source_info.shard_id;

    // Refuse when the source's delta log has been pruned (gc boundary
    // > 1): the replay below starts at sequence 1 and would silently
    // lose every upper-half key whose only deltas were dropped by
    // watermark-advance GC (P3a / I-SF6).
    // TODO(compacted-replay): replay a compacted per-key image
    // (latest delta per hashed_key) instead of raw history, then
    // lift this refusal.
    let boundary = source.gc_boundary().await;
    if !crate::split_merge_kernel::can_replay_unpruned_delta_log(boundary.0) {
        return Err(LogError::DeltaLogPruned {
            shard_id: source_id,
            gc_boundary: boundary.0,
        });
    }

    let tip = source_info.tip.0;
    if tip == 0 {
        return Ok(0); // empty source — nothing to redistribute
    }

    let mut replayed: u64 = 0;
    let mut from = 1u64;
    while from <= tip {
        let to = (from + BATCH_SIZE - 1).min(tip);
        let deltas = source
            .read_deltas(ReadDeltasRequest {
                shard_id: source_id,
                from: SequenceNumber(from),
                to: SequenceNumber(to),
            })
            .await?;
        for delta in deltas {
            // Range filter: only deltas in [upper_start, upper_end), and none
            // about a namespace, which stays with the source (ADR-033 §3a).
            if !delta.header.operation.goes_by_key()
                || delta.header.hashed_key < upper_start
                || delta.header.hashed_key >= upper_end
            {
                continue;
            }
            new_store
                .append_delta(AppendDeltaRequest {
                    shard_id: new_store.shard_id(),
                    tenant_id: delta.header.tenant_id,
                    operation: delta.header.operation,
                    timestamp: delta.header.timestamp.clone(),
                    hashed_key: delta.header.hashed_key,
                    chunk_refs: delta.header.chunk_refs.clone(),
                    payload: delta.payload.ciphertext.clone(),
                    has_inline_data: delta.header.has_inline_data,
                })
                .await?;
            replayed = replayed.saturating_add(1);
        }
        from = to + 1;
    }
    tracing::info!(
        source = %source_id.0,
        new_shard = %new_store.shard_id().0,
        replayed,
        "split: upper-half delta redistribution complete (ADR-033 §3)",
    );
    Ok(replayed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::voter::VoterView;
    use openraft::type_config::async_runtime::WatchReceiver as _;

    fn shard(low: u128) -> ShardId {
        ShardId(uuid::Uuid::from_u128(low))
    }

    fn fresh_map() -> SharedConsumerPositions {
        Arc::new(Mutex::new(HashMap::new()))
    }

    /// What is done every so many ticks keeps its time when reads wake the
    /// loop, and reads do not put the next tick off.
    #[test]
    fn a_wake_is_not_a_tick() {
        let mut pace = Pace::new(Duration::from_millis(50));
        let mut done = 0;
        for _ in 1..=10 {
            done += u32::from(pace.every(5));
            let due = pace.next();
            for _ in 0..7 {
                std::thread::sleep(Duration::from_millis(1));
                pace.woken();
                done += u32::from(pace.every(1));
                assert_eq!(pace.next(), due);
            }
            pace.tick();
            // As long after the work of a tick as ever.
            assert!(pace.next() >= due + Duration::from_millis(7));
        }
        assert_eq!(done, 2);
    }

    /// A read that waits for the log asks the supervisor once. Asking on and
    /// on would make it send what the log does not take without a pause.
    #[tokio::test]
    async fn a_read_that_waits_for_the_log_asks_once() {
        let intents = InMemIntentStore::new();
        let write = crate::intent::test_intent(1);
        let seq = write.perspective_seq;
        intents.put(write).unwrap();
        let recovery = ReadRecovery::default();
        let wait = all_in_the_log(shard(1), || true, &intents, &recovery);
        tokio::pin!(wait);
        let some_time = Duration::from_millis(60);
        assert!(tokio::time::timeout(some_time, &mut wait).await.is_err());
        assert_eq!(recovery.waiting.load(Ordering::SeqCst), 1);
        recovery.wake.notified().await;
        let more = async {
            tokio::select! {
                _ = &mut wait => unreachable!(),
                () = recovery.wake.notified() => {}
            }
        };
        assert!(tokio::time::timeout(some_time, more).await.is_err());
        intents.remove_seq(seq).unwrap();
        wait.await.unwrap();
        assert_eq!(recovery.waiting.load(Ordering::SeqCst), 0);
    }

    /// ADR-059 D7: a change of rights waits for the writes about its name and
    /// those above it. A busy shard always has others.
    #[tokio::test]
    async fn a_rights_barrier_waits_for_its_own_names_only() {
        let dir = tempfile::tempdir().unwrap();
        let durable = FjallIntentStore::open(dir.path()).unwrap();
        let in_memory = InMemIntentStore::new();
        let stores: [&dyn IntentStore; 2] = [&in_memory, &durable];
        let seqs = |intents: Vec<WriteIntent>| {
            Ok(intents
                .iter()
                .map(|i| i.perspective_seq)
                .collect::<Vec<_>>())
        };
        for intents in stores {
            let about = |ms, key| {
                let mut write = crate::intent::test_intent(ms);
                write.append.delta.hashed_key = [key; 32];
                write
            };
            let (ours, above, other) = (about(1, 1), about(2, 2), about(3, 3));
            for write in [&ours, &above, &other] {
                intents.put(write.clone()).unwrap();
            }
            let recovery = ReadRecovery::default();
            let asked = |keys: &'static [[u8; 32]]| {
                let pending = move || seqs(intents.pending_about(keys)?);
                in_the_log(shard(1), || true, pending, &recovery)
            };
            let some_time = Duration::from_millis(60);
            asked(&[[4; 32]]).await.unwrap();
            let wait = asked(&[[1; 32], [2; 32]]);
            tokio::pin!(wait);
            assert!(tokio::time::timeout(some_time, &mut wait).await.is_err());
            intents.remove_seq(ours.perspective_seq).unwrap();
            assert!(tokio::time::timeout(some_time, &mut wait).await.is_err());
            // Not for one that came after the question.
            intents.put(about(4, 1)).unwrap();
            intents.remove_seq(above.perspective_seq).unwrap();
            tokio::time::timeout(Duration::from_secs(5), wait)
                .await
                .expect("it waited for a later one")
                .unwrap();
            // Whoever does not lead any more cannot say it.
            let pending = || seqs(intents.pending_about(&[[3; 32]])?);
            let refused = in_the_log(shard(1), || false, pending, &recovery).await;
            assert!(matches!(refused, Err(LogError::LeaderUnavailable(_))));
        }
    }

    /// A shard that is retired leaves nothing open: its intent store, which
    /// locks its directory, goes with it.
    #[test]
    fn a_retired_shard_closes_its_intent_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = RaftShardStore::new(1, BTreeMap::new(), Some(dir.path().into()));
        let shard = ShardId(uuid::Uuid::from_u128(9));
        let config = ShardConfig::default();
        store.create_shard(shard, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        let intents = store.intent_stores.lock().unwrap().get(&shard).cloned();
        let intents = Arc::downgrade(&intents.expect("an intent store"));
        let group = store.get_shard(shard).unwrap().raft_handle();
        let running = || group.metrics().borrow_watched().running_state.is_ok();
        assert!(running());
        assert!(store.retire_shard(shard));
        assert!(!running(), "it writes to files that may be deleted now");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while intents.strong_count() > 0 {
            assert!(std::time::Instant::now() < deadline, "still open");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The files of a group that is slow to end stay until it has, however often it is asked.
    #[test]
    fn a_group_that_still_works_keeps_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = RaftShardStore::new(1, BTreeMap::new(), Some(dir.path().into()));
        let shard = ShardId(uuid::Uuid::from_u128(9));
        let config = ShardConfig::default();
        store.create_shard(shard, OrgId(uuid::Uuid::nil()), NodeId(1), config, None);
        assert!(store.retire_shard(shard));
        let ended = Arc::new(AtomicBool::new(false));
        let still = Arc::clone(&ended);
        store.ending.lock().unwrap().insert(shard, still);
        for _ in 0..2 {
            assert!(!store.retire_shard(shard));
            assert!(store.remove_leftovers(shard).is_err());
        }
        assert!(!store.leftovers().unwrap().is_empty());
        ended.store(true, Ordering::Release);
        assert!(store.retire_shard(shard));
        store.remove_leftovers(shard).unwrap();
        assert!(store.leftovers().unwrap().is_empty());
    }

    /// I-V3 (adversary F2): a recovery round counts a sealed voter's view
    /// when the gather did not reach it, and never twice.
    #[test]
    fn a_round_counts_a_sealed_voters_view_once() {
        let view = |pending| VoterView {
            pending,
            ..VoterView::default()
        };
        let stamp = FenceStamp {
            term: 4,
            request: 1,
        };
        let given = view(vec![crate::intent::test_intent(7)]);
        let sealed = SealedViews::from([(NodeId(3), (stamp, given))]);
        let in_term = |term, mut views: Views, voters: [u64; 3]| {
            add_sealed_views(&mut views, &sealed, &voters.into(), term);
            views
                .iter()
                .map(|(n, v)| (n.0, v.pending.len()))
                .collect::<Vec<_>>()
        };
        let held = |views, voters| in_term(Some(4), views, voters);
        let two = Views::from([(NodeId(2), view(Vec::new()))]);
        assert_eq!(held(two.clone(), [1, 2, 3]), [(2, 0), (3, 1)]);
        let reached = Views::from([(NodeId(3), view(Vec::new()))]);
        assert_eq!(held(reached, [1, 2, 3]), [(3, 0)], "counted as reached");
        // Adversary F-A: once node 3 is no longer a voter, its parked view
        // must not count, or two views could meet the threshold while missing
        // an intent acked on the two remaining peers.
        assert_eq!(held(two.clone(), [1, 2, 4]), [(2, 0)]);
        // Who led in between may have lifted the seal.
        for term in [None, Some(3), Some(5)] {
            assert_eq!(in_term(term, two.clone(), [1, 2, 3]), [(2, 0)]);
        }
    }

    /// A drain can take a shard down to three voters, and `min_acks` stays.
    #[test]
    fn min_acks_is_never_more_than_a_drained_shard_can_give() {
        let of = |configured, voters| shard_min_acks(configured, voters);
        assert_eq!([1, 2, 3, 5, 7].map(|n| of(2, n)), [2, 2, 2, 2, 2]);
        assert_eq!([1, 2, 3, 5, 7].map(|n| of(1, n)), [1, 2, 2, 2, 2]);
        assert_eq!([3, 5].map(|n| of(4, n)), [4, 4], "as configured");
    }

    /// A fence is not lifted during the removal it is for, and a lift that was
    /// decided before it has an earlier stamp.
    #[test]
    fn a_fence_is_not_lifted_during_the_removal() {
        let recovery = ReadRecovery::default();
        let before = recovery.lift_stamp(4, 1).unwrap();
        let removal = recovery.remove(4).unwrap();
        assert!(recovery.fence_stamp(1) > before);
        assert_eq!(recovery.lift_stamp(4, 1), None);
        assert!(recovery.lift_stamp(3, 1).is_some());
        assert!(recovery.remove(3).is_none());
        drop(removal);
        assert!(recovery.lift_stamp(4, 1).is_some());
    }

    /// A seal that is not lifted holds up a removal for a while only.
    #[test]
    fn a_removal_waits_for_a_seal_but_not_for_ever() {
        let recovery = ReadRecovery::default();
        let begin = Instant::now();
        let waits = |sealed: &[u64], secs| {
            recovery.waits_for_seals(sealed, begin + Duration::from_secs(secs))
        };
        assert!(!waits(&[], 0));
        assert!(waits(&[2], 0) && waits(&[2], 15) && waits(&[2], 29));
        assert!(!waits(&[2], 30) && !waits(&[2], 45));
        assert!(waits(&[2, 4], 50), "another one");
        assert!(!waits(&[], 51));
        assert!(waits(&[2], 52), "it was lifted meanwhile");
        assert!(!waits(&[2], 100), "it was not asked for a while");
        assert!(waits(&[2], 100 + 700), "found long ago: another seal");
    }

    /// Who leads again may not go on with what it began before.
    #[test]
    fn a_barrier_ends_in_the_term_it_began_in() {
        let shard = ShardId(uuid::Uuid::from_u128(1));
        assert!(still_in(4, Some(4), shard).is_ok());
        for now in [None, Some(3), Some(5)] {
            let ended = still_in(4, now, shard);
            assert!(matches!(ended, Err(LogError::LeaderUnavailable(_))));
        }
    }

    /// Nor is a seal. And what the voter gave then does not count once it is: the
    /// voter acknowledges again.
    #[test]
    fn a_seal_is_not_lifted_during_the_removal() {
        let recovery = ReadRecovery::default();
        let removal = recovery.remove(4).unwrap();
        let seal = recovery.fence_stamp(1);
        recovery.keep_view(4, seal, VoterView::default());
        assert_eq!(recovery.lift_seal_stamp(4, 1), None);
        assert!(recovery.gave_its_view(4, 1));
        assert!(!recovery.gave_its_view(4, 2), "another may have lifted it");
        drop(removal);
        assert!(recovery.lift_seal_stamp(4, 1) > Some(seal));
        assert!(!recovery.gave_its_view(4, 1));
    }

    /// A voter that is sealed and slow is asked for a promise by the next pull, and
    /// one that is not sealed any more is not.
    #[test]
    fn a_round_without_a_sealed_voter_does_not_forget_it() {
        let mut rounds = FloorRounds::default();
        let mut learn = |answers: &[(u64, bool)], parked: &[u64], of_all| {
            let view = |sealed| VoterView {
                sealed,
                ..VoterView::default()
            };
            let views = answers
                .iter()
                .map(|(n, sealed)| (NodeId(*n), view(*sealed)));
            let parked = parked.iter().map(|n| (NodeId(*n), FenceStamp::default()));
            let answers = Gathered {
                views: views.collect(),
                parked: parked.collect(),
                ..Gathered::default()
            };
            rounds.learn(&answers, of_all);
            rounds.held_out.clone()
        };
        let none = BTreeSet::new();
        assert_eq!(learn(&[(1, false), (3, true)], &[], true), [3].into());
        assert_eq!(learn(&[(1, false)], &[], false), [3].into());
        assert_eq!(learn(&[(3, false)], &[], false), none);

        // One that is gone can promise nothing. The shard would settle floors for ever.
        assert_eq!(learn(&[(3, true)], &[], true), [3].into());
        assert_eq!(learn(&[(1, false)], &[], true), none);
        assert_eq!(learn(&[(3, true)], &[], true), [3].into());
        assert_eq!(
            learn(&[(3, true)], &[3], true),
            none,
            "the view of its seal"
        );
    }

    /// The leader moves the floor of an idle shard for a voter that is held out, until
    /// that has promised it. Not for ever: some seals stay.
    #[test]
    fn a_voter_that_is_held_out_is_asked_for_one_promise() {
        let at = |ms: u64| crate::intent::test_intent(ms).perspective_seq;
        let mut rounds = FloorRounds::default();
        let mut awaits = |sealed, promise| {
            let view = VoterView {
                promise,
                sealed,
                ..VoterView::default()
            };
            let answers = Gathered {
                views: [(NodeId(3), view)].into(),
                ..Gathered::default()
            };
            rounds.learn(&answers, true);
            [[1, 2, 3], [1, 2, 4]].map(|v| rounds.awaits_a_promise(&v.into(), Some(at(5))))
        };
        assert_eq!(awaits(true, Some(at(4))), [true, false]);
        assert_eq!(awaits(true, None), [true, false]);
        assert_eq!(awaits(true, Some(at(5))), [false, false]);
        assert_eq!(awaits(false, Some(at(4))), [false, false]);
    }

    /// The view that a voter gave at its seal is not its own answer. One that
    /// answers, and is not sealed, has another store: that view holds no more.
    #[tokio::test]
    async fn an_answer_is_newer_than_the_view_of_the_seal() {
        let own = crate::intent::InMemIntentStore::new();
        let recovery = ReadRecovery::default();
        let seal = recovery.fence_stamp(1);
        recovery.keep_view(3, seal, VoterView::default());
        let parked = async |answer: Option<bool>| {
            let view = |sealed| VoterView {
                sealed,
                ..VoterView::default()
            };
            let answers = answer.map(|sealed| (NodeId(3), view(sealed)));
            let others = Answers(answers.into_iter().collect());
            let begin = Gathered {
                term: Some(1),
                voters: crate::round::Voters {
                    ids: [1, 2, 3].into(),
                    ..Default::default()
                },
                ..Gathered::default()
            };
            let round = gather_views(&others, NodeId(1), &own, &recovery, None, None, None, begin);
            let round = round.await.unwrap();
            assert!(round.views.contains_key(&NodeId(3)));
            (!round.parked.is_empty(), recovery.gave_its_view(3, 1))
        };
        assert_eq!(parked(None).await, (true, true));
        assert_eq!(parked(Some(true)).await, (false, true));
        assert_eq!(parked(Some(false)).await, (false, false));
    }
    struct Answers(Views);

    impl PeerIntentGatherer for Answers {
        async fn gather(
            &self,
            _ask: Ask<'_>,
            _enough: &(dyn Fn(&Views) -> bool + Sync),
        ) -> Result<Views, IntentError> {
            Ok(self.0.clone())
        }
    }

    /// ADR-047 R3-9: a voter that is fenced can answer a round and store a
    /// copy after that. During its removal only a view from its seal counts.
    #[tokio::test]
    async fn a_round_does_not_count_a_voter_that_is_being_removed() {
        let own = crate::intent::InMemIntentStore::new();
        let answers = [2, 3].map(|n| (NodeId(n), VoterView::default()));
        let others = Answers(answers.clone().into());
        let recovery = ReadRecovery::default();
        let counted = async || {
            let round = gather_views(
                &others,
                NodeId(1),
                &own,
                &recovery,
                Some(2),
                None,
                None,
                Gathered {
                    term: Some(1),
                    voters: crate::round::Voters {
                        ids: [1, 2, 3].into(),
                        ..Default::default()
                    },
                    ..Gathered::default()
                },
            );
            round.await.unwrap().views.contains_key(&NodeId(3))
        };
        assert!(counted().await);
        let _removal = recovery.remove(3).unwrap();
        assert!(!counted().await);
        let stamp = recovery.fence_stamp(1);
        recovery.keep_view(3, stamp, VoterView::default());
        assert!(counted().await);
    }

    /// A sequence may come from a clock that is far ahead, and the leader's
    /// own may be set back. The floor would not get there, and the leader
    /// would propose one every pull.
    #[test]
    fn a_leader_does_not_follow_a_clock_that_is_ahead() {
        let at = |ms: u64| crate::intent::test_intent(ms).perspective_seq;
        let now = crate::voter::wall_ms();
        let (old, ahead) = (at(now - 2 * LAG_MS), at(now + 10 * LAG_MS));
        let recovery = ReadRecovery::default();
        assert!(!recovery.wants_more_than(None));
        assert!(recovery.give_up(old));
        assert!(recovery.wants_more_than(None));
        assert!(!recovery.give_up(ahead));
        assert!(!recovery.wants_more_than(Some(old)));
        *recovery.given_up() = Some(ahead);
        assert!(!recovery.wants_more_than(Some(old)));
    }

    /// Barriers come often and do not wait for a slow voter. What a pull
    /// learned of it must last until the next pull.
    #[test]
    fn a_round_without_a_voter_does_not_forget_its_loss() {
        let mut rounds = FloorRounds::default();
        let view = |loss| VoterView {
            loss,
            ..VoterView::default()
        };
        let mut learn = |views: &[(u64, Option<u64>)]| {
            let views = views.iter().map(|(n, loss)| (NodeId(*n), view(*loss)));
            let answers = Gathered {
                views: views.collect(),
                ..Gathered::default()
            };
            rounds.learn(&answers, false);
            rounds.losses.clone()
        };
        assert_eq!(learn(&[(2, None), (3, Some(5))]), [(NodeId(3), 5)].into());
        assert_eq!(learn(&[(2, None)]), [(NodeId(3), 5)].into());
        assert_eq!(learn(&[(3, None)]), BTreeMap::new());
    }

    /// The same for a fenced voter that is slow: the next pull is to ask it
    /// for a promise. One that has never answered is not waited for.
    #[test]
    fn a_round_without_a_fenced_voter_does_not_forget_it() {
        let mut rounds = FloorRounds::default();
        let mut learn = |fenced: &[u64], answer: &[u64]| {
            let view = VoterView {
                fenced: fenced.to_vec(),
                ..VoterView::default()
            };
            let answers = Gathered {
                views: answer.iter().map(|n| (NodeId(*n), view.clone())).collect(),
                ..Gathered::default()
            };
            rounds.learn(&answers, false);
            rounds.held_out.clone()
        };
        assert_eq!(learn(&[3], &[1, 2]), BTreeSet::new());
        assert_eq!(learn(&[3], &[1, 2, 3]), [3].into());
        assert_eq!(learn(&[3], &[1, 2]), [3].into());
        assert_eq!(learn(&[], &[1, 2]), BTreeSet::new());
    }

    /// A leader that cannot store its own promise goes on with the answers of
    /// the others.
    #[tokio::test]
    async fn a_round_goes_on_without_the_leaders_own_answer() {
        let dir = tempfile::tempdir().unwrap();
        let own = crate::intent_seal::SealableIntentStore::open(
            Arc::new(crate::intent::InMemIntentStore::new()),
            &dir.path().join("intents"),
            crate::voter::Opening {
                boot: [1; 16],
                new_log: true,
                synced_puts: false,
                child_of: None,
            },
            Arc::default(),
        )
        .unwrap();
        drop(dir);
        let others = Answers(Views::from([(NodeId(2), VoterView::default())]));
        let begin = Gathered {
            asked: Some(crate::intent::test_intent(7).perspective_seq),
            ..Gathered::default()
        };
        let recovery = ReadRecovery::default();
        let round = gather_views(&others, NodeId(1), &own, &recovery, None, None, None, begin);
        let views = round.await.unwrap().views;
        assert_eq!(views.into_keys().collect::<Vec<_>>(), [NodeId(2)]);
    }

    /// I-L4: the watermark round runs beside the supervisor's committer
    /// drain. Starting it returns at once even while a member's gather
    /// waits out its timeout, so an unreachable learner (every non-voter
    /// is one, ADR-026) cannot hold up the drain on every shard.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_round_waiting_on_an_unreachable_member_does_not_block_its_caller() {
        // Accepts connections through its backlog and never answers.
        let hang = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hang_addr = hang.local_addr().unwrap().to_string();
        let s = shard(1);
        let me: BTreeMap<u64, String> = [(1, "127.0.0.1:1".to_owned())].into();
        let store = Arc::new(
            OpenRaftLogStore::new(
                1,
                s,
                kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1)),
                &me,
                None,
                None,
            )
            .await
            .unwrap(),
        );
        store.initialize_membership(&me).await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !store.is_leader() {
            assert!(std::time::Instant::now() < deadline, "no leader");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let learner = [(2, KisekiNode::new(&hang_addr))].into();
        store.ensure_learners(&learner).await;
        assert!(
            store.membership_view().learners.contains(&2),
            "learner not added"
        );
        let positions = fresh_map();
        record_local_position(&positions, s, HYDRATOR_CONSUMER, SequenceNumber(5));
        let ctx = WatermarkAdvanceCtx {
            positions,
            nodes: BTreeMap::from([(1, "127.0.0.1:1".to_owned()), (2, hang_addr)]).into(),
            local_node: 1,
            every_ticks: 1,
            draining: SharedDraining::default(),
            disks: PeerDisks::default(),
            member_wait: None,
        };
        let started = std::time::Instant::now();
        let round = spawn_watermark_round(s, &store, &ctx, MemberWatch::new(s, None));
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "starting the round blocked for {:?}",
            started.elapsed()
        );
        assert!(!round.is_finished(), "the round did not wait on the member");
        round.await.unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "the gather never waited on the unreachable member, so this proves nothing"
        );
        drop(hang);
    }

    /// D28g: a shard store that went by the nodes of its start would drop the voter that
    /// came later, and say nothing.
    #[test]
    fn a_node_that_came_later_can_be_a_voter() {
        use kiseki_common::cluster_nodes::NodeAddresses;
        let at = |id: u64| format!("n{id}:9300");
        let of = |ids: &[u64]| {
            ids.iter()
                .map(|id| (*id, at(*id)))
                .collect::<BTreeMap<_, _>>()
        };
        let all = |ids: &[u64]| {
            let one = |(id, raft)| {
                let node = NodeAddresses {
                    raft,
                    ..NodeAddresses::default()
                };
                (id, node)
            };
            of(ids).into_iter().map(one).collect()
        };
        let nodes = ClusterNodes::from(of(&[1, 2, 3]));
        let store = RaftShardStore::new(1, nodes.clone(), None);
        store.set_shard_voters(shard(1), vec![2, 3, 4]);
        assert_eq!(store.voter_peers(shard(1)), of(&[2, 3]), "nobody knows 4");
        assert_eq!(store.addr_of(4), None);

        nodes.replace(all(&[1, 2, 3, 4]));
        store.set_shard_voters(shard(1), vec![2, 3, 4]);
        assert_eq!(store.voter_peers(shard(1)), of(&[2, 3, 4]));
        assert_eq!(store.voter_peers(shard(2)), of(&[1, 2, 3, 4]));
        assert_eq!(store.addr_of(4), Some(at(4)), "barriers and the fan ask it");

        // How many voters it was made with does not change when one of them leaves.
        nodes.replace(all(&[1, 2, 4]));
        assert_eq!(store.placed_voters(shard(1)), 3);
        assert_eq!(store.voter_peers(shard(1)), of(&[2, 4]));
    }

    /// I-L4 (D4): the round must not pass any replica's hydrator, so it
    /// gathers learners as well as voters: a learner (a drain's caught-up
    /// replacement, say) runs a hydrator over its own replica.
    #[test]
    fn the_round_gathers_learners_as_well_as_voters() {
        let view = crate::raft::MembershipView {
            voters: [1, 2, 3].into(),
            learners: [4].into(),
            ..Default::default()
        };
        assert_eq!(round_members(&view), vec![1, 2, 3, 4]);
        let peers = |ids: &[u64]| ids.iter().map(|id| (*id, "at")).collect::<BTreeMap<_, _>>();
        assert!(super::not_to_be_asked(&view, &peers(&[1, 2, 3, 4])).is_empty());
        let one = super::not_to_be_asked(&view, &peers(&[1, 2, 4]));
        assert_eq!(one, ["node 3".to_owned()].into());
    }

    /// I-V1: a node's floor is the slowest of its hydrator and its views,
    /// so the replicated GC boundary never passes a view's watermark.
    #[tokio::test]
    async fn a_lagging_local_view_lowers_the_nodes_floor() {
        let map = fresh_map();
        let s = shard(1);
        record_local_position(&map, s, HYDRATOR_CONSUMER, SequenceNumber(100));
        record_local_position(&map, s, "view:301", SequenceNumber(40));
        let got = gather_hydrator_positions(s, &[1], &map, &BTreeMap::new(), 1).await;
        assert_eq!(got, vec![(1, Answer::At(40))]);
        // With no hydrator report the node has no floor yet: no advance.
        let only_view = fresh_map();
        record_local_position(&only_view, s, "view:301", SequenceNumber(40));
        let got = gather_hydrator_positions(s, &[1], &only_view, &BTreeMap::new(), 1).await;
        assert_eq!(got, vec![(1, Answer::NoPosition)]);
    }

    /// P3 — node-local reports are monotonic max per `(shard,
    /// consumer)`: a lower (stale) report never regresses the
    /// recorded position.
    #[test]
    fn record_local_position_is_monotonic_max() {
        let map = fresh_map();
        let s = shard(1);
        record_local_position(&map, s, HYDRATOR_CONSUMER, SequenceNumber(10));
        record_local_position(&map, s, HYDRATOR_CONSUMER, SequenceNumber(7));
        assert_eq!(
            read_local_positions(&map, s),
            vec![(HYDRATOR_CONSUMER.to_owned(), 10)],
            "stale report must not regress the position",
        );
        record_local_position(&map, s, HYDRATOR_CONSUMER, SequenceNumber(12));
        assert_eq!(
            read_local_positions(&map, s),
            vec![(HYDRATOR_CONSUMER.to_owned(), 12)]
        );
    }

    /// P3 — reports are isolated per shard AND per consumer.
    #[test]
    fn record_local_position_is_per_shard_and_per_consumer() {
        let map = fresh_map();
        let (a, b) = (shard(1), shard(2));
        record_local_position(&map, a, HYDRATOR_CONSUMER, SequenceNumber(5));
        record_local_position(&map, b, HYDRATOR_CONSUMER, SequenceNumber(9));
        record_local_position(&map, a, "audit", SequenceNumber(3));

        let mut on_a = read_local_positions(&map, a);
        on_a.sort();
        assert_eq!(
            on_a,
            vec![("audit".to_owned(), 3), (HYDRATOR_CONSUMER.to_owned(), 5),],
        );
        assert_eq!(
            read_local_positions(&map, b),
            vec![(HYDRATOR_CONSUMER.to_owned(), 9)],
            "shard b's report must not leak into shard a",
        );
    }

    /// The buffered-write sentinel must never be recorded — advancing
    /// a watermark with it would collapse the GC boundary to
    /// `u64::MAX` and discard everything.
    #[test]
    fn record_local_position_rejects_buffered_sentinel() {
        let map = fresh_map();
        let s = shard(1);
        record_local_position(&map, s, HYDRATOR_CONSUMER, SequenceNumber::BUFFERED);
        assert_eq!(
            read_local_positions(&map, s),
            [] as [(std::string::String, u64); 0]
        );
    }

    /// `LogOps::report_consumer_position` on the production store
    /// records into the node-local map (readable via
    /// `local_consumer_positions`) without the shard's Raft group
    /// existing — it must never block on, or require, consensus.
    #[test]
    fn report_consumer_position_records_without_raft_group() {
        std::env::set_var("KISEKI_RAFT_THREADS", "2");
        let store = RaftShardStore::new(1, BTreeMap::new(), None);
        let s = shard(0xBEEF);
        LogOps::report_consumer_position(&store, s, HYDRATOR_CONSUMER, SequenceNumber(42));
        LogOps::report_consumer_position(&store, s, HYDRATOR_CONSUMER, SequenceNumber(41));
        assert_eq!(
            store.local_consumer_positions(s),
            vec![(HYDRATOR_CONSUMER.to_owned(), 42)],
        );
        assert_eq!(
            store.local_consumer_positions(shard(0xDEAD)),
            [] as [(std::string::String, u64); 0]
        );
    }

    /// A split must not report success when its per-shard Raft writes
    /// fail. The source here has a Raft group but no leader -- what the
    /// control-plane leader sees for a source shard it does not lead, the
    /// position `SplitShard` is served from (Tier 2, 2026-12-15). Before the
    /// fix the range and state writes logged their failure and returned
    /// `Ok`, so the split "succeeded" while the source kept its full range:
    /// the ADR-033 §5a range check could then never reject upper-half keys.
    #[test]
    fn split_fails_when_the_source_range_write_fails() {
        std::env::set_var("KISEKI_RAFT_THREADS", "2");
        let store = RaftShardStore::new(1, BTreeMap::new(), None);
        let source = shard(0x5011);
        store.create_shard(
            source,
            OrgId(uuid::Uuid::from_u128(7)),
            NodeId(1),
            ShardConfig::default(),
            None,
        );
        // Deliberately never initialized: no leader, every write refused.
        let res = LogOps::split_shard(&store, source, shard(0x5012), NodeId(1));
        assert!(
            res.is_err(),
            "split_shard reported success although the source has no leader \
             and its range could not be tightened: {res:?}"
        );
        let info = store
            .shard_health_blocking(&store.get_shard(source).unwrap())
            .unwrap();
        assert_eq!(
            info.state,
            ShardState::Healthy,
            "a refused split must leave the source as it was"
        );
    }

    /// ADR-033 §3a: an intent may have been acknowledged before the range
    /// narrowed. It enters the log all the same, and does not hold up the
    /// batch it is in.
    #[test]
    fn a_batch_with_an_intent_outside_the_range_enters() {
        let store = RaftShardStore::new(1, BTreeMap::new(), None);
        let (id, tenant) = (shard(0x5031), OrgId(uuid::Uuid::from_u128(7)));
        store.create_shard(id, tenant, NodeId(1), ShardConfig::default(), None);
        store.initialize_shard(id).unwrap();
        let mut upper = [0; 32];
        upper[0] = 0x80;
        let log = store.get_shard(id).unwrap();
        // It does nothing before the shard has a leader.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while store.shard_health_blocking(&log).unwrap().range_start != upper {
            assert!(
                std::time::Instant::now() < deadline,
                "the range was not set"
            );
            LogOps::update_shard_range(&store, id, upper, [0xFF; 32]);
        }
        let item = |key: u8, seq: u64| crate::raft_store::IncorporateItem {
            hashed_key: [key; 32],
            ..crate::committer_pipeline::intent_to_item(&crate::intent::test_intent(seq))
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tip = rt.block_on(log.append_intents(vec![item(0x10, 1), item(0xa0, 2)]));
        assert_eq!(tip.expect("both enter").0, 2);
    }

    /// A task that wakes another one and then makes a blocking call must not keep
    /// that one from running: the call may wait for it, and the shard would stand
    /// still for good.
    #[test]
    fn a_blocking_call_lets_the_task_run_that_it_waits_for() {
        let (done, ended) = std::sync::mpsc::channel();
        // A thread of its own, so that a deadlock fails the test.
        std::thread::spawn(move || {
            let store = Arc::new(RaftShardStore::new(1, BTreeMap::new(), None));
            let (id, tenant) = (shard(0x5021), OrgId(uuid::Uuid::from_u128(7)));
            store.create_shard(id, tenant, NodeId(1), ShardConfig::default(), None);
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            // It owns a runtime, which must not end on a worker.
            let _outlives_the_tasks = Arc::clone(&store);
            // Spawned, so that it runs on a worker.
            let blocking = rt.spawn(async move {
                let (ran, next) = tokio::sync::oneshot::channel();
                tokio::spawn(async move { ran.send(()) });
                let shard = store.get_shard(id).unwrap();
                store.run_blocking(&shard, |_| Box::pin(next))
            });
            let ran = rt.block_on(blocking).unwrap();
            done.send(ran.is_ok_and(|ran| ran.is_ok())).unwrap();
        });
        let right = ended.recv_timeout(Duration::from_secs(20));
        assert_eq!(right, Ok(true), "Err: neither task got further");
    }

    // --- watermark_advance_decision (P3 / I-L4) --------------------------

    /// The slowest position, strictly forward only.
    #[test]
    fn decision_takes_the_slowest_position() {
        assert_eq!(watermark_advance_decision(&[10, 4, 7], 0), Some(4));
        // min == current → no proposal (no-op Raft write avoided).
        assert_eq!(watermark_advance_decision(&[10, 4], 4), None);
        // min < current (a member restarted behind the committed
        // boundary) → no proposal; the SM watermark is monotonic and
        // must not be re-proposed backwards.
        assert_eq!(watermark_advance_decision(&[3, 9], 5), None);
        assert_eq!(watermark_advance_decision(&[6], 5), Some(6));
        assert_eq!(watermark_advance_decision(&[], 0), None);
    }
}
