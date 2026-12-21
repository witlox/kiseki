//! openraft state machine for Log shards.

#![allow(clippy::doc_markdown)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::OnceLock;

use futures::TryStreamExt;
use kiseki_common::ids::{ChunkId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::derive_inline_key;
use kiseki_common::time::HybridLogicalClock;
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine, Snapshot};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder, StoredMembership};
use prometheus::{register_int_counter_vec, IntCounterVec, Opts};
use serde::{Deserialize, Serialize};

use super::types::{LogResponse, LogTypeConfig};
use crate::delta::{Delta, DeltaHeader, DeltaPayload, OperationType};
use crate::raft_store::{IncorporateItem, LogCommand, NewChunkMeta};
use crate::watermark::ConsumerWatermarks;

/// Default cap on the recent-incorporated-seqs window (entries).
/// PART 8 hybrid bound — whichever fires first.
const DEFAULT_DEDUP_WINDOW_ENTRIES: usize = 100_000;

/// Default cap on the recent-incorporated-seqs window (milliseconds since the
/// front entry's `apply_ms`).
const DEFAULT_DEDUP_WINDOW_MS: u64 = 60_000;

/// Prometheus counter for ancient-cutoff refusals (PART 8, Finding AA).
/// `OnceLock` so multi-shard processes only register the metric once;
/// Prometheus disallows duplicate registration.
fn dedup_ancient_refused_counter() -> &'static IntCounterVec {
    static C: OnceLock<IntCounterVec> = OnceLock::new();
    C.get_or_init(|| {
        register_int_counter_vec!(
            Opts::new(
                "kiseki_log_dedup_ancient_refused_total",
                "Per-shard count of IncorporateIntent entries refused-with-alarm \
                 because their log_index fell below the SM's ancient cutoff \
                 (PART 8 Finding AA: long-partition recovery dropping ancient \
                 intents). Non-zero indicates a recovery path is delivering \
                 intents whose log-index window has rolled off — investigate."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register dedup_ancient_refused counter")
    })
}

/// Prometheus counter for snapshots that serialized past the Raft
/// transport's framed-RPC budget (GH #220). The snapshot is still
/// returned — refusing would wedge log purge and follower hydration —
/// but every increment means a snapshot install over the TCP
/// transport WILL be rejected by the peer's `MAX_RAFT_RPC_SIZE`
/// guard. Non-zero ⇒ shrink the shard (split) or raise the cap.
fn snapshot_over_cap_counter() -> &'static IntCounterVec {
    static C: OnceLock<IntCounterVec> = OnceLock::new();
    C.get_or_init(|| {
        register_int_counter_vec!(
            Opts::new(
                "kiseki_log_snapshot_over_rpc_cap_total",
                "Per-shard count of state-machine snapshots whose serialized \
                 size exceeded MAX_RAFT_RPC_SIZE minus wire-frame headroom \
                 (GH #220). The snapshot is returned anyway (loud, not \
                 wedged) but cross-node snapshot transfer will fail."
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register snapshot_over_cap counter")
    })
}

/// Snapshot size budget: the multiplexed Raft transport rejects any
/// framed RPC above [`kiseki_raft::max_raft_rpc_size`] (default
/// [`kiseki_raft::MAX_RAFT_RPC_SIZE`], overridable via
/// `KISEKI_RAFT_MAX_RPC_BYTES` — GH #255 escape hatch); reserve the
/// envelope headroom so a snapshot at the cap still frames (ADR-041
/// gate-1 F-M3, GH #220). A fn (not a const) so the over-cap alarm
/// tracks the runtime cap.
fn snapshot_size_cap() -> usize {
    kiseki_raft::max_raft_rpc_size().saturating_sub(kiseki_raft::WIRE_FRAME_OVERHEAD_RESERVED)
}

/// The dedup window's caps. Fixed, not read from the environment: the window
/// decides whether an `IncorporateIntent` applies or is refused, so every
/// replica must use the same caps (#373 item 1; per-node env overrides made
/// the decision differ between replicas).
const fn dedup_window_entries() -> usize {
    DEFAULT_DEDUP_WINDOW_ENTRIES
}

/// See [`dedup_window_entries`].
const fn dedup_window_ms() -> u64 {
    DEFAULT_DEDUP_WINDOW_MS
}

/// `cluster_chunk_state` row — Raft-replicated chunk metadata
/// (Phase 16a, D-4). Keyed by `(tenant_id, chunk_id)` so cross-
/// tenant dedup doesn't leak refcounts (I-T1; round-2 fix).
///
/// Distinct from the local `chunk_meta` store in ADR-022 (a redb
/// table in rev-1, a fjall keyspace since rev-4):
/// that one maps `chunk_id → (device_id, offset, size, fragment_idx)`
/// for the on-disk layout. This one is cluster-wide replication
/// metadata.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClusterChunkStateEntry {
    /// Number of compositions referencing this chunk in this tenant.
    pub refcount: u64,
    /// Node IDs holding fragments for this chunk. Replication-N has
    /// N entries; EC X+Y has X+Y entries.
    pub placement: Vec<u64>,
    /// True when refcount reached 0 — the entry is held until the
    /// next compaction prunes it (preserves audit trail across
    /// concurrent reads in flight when the decrement applied).
    pub tombstoned: bool,
    /// Apply-time millisecond stamp from the Raft log index. Used
    /// by the orphan-fragment scrub to compute the 24h TTL
    /// (Risk #5 in the implementation plan).
    pub created_ms: u64,
    /// Phase 16d step 3: pre-encode ciphertext length. Lets the
    /// read path size the decoded output exactly under EC mode
    /// instead of relying on a trim-trailing-zeros heuristic.
    /// Defaults to 0 for entries created before 16d (round-trip
    /// safe via serde's default).
    #[serde(default)]
    pub original_len: u64,
    /// D28k: true once a drain has moved a slot of this placement
    /// (`RelocateChunkFragment`). Such rows feed the per-node
    /// `PlacementOverrides` index, since the placement no longer equals
    /// the computed one.
    #[serde(default)]
    pub relocated: bool,
}

type C = LogTypeConfig;

/// Serializable snapshot of a shard's delta state.
///
/// Encoded with **postcard** (node-internal format; pre-prod, no
/// compat shim — serde_json was 2-4× the bytes and the encode cost).
///
/// `cluster_chunk_state` and the parked decrements are not in this struct.
/// They travel in the [`SnapshotChunks`] section after the topology (#372),
/// which closes #220's restart gap.
/// PR-NOTE: `recent_incorporated` rides every snapshot — up to
/// `dedup_window_entries` (default 100k) entries of dedup state.
#[derive(Clone, Default, Serialize, Deserialize)]
struct ShardSnapshot {
    /// Number of deltas committed.
    delta_count: u64,
    /// Current tip sequence number.
    tip: u64,
    /// Whether in maintenance mode.
    maintenance: bool,
    /// Serialized deltas.
    deltas: Vec<SerializableDelta>,
    /// Serialized consumer watermarks.
    watermarks: Vec<(String, u64)>,
    /// Shard ID bytes (if set).
    shard_id: Option<[u8; 16]>,
    /// Tenant ID bytes (if set).
    tenant_id: Option<[u8; 16]>,
    /// ADR-047 PART 8 (Finding AA): log-index ancient-cutoff watermark. Any
    /// `IncorporateIntent` whose Raft log-index falls *below* this is
    /// refused-with-alarm (the SM increments
    /// `kiseki_log_dedup_ancient_refused_total` and logs `tracing::error!`).
    /// Persisted in snapshots so a freshly-installed follower honors the same
    /// cutoff.
    ancient_cutoff_log_index: u64,
    /// ADR-047 PART 8 — the bounded recent-incorporated-seqs window. One
    /// `RecentIncorporatedEntry` per applied `IncorporateIntent` *strictly above
    /// the ancient cutoff*, oldest at front. Pruned on push when the entry-cap
    /// or time-cap fires; eviction advances `ancient_cutoff_log_index`. The
    /// authoritative gate against duplicate apply for the recent window
    /// (multi-writer late-arrival / re-fan / replay).
    recent_incorporated: Vec<RecentIncorporatedEntry>,
}

/// The shard's consensus topology fields, written as a section appended
/// after the postcard-encoded [`ShardSnapshot`] (#373 item 2: the snapshot
/// carried none of them, so a follower installed from it kept defaults).
/// Appended rather than a new field so an image from before #373 still
/// decodes (no section: keep the follower's values), and a node not yet
/// upgraded still reads a new image (postcard ignores trailing bytes).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotTopology {
    range_start: [u8; 32],
    range_end: [u8; 32],
    /// [`crate::shard::ShardState::as_u8`].
    state: u8,
    max_delta_count: u64,
    max_byte_size: u64,
    inline_threshold_bytes: u64,
    inline_floor_bytes: u64,
    inline_ceiling_bytes: u64,
}

/// Decode a snapshot image: the [`ShardSnapshot`], then the topology
/// section if the image has one.
/// `(tenant, chunk)` as raw bytes, the key of the snapshot's chunk section.
type ChunkKeyBytes = ([u8; 16], [u8; 32]);

/// The shard's chunk accounting, a third section after [`SnapshotTopology`]
/// (#372). It was absent (the #220 restart gap): a follower installed from a
/// snapshot, or a node restarted from one, lost every refcount, placement and
/// parked decrement at or below the snapshot. Once snapshots persist (#372) a
/// restart always goes through one, so the gap would be hit on every restart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SnapshotChunks {
    rows: Vec<(ChunkKeyBytes, ClusterChunkStateEntry)>,
    pending_decrements: Vec<(ChunkKeyBytes, u64)>,
}

fn decode_snapshot(
    data: &[u8],
) -> io::Result<(
    ShardSnapshot,
    Option<SnapshotTopology>,
    Option<SnapshotChunks>,
)> {
    let bad = |e| io::Error::new(io::ErrorKind::InvalidData, e);
    let (snap, rest): (ShardSnapshot, &[u8]) = postcard::take_from_bytes(data).map_err(bad)?;
    if rest.is_empty() {
        return Ok((snap, None, None));
    }
    let (topology, rest): (SnapshotTopology, &[u8]) =
        postcard::take_from_bytes(rest).map_err(bad)?;
    let chunks = if rest.is_empty() {
        None
    } else {
        Some(postcard::from_bytes(rest).map_err(bad)?)
    };
    Ok((snap, Some(topology), chunks))
}

/// #372's durable snapshot file, shared with the audit group (D29a-i).
fn persist_snapshot(
    path: &std::path::Path,
    meta: &SnapshotMetaOf<C>,
    data: &[u8],
) -> io::Result<()> {
    kiseki_raft::snapshot_file::persist_snapshot::<C>(path, meta, data)
}

/// Read a snapshot written by [`persist_snapshot`]. `Ok(None)` when none.
fn load_snapshot(path: &std::path::Path) -> io::Result<Option<(SnapshotMetaOf<C>, Vec<u8>)>> {
    kiseki_raft::snapshot_file::load_snapshot::<C>(path)
}

/// One entry in the recent-incorporated window. Serializable so it survives
/// `ShardSnapshot` build/install. Triple `(log_index, perspective_seq,
/// apply_ms)` per the PART 8 spec — `log_index` for eviction-by-age coupling to
/// Raft progress, `perspective_seq` for O(log N) membership lookups in the
/// in-memory `HashSet` mirror, `apply_ms` for time-bound eviction.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct RecentIncorporatedEntry {
    /// The Raft log index of the `IncorporateIntent` apply that recorded this.
    log_index: u64,
    /// The committer-assigned perspective-seq the apply gate keys on.
    perspective_seq: HybridLogicalClock,
    /// Apply-time wall-clock (ms since Unix epoch) — drives the time-bound
    /// window eviction. Sourced from the SM apply-loop's clock read, not from
    /// the delta's HLC (the delta HLC is the log index, not a wall clock).
    apply_ms: u64,
}

/// Serializable form of a Delta for snapshots.
#[derive(Clone, Serialize, Deserialize)]
struct SerializableDelta {
    sequence: u64,
    shard_id: [u8; 16],
    tenant_id: [u8; 16],
    operation: u8,
    hashed_key: [u8; 32],
    tombstone: bool,
    chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
    payload_size: u32,
    has_inline_data: bool,
    /// `serde_bytes` gives postcard the length-prefix + memcpy fast
    /// path instead of per-byte seq dispatch (GH #194 pattern).
    #[serde(with = "serde_bytes")]
    ciphertext: Vec<u8>,
}

impl SerializableDelta {
    fn from_delta(d: &Delta) -> Self {
        Self {
            sequence: d.header.sequence.0,
            shard_id: *d.header.shard_id.0.as_bytes(),
            tenant_id: *d.header.tenant_id.0.as_bytes(),
            operation: op_to_u8(d.header.operation),
            hashed_key: d.header.hashed_key,
            tombstone: d.header.tombstone,
            chunk_refs: d.header.chunk_refs.clone(),
            payload_size: d.header.payload_size,
            has_inline_data: d.header.has_inline_data,
            ciphertext: d.payload.ciphertext.clone(),
        }
    }

    fn to_delta(&self) -> Delta {
        Delta {
            header: DeltaHeader {
                sequence: SequenceNumber(self.sequence),
                shard_id: ShardId(uuid::Uuid::from_bytes(self.shard_id)),
                tenant_id: OrgId(uuid::Uuid::from_bytes(self.tenant_id)),
                operation: u8_to_op(self.operation),
                timestamp: kiseki_common::time::DeltaTimestamp {
                    hlc: kiseki_common::time::HybridLogicalClock {
                        physical_ms: 0,
                        logical: 0,
                        node_id: kiseki_common::ids::NodeId(0),
                    },
                    wall: kiseki_common::time::WallTime {
                        millis_since_epoch: 0,
                        timezone: "UTC".into(),
                    },
                    quality: kiseki_common::time::ClockQuality::Ntp,
                },
                hashed_key: self.hashed_key,
                tombstone: self.tombstone,
                chunk_refs: self.chunk_refs.clone(),
                payload_size: self.payload_size,
                has_inline_data: self.has_inline_data,
            },
            payload: DeltaPayload {
                ciphertext: self.ciphertext.clone(),
                auth_tag: Vec::new(),
                nonce: Vec::new(),
                system_epoch: None,
                tenant_epoch: None,
                tenant_wrapped_material: Vec::new(),
            },
        }
    }
}

fn op_to_u8(op: OperationType) -> u8 {
    match op {
        OperationType::Create => 0,
        OperationType::Update => 1,
        OperationType::Delete => 2,
        OperationType::Rename => 3,
        OperationType::SetAttribute => 4,
        OperationType::Finalize => 5,
        OperationType::NamespaceCreate => 6,
        OperationType::MigrateChunkLocations => 7,
    }
}

fn u8_to_op(v: u8) -> OperationType {
    match v {
        0 => OperationType::Create,
        1 => OperationType::Update,
        2 => OperationType::Delete,
        3 => OperationType::Rename,
        4 => OperationType::SetAttribute,
        5 => OperationType::Finalize,
        6 => OperationType::NamespaceCreate,
        _ => OperationType::MigrateChunkLocations,
    }
}

/// Inner state for the shard state machine.
pub struct ShardSmInner {
    pub(crate) delta_count: u64,
    pub(crate) tip: u64,
    pub(crate) maintenance: bool,
    pub(crate) deltas: Vec<Delta>,
    pub(crate) watermarks: ConsumerWatermarks,
    pub(crate) shard_id: ShardId,
    pub(crate) tenant_id: OrgId,
    last_applied_log: Option<LogIdOf<C>>,
    last_membership: StoredMembershipOf<C>,
    /// Inline content store for small files (ADR-030, I-SF5).
    /// When set, inline payloads are offloaded to this store on apply
    /// and cleared from in-memory deltas.
    pub(crate) inline_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    /// D28k: the node's relocated-placement index, fed on apply.
    pub(crate) placement_overrides:
        Option<Arc<kiseki_common::placement_overrides::PlacementOverrides>>,
    /// `cluster_chunk_state` table (Phase 16a, D-4).
    /// Raft-replicated chunk metadata keyed by `(tenant, chunk_id)`.
    /// See `ClusterChunkStateEntry` doc for the contract.
    pub cluster_chunk_state: HashMap<(OrgId, ChunkId), ClusterChunkStateEntry>,
    /// Inclusive lower bound of the shard's hashed-key range
    /// (ADR-033 §4). Mutated through `LogCommand::UpdateShardRange`
    /// so every replica converges on the same range.
    pub(crate) range_start: [u8; 32],
    /// Exclusive upper bound of the shard's hashed-key range.
    pub(crate) range_end: [u8; 32],
    /// Shard lifecycle state (ADR-033 §3 / ADR-034). Mutated through
    /// `LogCommand::SetShardState`. `maintenance` (above) is the
    /// distinct W4 maintenance-mode flag — both can be set
    /// independently; the merged report in `shard_health` prefers
    /// `Maintenance` over the lifecycle state when the W4 flag is on.
    pub(crate) state: crate::shard::ShardState,
    /// Shard `ShardConfig` (delta + byte ceilings, inline
    /// thresholds). Mutated through `LogCommand::SetShardConfig`.
    /// The Raft-replicated copy makes auto-split triggers consistent
    /// across replicas (otherwise nodes disagree on when a shard
    /// crosses the I-L6 ceiling).
    pub(crate) config: crate::shard::ShardConfig,
    /// ADR-047 PART 8 (Finding AA): log-index ancient-cutoff watermark. An
    /// `IncorporateIntent` whose Raft log_index is *strictly below* this
    /// value is refused-with-alarm — never silently dropped. Advanced when
    /// the recent-incorporated window evicts its oldest entry.
    pub(crate) ancient_cutoff_log_index: u64,
    /// ADR-047 PART 8 — the recent-incorporated window itself, oldest at the
    /// front. One entry per applied `IncorporateIntent` strictly above the
    /// ancient cutoff. Bounded by `dedup_window_entries` and `dedup_window_ms`
    /// (whichever fires first); on eviction the front entry's log_index + 1
    /// becomes the new ancient cutoff.
    pub(crate) recent_incorporated: VecDeque<RecentIncorporatedEntry>,
    /// Mirror of the perspective-seq set in `recent_incorporated`, for O(1)
    /// membership checks in the apply gate. Kept strictly in sync with the
    /// deque: every push_back inserts here, every pop_front removes here.
    /// Rebuilt from the deque in `install_snapshot`.
    pub(crate) recent_incorporated_seqs: HashSet<HybridLogicalClock>,
    /// Per-shard cap on `recent_incorporated.len()`. Snapshot at SM
    /// construction so a deployment-time env-var change picks up on restart;
    /// not replicated (the cap is a local-policy knob, not consensus state).
    pub(crate) dedup_window_entries: usize,
    /// Per-shard cap on `apply_ms` age (ms) before the front entry evicts.
    pub(crate) dedup_window_ms: u64,
    /// GH #241 — decrements parked because `cluster_chunk_state` lacks the
    /// row. ADR-047 async-ack made this ordering COMMON: an S3 PUT fast-acks
    /// once its intent is quorum-durable, but the `cluster_chunk_state` row
    /// is only created when the committer incorporates the Create intent
    /// (~one `COMMITTER_INTERVAL` later). A DELETE inside that window
    /// commits its `DecrementChunkRefcount` BEFORE the row exists; dropping
    /// it (the pre-#241 behavior) leaked the refcount permanently — the row
    /// then materialized at refcount 1 with nothing ever decrementing it,
    /// so the chunk never tombstoned and GC never fired
    /// (chunk-storage.feature:141, bdd run 27316155103).
    ///
    /// Parked decrements drain inside `apply_chunk_refs` when the row is
    /// created, in the same apply step — every replica applies the same
    /// command sequence, so the map (and the drain) is deterministic
    /// replicated state. Bounded by [`PENDING_CHUNK_DECREMENTS_CAP`]; at
    /// the cap a new park degrades to the historical drop-with-ERROR.
    /// Carried, with `cluster_chunk_state`, in the snapshot's
    /// [`SnapshotChunks`] section (#372).
    pub(crate) pending_chunk_decrements: HashMap<(OrgId, ChunkId), u64>,
}

/// Upper bound on distinct parked-decrement keys (GH #241). A parked entry
/// is ~56 bytes; the legitimate population is "DELETEs racing their PUT's
/// create incorporation" — committer-drain-window sized, near zero at rest.
/// Hitting the cap means a bookkeeping anomaly is parking decrements for
/// rows that will never be created; refusing to park degrades exactly to
/// the pre-#241 drop semantics (ERROR-logged), never worse.
const PENDING_CHUNK_DECREMENTS_CAP: usize = 65_536;

impl ShardSmInner {
    /// The state writes are admitted against and health reports: the W4
    /// maintenance flag overrides the lifecycle state.
    #[must_use]
    pub(crate) fn effective_state(&self) -> crate::shard::ShardState {
        if self.maintenance {
            crate::shard::ShardState::Maintenance
        } else {
            self.state
        }
    }

    /// `Some(Refused)` when the shard does not admit writes (I-O6, through
    /// the proven kernel). Checked at the top of every delta-writing arm
    /// (`AppendDelta`, `ChunkAndDelta`, `IncorporateIntent` and
    /// `IncorporateIntents`), before any mutation, so the leader's advisory precheck is backed by a
    /// deterministic refusal on every replica (adversary review of #470,
    /// F2b).
    fn write_refusal(&self) -> Option<LogResponse> {
        let state = self.effective_state();
        (!state.accepts_writes()).then(|| LogResponse::Refused(state.as_u8()))
    }

    pub(crate) fn new(shard_id: ShardId, tenant_id: OrgId) -> Self {
        Self {
            delta_count: 0,
            tip: 0,
            maintenance: false,
            deltas: Vec::new(),
            watermarks: ConsumerWatermarks::new(),
            shard_id,
            tenant_id,
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
            inline_store: None,
            placement_overrides: None,
            cluster_chunk_state: HashMap::new(),
            // Default range covers the full 256-bit key space — a
            // single-shard cluster owns everything until split.
            range_start: [0u8; 32],
            range_end: [0xFFu8; 32],
            state: crate::shard::ShardState::Healthy,
            config: crate::shard::ShardConfig::default(),
            ancient_cutoff_log_index: 0,
            recent_incorporated: VecDeque::new(),
            recent_incorporated_seqs: HashSet::new(),
            dedup_window_entries: dedup_window_entries(),
            dedup_window_ms: dedup_window_ms(),
            pending_chunk_decrements: HashMap::new(),
        }
    }

    /// Construct with explicit dedup-window bounds (test-only constructor).
    /// Production picks bounds from env vars in [`Self::new`].
    #[cfg(test)]
    pub(crate) fn new_with_bounds(
        shard_id: ShardId,
        tenant_id: OrgId,
        window_entries: usize,
        window_ms: u64,
    ) -> Self {
        let mut s = Self::new(shard_id, tenant_id);
        s.dedup_window_entries = window_entries.max(1);
        s.dedup_window_ms = window_ms.max(1);
        s
    }

    /// O(1) membership check used by the SM apply gate.
    pub(crate) fn dedup_contains(&self, seq: &HybridLogicalClock) -> bool {
        self.recent_incorporated_seqs.contains(seq)
    }

    /// Snapshot the perspective-seqs currently in the recent-incorporated set
    /// — read by the supervisor's per-intent self-prune so it removes only the
    /// intents that are *replicated and applied on this node* (PART 8 §T).
    pub(crate) fn recent_incorporated_snapshot(&self) -> HashSet<HybridLogicalClock> {
        self.recent_incorporated_seqs.clone()
    }

    /// PART 8 §1 — push a newly-incorporated entry into the recent window and
    /// evict the front under the hybrid bound (entries OR time, whichever
    /// fires). Advances `ancient_cutoff_log_index` to `evicted.log_index + 1`
    /// so the next ancient check correctly sees `log_idx < cutoff` for the
    /// just-evicted region.
    ///
    /// `now_ms` is the apply-time wall-clock (ms since Unix epoch); pulled
    /// from `SystemTime::now()` at the apply site for production, supplied by
    /// the test driver in unit tests.
    fn push_recent_and_evict(
        &mut self,
        log_index: u64,
        perspective_seq: HybridLogicalClock,
        now_ms: u64,
    ) {
        self.recent_incorporated.push_back(RecentIncorporatedEntry {
            log_index,
            perspective_seq,
            apply_ms: now_ms,
        });
        self.recent_incorporated_seqs.insert(perspective_seq);

        // Evict from the front while EITHER cap is exceeded. Each eviction
        // pushes the ancient cutoff forward to the evicted entry's
        // log_index + 1, so an ancient intent at that index reads as
        // strictly-below-cutoff on the next gate check.
        loop {
            let evict = if self.recent_incorporated.len() > self.dedup_window_entries {
                true
            } else if let Some(front) = self.recent_incorporated.front() {
                now_ms.saturating_sub(front.apply_ms) > self.dedup_window_ms
            } else {
                false
            };
            if !evict {
                break;
            }
            // Both length and front existence are checked above so the pop
            // can never return None — but use `if let` for clippy hygiene.
            if let Some(front) = self.recent_incorporated.pop_front() {
                self.recent_incorporated_seqs.remove(&front.perspective_seq);
                // Cutoff is exclusive — anything at-or-below the evicted index
                // is now ancient.
                self.ancient_cutoff_log_index = self
                    .ancient_cutoff_log_index
                    .max(front.log_index.saturating_add(1));
            } else {
                break;
            }
        }
    }

    /// PART 8 §1 — apply one `IncorporateItem` (single or batch element).
    /// Returns the assigned tip (the SM's monotonic `tip` after a successful
    /// append, or the unchanged tip on duplicate/refuse — the SOLE truthful
    /// `Appended` shape, matching the prior `IncorporateIntent` contract).
    ///
    /// The apply order is (atomically in a single SM-lock holding):
    ///   1. duplicate check via recent_incorporated_seqs (skip if hit),
    ///   2. ancient cutoff check (refuse-with-alarm if log_idx < cutoff),
    ///   3. atomic chunk-meta + delta append (same body as ChunkAndDelta),
    ///   4. recent_incorporated push + evict-and-advance-cutoff.
    ///
    /// Inline payloads are NOT written here — they accumulate in
    /// `inline_batch` (payloads borrowed from the command, zero
    /// copies) so the caller commits ONE `put_many` per applied Raft
    /// entry regardless of item count (#212).
    fn apply_one_incorporate<'a>(
        &mut self,
        item: &'a IncorporateItem,
        log_index: u64,
        now_ms: u64,
        inline_batch: &mut Vec<([u8; 32], &'a [u8])>,
    ) -> u64 {
        // #373 item 1: the window's clock is derived from replicated state
        // only — the committer-assigned HLC of this intent, never earlier
        // than the newest entry already in the window — so every replica
        // evicts identically. `now_ms` is 0 in production; tests may pass a
        // larger value to drive time eviction.
        let window_now = now_ms
            .max(item.perspective_seq.physical_ms)
            .max(self.recent_incorporated.back().map_or(0, |e| e.apply_ms));
        // (1) Duplicate gate — seq already in the recent window. No-op,
        // return the unchanged tip (matches the pre-PART-8 `Appended(tip)`
        // contract for replay/duplicate).
        // ADR-047 hot-path timer (sm.recent_dedup) — HashSet::contains
        // on the seq set, sub-µs but fires on every apply.
        let is_dup = kiseki_tracing::hot_span!("sm.recent_dedup", {
            self.dedup_contains(&item.perspective_seq)
        });
        if is_dup {
            return self.tip;
        }
        // (2) Ancient gate — log_index below the cutoff is suspicious; record
        // the alarm + log and refuse. This catches a long-partition recovery
        // delivering a re-gathered intent whose log-index window has rolled
        // off, per Finding AA.
        // ADR-047 hot-path timer (sm.ancient_check) — single u64
        // compare; histogram exists so a future refuse-with-alarm
        // path that fans expensive logging is observable.
        let is_ancient = kiseki_tracing::hot_span!("sm.ancient_check", {
            log_index < self.ancient_cutoff_log_index
        });
        if is_ancient {
            dedup_ancient_refused_counter()
                .with_label_values(&[&self.shard_id.0.to_string()])
                .inc();
            tracing::error!(
                shard = %self.shard_id.0,
                seq = ?item.perspective_seq,
                log_index,
                cutoff = self.ancient_cutoff_log_index,
                "intent below ancient cutoff — refused (PART 8 Finding AA)",
            );
            return self.tip;
        }
        // (3) Real apply — chunk_meta + delta, atomic in this SM lock.
        // ADR-047 hot-path timer (sm.apply_new_chunks) — chunk_meta
        // table updates (one row per new chunk).
        kiseki_tracing::hot_span!("sm.apply_new_chunks", {
            self.apply_chunk_refs(
                &item.tenant_id_bytes,
                item.operation,
                &item.chunk_refs,
                &item.new_chunks,
                log_index,
            );
        });
        // #129: inline small-file payloads write to the local
        // InlineStore keyed by chunk_id (ADR-030 §2 canonical key).
        // Same as the ChunkAndDelta apply branch above — every
        // replica that applies this intent gets the bytes locally
        // so the gateway read path on ANY node finds them via
        // small_store.get(&chunk_id.0). Accumulated, not written —
        // the per-entry `put_many` happens in `apply_command_at`
        // (#212: one durable commit per applied Raft entry).
        if !item.inline_payloads.is_empty() && self.inline_store.is_some() {
            inline_batch.extend(
                item.inline_payloads
                    .iter()
                    .map(|entry| (entry.chunk_id, entry.payload.as_slice())),
            );
        }
        // ADR-047 hot-path timer (sm.append_delta_inner) — THE
        // per-apply cost: tip bump + delta append + (optional)
        // inline offload. Per the escalation this is one of the
        // candidates for the unattributed budget tail.
        let tip = kiseki_tracing::hot_span!("sm.append_delta_inner", {
            self.append_delta_inner(
                &item.tenant_id_bytes,
                item.operation,
                &item.hashed_key,
                &item.chunk_refs,
                &item.payload,
                item.has_inline_data,
                log_index,
                inline_batch,
            )
        });
        // (4) Record + evict — same apply block, so a follower applying this
        // same entry independently arrives at the same set state.
        // ADR-047 hot-path timer (sm.push_recent) — recent set push
        // + cutoff advance + evict. Dedup-window-size dependent.
        kiseki_tracing::hot_span!("sm.push_recent", {
            self.push_recent_and_evict(log_index, item.perspective_seq, window_now);
        });
        tip
    }

    /// D28k: apply `RelocateChunkFragment`. Returns whether the slot moved.
    /// Refused (no change) when the row is missing or tombstoned, the slot
    /// is out of range, `from` is not at `slot`, or `to` already holds
    /// another slot.
    fn relocate_chunk_fragment(
        &mut self,
        key: (OrgId, ChunkId),
        slot: u32,
        from: u64,
        to: u64,
    ) -> bool {
        let Some(entry) = self.cluster_chunk_state.get_mut(&key) else {
            return false;
        };
        let Ok(i) = usize::try_from(slot) else {
            return false;
        };
        if entry.tombstoned
            || entry.placement.get(i) != Some(&from)
            || entry.placement.contains(&to)
        {
            return false;
        }
        entry.placement[i] = to;
        entry.relocated = true;
        if let Some(o) = &self.placement_overrides {
            o.set(key.1, entry.placement.clone());
        }
        true
    }

    /// D28k: attach the node's relocated-placement index and backfill it
    /// from rows relocated before it was attached (log replay at boot).
    pub(crate) fn attach_placement_overrides(
        &mut self,
        overrides: Arc<kiseki_common::placement_overrides::PlacementOverrides>,
    ) {
        for ((_, chunk), e) in &self.cluster_chunk_state {
            if e.relocated {
                overrides.set(*chunk, e.placement.clone());
            }
        }
        self.placement_overrides = Some(overrides);
    }

    /// Set the inline store for small-file content offload.
    #[allow(dead_code)]
    pub(crate) fn with_inline_store(
        mut self,
        store: Arc<dyn kiseki_common::inline_store::InlineStore>,
    ) -> Self {
        self.inline_store = Some(store);
        self
    }

    #[allow(clippy::too_many_arguments)] // mirrors delta-args structure on the wire
    fn append_delta_inner<'a>(
        &mut self,
        tenant_id_bytes: &[u8; 16],
        operation: u8,
        hashed_key: &[u8; 32],
        chunk_refs: &[kiseki_common::ids::ChunkRef],
        payload: &'a [u8],
        has_inline_data: bool,
        log_index: u64,
        inline_batch: &mut Vec<([u8; 32], &'a [u8])>,
    ) -> u64 {
        // I-L3: the proven next sequence; an apply only appends above the tip.
        self.tip = crate::shard_kernel::next_delta_sequence(self.tip);
        self.delta_count += 1;
        let next_seq = SequenceNumber(self.tip);

        #[allow(clippy::cast_possible_truncation)]
        let payload_size = payload.len() as u32;

        let op = u8_to_op(operation);

        let timestamp = kiseki_common::time::DeltaTimestamp {
            hlc: kiseki_common::time::HybridLogicalClock {
                physical_ms: log_index,
                logical: 0,
                node_id: kiseki_common::ids::NodeId(0),
            },
            wall: kiseki_common::time::WallTime {
                millis_since_epoch: log_index,
                timezone: "UTC".into(),
            },
            quality: kiseki_common::time::ClockQuality::Ntp,
        };

        // Offload inline content to the store if available (I-SF5).
        // Canonical key derivation (`derive_inline_key`): two deltas
        // with the same hashed_key but different sequences produce
        // different inline keys. The payload is accumulated into the
        // per-entry batch — committed by `apply_command_at` in ONE
        // `put_many` per applied Raft entry (#212). Clearing semantics
        // match the old per-delta `store.put` whose Result was
        // discarded: ciphertext is cleared regardless of put outcome.
        let ciphertext = if has_inline_data && self.inline_store.is_some() {
            inline_batch.push((derive_inline_key(hashed_key, self.tip), payload));
            Vec::new()
        } else {
            payload.to_vec()
        };

        let delta = Delta {
            header: DeltaHeader {
                sequence: next_seq,
                shard_id: self.shard_id,
                tenant_id: OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes)),
                operation: op,
                timestamp,
                hashed_key: *hashed_key,
                tombstone: operation == 2,
                chunk_refs: chunk_refs.to_vec(),
                payload_size,
                has_inline_data,
            },
            payload: DeltaPayload {
                ciphertext,
                auth_tag: Vec::new(),
                nonce: Vec::new(),
                system_epoch: None,
                tenant_epoch: None,
                tenant_wrapped_material: Vec::new(),
            },
        };

        self.deltas.push(delta);
        self.tip
    }

    /// Apply one delta's `cluster_chunk_state` mutations, before the
    /// delta itself is appended (D-4 atomicity).
    ///
    /// I-C2 (GH #343): a Create delta adds one reference per entry in
    /// its `chunk_refs`, duplicates included — the delete side
    /// decrements once per entry of the composition's chunk list, so
    /// the two must count alike. A row this delta seeds (via
    /// `new_chunks`) starts at its occurrence count; a row that already
    /// exists gains it. Whether the gateway put a chunk in `new_chunks`
    /// is its node-local `was_new` bit, so a dedup hit (no `new_chunks`,
    /// plain `AppendDelta`) and a concurrent first write on another
    /// node (`new_chunks` for a row that now exists) are both just
    /// references here. Only `Create` counts: no other operation is
    /// emitted with new references. A chunk with no row that this
    /// delta does not seed (an inline payload) has nothing to count.
    ///
    /// GH #241: a freshly-created row immediately absorbs any parked
    /// decrements (a DELETE whose `DecrementChunkRefcount` applied
    /// before this create — the common ordering under ADR-047
    /// async-ack). Parked decrements covering every reference drive
    /// the row straight to refcount 0 + tombstoned, in this same apply
    /// step, so every replica converges identically and the GC scrub
    /// gets its signal.
    fn apply_chunk_refs(
        &mut self,
        tenant_id_bytes: &[u8; 16],
        operation: u8,
        chunk_refs: &[kiseki_common::ids::ChunkRef],
        new_chunks: &[NewChunkMeta],
        log_index: u64,
    ) {
        let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
        let mut references: std::collections::BTreeMap<[u8; 32], u64> =
            std::collections::BTreeMap::new();
        if u8_to_op(operation) == crate::delta::OperationType::Create {
            for c in chunk_refs {
                *references.entry(c.chunk_id.0).or_insert(0) += 1;
            }
        }
        for nc in new_chunks {
            let key = (tenant, ChunkId(nc.chunk_id));
            if self.cluster_chunk_state.contains_key(&key) {
                // Existing row: keep its placement; its references are
                // added below. No parked decrement can exist for a
                // present key (parks only accumulate while the key is
                // absent and drain the moment it is created).
                continue;
            }
            let seeded = references.remove(&nc.chunk_id).unwrap_or(1).max(1);
            let parked = self.pending_chunk_decrements.remove(&key).unwrap_or(0);
            let refcount = seeded.saturating_sub(parked);
            let tombstoned = crate::shard_kernel::chunk_tombstones(refcount);
            if tombstoned {
                tracing::info!(
                    shard = %self.shard_id.0,
                    tenant = %tenant.0,
                    chunk_id = ?nc.chunk_id,
                    parked,
                    "cluster_chunk_state row created with parked decrement(s) \
                     drained — tombstoned at birth (GH #241 delete-before-create)",
                );
            }
            self.cluster_chunk_state.insert(
                key,
                ClusterChunkStateEntry {
                    refcount,
                    placement: nc.placement.clone(),
                    tombstoned,
                    created_ms: log_index,
                    original_len: nc.original_len,
                    relocated: false,
                },
            );
        }
        for (chunk_id, n) in references {
            let key = (tenant, ChunkId(chunk_id));
            if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                entry.refcount = entry.refcount.saturating_add(n);
                if entry.tombstoned {
                    // Same revival `IncrementChunkRefcount` performs. The
                    // tombstone may already have fanned out
                    // `DeleteFragment`, so this reference can be to
                    // reclaimed bytes: a race GH #343 does not close.
                    tracing::warn!(
                        shard = %self.shard_id.0,
                        tenant = %tenant.0,
                        chunk_id = ?chunk_id,
                        "Create references a tombstoned chunk — row revived; \
                         its fragments may already be reclaimed (I-C2)",
                    );
                    entry.tombstoned = false;
                }
            }
        }
    }

    /// Commit one applied Raft entry's accumulated inline payloads in
    /// a SINGLE `put_many` (#212) — a durable backend (fjall) amortises
    /// one journal commit across the batch instead of N. On error,
    /// retry once item-by-item with per-item warns: a single bad
    /// payload keeps the pre-#212 per-item blast radius on the cold
    /// path instead of failing the whole entry's offload.
    fn flush_inline_batch(&self, batch: &[([u8; 32], &[u8])]) {
        if batch.is_empty() {
            return;
        }
        let Some(ref store) = self.inline_store else {
            return;
        };
        let items: Vec<(&[u8; 32], &[u8])> = batch.iter().map(|(k, p)| (k, *p)).collect();
        if let Err(e) = store.put_many(&items) {
            tracing::warn!(
                count = batch.len(),
                error = %e,
                "sm.apply: inline_store.put_many failed; retrying per-item",
            );
            for (key, payload) in batch {
                if let Err(e) = store.put(key, payload) {
                    tracing::warn!(
                        key = ?key,
                        error = %e,
                        "sm.apply: inline_store.put retry failed; read path falls back to chunk tier",
                    );
                }
            }
        }
    }

    /// Drop deltas below the consumer GC boundary (I-L4) and delete
    /// their offloaded inline payloads (I-SF6). Runs on every applied
    /// `AdvanceWatermark` — the command is Raft-replicated and the
    /// watermark state is part of the SM, so every replica computes
    /// the same boundary and drains the same prefix (deterministic).
    /// `gc_boundary() == None` (no consumers registered) is a no-op:
    /// an un-consumed shard never prunes.
    ///
    /// `delta_count` is intentionally NOT decremented — it is the
    /// cumulative committed count (split-trigger input), matching the
    /// existing `truncate_log` semantics.
    fn prune_deltas_below_gc_boundary(&mut self) {
        let Some(boundary) = self.watermarks.gc_boundary() else {
            return;
        };
        // `deltas` is sorted ascending by sequence (tip += 1, push).
        let cut = self
            .deltas
            .partition_point(|d| d.header.sequence < boundary);
        if cut == 0 {
            return;
        }
        if let Some(ref store) = self.inline_store {
            // #226 100k attempt — ONE batched backend commit for the
            // whole prune. The per-entry `delete` loop paid one
            // journal commit PER inline delta inside this apply-lock
            // critical section: ~100k+ serialized commits per advance
            // at 23k PUT/s, stalling every apply (and everything else
            // behind the SM mutex) for seconds — the measured
            // with-volume throughput decay. Best-effort either way: a
            // leaked inline entry is recoverable (scrub), a stalled
            // prune isn't.
            let keys: Vec<[u8; 32]> = self.deltas[..cut]
                .iter()
                .filter(|d| d.header.has_inline_data)
                .map(|d| derive_inline_key(&d.header.hashed_key, d.header.sequence.0))
                .collect();
            if !keys.is_empty() {
                if let Err(e) = store.delete_many(&keys) {
                    // One failed batch now leaks the WHOLE range
                    // (adversary finding 4) — loud, so scrub debt is
                    // visible instead of silent.
                    tracing::warn!(
                        leaked = keys.len(),
                        error = %e,
                        "inline-offload prune batch failed — entries leak until scrub",
                    );
                }
            }
        }
        self.deltas.drain(..cut);
    }

    /// Serialize the SM image for snapshot transfer / install.
    ///
    /// Single source of truth for BOTH snapshot paths
    /// (`build_snapshot` and `get_current_snapshot`): inline-offloaded
    /// deltas are read back from the store (I-SF5) so the snapshot
    /// carries full payloads — a follower installed via either path
    /// gets identical bytes. (Pre-unification, `get_current_snapshot`
    /// skipped the readback and shipped empty ciphertexts.)
    ///
    /// Postcard-encoded; if the result exceeds [`snapshot_size_cap`]
    /// we log + count but STILL return it (GH #220 — loud, not
    /// wedged: refusing would block log purge and local recovery,
    /// while only the cross-node transfer is actually doomed).
    fn snapshot_bytes(&self) -> io::Result<Vec<u8>> {
        let deltas: Vec<SerializableDelta> = self
            .deltas
            .iter()
            .map(|d| {
                let mut sd = SerializableDelta::from_delta(d);
                if d.header.has_inline_data && sd.ciphertext.is_empty() {
                    if let Some(ref store) = self.inline_store {
                        let key = derive_inline_key(&d.header.hashed_key, d.header.sequence.0);
                        if let Ok(Some(data)) = store.get(&key) {
                            sd.ciphertext = data;
                        }
                    }
                }
                sd
            })
            .collect();
        let snap = ShardSnapshot {
            delta_count: self.delta_count,
            tip: self.tip,
            maintenance: self.maintenance,
            deltas,
            watermarks: self.watermarks.as_vec(),
            shard_id: Some(*self.shard_id.0.as_bytes()),
            tenant_id: Some(*self.tenant_id.0.as_bytes()),
            ancient_cutoff_log_index: self.ancient_cutoff_log_index,
            recent_incorporated: self.recent_incorporated.iter().copied().collect(),
        };
        let topology = SnapshotTopology {
            range_start: self.range_start,
            range_end: self.range_end,
            state: self.state.as_u8(),
            max_delta_count: self.config.max_delta_count,
            max_byte_size: self.config.max_byte_size,
            inline_threshold_bytes: self.config.inline_threshold_bytes,
            inline_floor_bytes: self.config.inline_floor_bytes,
            inline_ceiling_bytes: self.config.inline_ceiling_bytes,
        };
        let key = |(t, c): &(OrgId, ChunkId)| (*t.0.as_bytes(), c.0);
        let mut rows: Vec<_> = self
            .cluster_chunk_state
            .iter()
            .map(|(k, v)| (key(k), v.clone()))
            .collect();
        rows.sort_by_key(|r| r.0);
        let mut pending_decrements: Vec<_> = self
            .pending_chunk_decrements
            .iter()
            .map(|(k, n)| (key(k), *n))
            .collect();
        pending_decrements.sort_by_key(|r| r.0);
        let chunks = SnapshotChunks {
            rows,
            pending_decrements,
        };
        let mut data = postcard::to_stdvec(&snap).map_err(io::Error::other)?;
        data.extend(postcard::to_stdvec(&topology).map_err(io::Error::other)?);
        data.extend(postcard::to_stdvec(&chunks).map_err(io::Error::other)?);
        if data.len() > snapshot_size_cap() {
            snapshot_over_cap_counter()
                .with_label_values(&[&self.shard_id.0.to_string()])
                .inc();
            tracing::error!(
                shard = %self.shard_id.0,
                size = data.len(),
                cap = snapshot_size_cap(),
                "shard snapshot exceeds Raft RPC frame budget — cross-node \
                 snapshot install WILL fail; split the shard (GH #220)",
            );
        }
        Ok(data)
    }

    #[allow(clippy::too_many_lines)] // Big match per LogCommand variant
    pub(crate) fn apply_command(&mut self, cmd: &LogCommand, log_index: u64) -> LogResponse {
        // #373 item 1: no wall clock in apply. The window's clock is the
        // replicated intents' own HLC time (see `apply_one_incorporate`).
        self.apply_command_at(cmd, log_index, 0)
    }

    /// Same as [`Self::apply_command`] but with an explicit `now_ms` (the
    /// apply-time wall-clock for the dedup time-bound). Production calls
    /// [`Self::apply_command`] (reads `SystemTime::now`); tests call this
    /// directly so the time-bound eviction is deterministic.
    #[allow(clippy::too_many_lines)]
    pub(crate) fn apply_command_at(
        &mut self,
        cmd: &LogCommand,
        log_index: u64,
        now_ms: u64,
    ) -> LogResponse {
        match cmd {
            LogCommand::AppendDelta {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
            } => {
                if let Some(refused) = self.write_refusal() {
                    return refused;
                }
                // A dedup-hit write lands here (its chunk was not new on
                // the gateway's node): its references still count (#343).
                self.apply_chunk_refs(tenant_id_bytes, *operation, chunk_refs, &[], log_index);
                let mut inline_batch = Vec::new();
                let tip = self.append_delta_inner(
                    tenant_id_bytes,
                    *operation,
                    hashed_key,
                    chunk_refs,
                    payload,
                    *has_inline_data,
                    log_index,
                    &mut inline_batch,
                );
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(tip)
            }
            LogCommand::ChunkAndDelta {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
                new_chunks,
                inline_payloads,
            } => {
                if let Some(refused) = self.write_refusal() {
                    return refused;
                }
                // Atomic per D-4 round 2: chunk_meta entries are
                // created BEFORE the delta is appended so a reader
                // observing the delta after this apply step always
                // finds the corresponding cluster_chunk_state.
                self.apply_chunk_refs(
                    tenant_id_bytes,
                    *operation,
                    chunk_refs,
                    new_chunks,
                    log_index,
                );
                // #129: inline small-file payloads land in the local
                // inline store keyed by chunk_id (ADR-030 §2 canonical
                // key) on every replica, so the gateway read path on
                // ANY node finds the bytes via
                // `small_store.get(&chunk_id.0)`. Accumulated here,
                // committed in ONE `put_many` per entry below (#212).
                let mut inline_batch = Vec::new();
                if !inline_payloads.is_empty() && self.inline_store.is_some() {
                    inline_batch.extend(
                        inline_payloads
                            .iter()
                            .map(|entry| (entry.chunk_id, entry.payload.as_slice())),
                    );
                }
                let tip = self.append_delta_inner(
                    tenant_id_bytes,
                    *operation,
                    hashed_key,
                    chunk_refs,
                    payload,
                    *has_inline_data,
                    log_index,
                    &mut inline_batch,
                );
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(tip)
            }
            // ADR-047 PART 8 — an async-committed intent. Two complementary
            // gates run inside the same `apply` lock:
            //   (1) **Recent set:** if `perspective_seq` is already in the
            //       bounded recent-incorporated set, SKIP (idempotent on
            //       re-fan / replay / recovery re-gather).
            //   (2) **Ancient cutoff:** if this entry's log_index is *strictly
            //       below* `ancient_cutoff_log_index`, REFUSE-with-alarm
            //       (`kiseki_log_dedup_ancient_refused_total` + tracing::error!)
            //       — catches a long-partition recovery delivering an intent
            //       whose dedup window has rolled off (Finding AA).
            // Otherwise: atomic chunk_meta + delta append, then push the seq
            // into the recent window and evict-and-advance-cutoff under the
            // hybrid bound (Finding Q). Atomicity (PART 8 §P) is preserved
            // because both the delta append and the set update happen in this
            // single apply-lock-held block.
            LogCommand::IncorporateIntent {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
                new_chunks,
                perspective_seq,
                inline_payloads,
            } => {
                if let Some(refused) = self.write_refusal() {
                    return refused;
                }
                let item = IncorporateItem {
                    tenant_id_bytes: *tenant_id_bytes,
                    operation: *operation,
                    hashed_key: *hashed_key,
                    chunk_refs: chunk_refs.clone(),
                    payload: payload.clone(),
                    has_inline_data: *has_inline_data,
                    new_chunks: new_chunks.clone(),
                    perspective_seq: *perspective_seq,
                    inline_payloads: inline_payloads.clone(),
                };
                let mut inline_batch = Vec::new();
                let tip = self.apply_one_incorporate(&item, log_index, now_ms, &mut inline_batch);
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(tip)
            }
            // PART 8 §U — the batched variant. Each item runs through the
            // same per-item gate as the single variant (`apply_one_incorporate`);
            // the supervisor caps each drain pass at 1 000 items so a single
            // Raft round absorbs at most 1 000 intents. Returns the final tip
            // (post-batch), matching the single-variant shape.
            LogCommand::IncorporateIntents { items } => {
                if let Some(refused) = self.write_refusal() {
                    return refused;
                }
                let mut last_tip = self.tip;
                // ONE inline-store commit for the whole entry (#212):
                // each item accumulates its payloads (borrowed from
                // `cmd`, zero copies); `flush_inline_batch` issues a
                // single `put_many` after the last item.
                let mut inline_batch = Vec::new();
                for item in items {
                    last_tip =
                        self.apply_one_incorporate(item, log_index, now_ms, &mut inline_batch);
                }
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(last_tip)
            }
            LogCommand::IncrementChunkRefcount {
                tenant_id_bytes,
                chunk_id,
            } => {
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                    entry.refcount = entry.refcount.saturating_add(1);
                    // A new reference revives a tombstoned entry —
                    // unusual (would mean concurrent decrement +
                    // re-create) but defensible.
                    entry.tombstoned = false;
                }
                LogResponse::Ok
            }
            LogCommand::RelocateChunkFragment {
                tenant_id_bytes,
                chunk_id,
                slot,
                from,
                to,
            } => {
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                LogResponse::DecrementOutcome(self.relocate_chunk_fragment(key, *slot, *from, *to))
            }
            LogCommand::DecrementChunkRefcount {
                tenant_id_bytes,
                chunk_id,
            } => {
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                let mut tombstoned_now = false;
                if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                    let was_tombstoned = entry.tombstoned;
                    entry.refcount = entry.refcount.saturating_sub(1);
                    if !was_tombstoned && crate::shard_kernel::chunk_tombstones(entry.refcount) {
                        entry.tombstoned = true;
                        tombstoned_now = true;
                    }
                } else if self.pending_chunk_decrements.len() >= PENDING_CHUNK_DECREMENTS_CAP
                    && !self.pending_chunk_decrements.contains_key(&key)
                {
                    // GH #241 overflow posture: refusing to park is
                    // exactly the pre-#241 drop (a leak the operator
                    // must reconcile) — never silent.
                    tracing::error!(
                        shard = %self.shard_id.0,
                        tenant = %tenant.0,
                        chunk_id = ?chunk_id,
                        parked = self.pending_chunk_decrements.len(),
                        "DecrementChunkRefcount on missing cluster_chunk_state row \
                         REFUSED: pending-decrement map at cap — refcount leak \
                         (I-C2), operator reconciliation required",
                    );
                } else {
                    // GH #241: the row does not exist yet — the Create
                    // intent that materializes it is still in the
                    // committer's drain window (ADR-047 async-ack).
                    // Park the decrement; `apply_chunk_refs` drains it
                    // when the row is created, in the same apply lock.
                    // The caller sees `false` (not tombstoned YET);
                    // the eventual tombstone is observed by the
                    // orphan-fragment scrub, which is the reclaim
                    // authority for this ordering.
                    *self.pending_chunk_decrements.entry(key).or_insert(0) += 1;
                    tracing::info!(
                        shard = %self.shard_id.0,
                        tenant = %tenant.0,
                        chunk_id = ?chunk_id,
                        "DecrementChunkRefcount precedes the chunk's create \
                         incorporation — parked until apply_chunk_refs (GH #241)",
                    );
                }
                LogResponse::DecrementOutcome(tombstoned_now)
            }
            LogCommand::SetMaintenance { enabled } => {
                self.maintenance = *enabled;
                LogResponse::Ok
            }
            LogCommand::AdvanceWatermark { consumer, position } => {
                self.watermarks.advance(consumer, SequenceNumber(*position));
                // P3a: GC at watermark-advance time. The dead-weight
                // alternative — deltas only ever pruned by an explicit
                // local `truncate_log` nobody schedules — let the Vec
                // (and every snapshot) grow without bound.
                self.prune_deltas_below_gc_boundary();
                LogResponse::Ok
            }
            LogCommand::SetShardState { state } => {
                if let Some(s) = crate::shard::ShardState::from_u8(*state) {
                    self.state = s;
                } else {
                    tracing::warn!(
                        byte = state,
                        "SetShardState: unknown ShardState byte; \
                         leaving state unchanged",
                    );
                }
                LogResponse::Ok
            }
            LogCommand::UpdateShardRange {
                range_start,
                range_end,
            } => {
                self.range_start = *range_start;
                self.range_end = *range_end;
                LogResponse::Ok
            }
            LogCommand::SetShardConfig {
                max_delta_count,
                max_byte_size,
                inline_threshold_bytes,
                inline_floor_bytes,
                inline_ceiling_bytes,
            } => {
                self.config = crate::shard::ShardConfig {
                    max_delta_count: *max_delta_count,
                    max_byte_size: *max_byte_size,
                    inline_threshold_bytes: *inline_threshold_bytes,
                    inline_floor_bytes: *inline_floor_bytes,
                    inline_ceiling_bytes: *inline_ceiling_bytes,
                };
                LogResponse::Ok
            }
        }
    }
}

/// openraft state machine for a Log shard.
#[derive(Clone)]
pub struct ShardStateMachine {
    inner: Arc<tokio::sync::Mutex<ShardSmInner>>,
    /// Where the latest snapshot is persisted (#372). `None` for an
    /// in-memory shard, whose log does not outlive the process either.
    snapshot_path: Option<Arc<std::path::PathBuf>>,
}

impl ShardStateMachine {
    pub(crate) fn new(inner: Arc<tokio::sync::Mutex<ShardSmInner>>) -> Self {
        Self {
            inner,
            snapshot_path: None,
        }
    }

    /// Persist every snapshot this machine builds or installs at `path`, and
    /// restore from it after a restart (#372, D28a).
    #[must_use]
    pub(crate) fn with_snapshot_path(mut self, path: std::path::PathBuf) -> Self {
        self.snapshot_path = Some(Arc::new(path));
        self
    }
}

impl RaftSnapshotBuilder<C> for ShardStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        let inner = self.inner.lock().await;
        // PART 8 — defensive sanity bound: the recent window must never grow
        // past 2× its configured entry-cap. Catches a runaway eviction bug
        // before it floods the snapshot.
        debug_assert!(
            inner.recent_incorporated.len() <= inner.dedup_window_entries.saturating_mul(2),
            "recent_incorporated runaway: len={} > 2x cap={}",
            inner.recent_incorporated.len(),
            inner.dedup_window_entries
        );
        // Shared image builder — inline readback (I-SF5) + postcard
        // encode + size-cap check, identical to `get_current_snapshot`.
        let data = inner.snapshot_bytes()?;
        // #212 flush-ordering barrier: openraft purges the log only
        // after a snapshot covers it, and restart recovery for the
        // (in-memory) SM is full retained-log replay. With the inline
        // store on group commit, a purged entry's buffered put would
        // be unrecoverable after power loss — so force the store
        // durable BEFORE this snapshot (and any purge it gates) can
        // exist. Failing the flush fails the snapshot, which is the
        // safe direction (log stays, replay still covers everything).
        if let Some(ref store) = inner.inline_store {
            store.flush()?;
        }
        let snapshot_id = format!(
            "snap-{}",
            inner
                .last_applied_log
                .as_ref()
                .map_or(0, openraft::LogId::index)
        );
        let meta = SnapshotMetaOf::<C> {
            last_log_id: inner.last_applied_log,
            last_membership: inner.last_membership.clone(),
            snapshot_id,
        };
        // #372: on disk before openraft may purge the log behind it. A failed
        // write fails the snapshot, so the log stays.
        if let Some(ref path) = self.snapshot_path {
            persist_snapshot(path, &meta, &data)?;
        }
        Ok(Snapshot {
            meta,
            snapshot: Cursor::new(data),
        })
    }
}

impl RaftStateMachine<C> for ShardStateMachine {
    type SnapshotBuilder = Self;

    async fn applied_state(
        &mut self,
    ) -> Result<(Option<LogIdOf<C>>, StoredMembershipOf<C>), io::Error> {
        let inner = self.inner.lock().await;
        Ok((inner.last_applied_log, inner.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        let mut inner = self.inner.lock().await;
        while let Some((entry, responder)) = entries.try_next().await? {
            let log_index = entry.log_id.index();
            inner.last_applied_log = Some(entry.log_id);
            let response = match &entry.payload {
                EntryPayload::Blank => LogResponse::Ok,
                EntryPayload::Normal(cmd) => inner.apply_command(cmd, log_index),
                EntryPayload::Membership(mem) => {
                    inner.last_membership = StoredMembership::new(Some(entry.log_id), mem.clone());
                    LogResponse::Ok
                }
            };
            if let Some(responder) = responder {
                responder.send(response);
            }
        }
        Ok(())
    }

    async fn begin_receiving_snapshot(
        &mut self,
    ) -> Result<<C as openraft::RaftTypeConfig>::SnapshotData, io::Error> {
        Ok(Cursor::new(Vec::new()))
    }

    async fn install_snapshot(
        &mut self,
        meta: &SnapshotMetaOf<C>,
        snapshot: <C as openraft::RaftTypeConfig>::SnapshotData,
    ) -> Result<(), io::Error> {
        let data = snapshot.into_inner();
        let (snap, topology, chunks) = decode_snapshot(&data)?;
        // #372: openraft purges the log up to an installed snapshot, so it
        // must survive a restart as a built one does.
        if let Some(ref path) = self.snapshot_path {
            persist_snapshot(path, meta, &data)?;
        }
        let mut inner = self.inner.lock().await;
        if let Some(c) = chunks {
            let key = |(t, c): ChunkKeyBytes| (OrgId(uuid::Uuid::from_bytes(t)), ChunkId(c));
            inner.cluster_chunk_state = c.rows.into_iter().map(|(k, v)| (key(k), v)).collect();
            if let Some(o) = inner.placement_overrides.clone() {
                inner.attach_placement_overrides(o);
            }
            inner.pending_chunk_decrements = c
                .pending_decrements
                .into_iter()
                .map(|(k, n)| (key(k), n))
                .collect();
        }
        if let Some(t) = topology {
            inner.range_start = t.range_start;
            inner.range_end = t.range_end;
            if let Some(state) = crate::shard::ShardState::from_u8(t.state) {
                inner.state = state;
            }
            inner.config = crate::shard::ShardConfig {
                max_delta_count: t.max_delta_count,
                max_byte_size: t.max_byte_size,
                inline_threshold_bytes: t.inline_threshold_bytes,
                inline_floor_bytes: t.inline_floor_bytes,
                inline_ceiling_bytes: t.inline_ceiling_bytes,
            };
        }
        inner.delta_count = snap.delta_count;
        inner.tip = snap.tip;
        inner.maintenance = snap.maintenance;
        // PART 8 — restore the ancient cutoff and rebuild the recent-set from
        // the VecDeque contents. The HashSet mirror is NOT persisted (it is a
        // derived index); rebuilding it here guarantees the two are in sync at
        // the snapshot-install boundary.
        inner.ancient_cutoff_log_index = snap.ancient_cutoff_log_index;
        inner.recent_incorporated = snap.recent_incorporated.iter().copied().collect();
        inner.recent_incorporated_seqs = inner
            .recent_incorporated
            .iter()
            .map(|e| e.perspective_seq)
            .collect();
        // The dedup-window caps are fixed (#373 item 1), the same on every
        // replica.
        inner.dedup_window_entries = dedup_window_entries();
        inner.dedup_window_ms = dedup_window_ms();
        // Restore deltas, offloading inline content to the store if available.
        inner.deltas = snap
            .deltas
            .iter()
            .map(|sd| {
                let delta = sd.to_delta();
                if delta.header.has_inline_data && !sd.ciphertext.is_empty() {
                    if let Some(ref store) = inner.inline_store {
                        // #213: the offload key MUST be the canonical
                        // derive_inline_key(hashed_key, sequence) — the
                        // read paths (read_deltas, snapshot_bytes, GC
                        // deletes) all derive with the sequence mixed
                        // in. Writing at the plain hashed_key left every
                        // snapshot-installed inline payload unreadable.
                        let key =
                            derive_inline_key(&delta.header.hashed_key, delta.header.sequence.0);
                        let _ = store.put(&key, &sd.ciphertext);
                    }
                }
                // Clear ciphertext from in-memory delta if store is available.
                if delta.header.has_inline_data && inner.inline_store.is_some() {
                    let mut d = delta;
                    d.payload.ciphertext = Vec::new();
                    d
                } else {
                    delta
                }
            })
            .collect();
        let mut wm = ConsumerWatermarks::new();
        for (consumer, pos) in &snap.watermarks {
            wm.advance(consumer, SequenceNumber(*pos));
        }
        inner.watermarks = wm;
        if let Some(sid) = snap.shard_id {
            inner.shard_id = ShardId(uuid::Uuid::from_bytes(sid));
        }
        if let Some(tid) = snap.tenant_id {
            inner.tenant_id = OrgId(uuid::Uuid::from_bytes(tid));
        }
        inner.last_applied_log = meta.last_log_id;
        inner.last_membership = meta.last_membership.clone();
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        let inner = self.inner.lock().await;
        let Some(ref last) = inner.last_applied_log else {
            // #372: an empty machine is a restart. openraft's startup asks for
            // the current snapshot to restore from before re-applying the
            // retained log; without the persisted one a purged prefix is lost.
            let Some(ref path) = self.snapshot_path else {
                return Ok(None);
            };
            return Ok(load_snapshot(path)?.map(|(meta, data)| Snapshot {
                meta,
                snapshot: Cursor::new(data),
            }));
        };
        // Same image builder as `build_snapshot` — INCLUDING the
        // inline readback. The pre-unification version skipped it, so
        // a follower hydrated through this path got empty ciphertexts
        // for every offloaded delta (divergent snapshot payloads).
        let data = inner.snapshot_bytes()?;
        let meta = SnapshotMetaOf::<C> {
            last_log_id: Some(*last),
            last_membership: inner.last_membership.clone(),
            snapshot_id: format!("snap-{}", last.index()),
        };
        Ok(Some(Snapshot {
            meta,
            snapshot: Cursor::new(data),
        }))
    }

    async fn get_snapshot_builder(&mut self) -> Self::SnapshotBuilder {
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    /// Inline store key derivation (I-SF5 uniqueness invariant) — the
    /// SM uses the canonical `kiseki_common::inline_store::derive_inline_key`
    /// everywhere (#213 fix surface; the open-coded XOR copies are gone).
    #[test]
    fn inline_key_differs_for_different_sequences() {
        let hashed_key = [0xAB_u8; 32];
        let key_seq1 = derive_inline_key(&hashed_key, 1);
        let key_seq2 = derive_inline_key(&hashed_key, 2);
        assert_ne!(
            key_seq1, key_seq2,
            "inline keys for same hashed_key with different sequences must differ"
        );
    }

    #[test]
    fn inline_key_same_for_same_sequence() {
        let hashed_key = [0xCD_u8; 32];
        let key_a = derive_inline_key(&hashed_key, 42);
        let key_b = derive_inline_key(&hashed_key, 42);
        assert_eq!(
            key_a, key_b,
            "inline keys for same hashed_key and same sequence must be identical"
        );
    }

    #[test]
    fn inline_key_xor_only_affects_last_8_bytes() {
        let hashed_key = [0xFF_u8; 32];
        let key = derive_inline_key(&hashed_key, 1);
        // First 24 bytes should be unchanged.
        assert_eq!(&key[..24], &[0xFF_u8; 24]);
        // Last 8 bytes should differ from original (XOR with non-zero sequence).
        assert_ne!(&key[24..], &[0xFF_u8; 8]);
    }

    // -----------------------------------------------------------
    // Phase 16a — cluster_chunk_state Raft state machine.
    //
    // Tests the atomic CombinedProposal path that bundles a
    // composition delta with chunk metadata creation per D-4 + D-10
    // of specs/implementation/phase-16-cross-node-chunks.md.
    // -----------------------------------------------------------

    use super::*;

    /// A chunk reference with no wrapped secret: these tests exercise
    /// refcounting, which keys on the id alone.
    fn cref(id: [u8; 32]) -> kiseki_common::ids::ChunkRef {
        kiseki_common::ids::ChunkRef::without_secret(ChunkId(id))
    }
    use crate::raft_store::{LogCommand, NewChunkMeta};
    use kiseki_common::ids::{ChunkId, OrgId, ShardId};

    fn fresh_inner() -> ShardSmInner {
        ShardSmInner::new(
            ShardId(uuid::Uuid::from_u128(0xabc)),
            OrgId(uuid::Uuid::from_u128(0xdef)),
        )
    }

    fn org(b: u8) -> [u8; 16] {
        [b; 16]
    }

    fn chunk(b: u8) -> [u8; 32] {
        [b; 32]
    }

    /// #129 — applying `LogCommand::ChunkAndDelta` with
    /// `inline_payloads` writes each (chunk_id, bytes) pair into the
    /// SM's local `InlineStore` (keyed by chunk_id, ADR-030 §2). This
    /// is the multi-node correctness contract for the inline write
    /// path: every replica's SM apply lands the bytes on its local
    /// SmallObjectStore so a cross-node GET resolves locally.
    #[test]
    fn chunk_and_delta_with_inline_payloads_writes_to_local_inline_store() {
        use kiseki_common::inline_store::InlineStore;
        use std::sync::Mutex;

        #[derive(Default)]
        struct CapturingInlineStore {
            puts: Mutex<Vec<([u8; 32], Vec<u8>)>>,
        }
        impl InlineStore for CapturingInlineStore {
            fn put(&self, key: &[u8; 32], data: &[u8]) -> std::io::Result<bool> {
                self.puts.lock().unwrap().push((*key, data.to_vec()));
                Ok(true)
            }
            fn get(&self, _: &[u8; 32]) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn delete(&self, _: &[u8; 32]) -> std::io::Result<bool> {
                Ok(false)
            }
        }

        let store = std::sync::Arc::new(CapturingInlineStore::default());
        let mut inner = fresh_inner();
        inner.inline_store = Some(std::sync::Arc::clone(&store) as std::sync::Arc<dyn InlineStore>);

        let tenant = org(7);
        let chunk_a = chunk(0xA1);
        let chunk_b = chunk(0xB2);
        let cmd = LogCommand::ChunkAndDelta {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [0x11; 32],
            chunk_refs: vec![cref(chunk_a), cref(chunk_b)],
            payload: vec![],
            // false so the legacy `derive_inline_key`-keyed offload
            // (pre-#129, hashed_key XOR seq) does NOT fire — this
            // test asserts only the #129 chunk_id-keyed path.
            has_inline_data: false,
            new_chunks: vec![],
            inline_payloads: vec![
                (chunk_a, vec![0xDE, 0xAD, 0xBE, 0xEF]).into(),
                (chunk_b, vec![0xCA, 0xFE]).into(),
            ],
        };
        let _ = inner.apply_command(&cmd, 1);

        let puts = store.puts.lock().unwrap();
        assert_eq!(puts.len(), 2, "both inline payloads must reach store");
        assert_eq!(
            puts[0].0, chunk_a,
            "first put keyed by chunk_id (ADR-030 §2)"
        );
        assert_eq!(puts[0].1, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(puts[1].0, chunk_b);
        assert_eq!(puts[1].1, vec![0xCA, 0xFE]);
    }

    /// Combined proposal: delta append + chunk meta create.
    /// Applying must produce BOTH a new delta AND a new
    /// `cluster_chunk_state` entry — atomically, in a single apply
    /// step. This is the I-L2 / I-L5 atomicity contract from D-4.
    /// I-L3: an apply appends at the next sequence and leaves every
    /// committed delta as it was: the log before is a prefix of the log
    /// after.
    #[test]
    fn each_apply_appends_above_the_tip_and_keeps_the_committed_prefix() {
        let mut inner = fresh_inner();
        let mk = |k: u8| LogCommand::ChunkAndDelta {
            tenant_id_bytes: org(1),
            operation: 0,
            hashed_key: [k; 32],
            chunk_refs: vec![],
            payload: vec![k; 8],
            has_inline_data: false,
            new_chunks: vec![],
            inline_payloads: vec![],
        };
        let mut before: Vec<(u64, [u8; 32])> = Vec::new();
        for (i, k) in [0x11u8, 0x22, 0x33].into_iter().enumerate() {
            let _ = inner.apply_command(&mk(k), i as u64 + 1);
            let now: Vec<(u64, [u8; 32])> = inner
                .deltas
                .iter()
                .map(|d| (d.header.sequence.0, d.header.hashed_key))
                .collect();
            assert_eq!(
                &now[..before.len()],
                &before[..],
                "a committed delta changed"
            );
            assert_eq!(now.len(), before.len() + 1, "one delta appended");
            assert_eq!(
                now.last().map(|d| d.0),
                Some(i as u64 + 1),
                "appended at tip + 1"
            );
            before = now;
        }
        assert_eq!(inner.tip, 3);
    }

    #[test]
    fn combined_proposal_atomically_appends_delta_and_creates_chunk_meta() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_id = chunk(2);
        let cmd = LogCommand::ChunkAndDelta {
            tenant_id_bytes: tenant,
            operation: 0, // Create
            hashed_key: [0x55; 32],
            chunk_refs: vec![cref(chunk_id)],
            payload: vec![0xAA; 16],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id,
                placement: vec![1, 2, 3],
                original_len: 1024,
            }],
            inline_payloads: vec![],
        };

        let _ = inner.apply_command(&cmd, 1);

        // Delta side observable.
        assert_eq!(inner.deltas.len(), 1, "delta must be appended");
        assert_eq!(inner.tip, 1);
        // Chunk meta side observable in the same apply step.
        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        let entry = inner
            .cluster_chunk_state
            .get(&key)
            .expect("chunk_meta entry must exist after CombinedProposal apply");
        assert_eq!(entry.refcount, 1);
        assert_eq!(entry.placement, vec![1, 2, 3]);
        assert!(!entry.tombstoned);
        // Phase 16d step 3: original_len round-trips into the
        // cluster_chunk_state row so read_chunk_ec can decode
        // without the trim-trailing-zeros heuristic.
        assert_eq!(
            entry.original_len, 1024,
            "original_len must round-trip into cluster_chunk_state"
        );
    }

    /// I-C2 edge from #343: identical content written by two tenants under
    /// opt-in global-hash dedup (I-X2). Rows are keyed by (tenant, chunk).
    /// Tenant B's write of a chunk tenant A already stored is a dedup hit
    /// on the gateway's node (no `new_chunks`), so it reaches the SM as a
    /// plain reference to a row B does not have, and is not counted.
    /// Deleting A's object would then tombstone the chunk B still reads.
    ///
    /// **Pins a latent defect.** Production pins `TenantIsolated`
    /// (`runtime.rs`), where chunk ids cannot collide across tenants, and
    /// ships no way to opt in. The fix needs a seeded row for B *and* a
    /// reclaim that checks every tenant's row for a shared chunk; it makes
    /// this test fail, and it is then inverted.
    #[test]
    fn a_second_tenants_dedup_hit_on_another_tenants_chunk_is_not_counted_today() {
        let mut inner = fresh_inner();
        let (a, b) = (org(1), org(2));
        let c = chunk(0xC7);
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: a,
                operation: 0,
                hashed_key: [1; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id: c,
                    placement: vec![1, 2, 3],
                    original_len: 1024,
                }],
                inline_payloads: vec![],
            },
            1,
        );
        let _ = inner.apply_command(
            &LogCommand::AppendDelta {
                tenant_id_bytes: b,
                operation: 0,
                hashed_key: [2; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
            },
            2,
        );
        let key_b = (OrgId(uuid::Uuid::from_bytes(b)), ChunkId(c));
        assert_eq!(
            inner.cluster_chunk_state.get(&key_b).map(|e| e.refcount),
            None,
            "pinned: if tenant B now has a row, the cross-tenant edge is fixed: invert this test"
        );
    }

    /// I-C2 (GH #343): every chunk reference a Create delta adds is
    /// counted, on every apply path. The delete side decrements once per
    /// entry in the composition's chunk list, so the increment must count
    /// the same way, or deleting one of two identical objects tombstones
    /// the chunk the other still references.
    #[test]
    fn create_counts_every_chunk_reference_on_every_apply_path() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let c = chunk(0xC2);
        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(c));
        let meta = || NewChunkMeta {
            chunk_id: c,
            placement: vec![1, 2, 3],
            original_len: 1024,
        };
        let rc = |inner: &ShardSmInner| inner.cluster_chunk_state[&key].refcount;

        // First writer seeds the row.
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [1; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![meta()],
                inline_payloads: vec![],
            },
            1,
        );
        assert_eq!(rc(&inner), 1, "first reference");

        // A dedup hit: the gateway's local store already holds the chunk,
        // so it sends no new_chunks and takes the plain AppendDelta path.
        let _ = inner.apply_command(
            &LogCommand::AppendDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [2; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
            },
            2,
        );
        assert_eq!(rc(&inner), 2, "a dedup hit is a second reference");

        // Another node's concurrent first write also carried new_chunks.
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [3; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![meta()],
                inline_payloads: vec![],
            },
            3,
        );
        assert_eq!(rc(&inner), 3, "a seed for an existing row is a reference");

        // The async-ack path, with the chunk twice in one composition.
        let _ = inner.apply_command(
            &LogCommand::IncorporateIntent {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [4; 32],
                chunk_refs: vec![cref(c), cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![],
                perspective_seq: hlc(10, 0, 1),
                inline_payloads: vec![],
            },
            4,
        );
        assert_eq!(rc(&inner), 5, "each occurrence is a reference");

        // A Delete delta names no new reference.
        let _ = inner.apply_command(
            &LogCommand::AppendDelta {
                tenant_id_bytes: tenant,
                operation: 2,
                hashed_key: [4; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
            },
            5,
        );
        assert_eq!(rc(&inner), 5, "only Create adds references");

        // Five per-occurrence decrements: only the last tombstones.
        for i in 0..5u64 {
            let r = inner.apply_command(
                &LogCommand::DecrementChunkRefcount {
                    tenant_id_bytes: tenant,
                    chunk_id: c,
                },
                6 + i,
            );
            let last = i == 4;
            assert!(
                matches!(r, LogResponse::DecrementOutcome(t) if t == last),
                "decrement {i}: tombstone only on the last reference"
            );
        }
    }

    /// I-C2 (GH #343): a row seeded by a Create that names its chunk twice
    /// starts at two, less any decrements parked before it (GH #241).
    #[test]
    fn seeded_row_counts_occurrences_less_parked_decrements() {
        let mut inner = fresh_inner();
        let tenant = org(2);
        let c = chunk(0xD3);
        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(c));
        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id: c,
            },
            1,
        );
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [9; 32],
                chunk_refs: vec![cref(c), cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id: c,
                    placement: vec![1],
                    original_len: 8,
                }],
                inline_payloads: vec![],
            },
            2,
        );
        let entry = &inner.cluster_chunk_state[&key];
        assert_eq!(entry.refcount, 1, "two references less one parked delete");
        assert!(!entry.tombstoned, "one reference remains");
    }

    /// D28k (`I-N5`): a relocation is a compare-and-set on one slot, feeds
    /// the node's placement index, survives a snapshot, and is refused for
    /// a stale `from`, a tombstoned row, or a target already in the set.
    #[tokio::test]
    async fn relocation_moves_one_slot_and_feeds_the_placement_index() {
        use kiseki_common::placement_overrides::PlacementOverrides;
        let mut inner = fresh_inner();
        let overrides = Arc::new(PlacementOverrides::new());
        inner.attach_placement_overrides(Arc::clone(&overrides));
        let c = chunk(9);
        let t = org(1);
        inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: t,
                operation: 0,
                hashed_key: [0x44; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id: c,
                    placement: vec![1, 2, 3],
                    original_len: 8,
                }],
                inline_payloads: vec![],
            },
            1,
        );
        let relocate = |slot, from, to| LogCommand::RelocateChunkFragment {
            tenant_id_bytes: t,
            chunk_id: c,
            slot,
            from,
            to,
        };
        let moved = |r: LogResponse| matches!(r, LogResponse::DecrementOutcome(true));
        let key = (OrgId(uuid::Uuid::from_bytes(t)), ChunkId(c));
        // Stale `from`, a target already holding a slot, a slot out of range.
        assert!(!moved(inner.apply_command(&relocate(1, 3, 4), 2)));
        assert!(!moved(inner.apply_command(&relocate(1, 2, 3), 3)));
        assert!(!moved(inner.apply_command(&relocate(7, 2, 4), 4)));
        assert_eq!(overrides.get(&ChunkId(c)), None);
        // The real move: only slot 1 changes.
        assert!(moved(inner.apply_command(&relocate(1, 2, 4), 5)));
        assert_eq!(inner.cluster_chunk_state[&key].placement, vec![1, 4, 3]);
        assert!(inner.cluster_chunk_state[&key].relocated);
        assert_eq!(overrides.get(&ChunkId(c)), Some(vec![1, 4, 3]));
        // Replayed: `from` is no longer there, so it is a no-op.
        assert!(!moved(inner.apply_command(&relocate(1, 2, 4), 6)));

        // A snapshot carries the relocation to a fresh node's index.
        let mut sm_a = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(inner)));
        let snap = sm_a.build_snapshot().await.expect("build_snapshot");
        let mut b = fresh_inner();
        let b_index = Arc::new(PlacementOverrides::new());
        b.attach_placement_overrides(Arc::clone(&b_index));
        let b = Arc::new(tokio::sync::Mutex::new(b));
        let mut sm_b = ShardStateMachine::new(Arc::clone(&b));
        sm_b.install_snapshot(&snap.meta, snap.snapshot)
            .await
            .expect("install_snapshot");
        assert_eq!(b_index.get(&ChunkId(c)), Some(vec![1, 4, 3]));

        // A tombstoned row is never moved.
        let mut b = b.lock().await;
        b.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: t,
                chunk_id: c,
            },
            9,
        );
        assert!(!moved(b.apply_command(&relocate(0, 1, 5), 10)));
    }

    /// Separate tenants writing the same `chunk_id` end up with
    /// independent `cluster_chunk_state` entries. Q1.C round-2 fix:
    /// `(tenant_id, chunk_id)` keying prevents the cross-tenant
    /// refcount inference leak under cross-tenant dedup.
    #[test]
    fn chunk_meta_keyed_by_tenant_isolates_refcount_across_tenants() {
        let mut inner = fresh_inner();
        let chunk_id = chunk(7);
        let tenant_a = org(1);
        let tenant_b = org(2);

        for tenant in [tenant_a, tenant_b] {
            let cmd = LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [0x33; 32],
                chunk_refs: vec![cref(chunk_id)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id,
                    placement: vec![1, 2, 3],
                    original_len: 0,
                }],
                inline_payloads: vec![],
            };
            let _ = inner.apply_command(&cmd, 1);
        }

        let key_a = (OrgId(uuid::Uuid::from_bytes(tenant_a)), ChunkId(chunk_id));
        let key_b = (OrgId(uuid::Uuid::from_bytes(tenant_b)), ChunkId(chunk_id));
        assert_eq!(
            inner.cluster_chunk_state.get(&key_a).map(|e| e.refcount),
            Some(1),
            "tenant A has its own refcount=1"
        );
        assert_eq!(
            inner.cluster_chunk_state.get(&key_b).map(|e| e.refcount),
            Some(1),
            "tenant B has its own refcount=1, independent of tenant A"
        );
    }

    /// `IncrementChunkRefcount` on an existing entry bumps refcount
    /// (used when a second composition references an already-stored
    /// chunk via dedup).
    #[test]
    fn increment_chunk_refcount_bumps_existing_entry() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_id = chunk(3);

        // Seed via combined proposal.
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![cref(chunk_id)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id,
                    placement: vec![1, 2, 3],
                    original_len: 0,
                }],
                inline_payloads: vec![],
            },
            1,
        );

        // Bump.
        let _ = inner.apply_command(
            &LogCommand::IncrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id,
            },
            2,
        );

        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        assert_eq!(inner.cluster_chunk_state[&key].refcount, 2);
    }

    /// Decrement to refcount=0 tombstones the entry (does not
    /// remove it from the map immediately — compaction prunes
    /// tombstones later, per D-4 round 2).
    #[test]
    fn decrement_to_zero_tombstones_entry_for_compaction_prune() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_id = chunk(4);

        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![cref(chunk_id)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id,
                    placement: vec![1, 2, 3],
                    original_len: 0,
                }],
                inline_payloads: vec![],
            },
            1,
        );
        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id,
            },
            2,
        );

        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        let entry = inner
            .cluster_chunk_state
            .get(&key)
            .expect("entry still present (tombstoned, not removed)");
        assert_eq!(entry.refcount, 0);
        assert!(entry.tombstoned, "refcount=0 must mark entry tombstoned");
    }

    // -----------------------------------------------------------
    // GH #241 — DELETE racing the async Create incorporation.
    //
    // The chunk-storage.feature:141 shape (bdd run 27316155103):
    // an S3 PUT fast-acks once its intent is quorum-durable
    // (ADR-047); the `cluster_chunk_state` row only materializes
    // when the committer incorporates the Create intent ~one
    // 50 ms drain tick later. A DELETE inside that window commits
    // `DecrementChunkRefcount` BEFORE the row exists. The decrement
    // MUST NOT be dropped: it parks and drains when the create
    // applies, leaving refcount 0 + tombstoned — the GC signal.
    // -----------------------------------------------------------

    /// RED before the #241 fix: the decrement no-opped on the missing
    /// row and the later `IncorporateIntent` (the production async-ack
    /// create path) materialized it at refcount 1 — leaked forever.
    #[test]
    fn decrement_before_async_create_parks_and_drains_on_incorporate() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_id = chunk(9);

        // 1. The DELETE's decrement applies first — no row yet.
        let resp = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id,
            },
            1,
        );
        // Not tombstoned NOW (the row doesn't exist) — the signal
        // fires at create-apply; reclaim is the scrub's job.
        assert!(matches!(resp, LogResponse::DecrementOutcome(false)));

        // 2. The committer incorporates the PUT's Create intent.
        let mut cmd = mk_incorporate(tenant, hlc(10, 0, 1));
        if let LogCommand::IncorporateIntent {
            ref mut new_chunks, ..
        } = cmd
        {
            *new_chunks = vec![NewChunkMeta {
                chunk_id,
                placement: vec![1, 2, 3],
                original_len: 1024,
            }];
        }
        let _ = inner.apply_command_at(&cmd, 2, 1_000);

        // 3. The row must converge to the deleted state, not leak at 1.
        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        let entry = inner
            .cluster_chunk_state
            .get(&key)
            .expect("create must still materialize the row");
        assert_eq!(
            entry.refcount, 0,
            "parked decrement must drain at create-apply (GH #241 leak)"
        );
        assert!(
            entry.tombstoned,
            "refcount 0 at birth must tombstone the row so GC has its signal"
        );
        assert!(
            inner.pending_chunk_decrements.is_empty(),
            "drained park must not linger"
        );
    }

    /// Same ordering through the synchronous `ChunkAndDelta` create
    /// path (POSIX surfaces) — the park must drain regardless of which
    /// create shape materializes the row.
    #[test]
    fn decrement_before_sync_create_drains_via_chunk_and_delta() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_id = chunk(10);

        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id,
            },
            1,
        );
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![cref(chunk_id)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id,
                    placement: vec![1, 2, 3],
                    original_len: 0,
                }],
                inline_payloads: vec![],
            },
            2,
        );

        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        let entry = inner.cluster_chunk_state.get(&key).expect("row exists");
        assert_eq!(entry.refcount, 0);
        assert!(entry.tombstoned);
    }

    /// A parked decrement for chunk A must not bleed into chunk B's
    /// create, and a create with NO parked decrement keeps the normal
    /// refcount-1 birth.
    #[test]
    fn parked_decrement_is_keyed_per_chunk() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let chunk_a = chunk(11);
        let chunk_b = chunk(12);

        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id: chunk_a,
            },
            1,
        );
        // Create B only — A's park must stay parked.
        let _ = inner.apply_command(
            &LogCommand::ChunkAndDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![cref(chunk_b)],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![NewChunkMeta {
                    chunk_id: chunk_b,
                    placement: vec![1, 2, 3],
                    original_len: 0,
                }],
                inline_payloads: vec![],
            },
            2,
        );

        let key_b = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_b));
        let entry_b = inner.cluster_chunk_state.get(&key_b).expect("B exists");
        assert_eq!(entry_b.refcount, 1, "B is untouched by A's park");
        assert!(!entry_b.tombstoned);
        let key_a = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_a));
        assert_eq!(
            inner.pending_chunk_decrements.get(&key_a).copied(),
            Some(1),
            "A's decrement stays parked until A's create applies"
        );
    }

    /// At the cap, a park for a NEW key is refused (degrades to the
    /// historical drop) while an existing parked key still accumulates
    /// — the bound is on distinct keys, deterministic across replicas.
    #[test]
    fn pending_decrement_park_refuses_new_keys_at_cap() {
        let mut inner = fresh_inner();
        let tenant = org(1);

        // Fill to the cap with distinct keys (no rows exist).
        for i in 0..PENDING_CHUNK_DECREMENTS_CAP {
            let mut id = [0u8; 32];
            let idx = u64::try_from(i).expect("usize fits u64");
            id[..8].copy_from_slice(&idx.to_be_bytes());
            id[8] = 0xA5; // disjoint from the probe keys below
            let _ = inner.apply_command(
                &LogCommand::DecrementChunkRefcount {
                    tenant_id_bytes: tenant,
                    chunk_id: id,
                },
                1,
            );
        }
        assert_eq!(
            inner.pending_chunk_decrements.len(),
            PENDING_CHUNK_DECREMENTS_CAP
        );

        // A new key is refused — map does not grow.
        let probe = chunk(0xEE);
        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id: probe,
            },
            2,
        );
        assert_eq!(
            inner.pending_chunk_decrements.len(),
            PENDING_CHUNK_DECREMENTS_CAP,
            "cap must hold for new keys"
        );
        let probe_key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(probe));
        assert!(
            !inner.pending_chunk_decrements.contains_key(&probe_key),
            "refused park must not be recorded"
        );

        // An EXISTING parked key still accumulates at the cap.
        let mut first = [0u8; 32];
        first[..8].copy_from_slice(&0u64.to_be_bytes());
        first[8] = 0xA5;
        let _ = inner.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: tenant,
                chunk_id: first,
            },
            3,
        );
        let first_key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(first));
        assert_eq!(
            inner.pending_chunk_decrements.get(&first_key).copied(),
            Some(2),
            "existing key accumulates past the cap check"
        );
    }

    // -----------------------------------------------------------
    // ADR-047 PART 8 — ancient cutoff + bounded recent-incorporated set.
    //
    // Replaces the broken global `max_incorporated_seq` floor (PART 6).
    // -----------------------------------------------------------

    fn hlc(physical_ms: u64, logical: u32, node: u64) -> kiseki_common::time::HybridLogicalClock {
        kiseki_common::time::HybridLogicalClock {
            physical_ms,
            logical,
            node_id: kiseki_common::ids::NodeId(node),
        }
    }

    fn mk_incorporate(
        tenant: [u8; 16],
        seq: kiseki_common::time::HybridLogicalClock,
    ) -> LogCommand {
        LogCommand::IncorporateIntent {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [0; 32],
            chunk_refs: vec![],
            payload: vec![],
            has_inline_data: false,
            new_chunks: vec![],
            perspective_seq: seq,
            inline_payloads: vec![],
        }
    }

    /// PART 8 / PART 6 §"The bug" — the multi-writer late-arrival case the
    /// broken global floor silently dropped. Two distinct writes (different
    /// keys) on different nodes: the newer-seq one arrives first, then the
    /// older-seq one lands a tick later. Under the broken floor design the
    /// older write was filtered out / pruned. Under PART 8, BOTH must be
    /// incorporated (different keys, neither in the recent set, neither below
    /// the cutoff). This is the test that would have caught the original bug.
    #[test]
    fn multi_writer_late_arrival_is_incorporated() {
        let mut inner = fresh_inner();
        let tenant = org(1);

        // Newer seq arrives first (a write to K2 on node-B with a later HLC).
        let mut cmd_b = mk_incorporate(tenant, hlc(10, 0, 2));
        if let LogCommand::IncorporateIntent {
            ref mut hashed_key, ..
        } = cmd_b
        {
            *hashed_key = [0xBB; 32];
        }
        let _ = inner.apply_command_at(&cmd_b, 1, 1_000);
        assert_eq!(inner.deltas.len(), 1);

        // Older seq arrives later (a write to K1 on node-A with an earlier
        // HLC). The fix: this MUST be incorporated; the broken global floor
        // would have skipped it.
        let mut cmd_a = mk_incorporate(tenant, hlc(5, 0, 1));
        if let LogCommand::IncorporateIntent {
            ref mut hashed_key, ..
        } = cmd_a
        {
            *hashed_key = [0xAA; 32];
        }
        let _ = inner.apply_command_at(&cmd_a, 2, 1_010);

        assert_eq!(
            inner.deltas.len(),
            2,
            "both writes must be incorporated; PART 6 bug regressed"
        );
        // Both seqs are in the recent set so a future replay is correctly
        // deduped.
        assert!(inner.recent_incorporated_seqs.contains(&hlc(10, 0, 2)));
        assert!(inner.recent_incorporated_seqs.contains(&hlc(5, 0, 1)));
    }

    /// A replay of the same seq is a no-op: the recent set dedups it. Exactly
    /// one delta, set carries the seq exactly once.
    #[test]
    fn recent_incorporated_dedups_replay() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let seq = hlc(7, 0, 1);

        let _ = inner.apply_command_at(&mk_incorporate(tenant, seq), 1, 1_000);
        assert_eq!(inner.deltas.len(), 1);
        assert!(inner.recent_incorporated_seqs.contains(&seq));

        // Replay: same seq, different log index. Still a no-op.
        let _ = inner.apply_command_at(&mk_incorporate(tenant, seq), 2, 1_010);
        assert_eq!(inner.deltas.len(), 1, "replay must not double the delta");
        assert_eq!(inner.recent_incorporated_seqs.len(), 1);
        // The seq appears exactly once in the deque.
        let count = inner
            .recent_incorporated
            .iter()
            .filter(|e| e.perspective_seq == seq)
            .count();
        assert_eq!(count, 1, "seq must appear exactly once in the deque");
    }

    /// PART 8 Finding AA — an intent below the ancient cutoff is REFUSED with
    /// an alarm (counter increment), NOT silently dropped. With a tiny
    /// window-entries cap of 3, four ascending seqs evict the oldest; a fifth
    /// intent issued at the just-evicted log-index is refused.
    /// #373 item 1: two replicas applying the same entries must reach the
    /// same dedup window, whatever their wall clocks read. Before, the
    /// time cap ran on each replica's apply-time clock, so a replica that
    /// applied later evicted more and refused intents the other applied.
    #[test]
    fn the_dedup_window_does_not_depend_on_the_apply_clock() {
        let mk = |n: u128| {
            ShardSmInner::new_with_bounds(
                ShardId(uuid::Uuid::from_u128(0xD373_0000 + n)),
                OrgId(uuid::Uuid::from_u128(0xdef)),
                1_000,
                50,
            )
        };
        let (mut fast, mut slow) = (mk(1), mk(2));
        let tenant = org(1);
        let cmds: Vec<LogCommand> = (1..=2u64)
            .map(|i| {
                let mut cmd = mk_incorporate(tenant, hlc(1_000 + i, 0, 1));
                if let LogCommand::IncorporateIntent {
                    ref mut hashed_key, ..
                } = cmd
                {
                    hashed_key[0] = u8::try_from(i).unwrap_or(0xff);
                }
                cmd
            })
            .collect();
        let _ = fast.apply_command(&cmds[0], 1);
        let _ = fast.apply_command(&cmds[1], 2);
        let _ = slow.apply_command(&cmds[0], 1);
        std::thread::sleep(std::time::Duration::from_millis(120));
        let _ = slow.apply_command(&cmds[1], 2);
        assert_eq!(
            fast.ancient_cutoff_log_index, slow.ancient_cutoff_log_index,
            "replicas diverged on the ancient cutoff"
        );
        assert_eq!(
            fast.recent_incorporated.len(),
            slow.recent_incorporated.len()
        );
    }

    #[test]
    fn ancient_cutoff_refuses() {
        // Unique shard id so the per-shard Prometheus counter doesn't
        // alias another test that also exercises the ancient path.
        let mut inner = ShardSmInner::new_with_bounds(
            ShardId(uuid::Uuid::from_u128(0xABC_AA1)),
            OrgId(uuid::Uuid::from_u128(0xdef)),
            3,
            60_000,
        );
        let tenant = org(1);
        let label = inner.shard_id.0.to_string();
        let before = dedup_ancient_refused_counter()
            .with_label_values(&[&label])
            .get();

        // Drive four ascending seqs at four ascending log indices. The 4th
        // push evicts the 1st (entry-cap = 3), advancing the cutoff to 1 + 1
        // = 2 (the evicted entry's log index was 1, so cutoff becomes 2).
        for i in 1..=4u64 {
            let mut cmd = mk_incorporate(tenant, hlc(i, 0, 1));
            if let LogCommand::IncorporateIntent {
                ref mut hashed_key, ..
            } = cmd
            {
                hashed_key[0] = u8::try_from(i).unwrap_or(0xff);
            }
            let _ = inner.apply_command_at(&cmd, i, 1_000 + i);
        }
        assert!(
            inner.ancient_cutoff_log_index >= 2,
            "cutoff must advance past evicted entry; got {}",
            inner.ancient_cutoff_log_index
        );
        let cutoff = inner.ancient_cutoff_log_index;

        // An ancient intent at log_index strictly below the cutoff is REFUSED
        // — alarm fires, no delta added.
        let ancient_log_index = cutoff.saturating_sub(1);
        let pre_delta_count = inner.deltas.len();
        let mut ancient = mk_incorporate(tenant, hlc(999, 0, 7));
        if let LogCommand::IncorporateIntent {
            ref mut hashed_key, ..
        } = ancient
        {
            *hashed_key = [0xDE; 32];
        }
        let _ = inner.apply_command_at(&ancient, ancient_log_index, 2_000);

        assert_eq!(
            inner.deltas.len(),
            pre_delta_count,
            "ancient intent must NOT append a delta"
        );
        let after = dedup_ancient_refused_counter()
            .with_label_values(&[&label])
            .get();
        assert_eq!(after, before + 1, "ancient counter must increment");
    }

    /// With window_entries=3 the 4th apply evicts the 1st; cutoff jumps to
    /// (evicted.log_index + 1). Strict log-index coupling so a stalled shard's
    /// window does not silently shrink (Finding Q).
    #[test]
    fn window_evicts_oldest_advances_cutoff() {
        let mut inner = ShardSmInner::new_with_bounds(
            ShardId(uuid::Uuid::from_u128(0xabc)),
            OrgId(uuid::Uuid::from_u128(0xdef)),
            3,
            60_000,
        );
        let tenant = org(1);

        // Apply seq(1)..seq(4) at log indices 10, 11, 12, 13.
        for (i, log_idx) in (1..=4u64).zip(10..=13u64) {
            let mut cmd = mk_incorporate(tenant, hlc(i, 0, 1));
            if let LogCommand::IncorporateIntent {
                ref mut hashed_key, ..
            } = cmd
            {
                hashed_key[0] = u8::try_from(i).unwrap_or(0xff);
            }
            let _ = inner.apply_command_at(&cmd, log_idx, 1_000 + log_idx);
        }

        assert_eq!(
            inner.recent_incorporated.len(),
            3,
            "window must hold exactly entry-cap"
        );
        let seqs: Vec<_> = inner
            .recent_incorporated
            .iter()
            .map(|e| e.perspective_seq)
            .collect();
        assert_eq!(seqs, vec![hlc(2, 0, 1), hlc(3, 0, 1), hlc(4, 0, 1)]);
        // The evicted entry's log_index was 10 → cutoff = 11.
        assert_eq!(inner.ancient_cutoff_log_index, 11);
    }

    /// PART 8 §1 — both the cutoff and the recent-incorporated window survive
    /// a `ShardSnapshot` serde round-trip.
    #[test]
    fn snapshot_round_trips_recent_and_cutoff() {
        let recent = vec![
            RecentIncorporatedEntry {
                log_index: 100,
                perspective_seq: hlc(1, 0, 1),
                apply_ms: 5_000,
            },
            RecentIncorporatedEntry {
                log_index: 101,
                perspective_seq: hlc(2, 0, 1),
                apply_ms: 5_010,
            },
        ];
        let snap = ShardSnapshot {
            delta_count: 0,
            tip: 0,
            maintenance: false,
            deltas: vec![],
            watermarks: vec![],
            shard_id: Some([1u8; 16]),
            tenant_id: Some([2u8; 16]),
            ancient_cutoff_log_index: 99,
            recent_incorporated: recent.clone(),
        };
        let bytes = postcard::to_stdvec(&snap).unwrap();
        let loaded: ShardSnapshot = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(loaded.ancient_cutoff_log_index, 99);
        assert_eq!(loaded.recent_incorporated.len(), 2);
        assert_eq!(loaded.recent_incorporated[0].perspective_seq, hlc(1, 0, 1));
        assert_eq!(loaded.recent_incorporated[1].perspective_seq, hlc(2, 0, 1));
    }

    /// PART 8 §U — a batched `IncorporateIntents` runs each item through the
    /// same gate as the single variant. With one item already in the recent
    /// set (dedupe-skip), one fresh, and one ancient, exactly one delta is
    /// appended, one is skipped, one is refused-with-alarm.
    #[test]
    fn batched_incorporate_intents_applies_each_with_gate() {
        // Unique shard id so the per-shard Prometheus counter is read in
        // isolation from `ancient_cutoff_refuses` (which uses 0xABC_AA1).
        let mut inner = ShardSmInner::new_with_bounds(
            ShardId(uuid::Uuid::from_u128(0xABC_BB2)),
            OrgId(uuid::Uuid::from_u128(0xdef)),
            3,
            60_000,
        );
        let tenant = org(1);

        // Pre-seed: apply seqs 1..=4 to advance cutoff past 10.
        for (i, log_idx) in (1..=4u64).zip(10..=13u64) {
            let mut cmd = mk_incorporate(tenant, hlc(i, 0, 1));
            if let LogCommand::IncorporateIntent {
                ref mut hashed_key, ..
            } = cmd
            {
                hashed_key[0] = u8::try_from(i).unwrap_or(0xff);
            }
            let _ = inner.apply_command_at(&cmd, log_idx, 1_000 + log_idx);
        }
        // Now cutoff = 11; recent_incorporated holds seqs (2),(3),(4).

        let pre_delta_count = inner.deltas.len();
        let already_seq = hlc(3, 0, 1); // in the recent set → SKIP
        let fresh_seq = hlc(50, 0, 1); // not in recent, above cutoff → APPLY
        let _ancient_seq = hlc(99, 0, 1); // log_index < cutoff → REFUSE

        let batch_cmd = LogCommand::IncorporateIntents {
            items: vec![
                IncorporateItem {
                    tenant_id_bytes: tenant,
                    operation: 0,
                    hashed_key: [0x11; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                    new_chunks: vec![],
                    perspective_seq: already_seq,
                    inline_payloads: vec![],
                },
                IncorporateItem {
                    tenant_id_bytes: tenant,
                    operation: 0,
                    hashed_key: [0x22; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                    new_chunks: vec![],
                    perspective_seq: fresh_seq,
                    inline_payloads: vec![],
                },
                // Ancient: log_index for the WHOLE batch is below the cutoff
                // (the apply uses the entry's log_index for every item — by
                // design; ancient detection is keyed on log index). We
                // simulate ancient by applying the batch at a tiny log index.
                IncorporateItem {
                    tenant_id_bytes: tenant,
                    operation: 0,
                    hashed_key: [0x33; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                    new_chunks: vec![],
                    perspective_seq: hlc(60, 0, 1),
                    inline_payloads: vec![],
                },
            ],
        };
        // Apply the whole batch at an ANCIENT log_index < cutoff. Now items
        // run as: (1) already in set → SKIP; (2) fresh seq + ancient
        // log_index → REFUSE; (3) fresh seq + ancient log_index → REFUSE.
        let label = inner.shard_id.0.to_string();
        let alarm_before = dedup_ancient_refused_counter()
            .with_label_values(&[&label])
            .get();
        let _ = inner.apply_command_at(&batch_cmd, 5, 2_000);
        // already → no-op, fresh → ancient-refuse, last → ancient-refuse
        assert_eq!(
            inner.deltas.len(),
            pre_delta_count,
            "no item applied: one already-set, two ancient",
        );
        let alarm_after = dedup_ancient_refused_counter()
            .with_label_values(&[&label])
            .get();
        assert_eq!(
            alarm_after,
            alarm_before + 2,
            "two ancient items incremented the alarm counter"
        );

        // Re-apply the batch at a non-ancient log_index. (1) already → SKIP;
        // (2) fresh → APPLY; (3) fresh → APPLY.
        let _ = inner.apply_command_at(&batch_cmd, 100, 2_100);
        assert_eq!(
            inner.deltas.len(),
            pre_delta_count + 2,
            "two fresh items appended on the non-ancient pass",
        );
    }

    // -----------------------------------------------------------
    // #212 per-entry inline batching + P3a watermark pruning +
    // P3b postcard snapshots (#213 install key fix).
    // -----------------------------------------------------------

    use kiseki_common::inline_store::InlineStore;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// HashMap-backed inline store that counts `put` / `put_many`
    /// invocations — `put_many` is overridden (the trait default
    /// falls back to per-item `put`, which would hide batching).
    #[derive(Default)]
    struct MapInlineStore {
        entries: std::sync::Mutex<HashMap<[u8; 32], Vec<u8>>>,
        put_calls: AtomicUsize,
        put_many_calls: AtomicUsize,
    }

    impl MapInlineStore {
        fn len(&self) -> usize {
            self.entries.lock().unwrap().len()
        }
    }

    impl InlineStore for MapInlineStore {
        fn put(&self, key: &[u8; 32], data: &[u8]) -> std::io::Result<bool> {
            self.put_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(self
                .entries
                .lock()
                .unwrap()
                .insert(*key, data.to_vec())
                .is_none())
        }
        fn put_many(&self, items: &[(&[u8; 32], &[u8])]) -> std::io::Result<u64> {
            self.put_many_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let mut entries = self.entries.lock().unwrap();
            let mut new_count = 0;
            for (key, data) in items {
                if entries.insert(**key, data.to_vec()).is_none() {
                    new_count += 1;
                }
            }
            Ok(new_count)
        }
        fn get(&self, key: &[u8; 32]) -> std::io::Result<Option<Vec<u8>>> {
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &[u8; 32]) -> std::io::Result<bool> {
            Ok(self.entries.lock().unwrap().remove(key).is_some())
        }
    }

    fn inner_with_store() -> (ShardSmInner, Arc<MapInlineStore>) {
        let store = Arc::new(MapInlineStore::default());
        let mut inner = fresh_inner();
        inner.inline_store = Some(Arc::clone(&store) as Arc<dyn InlineStore>);
        (inner, store)
    }

    /// I-O6 at apply time (adversary review of #470, F2b): a write command
    /// that reaches the log after the shard stopped admitting writes is
    /// refused deterministically on every replica, before it mutates
    /// anything. Before 2026-12-20 only the leader's precheck refused, so a
    /// write prechecked before `SetMaintenance` or `SetShardState(Retiring)`
    /// committed after it.
    #[test]
    #[allow(clippy::too_many_lines)] // four commands, a seed and two states, inline
    fn write_commands_are_refused_at_apply_when_the_shard_does_not_admit() {
        type Set = fn(&mut ShardSmInner);
        let tenant = org(1);
        // Chunks ride along so a guard placed after the refcount update is
        // caught (#471 review: with empty chunk lists it was not).
        let append = LogCommand::AppendDelta {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [1; 32],
            chunk_refs: vec![cref(chunk(1))],
            payload: vec![1; 4],
            has_inline_data: false,
        };
        let chunk_and_delta = LogCommand::ChunkAndDelta {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [2; 32],
            chunk_refs: vec![cref(chunk(2))],
            payload: vec![2; 4],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: chunk(2),
                placement: vec![1, 2, 3],
                original_len: 4,
            }],
            inline_payloads: vec![],
        };
        let incorporate_one = LogCommand::IncorporateIntent {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [4; 32],
            chunk_refs: vec![],
            payload: vec![4; 4],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: chunk(4),
                placement: vec![1, 2, 3],
                original_len: 4,
            }],
            perspective_seq: hlc(4, 0, 1),
            inline_payloads: vec![],
        };
        let incorporate = LogCommand::IncorporateIntents {
            items: vec![IncorporateItem {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [3; 32],
                chunk_refs: vec![],
                payload: vec![3; 4],
                has_inline_data: false,
                new_chunks: vec![],
                perspective_seq: hlc(3, 0, 1),
                inline_payloads: vec![],
            }],
        };
        let refusing: [(&str, Set); 2] = [
            ("maintenance", |i| i.maintenance = true),
            ("retiring", |i| i.state = crate::shard::ShardState::Retiring),
        ];
        // Chunk 1 exists before the shard stops admitting, so a refused
        // `AppendDelta` that still bumped its refcount would show.
        let seed = LogCommand::ChunkAndDelta {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [9; 32],
            chunk_refs: vec![cref(chunk(1))],
            payload: vec![9; 4],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: chunk(1),
                placement: vec![1, 2, 3],
                original_len: 4,
            }],
            inline_payloads: vec![],
        };
        let refcounts = |i: &ShardSmInner| {
            let mut v: Vec<_> = i
                .cluster_chunk_state
                .iter()
                .map(|(k, e)| (k.1 .0, e.refcount))
                .collect();
            v.sort_unstable();
            v
        };
        for (name, set) in refusing {
            let mut inner = fresh_inner();
            let _ = inner.apply_command_at(&seed, 1, 1_000);
            let before = refcounts(&inner);
            assert_eq!(before.len(), 1, "seeded");
            set(&mut inner);
            for (idx, cmd) in [&append, &chunk_and_delta, &incorporate, &incorporate_one]
                .into_iter()
                .enumerate()
            {
                let r = inner.apply_command_at(cmd, 2 + idx as u64, 1_000);
                assert!(matches!(r, LogResponse::Refused(_)), "{name}: {r}");
            }
            assert_eq!(inner.tip, 1, "{name}: nothing appended after the seed");
            assert_eq!(
                inner.deltas.len(),
                1,
                "{name}: nothing appended after the seed"
            );
            assert_eq!(
                refcounts(&inner),
                before,
                "{name}: no chunk metadata created and no refcount touched"
            );
        }
        // The caller sees the state's admission error, not `Unavailable`.
        let sid = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(9));
        assert!(matches!(
            LogResponse::Refused(crate::shard::ShardState::Retiring.as_u8()).appended(sid),
            Err(crate::error::LogError::MaintenanceMode(_))
        ));
        assert!(matches!(LogResponse::Appended(4).appended(sid), Ok(4)));
        // Splitting still admits (the cutover writes through it).
        let mut inner = fresh_inner();
        inner.state = crate::shard::ShardState::Splitting;
        let r = inner.apply_command_at(&append, 1, 1_000);
        assert!(matches!(r, LogResponse::Appended(1)), "{r}");
    }

    /// #212 — ONE `put_many` commit per applied Raft entry, regardless
    /// of how many items (and inline payloads per item) the entry
    /// carries. Each item contributes both its #129 chunk-id-keyed
    /// payload and its `derive_inline_key`-keyed delta offload to the
    /// same batch; no per-item `put` fires on the happy path.
    #[test]
    fn incorporate_intents_entry_commits_one_put_many_per_entry() {
        let (mut inner, store) = inner_with_store();
        let tenant = org(1);
        let mk_item = |i: u8| IncorporateItem {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [i; 32],
            chunk_refs: vec![],
            payload: vec![i; 4],
            has_inline_data: true,
            new_chunks: vec![],
            perspective_seq: hlc(u64::from(i), 0, 1),
            inline_payloads: vec![([i | 0x40; 32], vec![i; 2]).into()],
        };

        let batch = LogCommand::IncorporateIntents {
            items: vec![mk_item(1), mk_item(2), mk_item(3)],
        };
        let _ = inner.apply_command_at(&batch, 1, 1_000);

        assert_eq!(
            store.put_many_calls.load(AtomicOrdering::SeqCst),
            1,
            "one put_many per applied entry, regardless of item count"
        );
        assert_eq!(
            store.put_calls.load(AtomicOrdering::SeqCst),
            0,
            "no per-item puts on the happy path"
        );
        // 3 chunk-id keys (#129) + 3 derived delta keys (I-SF5).
        assert_eq!(store.len(), 6);
        for i in 1..=3u8 {
            assert_eq!(
                store.get(&[i | 0x40; 32]).unwrap().as_deref(),
                Some(&[i, i][..]),
                "chunk-id-keyed payload present"
            );
            assert_eq!(
                store
                    .get(&derive_inline_key(&[i; 32], u64::from(i)))
                    .unwrap()
                    .as_deref(),
                Some(&[i; 4][..]),
                "delta offload at the canonical derived key"
            );
        }
        // In-memory ciphertexts cleared (offloaded).
        assert!(inner.deltas.iter().all(|d| d.payload.ciphertext.is_empty()));

        // A second applied entry costs exactly one more commit.
        let single = LogCommand::IncorporateIntents {
            items: vec![mk_item(4)],
        };
        let _ = inner.apply_command_at(&single, 2, 1_010);
        assert_eq!(store.put_many_calls.load(AtomicOrdering::SeqCst), 2);
    }

    /// P3a — applying the replicated `AdvanceWatermark` command prunes
    /// deltas below the consumer GC boundary (I-L4) and deletes their
    /// offloaded inline payloads at the canonical key (I-SF6). The
    /// deltas Vec is bounded by the boundary; a hydrator-style range
    /// read from below it observes the documented compaction-gap
    /// evidence (first visible sequence > requested from, ADR-040
    /// §D6.3 / #87).
    #[test]
    fn advance_watermark_prunes_deltas_and_deletes_inline_payloads() {
        let (mut inner, store) = inner_with_store();
        let tenant = org(1);
        for i in 1..=5u8 {
            let _ = inner.apply_command_at(
                &LogCommand::AppendDelta {
                    tenant_id_bytes: tenant,
                    operation: 0,
                    hashed_key: [i; 32],
                    chunk_refs: vec![],
                    payload: vec![i; 8],
                    has_inline_data: true,
                },
                u64::from(i),
                1_000,
            );
        }
        assert_eq!(inner.deltas.len(), 5);
        assert_eq!(store.len(), 5);

        // No consumers registered → gc_boundary() is None → no-op.
        inner.prune_deltas_below_gc_boundary();
        assert_eq!(inner.deltas.len(), 5, "no consumers: prune is a no-op");

        // The replicated command is the production prune trigger.
        let _ = inner.apply_command_at(
            &LogCommand::AdvanceWatermark {
                consumer: "hydrator".into(),
                position: 3,
            },
            6,
            1_100,
        );
        assert_eq!(inner.deltas.len(), 3, "deltas below boundary pruned");
        assert_eq!(
            inner.deltas[0].header.sequence,
            SequenceNumber(3),
            "earliest visible sequence == gc boundary"
        );
        assert_eq!(inner.tip, 5, "tip is monotonic, unaffected by pruning");
        // I-SF6: pruned deltas' offloads deleted at the canonical key.
        assert!(store
            .get(&derive_inline_key(&[1; 32], 1))
            .unwrap()
            .is_none());
        assert!(store
            .get(&derive_inline_key(&[2; 32], 2))
            .unwrap()
            .is_none());
        assert!(store
            .get(&derive_inline_key(&[3; 32], 3))
            .unwrap()
            .is_some());
        assert_eq!(store.len(), 3);

        // Hydrator-style read from below the boundary: sequences 1-2
        // are unobtainable; first visible (3) > requested from (1) is
        // the documented gap evidence (ADR-040 §D6.3, #87).
        let from = SequenceNumber(1);
        let start = inner.deltas.partition_point(|d| d.header.sequence < from);
        let first_visible = inner.deltas[start..]
            .first()
            .map(|d| d.header.sequence)
            .expect("deltas remain above the boundary");
        assert!(
            first_visible > from,
            "gap evidence: first visible {first_visible:?} > requested {from:?}"
        );

        // A second consumer registering at a LOWER position lowers the
        // boundary but cannot resurrect pruned deltas — and prunes
        // nothing further.
        let _ = inner.apply_command_at(
            &LogCommand::AdvanceWatermark {
                consumer: "audit".into(),
                position: 2,
            },
            7,
            1_200,
        );
        assert_eq!(inner.deltas.len(), 3);

        // Both consumers past the tip → everything prunes; the Vec
        // (and therefore every future snapshot) is bounded.
        for consumer in ["hydrator", "audit"] {
            let _ = inner.apply_command_at(
                &LogCommand::AdvanceWatermark {
                    consumer: consumer.into(),
                    position: 10,
                },
                8,
                1_300,
            );
        }
        assert_eq!(inner.deltas, [] as [crate::delta::Delta; 0]);
        assert_eq!(store.len(), 0, "all inline offloads deleted (I-SF6)");
    }

    /// P3b — postcard snapshot round-trip: `build_snapshot` reads the
    /// offloaded ciphertext back from the inline store (I-SF5), and
    /// `install_snapshot` re-offloads it on the receiving node at the
    /// CANONICAL `derive_inline_key(hashed_key, sequence)` key — the
    /// #213 fix (it previously wrote at the plain hashed_key, which no
    /// reader ever derives).
    /// #373 item 2: a follower installed from a snapshot must hold the
    /// shard's range, lifecycle state and config. Before, the snapshot
    /// carried none of them and the follower kept its defaults.
    #[tokio::test(flavor = "multi_thread")]
    async fn snapshot_install_carries_range_state_and_config() {
        let mut a = fresh_inner();
        let range_start = [0x10u8; 32];
        let range_end = [0x80u8; 32];
        let _ = a.apply_command(
            &LogCommand::UpdateShardRange {
                range_start,
                range_end,
            },
            1,
        );
        let _ = a.apply_command(
            &LogCommand::SetShardState {
                state: crate::shard::ShardState::Splitting.as_u8(),
            },
            2,
        );
        let _ = a.apply_command(
            &LogCommand::SetShardConfig {
                max_delta_count: 7,
                max_byte_size: 8,
                inline_threshold_bytes: 9,
                inline_floor_bytes: 10,
                inline_ceiling_bytes: 11,
            },
            3,
        );
        let expected_config = a.config.clone();
        let mut sm_a = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(a)));
        let snapshot = sm_a.build_snapshot().await.expect("build_snapshot");

        let mut sm_b = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(fresh_inner())));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");
        let b = sm_b.inner.lock().await;
        assert_eq!((b.range_start, b.range_end), (range_start, range_end));
        assert_eq!(b.state, crate::shard::ShardState::Splitting);
        assert_eq!(b.config, expected_config);
    }

    /// #372 (#220's gap): chunk refcounts, placement and parked decrements
    /// ride the snapshot, so a node restored from one keeps them.
    #[tokio::test(flavor = "multi_thread")]
    async fn chunk_accounting_survives_a_snapshot_install() {
        let mut a = fresh_inner();
        let key = (OrgId(uuid::Uuid::from_u128(7)), ChunkId([3u8; 32]));
        let parked = (OrgId(uuid::Uuid::from_u128(7)), ChunkId([4u8; 32]));
        a.cluster_chunk_state.insert(
            key,
            ClusterChunkStateEntry {
                refcount: 2,
                placement: vec![1, 2, 3],
                tombstoned: false,
                created_ms: 11,
                original_len: 99,
                relocated: false,
            },
        );
        a.pending_chunk_decrements.insert(parked, 1);
        let mut sm_a = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(a)));
        let snapshot = sm_a.build_snapshot().await.expect("build_snapshot");

        let mut sm_b = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(fresh_inner())));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");
        let b = sm_b.inner.lock().await;
        let row = b.cluster_chunk_state.get(&key).expect("row restored");
        assert_eq!((row.refcount, row.placement.clone()), (2, vec![1, 2, 3]));
        assert_eq!((row.created_ms, row.original_len), (11, 99));
        assert_eq!(b.pending_chunk_decrements.get(&parked), Some(&1));
    }

    /// #372: a snapshot is on disk once built, and an empty machine (a
    /// restart) offers it back as the current snapshot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_built_snapshot_is_persisted_and_offered_after_a_restart() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let path = dir.path().join("shard.snapshot");
        let mut a = fresh_inner();
        let _ = a.apply_command(
            &LogCommand::SetShardState {
                state: crate::shard::ShardState::Splitting.as_u8(),
            },
            1,
        );
        a.last_applied_log = Some(openraft::LogId::new(
            <openraft::alias::CommittedLeaderIdOf<C> as openraft::vote::RaftLeaderId>::new(1, 1),
            1,
        ));
        let mut sm_a = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(a)))
            .with_snapshot_path(path.clone());
        let built = sm_a.build_snapshot().await.expect("build_snapshot");
        assert!(path.exists(), "persisted before the builder returns");

        let mut restarted =
            ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(fresh_inner())))
                .with_snapshot_path(path);
        let offered = restarted
            .get_current_snapshot()
            .await
            .unwrap()
            .expect("the persisted snapshot");
        assert_eq!(offered.meta.last_log_id, built.meta.last_log_id);
        assert_eq!(offered.snapshot.get_ref(), built.snapshot.get_ref());
    }

    /// An image written before #373 (no topology section) still installs.
    #[test]
    fn a_snapshot_without_a_topology_section_still_decodes() {
        let snap = ShardSnapshot {
            tip: 5,
            ..ShardSnapshot::default()
        };
        let bytes = postcard::to_stdvec(&snap).unwrap();
        let (decoded, topo, _chunks) = decode_snapshot(&bytes).unwrap();
        assert_eq!(decoded.tip, 5);
        assert!(topo.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn snapshot_postcard_round_trip_installs_inline_at_derived_key() {
        let (mut inner_a, store_a) = inner_with_store();
        let hashed_key = [0x42u8; 32];
        let payload = vec![0xAB, 0xCD, 0xEF];
        let _ = inner_a.apply_command_at(
            &LogCommand::AppendDelta {
                tenant_id_bytes: org(1),
                operation: 0,
                hashed_key,
                chunk_refs: vec![],
                payload: payload.clone(),
                has_inline_data: true,
            },
            1,
            1_000,
        );
        let derived = derive_inline_key(&hashed_key, 1);
        assert!(inner_a.deltas[0].payload.ciphertext.is_empty(), "offloaded");
        assert_eq!(
            store_a.get(&derived).unwrap().as_deref(),
            Some(&payload[..])
        );

        let mut sm_a = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(inner_a)));
        let snapshot = sm_a.build_snapshot().await.expect("build_snapshot");
        let bytes = snapshot.snapshot.get_ref().clone();
        // Postcard image carries the read-back ciphertext — both
        // snapshot paths share `snapshot_bytes`, so this also covers
        // `get_current_snapshot`'s readback.
        let decoded: ShardSnapshot = postcard::from_bytes(&bytes).expect("postcard image");
        assert_eq!(decoded.deltas.len(), 1);
        assert_eq!(decoded.deltas[0].ciphertext, payload, "inline readback");

        // Install into a fresh SM with its own (empty) inline store.
        let (inner_b, store_b) = inner_with_store();
        let mut sm_b = ShardStateMachine::new(Arc::new(tokio::sync::Mutex::new(inner_b)));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");

        let inner_b = sm_b.inner.lock().await;
        assert_eq!(inner_b.tip, 1);
        assert_eq!(inner_b.delta_count, 1);
        assert_eq!(inner_b.deltas.len(), 1);
        assert_eq!(inner_b.deltas[0].header.hashed_key, hashed_key);
        assert!(
            inner_b.deltas[0].payload.ciphertext.is_empty(),
            "re-offloaded on install"
        );
        // #213: readers derive the key with the sequence mixed in —
        // the install offload MUST land there, not at the plain key.
        assert_eq!(
            store_b.get(&derived).unwrap().as_deref(),
            Some(&payload[..]),
            "installed offload readable at the canonical derived key (#213)"
        );
        assert!(
            store_b.get(&hashed_key).unwrap().is_none(),
            "nothing written at the plain hashed_key"
        );
    }
}
