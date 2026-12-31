//! openraft state machine for Log shards.

#![allow(clippy::doc_markdown)]

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::OnceLock;

use futures::TryStreamExt;
use kiseki_common::ids::{ChunkId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::{derive_inline_key, InlineKey};
use kiseki_raft::VoterChanges;
use openraft::alias::{LogIdOf, SnapshotMetaOf, SnapshotOf, StoredMembershipOf};
use openraft::storage::{EntryResponder, RaftStateMachine, Snapshot};
use openraft::{EntryPayload, OptionalSend, RaftSnapshotBuilder, StoredMembership};
use prometheus::{register_int_counter_vec, IntCounterVec, Opts};
use serde::{Deserialize, Serialize};

use super::last_about::LastAbout;
use super::types::{LogResponse, LogTypeConfig};
use crate::counts::Counts;
use crate::delta::{Delta, DeltaHeader, DeltaPayload, OperationType};
use crate::intent::PerspectiveSeq;
use crate::leases::{
    GivenLeases, Judged, LeaseAnswer, LeaseChange, LeaseProof, Leases, TakenBefore,
};
use crate::pins::Pins;
use crate::raft_store::{IncorporateItem, InlinePayloadEntry, LogCommand, NewChunkMeta};
use crate::round::Voters;
use crate::settled::Settled;
use crate::splitting::{Begun, Born, Child, CutNote, JoinNote, Splits};
use crate::watermark::ConsumerWatermarks;

/// Whether `next` may follow `prev` in one batch (`I-L16`).
fn follows(prev: &IncorporateItem, next: &IncorporateItem) -> bool {
    let (a, b) = (&prev.perspective_seq, &next.perspective_seq);
    crate::shard_kernel::intent_follows(
        a.physical_ms,
        a.logical.into(),
        a.node_id.0,
        b.physical_ms,
        b.logical.into(),
        b.node_id.0,
    )
}

/// Intents that came to the log at or below the settled floor. They are late
/// copies of writes that the log has, or of writes never acknowledged.
fn below_floor_counter() -> &'static IntCounterVec {
    static C: OnceLock<IntCounterVec> = OnceLock::new();
    C.get_or_init(|| {
        register_int_counter_vec!(
            Opts::new(
                "kiseki_log_intent_below_floor_total",
                "Per-shard count of intents not applied because the settled floor had passed them"
            ),
            &["shard"],
        )
        .expect("kiseki-log: failed to register below_floor counter")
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
    /// by nothing today: a node counts an orphan's age itself (F-D7).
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
/// `cluster_chunk_state` is not in this struct.
/// They travel in the [`SnapshotChunks`] section after the topology (#372),
/// which closes #220's restart gap.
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
    /// Which intents the log has (ADR-047 Rev-3).
    settled: Settled,
    /// `LogCommand::SetMinAcks`.
    min_acks: Option<u32>,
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
/// snapshot, or a node restarted from one, lost every refcount and placement
/// at or below the snapshot. Once snapshots persist (#372) a
/// restart always goes through one, so the gap would be hit on every restart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SnapshotChunks {
    rows: Vec<(ChunkKeyBytes, ClusterChunkStateEntry)>,
    /// Always empty; kept for the format. It held decrements that came
    /// before their row (GH #241).
    pending_decrements: Vec<(ChunkKeyBytes, u64)>,
}

/// The shard's splits, a fourth section after [`SnapshotChunks`]. The fifth is its [`Pins`],
/// the sixth its [`Leases`], the seventh its [`Counts`].
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SnapshotSplits {
    splits: Splits,
    unborn: bool,
    born: Vec<Born>,
}

/// What an image holds. A section that an older one lacks is `None`.
type Sections = (
    ShardSnapshot,
    Option<SnapshotTopology>,
    Option<SnapshotChunks>,
    Option<SnapshotSplits>,
    Option<Pins>,
    Option<Leases>,
    Option<Counts>,
);

fn decode_snapshot(data: &[u8]) -> io::Result<Sections> {
    let bad = |e| io::Error::new(io::ErrorKind::InvalidData, e);
    let (snap, rest): (ShardSnapshot, &[u8]) = postcard::take_from_bytes(data).map_err(bad)?;
    if rest.is_empty() {
        return Ok((snap, None, None, None, None, None, None));
    }
    let (topology, rest): (SnapshotTopology, &[u8]) =
        postcard::take_from_bytes(rest).map_err(bad)?;
    if rest.is_empty() {
        return Ok((snap, Some(topology), None, None, None, None, None));
    }
    let (chunks, rest) = postcard::take_from_bytes(rest).map_err(bad)?;
    if rest.is_empty() {
        return Ok((snap, Some(topology), Some(chunks), None, None, None, None));
    }
    let (splits, rest) = postcard::take_from_bytes(rest).map_err(bad)?;
    let all = (snap, Some(topology), Some(chunks), Some(splits));
    let (snap, topology, chunks, splits) = all;
    if rest.is_empty() {
        return Ok((snap, topology, chunks, splits, None, None, None));
    }
    let (pins, rest) = postcard::take_from_bytes(rest).map_err(bad)?;
    if rest.is_empty() {
        return Ok((snap, topology, chunks, splits, Some(pins), None, None));
    }
    let (leases, rest) = postcard::take_from_bytes(rest).map_err(bad)?;
    let counts = if rest.is_empty() {
        None
    } else {
        Some(postcard::from_bytes(rest).map_err(bad)?)
    };
    let (pins, leases) = (Some(pins), Some(leases));
    Ok((snap, topology, chunks, splits, pins, leases, counts))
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
            operation: d.header.operation.code(),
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
                operation: OperationType::from_code(self.operation),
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

/// What a delta counts for in [`ShardInfo::byte_size`](crate::shard::ShardInfo): its content,
/// and 128 for its header.
fn size_of(delta: &Delta) -> u64 {
    u64::from(delta.header.payload_size) + 128
}

/// The bytes of the small objects that come with a delta.
fn payload_bytes(of: &[InlinePayloadEntry]) -> u64 {
    of.iter().map(|entry| entry.payload.len() as u64).sum()
}

/// Inner state for the shard state machine.
pub struct ShardSmInner {
    pub(crate) delta_count: u64,
    pub(crate) tip: u64,
    pub(crate) maintenance: bool,
    deltas: Vec<Delta>,
    /// What [`size_of`] says of all `deltas`. Every write asks this machine something, so
    /// no answer may go through all that it has.
    byte_size: u64,
    pub(crate) watermarks: ConsumerWatermarks,
    pub(crate) shard_id: ShardId,
    pub(crate) tenant_id: OrgId,
    pub(crate) last_applied_log: Option<LogIdOf<C>>,
    pub(crate) last_membership: StoredMembershipOf<C>,
    /// Inline content store for small files (ADR-030, I-SF5).
    /// When set, inline payloads are offloaded to this store on apply
    /// and cleared from in-memory deltas.
    pub(crate) inline_store: Option<Arc<dyn kiseki_common::inline_store::InlineStore>>,
    /// I-SF5: noted when small objects' bytes may be missing on this node.
    pub(crate) payload_mark: Option<Arc<crate::payloads::PayloadMark>>,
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
    /// Which intents the log has (ADR-047 Rev-3): the gate against applying
    /// one twice.
    pub(crate) settled: Settled,
    /// The copies an acknowledged intent has (`LogCommand::SetMinAcks`).
    pub(crate) min_acks: Option<u32>,
    /// The shard's splits (ADR-033 §3a).
    pub(crate) splits: Splits,
    /// The shard was made by a split, and its log has no birth yet. The nodes
    /// that open it then know so; its log takes nothing else before.
    pub(crate) unborn: bool,
    /// The splits it comes from, the first one first.
    pub(crate) born: Vec<Born>,
    /// The sequences the floor has passed since the node's prune last asked
    /// ([`Self::take_passed`]). Local, not replicated. `None` after a
    /// snapshot: which ones it passed is not known then.
    passed: Option<BTreeSet<PerspectiveSeq>>,
    /// Up to where the log says something about a name. Local, not replicated.
    pub(super) last_about: LastAbout,
    /// Chunks whose row lost its last reference since the node's reclaim
    /// sweep last asked ([`Self::take_tombstoned`]). Local, not replicated:
    /// a snapshot install and a log replay fill it again.
    pub(crate) newly_tombstoned: Vec<(OrgId, ChunkId)>,
    /// The shard's read pins (`I-V4`).
    pub(crate) pins: Pins,
    /// The leases on its files (`I-NG10`).
    pub(crate) leases: Leases,
    /// Who counts the references, if the shard is part of a merge (ADR-034 §2b).
    pub(crate) counts: Counts,
    /// The bytes of small objects that this replica has applied since it was opened
    /// (`I-SF7`). Local, not replicated.
    pub(crate) inline_bytes: std::sync::atomic::AtomicU64,
    /// See [`crate::shard::TakenIn::bytes`]. Local, not replicated.
    taken_in: u64,
    /// See [`crate::shard::TakenIn::deltas`]. Local, not replicated.
    deltas_taken_in: u64,
}

impl Voters {
    pub(crate) fn of(stored: &StoredMembershipOf<C>) -> Self {
        let membership = stored.membership();
        Self {
            ids: membership.voter_ids().collect(),
            index: stored.log_id().as_ref().map_or(0, |id| id.index),
            joint: membership.get_joint_config().len() > 1,
        }
    }
}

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

    /// [`Self::write_refusal`], or `Some(OutOfRange)`: the leader checks the
    /// range before it proposes (`precheck_append`), and the range can be
    /// narrowed in between (ADR-033 §3a). An intent is not judged by it here:
    /// it may have been acknowledged.
    fn append_refusal(&self, operation: u8, hashed_key: &[u8; 32]) -> Option<LogResponse> {
        self.write_refusal().or_else(|| {
            (!self.takes(OperationType::from_code(operation), hashed_key))
                .then_some(LogResponse::OutOfRange)
        })
    }

    /// Whether an entry with `hashed_key` belongs in the shard.
    pub(crate) fn takes(&self, operation: OperationType, hashed_key: &[u8; 32]) -> bool {
        !operation.goes_by_key() || self.has_key(hashed_key)
    }

    /// Whether the key is in the shard's range.
    pub(crate) fn has_key(&self, hashed_key: &[u8; 32]) -> bool {
        kiseki_common::shard_range::key_in_shard_range_bytes32(
            hashed_key,
            &self.range_start,
            &self.range_end,
        )
    }

    /// ADR-059 D7: up to where a node has to have applied this shard's log to know
    /// all that it says about the names with these `keys`. `None`: the shard does
    /// not have one of them.
    pub(crate) fn last_about(&self, keys: &[[u8; 32]]) -> Option<SequenceNumber> {
        let has = keys.iter().all(|key| self.has_key(key));
        has.then(|| SequenceNumber(self.last_about.of(keys)))
    }

    /// How many of the log's first deltas may leave it (`I-L4`): every consumer has passed
    /// them, and every read pin. None if there is no consumer.
    pub(crate) fn may_go(&self) -> usize {
        let Some(consumers) = self.watermarks.gc_boundary() else {
            return 0;
        };
        let pins = self.pins.bound(SequenceNumber(u64::MAX));
        // They are in the order of their sequences.
        self.deltas.partition_point(|d| {
            crate::shard_kernel::is_delta_gc_eligible(d.header.sequence.0, consumers.0, pins.0)
        })
    }

    /// The log no longer has its first `cut` deltas.
    pub(crate) fn forget_first(&mut self, cut: usize) {
        self.last_about.forget(&self.deltas[..cut]);
        self.byte_size -= self.deltas.drain(..cut).map(|d| size_of(&d)).sum::<u64>();
    }

    /// What the log has, by sequence.
    pub(crate) fn deltas(&self) -> &[Delta] {
        &self.deltas
    }

    /// Takes the deltas of a snapshot instead of its own, with their payloads in the inline store.
    fn replace_deltas(&mut self, of_snapshot: &[SerializableDelta]) {
        // What the state named until now.
        let named = |deltas: &[Delta]| -> std::collections::HashSet<InlineKey> {
            let headers = deltas.iter().map(|delta| &delta.header);
            let apart = headers.filter(|header| header.has_inline_data);
            let key = |h: &DeltaHeader| derive_inline_key(h.shard_id, &h.hashed_key, h.sequence.0);
            apart.map(key).collect()
        };
        let before = named(self.deltas());
        // Restore deltas, offloading inline content to the store if available.
        let deltas: Vec<Delta> = of_snapshot
            .iter()
            .map(|sd| {
                let delta = sd.to_delta();
                if delta.header.has_inline_data && !sd.ciphertext.is_empty() {
                    if let Some(ref store) = self.inline_store {
                        // #213: the offload key MUST be the canonical
                        // derive_inline_key(hashed_key, sequence) — the
                        // read paths (read_deltas, snapshot_bytes, GC
                        // deletes) all derive with the sequence mixed
                        // in. Writing at the plain hashed_key left every
                        // snapshot-installed inline payload unreadable.
                        let key = derive_inline_key(
                            delta.header.shard_id,
                            &delta.header.hashed_key,
                            delta.header.sequence.0,
                        );
                        let _ = store.put(&key, &sd.ciphertext);
                    }
                }
                // Clear ciphertext from in-memory delta if store is available.
                if delta.header.has_inline_data && self.inline_store.is_some() {
                    let mut d = delta;
                    d.payload.ciphertext = Vec::new();
                    d
                } else {
                    delta
                }
            })
            .collect();
        let now = named(&deltas);
        self.set_deltas(deltas);
        // Nobody would find them any more.
        let gone: Vec<_> = before.difference(&now).copied().collect();
        if let Some(store) = self.inline_store.as_ref().filter(|_| !gone.is_empty()) {
            if let Err(e) = store.delete_many(&gone) {
                tracing::warn!(left = gone.len(), error = %e, "payloads that the snapshot does not have stay in the store");
            }
        }
    }

    /// The log has `deltas`, which are in the order of their sequences, and nothing else.
    pub(crate) fn set_deltas(&mut self, deltas: Vec<Delta>) {
        self.byte_size = deltas.iter().map(size_of).sum();
        self.deltas = deltas;
    }

    /// The bytes that the log's deltas count for.
    pub(crate) fn byte_size(&self) -> u64 {
        self.byte_size
    }

    pub(crate) fn new(shard_id: ShardId, tenant_id: OrgId) -> Self {
        Self {
            delta_count: 0,
            tip: 0,
            maintenance: false,
            deltas: Vec::new(),
            byte_size: 0,
            watermarks: ConsumerWatermarks::new(),
            shard_id,
            tenant_id,
            last_applied_log: None,
            last_membership: StoredMembershipOf::<C>::default(),
            inline_store: None,
            payload_mark: None,
            placement_overrides: None,
            cluster_chunk_state: HashMap::new(),
            // Default range covers the full 256-bit key space — a
            // single-shard cluster owns everything until split.
            range_start: [0u8; 32],
            range_end: [0xFFu8; 32],
            state: crate::shard::ShardState::Healthy,
            config: crate::shard::ShardConfig::default(),
            settled: Settled::default(),
            min_acks: None,
            splits: Splits::default(),
            unborn: false,
            born: Vec::new(),
            passed: Some(BTreeSet::new()),
            last_about: LastAbout::default(),
            newly_tombstoned: Vec::new(),
            pins: Pins::default(),
            leases: Leases::default(),
            counts: Counts::default(),
            inline_bytes: std::sync::atomic::AtomicU64::default(),
            taken_in: 0,
            deltas_taken_in: 0,
        }
    }

    pub(crate) fn taken_in(&self) -> crate::shard::TakenIn {
        let floor = self.settled.floor();
        crate::shard::TakenIn {
            bytes: self.taken_in,
            deltas: self.deltas_taken_in,
            log_ms: floor.map_or(0, |floor| floor.0.physical_ms),
        }
    }

    /// What the shard's voter on this node has to know.
    pub(crate) fn for_voter(&self) -> crate::voter::Applied {
        let bar = |number, from, index| crate::voter::Bar {
            number,
            from,
            index,
        };
        let begun = self.splits.begun();
        let to_cut = begun.filter(|b| self.splits.child(b.number).is_none());
        crate::voter::Applied {
            floor: self.settled.floor(),
            index: self.last_applied_log.as_ref().map_or(0, |id| id.index),
            to_cut: to_cut.map(|b| bar(b.number, b.midpoint, b.index)),
            cut: (self.splits.children().iter())
                .map(|c| bar(c.number, c.start, c.index))
                .collect(),
            unborn: self.unborn,
        }
    }

    /// The voters of the last applied membership.
    pub(crate) fn applied_voters(&self) -> Voters {
        Voters::of(&self.last_membership)
    }

    /// The disk that the last applied membership names for `node`.
    pub(crate) fn applied_disk(&self, node: u64) -> Option<kiseki_raft::DiskId> {
        let mut nodes = self.last_membership.nodes();
        nodes.find(|(id, _)| **id == node)?.1.disk
    }

    /// The sequences the floor has passed since the last call; `None` if a
    /// snapshot raised it meanwhile.
    pub(crate) fn take_passed(&mut self) -> Option<BTreeSet<PerspectiveSeq>> {
        self.passed.replace(BTreeSet::new())
    }

    /// Apply `SettleFloor` (ADR-047 R3-2). No effect under another
    /// membership than the one the round was counted with.
    fn settle_floor(&mut self, floor: PerspectiveSeq, membership_index: u64) -> LogResponse {
        if self.membership_is(membership_index) {
            let passed = self.settled.settle(floor);
            if let Some(all) = &mut self.passed {
                all.extend(passed);
            }
        }
        LogResponse::Ok
    }

    /// Whether the applied membership is the one at `index`.
    fn membership_is(&self, index: u64) -> bool {
        let applied = self.last_membership.log_id().as_ref();
        applied.is_some_and(|id| id.index == index)
    }

    /// Whether the shard may be told its range: only while no split or merge
    /// has made it what it is.
    fn range_may_be_told(&self) -> bool {
        let splits = &self.splits;
        splits.begun().is_none() && splits.children().is_empty() && self.born.is_empty()
    }

    /// Apply `BeginSplit`.
    fn begin_split(&mut self, split: Begun) -> LogResponse {
        let inside = split.midpoint > self.range_start && split.midpoint < self.range_end;
        if inside {
            self.begin(split)
        } else {
            LogResponse::SplitForbids
        }
    }

    /// Apply `BeginMerge`: a split whose upper half is the whole range.
    fn begin_merge(&mut self, number: u64, into: ShardId, index: u64) -> LogResponse {
        if self.range_start >= self.range_end || into == self.shard_id {
            return LogResponse::SplitForbids;
        }
        self.begin(Begun {
            number,
            child: into,
            midpoint: self.range_start,
            index,
            whole: true,
        })
    }

    fn begin(&mut self, split: Begun) -> LogResponse {
        // Its counts are not complete, and nobody else could take what is missing.
        if self.counts.taking().is_some() {
            return LogResponse::SplitForbids;
        }
        let free = crate::shard_kernel::split_admits(self.effective_state().as_u8());
        if !(free && self.splits.may_begin(split.number)) {
            return LogResponse::SplitForbids;
        }
        self.splits.begin(split);
        self.state = crate::shard::ShardState::Splitting;
        LogResponse::Ok
    }

    /// Apply `AbortSplit`.
    fn abort_split(&mut self, number: u64) -> LogResponse {
        let Some(was_begun) = self.splits.abort(number) else {
            return LogResponse::SplitForbids;
        };
        if was_begun {
            self.state = crate::shard::ShardState::Healthy;
        }
        LogResponse::Ok
    }

    /// Apply `CutSplit`: a delta at the cut, and in the same step the shard is
    /// the lower half.
    fn cut_split(&mut self, number: u64, membership_index: u64, log_index: u64) -> LogResponse {
        if let Some(refused) = self.write_refusal() {
            return refused;
        }
        let begun = self.splits.to_cut(number).cloned();
        let Some(begun) = begun.filter(|_| self.membership_is(membership_index)) else {
            return LogResponse::SplitForbids;
        };
        let note = CutNote {
            child: begun.child,
            start: begun.midpoint,
            end: self.range_end,
        };
        let whole = begun.whole;
        let kind = if whole {
            OperationType::ShardLeave
        } else {
            OperationType::ShardCut
        };
        let cut = self.append_own(kind, &note.start, &note, log_index);
        let mut born = self.born.clone();
        born.push(Born {
            of: self.shard_id,
            cut: SequenceNumber(cut),
            at: SequenceNumber(cut),
            whole,
        });
        self.splits.cut(Child {
            number,
            index: begun.index,
            born,
            shard: note.child,
            start: note.start,
            end: note.end,
            cut: SequenceNumber(cut),
            settled: self.settled.clone(),
            min_acks: self.min_acks,
        });
        self.leases.cut(number, whole);
        self.range_end = note.start;
        LogResponse::Appended(cut)
    }

    /// Apply `EndSplit`.
    fn end_split(&mut self, number: u64) -> LogResponse {
        if !self.splits.end(number) {
            return LogResponse::SplitForbids;
        }
        if self.counts.are_being_taken() {
            self.give_counts_to(number);
        }
        self.leases.end_split();
        self.state = crate::shard::ShardState::Healthy;
        LogResponse::Ok
    }

    /// Apply `Birth`: the log goes on where the other one was cut. That its
    /// tip is 0 is what makes it the first, and not `unborn`: a node that
    /// joins later opens the shard as any other.
    fn birth(&mut self, part: &Child, leases: &GivenLeases, log_index: u64) -> LogResponse {
        if self.tip != 0 {
            return LogResponse::Ok;
        }
        self.leases = Leases::born(leases);
        self.unborn = false;
        self.born.clone_from(&part.born);
        self.tip = part.cut.0;
        self.range_start = part.start;
        self.range_end = part.end;
        self.settled = part.settled.clone();
        self.min_acks = part.min_acks;
        let note = CutNote {
            child: part.shard,
            start: part.start,
            end: part.end,
        };
        let birth = OperationType::ShardBirth;
        LogResponse::Appended(self.append_own(birth, &part.start, &note, log_index))
    }

    /// Apply `Join`: the shard also has the range of the one below, and knows
    /// which intents that one's log had. Maintenance does not refuse it: the
    /// merge is decided, and until here nobody takes writes for that range.
    fn join(&mut self, part: &Child, leases: &GivenLeases, log_index: u64) -> LogResponse {
        let Some(from) = part.born.last() else {
            return LogResponse::SplitForbids;
        };
        if self.counts.taking().is_some_and(|t| t.from != from.of) {
            return LogResponse::SplitForbids;
        }
        let same = |b: &Born| (b.of, b.cut) == (from.of, from.cut);
        if self.born.iter().any(same) {
            return LogResponse::Ok;
        }
        let below = part.shard == self.shard_id && part.end == self.range_start;
        if !below || self.splits.begun().is_some() || !self.settled.join(&part.settled) {
            return LogResponse::SplitForbids;
        }
        self.min_acks = self.min_acks.max(part.min_acks);
        self.leases.join(leases);
        self.range_start = part.start;
        let note = JoinNote {
            from: from.of,
            cut: from.cut,
        };
        let join = OperationType::ShardJoin;
        let at = SequenceNumber(self.append_own(join, &part.start, &note, log_index));
        // Its own line came to it before the cut, and all of it comes here now.
        let line = part.born.iter().map(|b| Born { at, ..*b });
        self.born.extend(line);
        LogResponse::Appended(at.0)
    }

    /// Apply `JoinWithCounts`.
    fn join_with_counts(
        &mut self,
        part: &Child,
        leases: &GivenLeases,
        log_index: u64,
    ) -> LogResponse {
        let joined = self.join(part, leases, log_index);
        if let (LogResponse::Appended(_), Some(from)) = (&joined, part.born.last()) {
            self.counts.begin_to_take(from.of);
        }
        joined
    }

    /// Apply `SealCounts`: merge `number` is cut, and the shard gives up no reference while the
    /// other one reads its rows.
    fn seal_counts(&mut self, number: u64) -> LogResponse {
        let begun = self.splits.begun();
        let is_merge = begun.is_some_and(|b| b.whole && b.number == number);
        if !is_merge || self.splits.child(number).is_none() {
            return LogResponse::SplitForbids;
        }
        self.counts.seal();
        LogResponse::Ok
    }

    /// The living rows, in the order of their keys, that come after `after`. `None`: the shard is
    /// not sealed here, so they can still change.
    pub(crate) fn rows_to_give(
        &self,
        after: Option<crate::counts::RowKey>,
    ) -> Option<Vec<(crate::counts::RowKey, ClusterChunkStateEntry)>> {
        if !self.counts.are_being_taken() {
            return None;
        }
        let rows = self.cluster_chunk_state.iter();
        let living = rows.filter(|(_, row)| !row.tombstoned);
        let living = living.map(|(key, row)| (crate::counts::key_of(key), row));
        let to_come = living.filter(|(key, _)| after.is_none_or(|after| *key > after));
        let mut rows: Vec<_> = to_come.map(|(key, row)| (key, row.clone())).collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        Some(rows)
    }

    /// Apply `TakeCounts`. No effect unless it is the next part.
    fn take_counts(&mut self, part: &crate::counts::CountsPart) -> LogResponse {
        if !self.counts.is_next(part) {
            return LogResponse::SplitForbids;
        }
        for (key, row) in &part.rows {
            self.take_row(crate::counts::chunk_of(*key), row);
        }
        self.counts.took(part);
        LogResponse::Ok
    }

    /// The shard counts what `row` counts, too. If it counts the chunk already, its own place is
    /// right as well: where its writer had a quorum, nothing was freed while it lived (`I-L5`).
    fn take_row(&mut self, key: (OrgId, ChunkId), row: &ClusterChunkStateEntry) {
        if let Some(own) = self.cluster_chunk_state.get_mut(&key) {
            if !own.tombstoned {
                own.refcount = own.refcount.saturating_add(row.refcount);
                return;
            }
        }
        let was_dead = self.cluster_chunk_state.insert(key, row.clone()).is_some();
        if was_dead {
            self.pins.revived(&key);
        }
        self.show_place(key);
    }

    /// Merge `number` is over, and the other shard has every living row: this one drops them.
    /// The dead ones stay, as a read pin can need one.
    fn give_counts_to(&mut self, number: u64) {
        let Some(to) = self.splits.child(number).map(|part| part.shard) else {
            return;
        };
        let rows = self.cluster_chunk_state.iter();
        let living = rows.filter(|(_, row)| !row.tombstoned);
        let living: Vec<_> = living.map(|(key, _)| *key).collect();
        for key in living {
            self.cluster_chunk_state.remove(&key);
            self.show_place(key);
        }
        self.counts.gone(to);
    }

    /// Whether the shard has taken all that `from` had. A part that `from`
    /// gave when it was split is not that.
    pub(crate) fn has_joined(&self, from: ShardId) -> bool {
        self.born.iter().any(|b| b.whole && b.of == from)
    }

    /// Append an entry that the log itself makes.
    fn append_own(
        &mut self,
        kind: OperationType,
        key: &[u8; 32],
        note: &impl Serialize,
        log_index: u64,
    ) -> u64 {
        let payload = postcard::to_stdvec(note).unwrap_or_default();
        let tenant = *self.tenant_id.0.as_bytes();
        self.append_delta_inner(
            &tenant,
            kind.code(),
            key,
            &[],
            &payload,
            false,
            log_index,
            &mut Vec::new(),
        )
    }

    /// Apply one `IncorporateItem` (single or batch element). Returns the tip
    /// afterwards: unchanged when the log has the intent already, or when the
    /// settled floor has ruled it out (ADR-047 R3-1).
    ///
    /// Inline payloads are NOT written here — they accumulate in
    /// `inline_batch` (payloads borrowed from the command, zero
    /// copies) so the caller commits ONE `put_many` per applied Raft
    /// entry regardless of item count (#212).
    fn apply_one_incorporate<'a>(
        &mut self,
        item: &'a IncorporateItem,
        log_index: u64,
        inline_batch: &mut Vec<(InlineKey, &'a [u8])>,
    ) -> u64 {
        let seq = PerspectiveSeq(item.perspective_seq);
        let new = kiseki_tracing::hot_span!("sm.settled_enter", { self.settled.enter(seq) });
        if !new {
            if self.settled.is_below(seq) {
                below_floor_counter()
                    .with_label_values(&[&self.shard_id.0.to_string()])
                    .inc();
            }
            return self.tip;
        }
        // ADR-033 §3a: the voters had stopped taking it before the cut, so
        // nobody was told that it is stored. It is settled all the same, or
        // the floor would wait for it.
        let by_key = OperationType::from_code(item.operation).goes_by_key();
        if by_key && self.splits.gave_away(&item.hashed_key) {
            return self.tip;
        }
        // Chunk rows, the delta and `settled` change in one hold of the lock.
        // ADR-047 hot-path timer (sm.apply_new_chunks) — chunk_meta
        // table updates (one row per new chunk).
        kiseki_tracing::hot_span!("sm.apply_new_chunks", {
            self.apply_chunk_refs(
                &item.tenant_id_bytes,
                item.operation,
                &item.chunk_refs,
                item.has_inline_data,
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
        // the per-entry `put_many` happens in `apply_command`
        // (#212: one durable commit per applied Raft entry).
        self.taken_in += payload_bytes(&item.inline_payloads);
        if !item.inline_payloads.is_empty() && self.inline_store.is_some() {
            inline_batch.extend(
                item.inline_payloads
                    .iter()
                    .map(|entry| (InlineKey::Object(entry.chunk_id), entry.payload.as_slice())),
            );
        }
        // ADR-047 hot-path timer (sm.append_delta_inner) — THE
        // per-apply cost: tip bump + delta append + (optional)
        // inline offload. Per the escalation this is one of the
        // candidates for the unattributed budget tail.
        kiseki_tracing::hot_span!("sm.append_delta_inner", {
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
        self.tip
    }

    /// Apply an item that was acknowledged as an intent. A creation is then about
    /// the name of its key and about no other. The same item in
    /// [`LogCommand::Once`] can be a new version of a file that has another name by
    /// now.
    fn apply_intent<'a>(
        &mut self,
        item: &'a IncorporateItem,
        log_index: u64,
        inline_batch: &mut Vec<(InlineKey, &'a [u8])>,
    ) -> u64 {
        let (others, before) = (self.last_about.of(&[]), self.tip);
        let tip = self.apply_one_incorporate(item, log_index, inline_batch);
        let create = OperationType::from_code(item.operation) == OperationType::Create;
        if create && tip > before {
            self.last_about.entry(others);
            self.last_about.created(item.hashed_key, tip);
        }
        tip
    }

    /// Apply `Once` or `FencedOnce`: first whether the change belongs here, then its leases, and
    /// only then whether the log has it (`I-NG18`). A shard that has given all its keys away takes
    /// none, so what is under a lease goes where the lease went.
    fn once(&mut self, item: &IncorporateItem, proofs: &[LeaseProof], index: u64) -> LogResponse {
        if let Some(refused) = self.append_refusal(item.operation, &item.hashed_key) {
            return refused;
        }
        let seq = PerspectiveSeq(item.perspective_seq);
        let is_below = self.settled.is_below(seq);
        let is_there = self.settled.covers(seq);
        match self.leases.judge(proofs, is_there) {
            Judged::Fenced { current } => LogResponse::Fenced {
                current,
                taken_before: match (is_below, is_there) {
                    (true, _) => TakenBefore::NotKnown,
                    (false, true) => TakenBefore::Yes,
                    (false, false) => TakenBefore::No,
                },
            },
            Judged::IsThere if is_below => LogResponse::RuledOut(self.tip),
            Judged::IsThere => LogResponse::Appended(self.tip),
            Judged::Goes => {
                let mut inline_batch = Vec::new();
                let tip = self.apply_one_incorporate(item, index, &mut inline_batch);
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(tip)
            }
        }
    }

    /// Apply `Lease`. A file leaves the shard by a cut only. So it is here if it was after the
    /// shard's last one, and if not the whole range is gone (ADR-042 §9.1, L1).
    fn lease(&mut self, change: &LeaseChange, cut: Option<u64>) -> LeaseAnswer {
        if self.has_given_all() || cut != self.splits.last_cut() {
            return LeaseAnswer::LookAgain;
        }
        self.leases.change(change)
    }

    /// Whether the shard is being merged into another one, or is.
    pub(crate) fn has_given_all(&self) -> bool {
        self.range_start >= self.range_end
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
        if (entry.tombstoned && !self.pins.keep(&key))
            || entry.placement.get(i) != Some(&from)
            || entry.placement.contains(&to)
        {
            return false;
        }
        entry.placement[i] = to;
        entry.relocated = true;
        self.show_place(key);
        true
    }

    /// Whether an object or a read pin needs the chunk of this row.
    fn is_needed(&self, key: &(OrgId, ChunkId), row: &ClusterChunkStateEntry) -> bool {
        !row.tombstoned || self.pins.keep(key)
    }

    /// The row as everybody has to take it who asks whether the chunk is needed. If only a read
    /// pin needs it, its count is 0 and it is not tombstoned: it is kept, moved and repaired as
    /// any other one.
    pub(crate) fn chunk_row(&self, key: &(OrgId, ChunkId)) -> Option<ClusterChunkStateEntry> {
        self.cluster_chunk_state
            .get(key)
            .map(|row| self.as_needed(key, row))
    }

    /// The chunks whose [`Self::chunk_row`] is not tombstoned.
    pub(crate) fn needed_chunks(&self) -> Vec<ChunkId> {
        let rows = self.cluster_chunk_state.iter();
        let needed = rows.filter(|(key, row)| self.is_needed(key, row));
        needed.map(|(key, _)| key.1).collect()
    }

    /// See [`Self::chunk_row`].
    pub(crate) fn as_needed(
        &self,
        key: &(OrgId, ChunkId),
        row: &ClusterChunkStateEntry,
    ) -> ClusterChunkStateEntry {
        ClusterChunkStateEntry {
            tombstoned: !self.is_needed(key, row),
            ..row.clone()
        }
    }

    /// No read pin keeps these any more. Now the reclaim sweep has to hear of them.
    fn let_go(&mut self, chunks: Vec<(OrgId, ChunkId)>) {
        for key in &chunks {
            self.show_place(*key);
        }
        self.newly_tombstoned.extend(chunks);
    }

    /// Bring the node's index of places up to date with one row, after a
    /// change of its place or of whether it lives (I-L5).
    fn show_place(&self, key: (OrgId, ChunkId)) {
        if let Some(o) = &self.placement_overrides {
            let row = self.cluster_chunk_state.get(&key);
            let row = row.filter(|e| self.is_needed(&key, e));
            let place = row.map(|e| &e.placement[..]);
            o.row((self.shard_id, key.0), key.1, place);
        }
    }

    /// D28k: attach the node's index of places and fill it from the rows
    /// applied before it was attached (log replay at boot).
    pub(crate) fn attach_placement_overrides(
        &mut self,
        overrides: Arc<kiseki_common::placement_overrides::PlacementOverrides>,
    ) {
        let rows = self.cluster_chunk_state.iter();
        let living = rows.filter(|(key, e)| self.is_needed(key, e));
        overrides.shard(
            self.shard_id,
            living.map(|((tenant, chunk), e)| (*tenant, *chunk, &e.placement[..])),
        );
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
        inline_batch: &mut Vec<(InlineKey, &'a [u8])>,
    ) -> u64 {
        // I-L3: the proven next sequence; an apply only appends above the tip.
        self.tip = crate::shard_kernel::next_delta_sequence(self.tip);
        self.delta_count += 1;
        let next_seq = SequenceNumber(self.tip);

        #[allow(clippy::cast_possible_truncation)]
        let payload_size = payload.len() as u32;

        let op = OperationType::from_code(operation);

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
        // per-entry batch — committed by `apply_command` in ONE
        // `put_many` per applied Raft entry (#212). Clearing semantics
        // match the old per-delta `store.put` whose Result was
        // discarded: ciphertext is cleared regardless of put outcome.
        let ciphertext = if has_inline_data && self.inline_store.is_some() {
            inline_batch.push((
                derive_inline_key(self.shard_id, hashed_key, self.tip),
                payload,
            ));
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

        self.byte_size += size_of(&delta);
        self.deltas.push(delta);
        self.last_about.entry(self.tip);
        self.taken_in += self.deltas.last().map_or(0, size_of);
        self.deltas_taken_in += 1;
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
    /// exists gains it. The gateway names every chunk of the object in
    /// `new_chunks`, those it already had included. Only `Create` counts: no other operation is
    /// emitted with new references. An inline object counts none (GH #263):
    /// its bytes are with the delta, and its delete gives none up
    /// (`CompositionStore::released_with`).
    fn apply_chunk_refs(
        &mut self,
        tenant_id_bytes: &[u8; 16],
        operation: u8,
        chunk_refs: &[kiseki_common::ids::ChunkRef],
        has_inline_data: bool,
        new_chunks: &[NewChunkMeta],
        log_index: u64,
    ) {
        let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
        let mut references: std::collections::BTreeMap<[u8; 32], u64> =
            std::collections::BTreeMap::new();
        let creates = OperationType::from_code(operation) == OperationType::Create;
        if creates && !has_inline_data {
            for c in chunk_refs {
                *references.entry(c.chunk_id.0).or_insert(0) += 1;
            }
        }
        for nc in new_chunks {
            let key = (tenant, ChunkId(nc.chunk_id));
            if let Some(row) = self.cluster_chunk_state.get_mut(&key) {
                // Existing row: keep its placement; its references are
                // added below. A dead one keeps nothing: this write sent the
                // bytes, or found them, where it says.
                if row.tombstoned && !nc.placement.is_empty() {
                    row.placement.clone_from(&nc.placement);
                }
                continue;
            }
            let refcount = references.remove(&nc.chunk_id).unwrap_or(1).max(1);
            self.cluster_chunk_state.insert(
                key,
                ClusterChunkStateEntry {
                    refcount,
                    placement: nc.placement.clone(),
                    tombstoned: false,
                    created_ms: log_index,
                    original_len: nc.original_len,
                    relocated: false,
                },
            );
            self.show_place(key);
        }
        for (chunk_id, n) in references {
            let key = (tenant, ChunkId(chunk_id));
            if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                entry.refcount = entry.refcount.saturating_add(n);
                if entry.tombstoned {
                    // Same revival `IncrementChunkRefcount` performs. The
                    // bytes are there: the write sent them again, or found
                    // them held less than a grace period ago
                    // (`kiseki_chunk::dying`).
                    tracing::info!(
                        shard = %self.shard_id.0,
                        tenant = %tenant.0,
                        chunk_id = ?chunk_id,
                        "Create references a tombstoned chunk — row revived",
                    );
                    entry.tombstoned = false;
                    self.pins.revived(&key);
                    self.show_place(key);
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
    fn flush_inline_batch(&self, batch: &[(InlineKey, &[u8])]) {
        if batch.is_empty() {
            return;
        }
        let bytes: usize = batch.iter().map(|(_, payload)| payload.len()).sum();
        self.inline_bytes
            .fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
        let Some(ref store) = self.inline_store else {
            return;
        };
        if let Err(e) = store.put_many(batch) {
            tracing::warn!(
                count = batch.len(),
                error = %e,
                "sm.apply: inline_store.put_many failed; retrying per-item",
            );
            let mut all_kept = true;
            for (key, payload) in batch {
                if let Err(e) = store.put(key, payload) {
                    all_kept = false;
                    tracing::warn!(
                        key = ?key,
                        error = %e,
                        "sm.apply: inline_store.put retry failed; other members are asked for it",
                    );
                }
            }
            // The log entry can be purged, and then only others have it.
            if let Some(mark) = self.payload_mark.as_ref().filter(|_| !all_kept) {
                if let Err(e) = mark.owe(self.tip) {
                    tracing::error!(error = %e, "I-SF5: missing payloads not noted on disk");
                }
            }
        }
    }

    /// The deltas below this may go (`I-L4`): every consumer has passed them, and every read
    /// pin. `None`: there is no consumer.
    pub(crate) fn gc_boundary(&self) -> Option<SequenceNumber> {
        let boundary = self.watermarks.gc_boundary()?;
        Some(self.pins.bound(boundary))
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
        let cut = self.may_go();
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
            let keys: Vec<InlineKey> = self.deltas[..cut]
                .iter()
                .filter(|d| d.header.has_inline_data)
                .map(|d| {
                    derive_inline_key(d.header.shard_id, &d.header.hashed_key, d.header.sequence.0)
                })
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
        self.forget_first(cut);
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
                        let key = derive_inline_key(
                            d.header.shard_id,
                            &d.header.hashed_key,
                            d.header.sequence.0,
                        );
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
            settled: self.settled.clone(),
            min_acks: self.min_acks,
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
        let chunks = SnapshotChunks {
            rows,
            pending_decrements: Vec::new(),
        };
        let mut data = postcard::to_stdvec(&snap).map_err(io::Error::other)?;
        data.extend(postcard::to_stdvec(&topology).map_err(io::Error::other)?);
        data.extend(postcard::to_stdvec(&chunks).map_err(io::Error::other)?);
        let splits = SnapshotSplits {
            splits: self.splits.clone(),
            unborn: self.unborn,
            born: self.born.clone(),
        };
        data.extend(postcard::to_stdvec(&splits).map_err(io::Error::other)?);
        data.extend(postcard::to_stdvec(&self.pins).map_err(io::Error::other)?);
        data.extend(postcard::to_stdvec(&self.leases).map_err(io::Error::other)?);
        data.extend(postcard::to_stdvec(&self.counts).map_err(io::Error::other)?);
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
        // The leader proposes nothing before the birth either, so a node that
        // does not know the shard as unborn applies the same.
        let births = matches!(
            cmd,
            LogCommand::Birth { .. } | LogCommand::BirthWithLeases { .. }
        );
        if self.unborn && !births {
            return LogResponse::SplitForbids;
        }
        match cmd {
            LogCommand::AppendDelta {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
            } => {
                if let Some(refused) = self.append_refusal(*operation, hashed_key) {
                    return refused;
                }
                // A dedup-hit write lands here (its chunk was not new on
                // the gateway's node): its references still count (#343).
                self.apply_chunk_refs(
                    tenant_id_bytes,
                    *operation,
                    chunk_refs,
                    *has_inline_data,
                    &[],
                    log_index,
                );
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
                if let Some(refused) = self.append_refusal(*operation, hashed_key) {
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
                    *has_inline_data,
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
                self.taken_in += payload_bytes(inline_payloads);
                if !inline_payloads.is_empty() && self.inline_store.is_some() {
                    inline_batch.extend(inline_payloads.iter().map(|entry| {
                        (InlineKey::Object(entry.chunk_id), entry.payload.as_slice())
                    }));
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
            // ADR-047: an async-committed intent. It applies once
            // (`apply_intent`).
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
                let tip = self.apply_intent(&item, log_index, &mut inline_batch);
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(tip)
            }
            // PART 8 §U — the batched variant. Each item runs through the
            // same per-item gate as the single variant (`apply_intent`);
            // the supervisor caps each drain pass at 1 000 items so a single
            // Raft round absorbs at most 1 000 intents. Returns the final tip
            // (post-batch), matching the single-variant shape.
            LogCommand::IncorporateIntents { items } => {
                if let Some(refused) = self.write_refusal() {
                    return refused;
                }
                if !items.windows(2).all(|pair| follows(&pair[0], &pair[1])) {
                    tracing::error!(
                        shard = %self.shard_id.0, intents = items.len(),
                        "a batch of intents out of order is refused; the leader that sent it has a defect",
                    );
                    return LogResponse::Disordered;
                }
                let mut last_tip = self.tip;
                // ONE inline-store commit for the whole entry (#212):
                // each item accumulates its payloads (borrowed from
                // `cmd`, zero copies); `flush_inline_batch` issues a
                // single `put_many` after the last item.
                let mut inline_batch = Vec::new();
                for item in items {
                    last_tip = self.apply_intent(item, log_index, &mut inline_batch);
                }
                self.flush_inline_batch(&inline_batch);
                LogResponse::Appended(last_tip)
            }
            LogCommand::Once { item } => self.once(item, &[], log_index),
            LogCommand::FencedOnce { item, proofs } => self.once(item, proofs, log_index),
            LogCommand::IncrementChunkRefcount {
                tenant_id_bytes,
                chunk_id,
            } => {
                if self.counts.sealed() {
                    return LogResponse::CountsElsewhere;
                }
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                    entry.refcount = entry.refcount.saturating_add(1);
                    // A new reference revives a tombstoned entry —
                    // unusual (would mean concurrent decrement +
                    // re-create) but defensible.
                    if std::mem::take(&mut entry.tombstoned) {
                        self.pins.revived(&key);
                        self.show_place(key);
                    }
                }
                LogResponse::Ok
            }
            LogCommand::SettleFloor {
                floor,
                membership_index,
            } => self.settle_floor(PerspectiveSeq(*floor), *membership_index),
            LogCommand::SetMinAcks { min_acks } => {
                self.min_acks.get_or_insert(*min_acks);
                LogResponse::Ok
            }
            LogCommand::BeginSplit {
                number,
                child,
                midpoint,
            } => self.begin_split(Begun {
                number: *number,
                child: *child,
                midpoint: *midpoint,
                index: log_index,
                whole: false,
            }),
            LogCommand::AbortSplit { number } => self.abort_split(*number),
            LogCommand::CutSplit {
                number,
                membership_index,
            } => self.cut_split(*number, *membership_index, log_index),
            LogCommand::EndSplit { number } => self.end_split(*number),
            LogCommand::Birth { part } => self.birth(part, &GivenLeases::default(), log_index),
            LogCommand::BirthWithLeases { part, leases } => self.birth(part, leases, log_index),
            LogCommand::BeginMerge { number, into } => self.begin_merge(*number, *into, log_index),
            LogCommand::Join { part } => self.join(part, &GivenLeases::default(), log_index),
            LogCommand::JoinWithLeases { part, leases } => self.join(part, leases, log_index),
            LogCommand::JoinWithCounts { part, leases } => {
                self.join_with_counts(part, leases, log_index)
            }
            LogCommand::SealCounts { number } => self.seal_counts(*number),
            LogCommand::TakeCounts { part } => self.take_counts(part),
            LogCommand::Lease { change, cut } => LogResponse::Lease(self.lease(change, *cut)),
            LogCommand::AgeLeases { after, ms } => {
                self.leases.add_to_ages(*after, *ms);
                LogResponse::Ok
            }
            LogCommand::MakePins { asked } => {
                // Nothing that it counts could be kept by one.
                if self.counts.gone_to().is_some() {
                    return LogResponse::CountsElsewhere;
                }
                let now = || {
                    let born_of = self.born.iter().map(|b| b.of).collect();
                    let range = (self.range_start, self.range_end);
                    (SequenceNumber(self.tip), range, born_of)
                };
                let made = asked.iter().map(|a| self.pins.make(*a, now, log_index));
                LogResponse::Pinned(made.collect())
            }
            LogCommand::ReleasePins { which } => {
                let free = self.pins.release(which);
                self.let_go(free);
                LogResponse::Ok
            }
            LogCommand::AgePins { after, ms } => {
                let free = self.pins.add_to_ages(*after, *ms);
                self.let_go(free);
                LogResponse::Ok
            }
            LogCommand::RelocateChunkFragment {
                tenant_id_bytes,
                chunk_id,
                slot,
                from,
                to,
            } => {
                if self.counts.are_being_taken() {
                    return LogResponse::CountsElsewhere;
                }
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                LogResponse::DecrementOutcome(self.relocate_chunk_fragment(key, *slot, *from, *to))
            }
            LogCommand::DecrementChunkRefcount {
                tenant_id_bytes,
                chunk_id,
            } => {
                if self.counts.sealed() {
                    return LogResponse::CountsElsewhere;
                }
                let tenant = OrgId(uuid::Uuid::from_bytes(*tenant_id_bytes));
                let key = (tenant, ChunkId(*chunk_id));
                let mut tombstoned_now = false;
                if let Some(entry) = self.cluster_chunk_state.get_mut(&key) {
                    let was_tombstoned = entry.tombstoned;
                    entry.refcount = entry.refcount.saturating_sub(1);
                    if !was_tombstoned && crate::shard_kernel::chunk_tombstones(entry.refcount) {
                        entry.tombstoned = true;
                        tombstoned_now = !self.pins.dropped(key, log_index);
                        if tombstoned_now {
                            self.newly_tombstoned.push(key);
                        }
                        self.show_place(key);
                    }
                } else {
                    // Every write acknowledged before a delete is in the log
                    // before the delete looks (I-V5), so this chunk was never
                    // counted here: an inline payload, or a row on another
                    // shard. Kept for later, the decrement would take a
                    // reference from an object written after it (I-C2).
                    tracing::info!(
                        shard = %self.shard_id.0,
                        tenant = %tenant.0,
                        chunk_id = ?chunk_id,
                        "DecrementChunkRefcount on a chunk with no row here — ignored",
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
                if self.splits.begun().is_some() {
                    return LogResponse::SplitForbids;
                }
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
                if !self.range_may_be_told() {
                    return LogResponse::SplitForbids;
                }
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
    inner: Arc<parking_lot::Mutex<ShardSmInner>>,
    /// Where the latest snapshot is persisted (#372). `None` for an
    /// in-memory shard, whose log does not outlive the process either.
    snapshot_path: Option<Arc<std::path::PathBuf>>,
    /// Told of the membership that a snapshot brings.
    voter_changes: VoterChanges<C>,
}

impl ShardStateMachine {
    pub(crate) fn new(inner: Arc<parking_lot::Mutex<ShardSmInner>>) -> Self {
        Self {
            inner,
            snapshot_path: None,
            voter_changes: VoterChanges::default(),
        }
    }

    /// Persist every snapshot this machine builds or installs at `path`, and
    /// restore from it after a restart (#372, D28a).
    #[must_use]
    pub(crate) fn with_snapshot_path(mut self, path: std::path::PathBuf) -> Self {
        self.snapshot_path = Some(Arc::new(path));
        self
    }

    /// The voter changes that this shard's Raft log notes.
    #[must_use]
    pub(crate) fn with_voter_changes(mut self, changes: VoterChanges<C>) -> Self {
        self.voter_changes = changes;
        self
    }
}

impl ShardStateMachine {
    /// The shard's state, for the state machine itself. It keeps its place in the queue,
    /// so that those who only ask cannot keep it out.
    ///
    /// A snapshot that is being built has the state until it is on disk. The task that this
    /// worker would run next may be the loop of the Raft group, with its heartbeats, and
    /// no other worker takes that one over unless this one says that it blocks.
    fn state(&self) -> parking_lot::MutexGuard<'_, ShardSmInner> {
        if let Some(state) = self.inner.try_lock() {
            return state;
        }
        let on_workers = tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread);
        if on_workers {
            tokio::task::block_in_place(|| self.inner.lock())
        } else {
            self.inner.lock()
        }
    }
}

impl RaftSnapshotBuilder<C> for ShardStateMachine {
    async fn build_snapshot(&mut self) -> Result<SnapshotOf<C>, io::Error> {
        let inner = self.state();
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
        let inner = self.state();
        Ok((inner.last_applied_log, inner.last_membership.clone()))
    }

    async fn apply<Strm>(&mut self, mut entries: Strm) -> Result<(), io::Error>
    where
        Strm: futures::Stream<Item = Result<EntryResponder<C>, io::Error>> + Unpin + OptionalSend,
    {
        while let Some((entry, responder)) = entries.try_next().await? {
            // An entry at a time: the next one may have to come from the disk.
            let mut inner = self.state();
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
        let (snap, topology, chunks, splits, pins, leases, counts) = decode_snapshot(&data)?;
        // #372: openraft purges the log up to an installed snapshot, so it
        // must survive a restart as a built one does.
        if let Some(ref path) = self.snapshot_path {
            // I-SF5: before anything of the snapshot is kept, or a crash
            // between the two would forget that bytes are missing.
            let mark = self.state().payload_mark.clone();
            if let Some(mark) = mark {
                if !kiseki_raft::snapshot_file::on_disk_covers::<C>(path, meta) {
                    mark.owe(snap.tip)?;
                }
            }
            persist_snapshot(path, meta, &data)?;
        }
        let mut inner = self.state();
        // First: which rows count for the index of places is a question of the pins.
        inner.pins = pins.unwrap_or_default();
        inner.leases = leases.unwrap_or_default();
        inner.counts = counts.unwrap_or_default();
        if let Some(c) = chunks {
            let key = |(t, c): ChunkKeyBytes| (OrgId(uuid::Uuid::from_bytes(t)), ChunkId(c));
            inner.cluster_chunk_state = c.rows.into_iter().map(|(k, v)| (key(k), v)).collect();
            if let Some(o) = inner.placement_overrides.clone() {
                inner.attach_placement_overrides(o);
            }
            let dead = inner.cluster_chunk_state.iter();
            let dead = dead.filter(|(_, e)| e.tombstoned).map(|(k, _)| *k);
            inner.newly_tombstoned = dead.collect();
        }
        if let Some(s) = splits {
            inner.splits = s.splits;
            inner.unborn = s.unborn;
            inner.born = s.born;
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
        inner.settled = snap.settled;
        inner.min_acks = snap.min_acks;
        inner.passed = None;
        inner.last_about = LastAbout::up_to(snap.tip);
        inner.replace_deltas(&snap.deltas);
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
        if let Some(id) = *meta.last_membership.log_id() {
            self.voter_changes.installed(id);
        }
        Ok(())
    }

    async fn get_current_snapshot(&mut self) -> Result<Option<SnapshotOf<C>>, io::Error> {
        let inner = self.state();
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
#[path = "split_tests.rs"]
mod split_tests;

#[cfg(test)]
#[path = "counts_tests.rs"]
mod counts_tests;

#[cfg(test)]
mod tests {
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
            puts: Mutex<Vec<(InlineKey, Vec<u8>)>>,
        }
        impl InlineStore for CapturingInlineStore {
            fn put(&self, key: &InlineKey, data: &[u8]) -> std::io::Result<bool> {
                self.puts.lock().unwrap().push((*key, data.to_vec()));
                Ok(true)
            }
            fn get(&self, _: &InlineKey) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn delete(&self, _: &InlineKey) -> std::io::Result<bool> {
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
            puts[0].0,
            InlineKey::Object(chunk_a),
            "first put keyed by chunk_id (ADR-030 §2)"
        );
        assert_eq!(puts[0].1, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(puts[1].0, InlineKey::Object(chunk_b));
        assert_eq!(puts[1].1, vec![0xCA, 0xFE]);
    }

    /// I-C2 (GH #263): the bytes of an inline object are not a chunk. It
    /// counts no reference on any apply path, also if an object with the same
    /// content has a row, and its delete gives none up.
    #[test]
    fn an_inline_create_counts_no_reference() {
        let mut inner = fresh_inner();
        let tenant = org(1);
        let c = chunk(0xC3);
        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(c));
        let create = |inline: bool| LogCommand::ChunkAndDelta {
            tenant_id_bytes: tenant,
            operation: 0,
            hashed_key: [1; 32],
            chunk_refs: vec![cref(c)],
            payload: vec![],
            has_inline_data: inline,
            new_chunks: if inline {
                vec![]
            } else {
                vec![NewChunkMeta {
                    chunk_id: c,
                    placement: vec![1, 2, 3],
                    original_len: 1024,
                }]
            },
            inline_payloads: vec![],
        };
        let _ = inner.apply_command(&create(true), 1);
        assert!(!inner.cluster_chunk_state.contains_key(&key));
        let _ = inner.apply_command(&create(false), 2);
        let _ = inner.apply_command(&create(true), 3);
        let _ = inner.apply_command(
            &LogCommand::AppendDelta {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [2; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: true,
            },
            4,
        );
        let _ = inner.apply_command(
            &LogCommand::IncorporateIntent {
                tenant_id_bytes: tenant,
                operation: 0,
                hashed_key: [3; 32],
                chunk_refs: vec![cref(c)],
                payload: vec![],
                has_inline_data: true,
                new_chunks: vec![],
                perspective_seq: hlc(10, 0, 1),
                inline_payloads: vec![],
            },
            5,
        );
        assert_eq!(inner.deltas.len(), 5);
        assert_eq!(inner.cluster_chunk_state[&key].refcount, 1);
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
    /// starts at two.
    #[test]
    fn seeded_row_counts_occurrences() {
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
        assert_eq!(entry.refcount, 2, "two references");
        assert!(!entry.tombstoned, "one reference remains");
    }

    /// D28k (`I-N5`): a relocation is a compare-and-set on one slot, feeds
    /// the node's placement index, survives a snapshot, and is refused for
    /// a stale `from`, a tombstoned row, or a target already in the set.
    #[tokio::test]
    async fn relocation_moves_one_slot_and_feeds_the_placement_index() {
        use kiseki_common::placement_overrides::PlacementOverrides;
        let mut inner = fresh_inner();
        let overrides = Arc::new(PlacementOverrides::beside(|_| vec![1, 2, 3]));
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
        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner)));
        let snap = sm_a.build_snapshot().await.expect("build_snapshot");
        let mut b = fresh_inner();
        let b_index = Arc::new(PlacementOverrides::beside(|_| vec![1, 2, 3]));
        b.attach_placement_overrides(Arc::clone(&b_index));
        let b = Arc::new(parking_lot::Mutex::new(b));
        let mut sm_b = ShardStateMachine::new(Arc::clone(&b));
        sm_b.install_snapshot(&snap.meta, snap.snapshot)
            .await
            .expect("install_snapshot");
        assert_eq!(b_index.get(&ChunkId(c)), Some(vec![1, 4, 3]));

        // A tombstoned row is never moved.
        let mut b = b.lock();
        b.apply_command(
            &LogCommand::DecrementChunkRefcount {
                tenant_id_bytes: t,
                chunk_id: c,
            },
            9,
        );
        assert!(!moved(b.apply_command(&relocate(0, 1, 5), 10)));
    }

    /// I-L5: a row that names other nodes than this node computes is in its
    /// placement index: on apply, when the index is attached after the log
    /// was read, and after a snapshot. A dead row is not, and takes the place
    /// where its content is written anew; a live one keeps its own.
    #[tokio::test]
    async fn a_row_from_before_the_cluster_grew_feeds_the_placement_index() {
        use kiseki_common::placement_overrides::PlacementOverrides;
        let index = || Arc::new(PlacementOverrides::beside(|_| vec![1, 2, 3, 4, 5, 6]));
        let (t, c) = (org(1), chunk(9));
        let write = |placement: Vec<u64>| LogCommand::ChunkAndDelta {
            tenant_id_bytes: t,
            operation: 0,
            hashed_key: [0x44; 32],
            chunk_refs: vec![cref(c)],
            payload: vec![],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: c,
                placement,
                original_len: 8,
            }],
            inline_payloads: vec![],
        };
        let (mut a, on_apply) = (fresh_inner(), index());
        a.attach_placement_overrides(Arc::clone(&on_apply));
        a.apply_command(&write(vec![1, 2, 3]), 1);
        assert_eq!(on_apply.get(&ChunkId(c)), Some(vec![1, 2, 3]));

        let attached = index();
        a.attach_placement_overrides(Arc::clone(&attached));
        assert_eq!(attached.get(&ChunkId(c)), Some(vec![1, 2, 3]));

        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(a)));
        let snap = sm_a.build_snapshot().await.expect("build_snapshot");
        let (mut b, installed) = (fresh_inner(), index());
        b.attach_placement_overrides(Arc::clone(&installed));
        // It has a row that the snapshot does not have: that one is dead.
        let gone = ChunkId(chunk(8));
        installed.row(
            (b.shard_id, OrgId(uuid::Uuid::from_bytes(t))),
            gone,
            Some(&[7, 8, 9]),
        );
        let b = Arc::new(parking_lot::Mutex::new(b));
        let mut sm_b = ShardStateMachine::new(Arc::clone(&b));
        sm_b.install_snapshot(&snap.meta, snap.snapshot)
            .await
            .expect("install_snapshot");
        assert_eq!(installed.get(&ChunkId(c)), Some(vec![1, 2, 3]));
        assert_eq!(installed.get(&gone), None);

        let mut b = b.lock();
        let key = (OrgId(uuid::Uuid::from_bytes(t)), ChunkId(c));
        b.apply_command(&write(vec![1, 2, 3, 4, 5, 6]), 2);
        assert_eq!(b.cluster_chunk_state[&key].placement, [1, 2, 3], "it lives");
        let release = LogCommand::DecrementChunkRefcount {
            tenant_id_bytes: t,
            chunk_id: c,
        };
        b.apply_command(&release, 3);
        b.apply_command(&release, 4);
        assert!(b.cluster_chunk_state[&key].tombstoned);
        assert_eq!(installed.get(&ChunkId(c)), None, "it is dead");
        let attached = index();
        b.attach_placement_overrides(Arc::clone(&attached));
        assert!(attached.is_empty(), "dead rows are not in it");
        b.apply_command(&write(vec![1, 2, 7]), 5);
        assert_eq!(b.cluster_chunk_state[&key].placement, [1, 2, 7]);
        assert_eq!(attached.get(&ChunkId(c)), Some(vec![1, 2, 7]));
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

    /// I-C2: a decrement for a chunk that has no row here takes nothing from
    /// an object written later. Kept for later (GH #241), it made that
    /// object's row dead at birth.
    #[test]
    fn a_decrement_without_a_row_takes_no_later_reference() {
        let mut inner = fresh_inner();
        let (tenant, chunk_id) = (org(1), chunk(9));
        let decrement = LogCommand::DecrementChunkRefcount {
            tenant_id_bytes: tenant,
            chunk_id,
        };
        let resp = inner.apply_command(&decrement, 1);
        assert!(matches!(resp, LogResponse::DecrementOutcome(false)));

        let mut create = mk_incorporate(tenant, hlc(10, 0, 1));
        if let LogCommand::IncorporateIntent {
            ref mut new_chunks, ..
        } = create
        {
            *new_chunks = vec![NewChunkMeta {
                chunk_id,
                placement: vec![1, 2, 3],
                original_len: 1024,
            }];
        }
        let _ = inner.apply_command(&create, 2);

        let key = (OrgId(uuid::Uuid::from_bytes(tenant)), ChunkId(chunk_id));
        let row = &inner.cluster_chunk_state[&key];
        assert_eq!((row.refcount, row.tombstoned), (1, false));
        assert_eq!(inner.newly_tombstoned, Vec::new());

        let _ = inner.apply_command(&decrement, 3);
        assert_eq!(inner.newly_tombstoned, vec![key], "the last reference");
    }

    // -----------------------------------------------------------
    // ADR-047 Rev-3 — an intent applies once (`I-L16`).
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

    /// A cluster membership entry, applied at log index `index`.
    fn with_membership(inner: &mut ShardSmInner, index: u64) {
        use openraft::vote::RaftLeaderId;
        let leader = openraft::vote::leader_id_adv::LeaderId::new(1, 1);
        let log_id = openraft::LogId::new(leader, index);
        inner.last_membership =
            StoredMembership::new(Some(log_id), openraft::Membership::default());
    }

    fn settle(inner: &mut ShardSmInner, floor: kiseki_common::time::HybridLogicalClock) {
        with_membership(inner, 1);
        let cmd = LogCommand::SettleFloor {
            floor,
            membership_index: 1,
        };
        let _ = inner.apply_command(&cmd, 90);
    }

    /// ADR-059 D7: a write waits for what is said about its own names. A creation
    /// that came as an intent is about its key's name; what else there is can be
    /// about any, since a renamed file keeps its first key.
    #[tokio::test]
    async fn an_entry_counts_for_the_names_that_it_can_be_about() {
        let mut inner = fresh_inner();
        let intent = |key: u8, operation: OperationType, ms: u64| {
            let mut cmd = mk_incorporate(org(1), hlc(ms, 0, 1));
            if let LogCommand::IncorporateIntent {
                hashed_key,
                operation: code,
                ..
            } = &mut cmd
            {
                (*hashed_key, *code) = ([key; 32], operation.code());
            }
            cmd
        };
        // A new version of a file that was made as 1 and may be called 2 by now.
        let flushed = LogCommand::Once {
            item: IncorporateItem {
                tenant_id_bytes: org(1),
                operation: OperationType::Create.code(),
                hashed_key: [1; 32],
                chunk_refs: vec![],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![],
                perspective_seq: hlc(4, 0, 1),
                inline_payloads: vec![],
            },
        };
        let made = |key: u8| LogCommand::AppendDelta {
            tenant_id_bytes: org(1),
            operation: OperationType::Create.code(),
            hashed_key: [key; 32],
            chunk_refs: vec![],
            payload: vec![],
            has_inline_data: false,
        };
        let about = |inner: &ShardSmInner, keys: &[u8]| {
            let keys: Vec<_> = keys.iter().map(|key| [*key; 32]).collect();
            inner.last_about(&keys).unwrap().0
        };
        let create = OperationType::Create;
        // Again, and it changes nothing: the log takes an intent once.
        for cmd in [
            intent(1, create, 1),
            intent(2, create, 2),
            intent(1, create, 1),
        ] {
            let _ = inner.apply_command(&cmd, 1);
        }
        assert_eq!(
            [&[1][..], &[2], &[3], &[1, 2, 3]].map(|k| about(&inner, k)),
            [1, 2, 0, 2]
        );
        let _ = inner.apply_command(&made(9), 2);
        assert_eq!([1, 2, 3].map(|k| about(&inner, &[k])), [3, 3, 3]);
        let _ = inner.apply_command(&intent(1, create, 3), 3);
        assert_eq!([1, 2].map(|k| about(&inner, &[k])), [4, 3]);
        let _ = inner.apply_command(&flushed, 4);
        assert_eq!([1, 2].map(|k| about(&inner, &[k])), [5, 5]);
        // Sent again, the log does not take it.
        let _ = inner.apply_command(&flushed, 4);
        assert_eq!((inner.tip, about(&inner, &[1])), (5, 5));
        let _ = inner.apply_command(&intent(1, OperationType::Delete, 5), 4);
        assert_eq!([1, 2].map(|k| about(&inner, &[k])), [6, 6]);

        // What was pruned, every node has applied, and nobody remembers its key.
        for (key, ms) in [(1, 6), (2, 7), (1, 8)] {
            let _ = inner.apply_command(&intent(key, create, ms), 5);
        }
        assert_eq!([1, 2, 3].map(|k| about(&inner, &[k])), [9, 8, 6]);
        let cmd = LogCommand::AdvanceWatermark {
            consumer: "hydrator".into(),
            position: 9,
        };
        let _ = inner.apply_command(&cmd, 6);
        assert_eq!(inner.deltas.len(), 1);
        assert_eq!([1, 2, 3].map(|k| about(&inner, &[k])), [9, 8, 8]);

        // A snapshot does not say how an entry came.
        let mut from = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner)));
        let snapshot = from.build_snapshot().await.unwrap();
        let mut to = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(fresh_inner())));
        let installed = to.install_snapshot(&snapshot.meta, snapshot.snapshot);
        installed.await.unwrap();
        assert_eq!(about(&to.inner.lock(), &[3]), 9);
    }

    /// Another node's older write can come to the log after a newer one, and
    /// both enter it. Each enters once, however often it is sent.
    #[test]
    fn a_late_intent_enters_the_log_once() {
        let mut inner = fresh_inner();
        for (n, ms) in [10, 5, 10, 5].into_iter().enumerate() {
            let _ = inner.apply_command(&mk_incorporate(org(1), hlc(ms, 0, ms)), n as u64);
        }
        assert_eq!(inner.deltas.len(), 2);
    }

    /// However long ago it entered the log, and however many came since: the
    /// 60 s and 100,000 entries that this replaces took it a second time.
    #[test]
    fn an_old_intent_does_not_enter_the_log_again() {
        let mut inner = fresh_inner();
        let first = mk_incorporate(org(1), hlc(1, 0, 1));
        let _ = inner.apply_command(&first, 1);
        for n in 0..101 {
            let item = |i: u32| IncorporateItem {
                tenant_id_bytes: org(1),
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![],
                perspective_seq: hlc(100_000 + n, i, 1),
                inline_payloads: vec![],
            };
            let items = (0..1000).map(item).collect();
            let _ = inner.apply_command(&LogCommand::IncorporateIntents { items }, 2 + n);
        }
        let before = inner.tip;
        let _ = inner.apply_command(&first, 200);
        assert_eq!(inner.tip, before);
        // One as old that the log has not had does enter it.
        let _ = inner.apply_command(&mk_incorporate(org(1), hlc(1, 0, 2)), 201);
        assert_eq!(inner.tip, before + 1);
    }

    /// The floor rules out what is at or below it, and forgets nothing above.
    #[test]
    fn a_settled_floor_keeps_out_what_is_below_it() {
        let mut inner = fresh_inner();
        for ms in [3, 5, 7] {
            let _ = inner.apply_command(&mk_incorporate(org(1), hlc(ms, 0, 1)), ms);
        }
        settle(&mut inner, hlc(5, 0, 1));
        settle(&mut inner, hlc(2, 0, 1)); // it does not go down
        for ms in [2, 3, 4, 5, 7] {
            let _ = inner.apply_command(&mk_incorporate(org(1), hlc(ms, 0, 1)), 90 + ms);
        }
        assert_eq!(inner.deltas.len(), 3);
        let _ = inner.apply_command(&mk_incorporate(org(1), hlc(6, 0, 1)), 99);
        assert_eq!(inner.deltas.len(), 4);
        assert_eq!(inner.settled.len_above(), 2);
        let passed = inner.take_passed().unwrap();
        let passed: Vec<_> = passed.iter().map(|s| s.0.physical_ms).collect();
        assert_eq!(passed, [3, 5]);
        assert_eq!(inner.take_passed(), Some(BTreeSet::new()));
    }

    /// Every round of the shard is sized by it, so a leader with another
    /// setting must not change it.
    #[test]
    fn the_first_min_acks_of_a_shard_stays() {
        let mut inner = fresh_inner();
        let _ = inner.apply_command(&LogCommand::SetMinAcks { min_acks: 2 }, 1);
        let _ = inner.apply_command(&LogCommand::SetMinAcks { min_acks: 1 }, 2);
        assert_eq!(inner.min_acks, Some(2));
    }

    /// The answers were counted with the voters of one membership. A voter
    /// that joined since has promised nothing.
    #[test]
    fn a_floor_counted_with_an_older_membership_has_no_effect() {
        let mut inner = fresh_inner();
        with_membership(&mut inner, 4);
        let cmd = |membership_index| LogCommand::SettleFloor {
            floor: hlc(5, 0, 1),
            membership_index,
        };
        let _ = inner.apply_command(&cmd(3), 5);
        assert_eq!(inner.settled.floor(), None);
        let _ = inner.apply_command(&cmd(4), 6);
        assert_eq!(inner.settled.floor(), Some(PerspectiveSeq(hlc(5, 0, 1))));
    }

    /// The state machine waits for a snapshot that is being written. What its worker
    /// would run next is the loop of the Raft group, and that must not wait too.
    #[test]
    fn a_state_machine_that_waits_lets_the_next_task_run() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let state = Arc::new(parking_lot::Mutex::new(fresh_inner()));
        let mut machine = ShardStateMachine::new(Arc::clone(&state));
        let (ran, told) = std::sync::mpsc::channel();
        let held = state.lock();
        let waits = rt.spawn(async move {
            // Woken by this task, it is the next one of this worker.
            tokio::spawn(async move { ran.send(()) });
            machine.applied_state().await.is_ok()
        });
        let next = told.recv_timeout(std::time::Duration::from_secs(5));
        drop(held);
        assert!(rt.block_on(waits).unwrap());
        assert!(next.is_ok(), "the next task waited too");
    }

    /// The size of a log is kept, not added up, and has to stay what the sum would be.
    #[tokio::test]
    async fn the_size_of_a_log_is_that_of_its_deltas() {
        let sum = |inner: &ShardSmInner| inner.deltas().iter().map(size_of).sum::<u64>();
        let mut inner = fresh_inner();
        assert_eq!(inner.byte_size(), 0);
        for ms in 1..=6 {
            let _ = inner.apply_command(&mk_incorporate(org(1), hlc(ms, 0, 1)), ms);
        }
        let six = inner.byte_size();
        assert_eq!(inner.deltas().len(), 6);
        assert_eq!(six, sum(&inner));
        inner.forget_first(3);
        assert_eq!(inner.deltas().len(), 3);
        assert_eq!(inner.byte_size(), sum(&inner));
        assert!((1..six).contains(&inner.byte_size()));

        let left = inner.byte_size();
        let mut from = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner)));
        let snapshot = from.build_snapshot().await.unwrap();
        let mut other = fresh_inner();
        let _ = other.apply_command(&mk_incorporate(org(1), hlc(9, 0, 1)), 1);
        let to = Arc::new(parking_lot::Mutex::new(other));
        let mut machine = ShardStateMachine::new(Arc::clone(&to));
        let installed = machine.install_snapshot(&snapshot.meta, snapshot.snapshot);
        installed.await.unwrap();
        assert_eq!(to.lock().byte_size(), left);
    }

    /// What a replica has taken in only grows, and a snapshot is no write. The time is the
    /// log's.
    #[tokio::test]
    async fn what_a_replica_takes_in_is_what_is_written() {
        // The bytes of a small object go beside its delta, also where nothing keeps them.
        let mut small = fresh_inner();
        let mut write = mk_incorporate(org(1), hlc(1, 0, 1));
        let LogCommand::IncorporateIntent {
            inline_payloads, ..
        } = &mut write
        else {
            panic!("not that command");
        };
        *inline_payloads = vec![([1; 32], vec![7; 1000]).into()];
        let _ = small.apply_command(&write, 1);
        assert_eq!(small.taken_in().bytes, small.byte_size() + 1000);

        let taken = |bytes, log_ms, deltas| crate::shard::TakenIn {
            bytes,
            log_ms,
            deltas,
        };
        let one = fresh_inner();
        assert_eq!(one.taken_in(), crate::shard::TakenIn::default());
        let mut from = one;
        for ms in 1..=6 {
            let _ = from.apply_command(&mk_incorporate(org(1), hlc(ms, 0, 1)), ms);
        }
        let bytes = from.byte_size();
        assert_eq!(from.taken_in(), taken(bytes, 0, 6));
        settle(&mut from, hlc(5, 0, 1));
        from.forget_first(3);
        assert_eq!(from.taken_in(), taken(bytes, 5, 6));

        let mut from = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(from)));
        let snapshot = from.build_snapshot().await.unwrap();
        let to = Arc::new(parking_lot::Mutex::new(fresh_inner()));
        let mut machine = ShardStateMachine::new(Arc::clone(&to));
        let installed = machine.install_snapshot(&snapshot.meta, snapshot.snapshot);
        installed.await.unwrap();
        let there = to.lock().taken_in();
        assert_eq!(there, taken(0, 5, 0));
    }

    /// A node that is installed from a snapshot decides as the others do.
    #[tokio::test]
    async fn a_snapshot_carries_what_is_settled() {
        let mut from = fresh_inner();
        for ms in [3, 7] {
            let _ = from.apply_command(&mk_incorporate(org(1), hlc(ms, 0, 1)), ms);
        }
        settle(&mut from, hlc(5, 0, 1));
        let settled = from.settled.clone();
        let mut from = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(from)));
        let snapshot = from.build_snapshot().await.unwrap();
        let to = Arc::new(parking_lot::Mutex::new(fresh_inner()));
        let changes = VoterChanges::default();
        let mut machine =
            ShardStateMachine::new(Arc::clone(&to)).with_voter_changes(changes.clone());
        let installed = machine.install_snapshot(&snapshot.meta, snapshot.snapshot);
        installed.await.unwrap();
        let voters_of = changes.newest().map(|id| id.index);
        assert_eq!(voters_of, Some(1), "R3-13: it names the voters it got");
        let mut to = to.lock();
        assert_eq!(to.settled, settled);
        assert_eq!(to.take_passed(), None, "not known after a snapshot");
        assert_eq!(to.take_passed(), Some(BTreeSet::new()));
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
        entries: std::sync::Mutex<HashMap<InlineKey, Vec<u8>>>,
        put_calls: AtomicUsize,
        put_many_calls: AtomicUsize,
    }

    impl MapInlineStore {
        fn len(&self) -> usize {
            self.entries.lock().unwrap().len()
        }
    }

    impl InlineStore for MapInlineStore {
        fn put(&self, key: &InlineKey, data: &[u8]) -> std::io::Result<bool> {
            self.put_calls.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(self
                .entries
                .lock()
                .unwrap()
                .insert(*key, data.to_vec())
                .is_none())
        }
        fn put_many(&self, items: &[(InlineKey, &[u8])]) -> std::io::Result<u64> {
            self.put_many_calls.fetch_add(1, AtomicOrdering::SeqCst);
            let mut entries = self.entries.lock().unwrap();
            let mut new_count = 0;
            for (key, data) in items {
                if entries.insert(*key, data.to_vec()).is_none() {
                    new_count += 1;
                }
            }
            Ok(new_count)
        }
        fn get(&self, key: &InlineKey) -> std::io::Result<Option<Vec<u8>>> {
            Ok(self.entries.lock().unwrap().get(key).cloned())
        }
        fn delete(&self, key: &InlineKey) -> std::io::Result<bool> {
            Ok(self.entries.lock().unwrap().remove(key).is_some())
        }
    }

    fn inner_with_store() -> (ShardSmInner, Arc<MapInlineStore>) {
        let store = Arc::new(MapInlineStore::default());
        let mut inner = fresh_inner();
        inner.inline_store = Some(Arc::clone(&store) as Arc<dyn InlineStore>);
        (inner, store)
    }

    /// ADR-033 §3a: an append that passed the leader's check and commits
    /// behind a narrowed range changes nothing.
    #[test]
    fn an_append_behind_a_narrowed_range_changes_nothing() {
        let append = |key: u8, id: u8| LogCommand::AppendDelta {
            tenant_id_bytes: org(1),
            operation: 0,
            hashed_key: [key; 32],
            chunk_refs: vec![cref(chunk(id))],
            payload: vec![1; 4],
            has_inline_data: false,
        };
        let with_chunk = |key: u8, id: u8| LogCommand::ChunkAndDelta {
            tenant_id_bytes: org(1),
            operation: 0,
            hashed_key: [key; 32],
            chunk_refs: vec![cref(chunk(id))],
            payload: vec![2; 4],
            has_inline_data: false,
            new_chunks: vec![NewChunkMeta {
                chunk_id: chunk(id),
                placement: vec![1, 2, 3],
                original_len: 4,
            }],
            inline_payloads: vec![],
        };
        let mut inner = ShardSmInner::new(
            ShardId(uuid::Uuid::from_u128(1)),
            OrgId(uuid::Uuid::from_bytes(org(1))),
        );
        assert_eq!(
            inner.apply_command(&with_chunk(0x90, 1), 1),
            LogResponse::Appended(1)
        );
        let narrow = LogCommand::UpdateShardRange {
            range_start: [0x10; 32],
            range_end: [0x80; 32],
        };
        assert_eq!(inner.apply_command(&narrow, 2), LogResponse::Ok);
        let counts = |i: &ShardSmInner| {
            let mut c: Vec<_> = i
                .cluster_chunk_state
                .iter()
                .map(|(k, e)| (k.1, e.refcount))
                .collect();
            c.sort_by_key(|c| c.0 .0);
            c
        };
        let before = counts(&inner);
        for cmd in [
            append(0x80, 1),
            with_chunk(0x90, 2),
            append(0x0F, 1),
            with_chunk(0x0F, 3),
        ] {
            assert_eq!(inner.apply_command(&cmd, 3), LogResponse::OutOfRange);
            assert_eq!((inner.tip, inner.deltas.len()), (1, 1));
            assert_eq!(counts(&inner), before);
        }
        assert_eq!(
            inner.apply_command(&append(0x10, 1), 4),
            LogResponse::Appended(2)
        );
        // An entry about a namespace goes to the namespace's shard. Its key
        // says nothing.
        let mut of_namespace = append(0x90, 1);
        if let LogCommand::AppendDelta {
            operation,
            chunk_refs,
            ..
        } = &mut of_namespace
        {
            *operation = OperationType::NamespaceCreate.code();
            chunk_refs.clear();
        }
        assert_eq!(
            inner.apply_command(&of_namespace, 4),
            LogResponse::Appended(3)
        );
        assert_eq!(
            inner.apply_command(&with_chunk(0x7F, 2), 5),
            LogResponse::Appended(4)
        );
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
            let _ = inner.apply_command(&seed, 1);
            let before = refcounts(&inner);
            assert_eq!(before.len(), 1, "seeded");
            set(&mut inner);
            for (idx, cmd) in [&append, &chunk_and_delta, &incorporate, &incorporate_one]
                .into_iter()
                .enumerate()
            {
                let r = inner.apply_command(cmd, 2 + idx as u64);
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
        let r = inner.apply_command(&append, 1);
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
        let _ = inner.apply_command(&batch, 1);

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
                store
                    .get(&InlineKey::Object([i | 0x40; 32]))
                    .unwrap()
                    .as_deref(),
                Some(&[i, i][..]),
                "chunk-id-keyed payload present"
            );
            assert_eq!(
                store
                    .get(&derive_inline_key(inner.shard_id, &[i; 32], u64::from(i)))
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
        let _ = inner.apply_command(&single, 2);
        assert_eq!(store.put_many_calls.load(AtomicOrdering::SeqCst), 2);
    }

    /// @lemma I-L16 (ADR-047 R3-7). A batch enters the log in the order of its
    /// sequences or not at all.
    #[test]
    fn a_batch_out_of_order_changes_nothing() {
        let item = |ms: u64, node: u64| IncorporateItem {
            tenant_id_bytes: org(1),
            operation: 0,
            hashed_key: [1; 32],
            chunk_refs: vec![],
            payload: vec![1],
            has_inline_data: false,
            new_chunks: vec![],
            perspective_seq: hlc(ms, 0, node),
            inline_payloads: vec![],
        };
        let (mut inner, _store) = inner_with_store();
        for items in [
            vec![item(2, 1), item(1, 1)],
            vec![item(1, 1), item(3, 1), item(2, 1)],
            vec![item(1, 2), item(1, 1)],
            vec![item(1, 1), item(1, 1)],
        ] {
            let batch = LogCommand::IncorporateIntents { items };
            let answer = inner.apply_command(&batch, 1);
            assert!(answer.appended(ShardId(uuid::Uuid::nil())).is_err());
            assert_eq!((inner.tip, inner.deltas.len()), (0, 0));
            assert_eq!(inner.settled, Settled::default());
        }
        let items = vec![item(1, 1), item(1, 2), item(2, 1)];
        let _ = inner.apply_command(&LogCommand::IncorporateIntents { items }, 1);
        assert_eq!(inner.tip, 3);
        // A later batch may be older: it was acknowledged by other nodes.
        let items = vec![item(0, 1)];
        let _ = inner.apply_command(&LogCommand::IncorporateIntents { items }, 2);
        assert_eq!(inner.tip, 4);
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
            let _ = inner.apply_command(
                &LogCommand::AppendDelta {
                    tenant_id_bytes: tenant,
                    operation: 0,
                    hashed_key: [i; 32],
                    chunk_refs: vec![],
                    payload: vec![i; 8],
                    has_inline_data: true,
                },
                u64::from(i),
            );
        }
        assert_eq!(inner.deltas.len(), 5);
        assert_eq!(store.len(), 5);

        // No consumers registered → gc_boundary() is None → no-op.
        inner.prune_deltas_below_gc_boundary();
        assert_eq!(inner.deltas.len(), 5, "no consumers: prune is a no-op");

        // The replicated command is the production prune trigger.
        let _ = inner.apply_command(
            &LogCommand::AdvanceWatermark {
                consumer: "hydrator".into(),
                position: 3,
            },
            6,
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
            .get(&derive_inline_key(inner.shard_id, &[1; 32], 1))
            .unwrap()
            .is_none());
        assert!(store
            .get(&derive_inline_key(inner.shard_id, &[2; 32], 2))
            .unwrap()
            .is_none());
        assert!(store
            .get(&derive_inline_key(inner.shard_id, &[3; 32], 3))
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
        let _ = inner.apply_command(
            &LogCommand::AdvanceWatermark {
                consumer: "audit".into(),
                position: 2,
            },
            7,
        );
        assert_eq!(inner.deltas.len(), 3);

        // Both consumers past the tip → everything prunes; the Vec
        // (and therefore every future snapshot) is bounded.
        for consumer in ["hydrator", "audit"] {
            let _ = inner.apply_command(
                &LogCommand::AdvanceWatermark {
                    consumer: consumer.into(),
                    position: 10,
                },
                8,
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
        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(a)));
        let snapshot = sm_a.build_snapshot().await.expect("build_snapshot");

        let mut sm_b = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(fresh_inner())));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");
        let b = sm_b.inner.lock();
        assert_eq!((b.range_start, b.range_end), (range_start, range_end));
        assert_eq!(b.state, crate::shard::ShardState::Splitting);
        assert_eq!(b.config, expected_config);
    }

    /// #372 (#220's gap): chunk refcounts and placement
    /// ride the snapshot, so a node restored from one keeps them.
    #[tokio::test(flavor = "multi_thread")]
    async fn chunk_accounting_survives_a_snapshot_install() {
        let mut a = fresh_inner();
        let key = (OrgId(uuid::Uuid::from_u128(7)), ChunkId([3u8; 32]));
        let dead = (OrgId(uuid::Uuid::from_u128(7)), ChunkId([4u8; 32]));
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
        let mut dead_row = a.cluster_chunk_state[&key].clone();
        (dead_row.refcount, dead_row.tombstoned) = (0, true);
        a.cluster_chunk_state.insert(dead, dead_row);
        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(a)));
        let snapshot = sm_a.build_snapshot().await.expect("build_snapshot");

        let mut sm_b = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(fresh_inner())));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");
        let b = sm_b.inner.lock();
        let row = b.cluster_chunk_state.get(&key).expect("row restored");
        assert_eq!((row.refcount, row.placement.clone()), (2, vec![1, 2, 3]));
        assert_eq!((row.created_ms, row.original_len), (11, 99));
        assert_eq!(
            b.newly_tombstoned,
            vec![dead],
            "the sweep hears of it again"
        );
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
        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(a)))
            .with_snapshot_path(path.clone());
        let built = sm_a.build_snapshot().await.expect("build_snapshot");
        assert!(path.exists(), "persisted before the builder returns");

        let mut restarted =
            ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(fresh_inner())))
                .with_snapshot_path(path);
        let offered = restarted
            .get_current_snapshot()
            .await
            .unwrap()
            .expect("the persisted snapshot");
        assert_eq!(offered.meta.last_log_id, built.meta.last_log_id);
        assert_eq!(offered.snapshot.get_ref(), built.snapshot.get_ref());
    }

    /// I-SF5: a snapshot from another member stands for payloads this node
    /// never saw, which is on disk before the snapshot is. Its own, restored
    /// at a restart, does not.
    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_snapshot_from_another_member_leaves_a_payload_mark() {
        let dir = tempfile::tempdir().unwrap();
        let machine = |name: &str, inner: ShardSmInner| {
            let path = dir.path().join(name);
            let mark = crate::payloads::PayloadMark::open(&path).unwrap();
            let mut inner = inner;
            inner.payload_mark = Some(Arc::clone(&mark));
            let sm = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner)))
                .with_snapshot_path(path);
            (sm, mark)
        };
        let mut a = fresh_inner();
        a.tip = 7;
        a.last_applied_log = Some(openraft::LogId::new(
            <openraft::alias::CommittedLeaderIdOf<C> as openraft::vote::RaftLeaderId>::new(1, 1),
            1,
        ));
        let (mut sm_a, _) = machine("a", a);
        let built = sm_a.build_snapshot().await.unwrap();

        let (mut restarted, own) = machine("a", fresh_inner());
        let image = Cursor::new(built.snapshot.get_ref().clone());
        restarted
            .install_snapshot(&built.meta, image)
            .await
            .unwrap();
        assert_eq!(own.owed(), None, "its own snapshot");

        let (mut behind, owed) = machine("b", fresh_inner());
        behind
            .install_snapshot(&built.meta, built.snapshot)
            .await
            .unwrap();
        assert_eq!(owed.owed(), Some(7));
        assert_eq!(machine("b", fresh_inner()).1.owed(), Some(7), "on disk");
    }

    /// I-SF5: a payload that the store does not take is noted as missing, since
    /// the log entry that has it can be purged.
    #[test]
    fn a_payload_that_is_not_stored_leaves_a_mark() {
        struct Full;
        impl InlineStore for Full {
            fn put(&self, _: &InlineKey, _: &[u8]) -> std::io::Result<bool> {
                Err(std::io::ErrorKind::StorageFull.into())
            }
            fn get(&self, _: &InlineKey) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn delete(&self, _: &InlineKey) -> std::io::Result<bool> {
                Ok(false)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mark = crate::payloads::PayloadMark::open(&dir.path().join("s")).unwrap();
        let (mut inner, store) = inner_with_store();
        inner.payload_mark = Some(Arc::clone(&mark));
        inner.tip = 3;
        inner.flush_inline_batch(&[(InlineKey::Object([1; 32]), b"kept")]);
        assert_eq!(
            (
                store.get(&InlineKey::Object([1; 32])).unwrap().is_some(),
                mark.owed()
            ),
            (true, None)
        );
        inner.inline_store = Some(Arc::new(Full));
        inner.flush_inline_batch(&[(InlineKey::Object([2; 32]), b"lost")]);
        assert_eq!(mark.owed(), Some(3));
    }

    /// An image written before #373 (no topology section) still installs.
    #[test]
    fn a_snapshot_without_a_topology_section_still_decodes() {
        let snap = ShardSnapshot {
            tip: 5,
            ..ShardSnapshot::default()
        };
        let bytes = postcard::to_stdvec(&snap).unwrap();
        let (decoded, topo, _chunks, _splits, _pins, _leases, _counts) =
            decode_snapshot(&bytes).unwrap();
        assert_eq!(decoded.tip, 5);
        assert!(topo.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn snapshot_postcard_round_trip_installs_inline_at_derived_key() {
        let (mut inner_a, store_a) = inner_with_store();
        let hashed_key = [0x42u8; 32];
        let payload = vec![0xAB, 0xCD, 0xEF];
        let _ = inner_a.apply_command(
            &LogCommand::AppendDelta {
                tenant_id_bytes: org(1),
                operation: 0,
                hashed_key,
                chunk_refs: vec![],
                payload: payload.clone(),
                has_inline_data: true,
            },
            1,
        );
        let derived = derive_inline_key(inner_a.shard_id, &hashed_key, 1);
        assert!(inner_a.deltas[0].payload.ciphertext.is_empty(), "offloaded");
        assert_eq!(
            store_a.get(&derived).unwrap().as_deref(),
            Some(&payload[..])
        );

        let mut sm_a = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner_a)));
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
        let mut sm_b = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(inner_b)));
        sm_b.install_snapshot(&snapshot.meta, snapshot.snapshot)
            .await
            .expect("install_snapshot");

        let inner_b = sm_b.inner.lock();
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
            store_b
                .get(&InlineKey::Delta(hashed_key))
                .unwrap()
                .is_none(),
            "nothing written at the plain hashed_key"
        );
    }

    /// A member that was behind had payloads that the snapshot does not have any more. No state
    /// names them then, so nobody would delete them later.
    #[tokio::test]
    async fn payloads_that_a_snapshot_does_not_have_leave_the_store() {
        let append = |key: u8| LogCommand::AppendDelta {
            tenant_id_bytes: org(1),
            operation: 0,
            hashed_key: [key; 32],
            chunk_refs: vec![],
            payload: vec![key; 3],
            has_inline_data: true,
        };
        let (mut ahead, _) = inner_with_store();
        let (mut behind, store) = inner_with_store();
        for inner in [&mut ahead, &mut behind] {
            for key in 1..=2 {
                let _ = inner.apply_command(&append(key), u64::from(key));
            }
        }
        let _ = ahead.apply_command(&append(3), 3);
        // The first one has left there.
        ahead.forget_first(1);
        let key = |k: u8| derive_inline_key(ahead.shard_id, &[k; 32], u64::from(k));
        let keys = [1, 2, 3].map(key);
        let object = InlineKey::Object([1; 32]);
        store.put(&object, b"small").unwrap();

        let mut from = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(ahead)));
        let snapshot = from.build_snapshot().await.unwrap();
        let mut to = ShardStateMachine::new(Arc::new(parking_lot::Mutex::new(behind)));
        let installed = to.install_snapshot(&snapshot.meta, snapshot.snapshot);
        installed.await.unwrap();
        let has = keys.map(|key| store.get(&key).unwrap().is_some());
        assert_eq!(has, [false, true, true]);
        assert!(store.get(&object).unwrap().is_some());
    }
}
