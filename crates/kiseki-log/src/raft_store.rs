//! Raft-ready log store — command-log state machine for shard operations.
//!
//! Each shard has its own command log and state machine. In production,
//! each shard's log is a separate Raft group. The state machine is
//! deterministic: given the same command sequence, it always reaches
//! the same state.

use std::collections::HashMap;
use std::sync::Mutex;

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use serde::{Deserialize, Serialize};

use crate::delta::{Delta, DeltaHeader, DeltaPayload};
use crate::error::LogError;
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};
use crate::watermark::ConsumerWatermarks;
use kiseki_common::locks::LockOrDie;

/// Commands applied to a shard's state machine via the Raft log.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LogCommand {
    /// Append a delta to the shard.
    AppendDelta {
        /// Tenant ID.
        tenant_id_bytes: [u8; 16],
        /// Operation type code.
        operation: u8,
        /// Hashed key.
        hashed_key: [u8; 32],
        /// Chunk reference IDs.
        chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
        /// Encrypted payload. `serde_bytes` skips per-byte serde
        /// dispatch — see GH #194.
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
        /// Has inline data.
        has_inline_data: bool,
    },
    /// Atomic combined proposal — appends a delta AND creates one
    /// or more `cluster_chunk_state` entries in a single state-
    /// machine apply step. Used by Phase 16a's cross-node chunk
    /// write path: the gateway fans out fragments to peers (2-of-3
    /// quorum), then submits this combined proposal to Raft. On
    /// commit, every replica has both the composition delta AND
    /// the `cluster_chunk_state` entries.
    ///
    /// Atomicity is mandatory: applying this command must produce
    /// either both effects or neither. The gateway's client ack
    /// happens after the Raft commit of this command, NOT after
    /// the fragment fan-out. See specs/implementation/phase-16-
    /// cross-node-chunks.md D-4 + D-10 for the contract.
    ChunkAndDelta {
        /// Tenant ID (delta side).
        tenant_id_bytes: [u8; 16],
        /// Operation type code (delta side).
        operation: u8,
        /// Hashed key (delta side).
        hashed_key: [u8; 32],
        /// Chunk reference IDs (delta side).
        chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
        /// Encrypted payload (delta side). `serde_bytes` skips per-byte
        /// serde dispatch — see GH #194.
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
        /// Has inline data (delta side).
        has_inline_data: bool,
        /// Chunk metadata to create alongside the delta. Each entry
        /// becomes a `cluster_chunk_state` row keyed by
        /// `(tenant_id, chunk_id)`. Empty list means "delta only,
        /// no new chunks" (e.g., delete operation).
        new_chunks: Vec<NewChunkMeta>,
        /// #129 — inline small-file payloads written to each
        /// replica's `InlineStore` at apply time. `(chunk_id,
        /// env_bytes)` per entry; the gateway read path resolves
        /// `chunk_refs[i]` via `small_store.get(&chunk_id.0)`
        /// first before falling back to the chunk store. Empty
        /// for non-inline writes — pre-prod wipe-and-redeploy
        /// clears persisted history of the legacy
        /// `has_inline_data` offload path.
        ///
        /// Wrapped in [`InlinePayloadEntry`] so the inner `payload`
        /// can pick up `serde_bytes` (GH #194); per-byte dispatch
        /// here is dominant for inline-path writes.
        inline_payloads: Vec<InlinePayloadEntry>,
    },
    /// Increment the refcount of an existing `cluster_chunk_state`
    /// entry. Used when a second composition references an already-
    /// stored chunk via dedup (I-C2). No effect on deltas.
    IncrementChunkRefcount {
        /// Tenant scope (chunk-meta key).
        tenant_id_bytes: [u8; 16],
        /// Chunk identifier.
        chunk_id: [u8; 32],
    },
    /// Decrement the refcount of an existing `cluster_chunk_state`
    /// entry. When refcount reaches 0, the entry is *tombstoned*
    /// (kept in the state for compaction-time pruning) and the
    /// chunk's fragments become eligible for cluster-wide GC.
    DecrementChunkRefcount {
        /// Tenant scope (chunk-meta key).
        tenant_id_bytes: [u8; 16],
        /// Chunk identifier.
        chunk_id: [u8; 32],
    },
    /// Set maintenance mode.
    SetMaintenance {
        /// Whether to enable or disable.
        enabled: bool,
    },
    /// Advance a consumer watermark.
    AdvanceWatermark {
        /// Consumer name.
        consumer: String,
        /// New position.
        position: u64,
    },
    /// Set the shard's lifecycle state (`Healthy`, `Splitting`,
    /// `Merging`, `Retiring`, `Maintenance`). ADR-033 §3 / ADR-034
    /// gate splits and merges on this transition; setting it through
    /// Raft consensus ensures every replica agrees on the cutover.
    SetShardState {
        /// State code per `crate::shard::ShardState` (`u8` repr).
        state: u8,
    },
    /// Update the shard's `[range_start, range_end)` key range. Splits
    /// shrink the source range and create a new shard for the upper
    /// half; merges extend the target's range to the union. Both
    /// operations write this command on each affected shard.
    UpdateShardRange {
        /// New inclusive lower bound.
        range_start: [u8; 32],
        /// New exclusive upper bound.
        range_end: [u8; 32],
    },
    /// Replace the shard's `ShardConfig` (delta-count + byte-size
    /// ceilings, inline thresholds). Sent through Raft so every
    /// replica sees the same auto-split trigger thresholds.
    SetShardConfig {
        /// `ShardConfig::max_delta_count`.
        max_delta_count: u64,
        /// `ShardConfig::max_byte_size`.
        max_byte_size: u64,
        /// `ShardConfig::inline_threshold_bytes`.
        inline_threshold_bytes: u64,
        /// `ShardConfig::inline_floor_bytes`.
        inline_floor_bytes: u64,
        /// `ShardConfig::inline_ceiling_bytes`.
        inline_ceiling_bytes: u64,
    },
    /// ADR-047 phase 5a (option 2): incorporate an async-committed write
    /// intent into the Raft log. Semantically identical to [`Self::ChunkAndDelta`]
    /// (seed `cluster_chunk_state` rows + append the delta, atomically) but
    /// additionally carries the committer-assigned `perspective_seq`; the state
    /// machine records the running max as `max_incorporated_seq`, the gate-1
    /// **F-2** idempotency floor a recovering leader reads to drop re-gathered
    /// intents.
    ///
    /// This is a NEW variant rather than a field on `ChunkAndDelta` because the
    /// Raft log and network are `postcard`-encoded (positional, non-self-
    /// describing — `#[serde(default)]` is inert): adding a field would break
    /// decode of every pre-upgrade log entry. A new variant keeps all existing
    /// variant indices byte-identical, so a post-upgrade binary still replays
    /// the old log; the variant only appears once the ADR-047 capability gate
    /// flips, per the F-4 two-release migration (release 1 ships the decoder,
    /// release 2 enables writing). **Keep this variant LAST** — postcard keys
    /// variants by declaration order.
    IncorporateIntent {
        /// Tenant ID (delta side).
        tenant_id_bytes: [u8; 16],
        /// Operation type code (delta side).
        operation: u8,
        /// Hashed key (delta side).
        hashed_key: [u8; 32],
        /// Chunk reference IDs (delta side).
        chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
        /// Encrypted payload (delta side). `serde_bytes` fast path
        /// — see GH #194.
        #[serde(with = "serde_bytes")]
        payload: Vec<u8>,
        /// Has inline data (delta side).
        has_inline_data: bool,
        /// Chunk metadata to create alongside the delta (see
        /// [`Self::ChunkAndDelta::new_chunks`]).
        new_chunks: Vec<NewChunkMeta>,
        /// The committer-assigned perspective-seq for this intent (mandatory —
        /// this variant is only ever produced by the async-commit path).
        perspective_seq: kiseki_common::time::HybridLogicalClock,
        /// #129 — inline small-file payloads (see
        /// [`Self::ChunkAndDelta::inline_payloads`]).
        inline_payloads: Vec<InlinePayloadEntry>,
    },
    /// ADR-047 PART 8 §U — batched async-committed intents.
    ///
    /// One Raft round absorbs up to `KISEKI_DEDUP_DRAIN_BATCH_CAP` (default
    /// 1 000) intents; each item runs through the same SM gate as the single
    /// [`Self::IncorporateIntent`] variant (recent-set dedup + ancient cutoff +
    /// atomic `chunk_meta` + delta append + window push/evict). Replaces the
    /// per-intent N-Raft-round drain (Finding U) at the cost of a slightly
    /// larger per-entry payload — the SM apply still runs O(items) work
    /// inside the same lock-held block, so atomicity (§P) is preserved.
    ///
    /// `postcard` keys variants by declaration order: a new variant is
    /// appended at the end of the enum, never inserted before this one.
    IncorporateIntents {
        /// The batch — every item carries the same shape as a single
        /// [`Self::IncorporateIntent`].
        items: Vec<IncorporateItem>,
    },
    /// Variant 11, appended after `IncorporateIntents` (postcard keys
    /// variants by declaration order).
    ///
    /// D28k (`I-N5`): move one placement slot of a chunk off a draining
    /// node. A compare-and-set: it applies only if the row exists, is not
    /// tombstoned and `placement[slot] == from`. The caller has already
    /// copied the slot's fragment to `to`.
    RelocateChunkFragment {
        /// Tenant scope (chunk-meta key).
        tenant_id_bytes: [u8; 16],
        /// Chunk identifier.
        chunk_id: [u8; 32],
        /// Index into the row's placement (the EC fragment index).
        slot: u32,
        /// The node expected at `slot` (the draining node).
        from: u64,
        /// The node that now holds the slot's fragment.
        to: u64,
    },
}

/// One element of a batched [`LogCommand::IncorporateIntents`] (PART 8 §U).
///
/// Mirrors the fields of [`LogCommand::IncorporateIntent`] one-for-one so the
/// per-item apply path is shared. Carrying the perspective-seq per item is
/// mandatory — different items in the same batch can target different keys
/// and were independently fanned to durability quorums.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IncorporateItem {
    /// Tenant ID (delta side).
    pub tenant_id_bytes: [u8; 16],
    /// Operation type code (delta side).
    pub operation: u8,
    /// Hashed key (delta side).
    pub hashed_key: [u8; 32],
    /// Chunk reference IDs (delta side).
    pub chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
    /// Encrypted payload (delta side). `serde_bytes` fast path —
    /// see GH #194.
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
    /// Has inline data (delta side).
    pub has_inline_data: bool,
    /// Chunk metadata to create alongside the delta.
    pub new_chunks: Vec<NewChunkMeta>,
    /// The committer-assigned perspective-seq for this intent.
    pub perspective_seq: kiseki_common::time::HybridLogicalClock,
    /// #129 — inline small-file payloads (see
    /// [`LogCommand::ChunkAndDelta::inline_payloads`]).
    pub inline_payloads: Vec<InlinePayloadEntry>,
}

/// Carrier for a single inline small-file payload. Exists as a
/// dedicated struct (rather than a `([u8; 32], Vec<u8>)` tuple) so
/// the bytes field can pick up `#[serde(with = "serde_bytes")]` —
/// the inner `Vec<u8>` used to walk through `SerializeSeq` per byte
/// and dominated PUT CPU (GH #194). Wire-format change: the tuple
/// form serialized as `(chunk_id, length, bytes)` via two seq writes;
/// the struct form serializes as `(chunk_id, bytes)` with a
/// length-prefix + memcpy for `bytes`. Pre-prod wipe-and-redeploy
/// at cutover (`feedback_no_backcompat`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InlinePayloadEntry {
    /// Content-addressed chunk identifier (32 bytes).
    pub chunk_id: [u8; 32],
    /// Inline-stored envelope bytes (the small-file payload).
    #[serde(with = "serde_bytes")]
    pub payload: Vec<u8>,
}

impl From<([u8; 32], Vec<u8>)> for InlinePayloadEntry {
    fn from((chunk_id, payload): ([u8; 32], Vec<u8>)) -> Self {
        Self { chunk_id, payload }
    }
}

impl From<InlinePayloadEntry> for ([u8; 32], Vec<u8>) {
    fn from(e: InlinePayloadEntry) -> Self {
        (e.chunk_id, e.payload)
    }
}

/// New `cluster_chunk_state` entry to be created as part of a
/// `ChunkAndDelta` combined proposal. The entry's
/// `(tenant_id, chunk_id)` key is derived from the enclosing
/// command's tenant + this struct's `chunk_id`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewChunkMeta {
    /// Content-addressed chunk identifier (32 bytes).
    pub chunk_id: [u8; 32],
    /// Node IDs holding fragments for this chunk. For Replication-3
    /// with 3 peers, all 3 node ids; under EC the placement list
    /// matches the CRUSH derivation in `kiseki-chunk::placement`.
    pub placement: Vec<u64>,
    /// Phase 16d step 3: pre-encode ciphertext length. Used by
    /// `ClusteredChunkStore::read_chunk_ec` to size the decoded
    /// output exactly; without this the read path falls back to a
    /// trim-trailing-zeros heuristic that's wrong for plaintext
    /// ending in zeros.
    #[serde(default)]
    pub original_len: u64,
}

impl std::fmt::Display for LogCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AppendDelta { operation, .. } => write!(f, "AppendDelta(op={operation})"),
            Self::ChunkAndDelta {
                operation,
                new_chunks,
                ..
            } => write!(
                f,
                "ChunkAndDelta(op={operation}, new_chunks={})",
                new_chunks.len()
            ),
            Self::IncorporateIntent {
                operation,
                new_chunks,
                ..
            } => write!(
                f,
                "IncorporateIntent(op={operation}, new_chunks={})",
                new_chunks.len()
            ),
            Self::IncorporateIntents { items } => {
                write!(f, "IncorporateIntents(items={})", items.len())
            }
            Self::IncrementChunkRefcount { .. } => write!(f, "IncrementChunkRefcount"),
            Self::DecrementChunkRefcount { .. } => write!(f, "DecrementChunkRefcount"),
            Self::RelocateChunkFragment { slot, from, to, .. } => {
                write!(f, "RelocateChunkFragment(slot={slot}, {from}->{to})")
            }
            Self::SetMaintenance { enabled } => write!(f, "SetMaintenance({enabled})"),
            Self::AdvanceWatermark { consumer, position } => {
                write!(f, "AdvanceWatermark({consumer}={position})")
            }
            Self::SetShardState { state } => write!(f, "SetShardState({state})"),
            Self::UpdateShardRange { .. } => write!(f, "UpdateShardRange"),
            Self::SetShardConfig {
                max_delta_count, ..
            } => write!(f, "SetShardConfig(max_delta_count={max_delta_count})"),
        }
    }
}

/// Per-shard state machine.
struct ShardStateMachine {
    info: ShardInfo,
    deltas: Vec<Delta>,
    watermarks: ConsumerWatermarks,
    last_applied: u64,
}

/// Inner state: all shards.
struct Inner {
    shards: HashMap<ShardId, ShardStateMachine>,
    logs: HashMap<ShardId, Vec<(u64, LogCommand)>>,
}

/// Raft-ready log store with per-shard command logs.
pub struct RaftLogStore {
    inner: Mutex<Inner>,
}

impl RaftLogStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                shards: HashMap::new(),
                logs: HashMap::new(),
            }),
        }
    }

    /// Create a new shard (called during namespace creation or split).
    pub fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let info = ShardInfo {
            shard_id,
            tenant_id,
            raft_members: vec![node_id],
            voters: vec![node_id],
            leader: Some(node_id),
            tip: SequenceNumber(0),
            delta_count: 0,
            byte_size: 0,
            state: ShardState::Healthy,
            config,
            range_start: [0u8; 32],
            range_end: [0xff; 32],
        };
        inner.shards.insert(
            shard_id,
            ShardStateMachine {
                info,
                deltas: Vec::new(),
                watermarks: ConsumerWatermarks::new(),
                last_applied: 0,
            },
        );
        inner.logs.insert(shard_id, Vec::new());
    }

    /// Register a consumer watermark.
    pub fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        sm.watermarks.register(consumer, position);
        Ok(())
    }

    /// Get the command log length for a shard.
    #[must_use]
    pub fn log_length(&self, shard_id: ShardId) -> usize {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        inner.logs.get(&shard_id).map_or(0, Vec::len)
    }

    /// Apply a command to a shard: append to log, apply to state machine.
    #[allow(clippy::needless_pass_by_value)]
    fn apply_command(&self, shard_id: ShardId, cmd: LogCommand) -> Result<(), LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");

        let log = inner
            .logs
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        let index = log.len() as u64 + 1;
        log.push((index, cmd.clone()));

        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;

        Self::apply_to_sm(sm, shard_id, index, &cmd);
        Ok(())
    }

    /// Apply a single command to a shard state machine.
    #[allow(clippy::too_many_lines)] // big match per LogCommand variant
    fn apply_to_sm(sm: &mut ShardStateMachine, shard_id: ShardId, index: u64, cmd: &LogCommand) {
        if index <= sm.last_applied {
            return;
        }
        sm.last_applied = index;

        match cmd {
            LogCommand::AppendDelta {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
            } => {
                let next_seq = SequenceNumber(sm.info.tip.0 + 1);
                #[allow(clippy::cast_possible_truncation)]
                let payload_size = payload.len() as u32;

                let op = match operation {
                    0 => crate::delta::OperationType::Create,
                    1 => crate::delta::OperationType::Update,
                    2 => crate::delta::OperationType::Delete,
                    3 => crate::delta::OperationType::Rename,
                    4 => crate::delta::OperationType::SetAttribute,
                    5 => crate::delta::OperationType::Finalize,
                    6 => crate::delta::OperationType::NamespaceCreate,
                    _ => crate::delta::OperationType::MigrateChunkLocations,
                };

                // Construct a minimal timestamp for the state machine.
                let timestamp = kiseki_common::time::DeltaTimestamp {
                    hlc: kiseki_common::time::HybridLogicalClock {
                        physical_ms: index,
                        logical: 0,
                        node_id: NodeId(0),
                    },
                    wall: kiseki_common::time::WallTime {
                        millis_since_epoch: index,
                        timezone: "UTC".into(),
                    },
                    quality: kiseki_common::time::ClockQuality::Ntp,
                };

                let delta = Delta {
                    header: DeltaHeader {
                        sequence: next_seq,
                        shard_id,
                        tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::from_bytes(
                            *tenant_id_bytes,
                        )),
                        operation: op,
                        timestamp,
                        hashed_key: *hashed_key,
                        tombstone: *operation == 2,
                        chunk_refs: chunk_refs.clone(),
                        payload_size,
                        has_inline_data: *has_inline_data,
                    },
                    payload: DeltaPayload {
                        ciphertext: payload.clone(),
                        auth_tag: Vec::new(),
                        nonce: Vec::new(),
                        system_epoch: None,
                        tenant_epoch: None,
                        tenant_wrapped_material: Vec::new(),
                    },
                };

                sm.info.tip = next_seq;
                sm.info.delta_count += 1;
                sm.info.byte_size += u64::from(payload_size) + 128;
                sm.deltas.push(delta);
            }
            // ADR-047 phase 5a / PART 8: the in-memory fallback store tracks
            // neither `cluster_chunk_state` nor the dedup window (both live in
            // the openraft `ShardStateMachine`), so `IncorporateIntent` and
            // the batched `IncorporateIntents` are applied exactly like
            // `ChunkAndDelta` — append the delta, discard `new_chunks` and the
            // perspective-seq. The batched variant is unrolled below by
            // calling back into `apply_to_sm` per item.
            LogCommand::ChunkAndDelta {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
                new_chunks: _,
                inline_payloads: _,
            }
            | LogCommand::IncorporateIntent {
                tenant_id_bytes,
                operation,
                hashed_key,
                chunk_refs,
                payload,
                has_inline_data,
                new_chunks: _,
                perspective_seq: _,
                inline_payloads: _,
            } => {
                // The simple in-memory RaftLogStore doesn't track
                // cluster_chunk_state — that lives in the openraft
                // ShardStateMachine. For this fallback path we
                // treat ChunkAndDelta as a plain AppendDelta and
                // discard the new_chunks list. Production uses
                // the openraft-backed RaftShardStore which DOES
                // track cluster_chunk_state.
                let next_seq = SequenceNumber(sm.info.tip.0 + 1);
                #[allow(clippy::cast_possible_truncation)]
                let payload_size = payload.len() as u32;
                let op = match operation {
                    0 => crate::delta::OperationType::Create,
                    1 => crate::delta::OperationType::Update,
                    2 => crate::delta::OperationType::Delete,
                    3 => crate::delta::OperationType::Rename,
                    4 => crate::delta::OperationType::SetAttribute,
                    5 => crate::delta::OperationType::Finalize,
                    6 => crate::delta::OperationType::NamespaceCreate,
                    _ => crate::delta::OperationType::MigrateChunkLocations,
                };
                let timestamp = kiseki_common::time::DeltaTimestamp {
                    hlc: kiseki_common::time::HybridLogicalClock {
                        physical_ms: index,
                        logical: 0,
                        node_id: NodeId(0),
                    },
                    wall: kiseki_common::time::WallTime {
                        millis_since_epoch: index,
                        timezone: "UTC".into(),
                    },
                    quality: kiseki_common::time::ClockQuality::Ntp,
                };
                let delta = Delta {
                    header: DeltaHeader {
                        sequence: next_seq,
                        shard_id,
                        tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::from_bytes(
                            *tenant_id_bytes,
                        )),
                        operation: op,
                        timestamp,
                        hashed_key: *hashed_key,
                        tombstone: *operation == 2,
                        chunk_refs: chunk_refs.clone(),
                        payload_size,
                        has_inline_data: *has_inline_data,
                    },
                    payload: DeltaPayload {
                        ciphertext: payload.clone(),
                        auth_tag: Vec::new(),
                        nonce: Vec::new(),
                        system_epoch: None,
                        tenant_epoch: None,
                        tenant_wrapped_material: Vec::new(),
                    },
                };
                sm.info.tip = next_seq;
                sm.info.delta_count += 1;
                sm.info.byte_size += u64::from(payload_size) + 128;
                sm.deltas.push(delta);
            }
            LogCommand::IncorporateIntents { items } => {
                // Unroll each item into a plain AppendDelta apply. The
                // fallback store has no dedup window, so duplicates are not
                // gated here; production (openraft SM) is authoritative.
                for item in items {
                    let next_seq = SequenceNumber(sm.info.tip.0 + 1);
                    #[allow(clippy::cast_possible_truncation)]
                    let payload_size = item.payload.len() as u32;
                    let op = match item.operation {
                        0 => crate::delta::OperationType::Create,
                        1 => crate::delta::OperationType::Update,
                        2 => crate::delta::OperationType::Delete,
                        3 => crate::delta::OperationType::Rename,
                        4 => crate::delta::OperationType::SetAttribute,
                        5 => crate::delta::OperationType::Finalize,
                        6 => crate::delta::OperationType::NamespaceCreate,
                        _ => crate::delta::OperationType::MigrateChunkLocations,
                    };
                    let timestamp = kiseki_common::time::DeltaTimestamp {
                        hlc: kiseki_common::time::HybridLogicalClock {
                            physical_ms: index,
                            logical: 0,
                            node_id: NodeId(0),
                        },
                        wall: kiseki_common::time::WallTime {
                            millis_since_epoch: index,
                            timezone: "UTC".into(),
                        },
                        quality: kiseki_common::time::ClockQuality::Ntp,
                    };
                    let delta = Delta {
                        header: DeltaHeader {
                            sequence: next_seq,
                            shard_id,
                            tenant_id: kiseki_common::ids::OrgId(uuid::Uuid::from_bytes(
                                item.tenant_id_bytes,
                            )),
                            operation: op,
                            timestamp,
                            hashed_key: item.hashed_key,
                            tombstone: item.operation == 2,
                            chunk_refs: item.chunk_refs.clone(),
                            payload_size,
                            has_inline_data: item.has_inline_data,
                        },
                        payload: DeltaPayload {
                            ciphertext: item.payload.clone(),
                            auth_tag: Vec::new(),
                            nonce: Vec::new(),
                            system_epoch: None,
                            tenant_epoch: None,
                            tenant_wrapped_material: Vec::new(),
                        },
                    };
                    sm.info.tip = next_seq;
                    sm.info.delta_count += 1;
                    sm.info.byte_size += u64::from(payload_size) + 128;
                    sm.deltas.push(delta);
                }
            }
            LogCommand::IncrementChunkRefcount { .. }
            | LogCommand::DecrementChunkRefcount { .. }
            | LogCommand::RelocateChunkFragment { .. } => {
                // The simple in-memory RaftLogStore doesn't track
                // cluster_chunk_state. No-op here; production path
                // is the openraft-backed RaftShardStore.
            }
            LogCommand::SetMaintenance { enabled } => {
                sm.info.state = if *enabled {
                    ShardState::Maintenance
                } else {
                    ShardState::Healthy
                };
            }
            LogCommand::AdvanceWatermark { consumer, position } => {
                sm.watermarks.advance(consumer, SequenceNumber(*position));
            }
            LogCommand::SetShardState { state } => {
                if let Some(s) = ShardState::from_u8(*state) {
                    sm.info.state = s;
                }
            }
            LogCommand::UpdateShardRange {
                range_start,
                range_end,
            } => {
                sm.info.range_start = *range_start;
                sm.info.range_end = *range_end;
            }
            LogCommand::SetShardConfig {
                max_delta_count,
                max_byte_size,
                inline_threshold_bytes,
                inline_floor_bytes,
                inline_ceiling_bytes,
            } => {
                sm.info.config = crate::shard::ShardConfig {
                    max_delta_count: *max_delta_count,
                    max_byte_size: *max_byte_size,
                    inline_threshold_bytes: *inline_threshold_bytes,
                    inline_floor_bytes: *inline_floor_bytes,
                    inline_ceiling_bytes: *inline_ceiling_bytes,
                };
            }
        }
    }
}

impl Default for RaftLogStore {
    fn default() -> Self {
        Self::new()
    }
}

fn op_to_u8(op: crate::delta::OperationType) -> u8 {
    match op {
        crate::delta::OperationType::Create => 0,
        crate::delta::OperationType::Update => 1,
        crate::delta::OperationType::Delete => 2,
        crate::delta::OperationType::Rename => 3,
        crate::delta::OperationType::SetAttribute => 4,
        crate::delta::OperationType::Finalize => 5,
        crate::delta::OperationType::NamespaceCreate => 6,
        crate::delta::OperationType::MigrateChunkLocations => 7,
    }
}

#[async_trait::async_trait]
impl LogOps for RaftLogStore {
    /// ADR-047: simple in-memory `RaftLogStore` is single-node /
    /// test-fixture grade — `min_acks = 1` is satisfied by appending the
    /// intent's delta locally (same collapse as `MemShardStore`).
    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.append_chunk_and_delta(intent.append).await.map(|_| ())
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        // Pre-check state and key range.
        {
            let inner = self.inner.lock().lock_or_die("raft_store.inner");
            let sm = inner
                .shards
                .get(&req.shard_id)
                .ok_or(LogError::ShardNotFound(req.shard_id))?;

            match sm.info.state {
                ShardState::Maintenance | ShardState::Retiring => {
                    return Err(LogError::MaintenanceMode(req.shard_id));
                }
                ShardState::Election => return Err(LogError::LeaderUnavailable(req.shard_id)),
                ShardState::QuorumLost => return Err(LogError::QuorumLost(req.shard_id)),
                ShardState::Healthy | ShardState::Splitting | ShardState::Merging => {}
            }

            if req.hashed_key < sm.info.range_start || req.hashed_key >= sm.info.range_end {
                return Err(LogError::KeyOutOfRange(req.shard_id));
            }
        }

        let cmd = LogCommand::AppendDelta {
            tenant_id_bytes: *req.tenant_id.0.as_bytes(),
            operation: op_to_u8(req.operation),
            hashed_key: req.hashed_key,
            chunk_refs: req.chunk_refs.clone(),
            payload: req.payload,
            has_inline_data: req.has_inline_data,
        };

        self.apply_command(req.shard_id, cmd)?;

        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        Ok(inner.shards[&req.shard_id].info.tip)
    }

    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get(&req.shard_id)
            .ok_or(LogError::ShardNotFound(req.shard_id))?;

        if req.from > req.to {
            return Err(LogError::InvalidRange(req.shard_id));
        }

        Ok(sm
            .deltas
            .iter()
            .filter(|d| d.header.sequence >= req.from && d.header.sequence <= req.to)
            .cloned()
            .collect())
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        let inner = self.inner.lock().lock_or_die("raft_store.inner");
        inner
            .shards
            .get(&shard_id)
            .map(|sm| sm.info.clone())
            .ok_or(LogError::ShardNotFound(shard_id))
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        self.apply_command(shard_id, LogCommand::SetMaintenance { enabled })
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;

        let gc_boundary = sm.watermarks.gc_boundary().unwrap_or(SequenceNumber(0));
        sm.deltas.retain(|d| d.header.sequence >= gc_boundary);

        Ok(gc_boundary)
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;

        let before = sm.deltas.len() as u64;
        let gc_boundary = sm.watermarks.gc_boundary().unwrap_or(SequenceNumber(0));

        let mut latest: HashMap<[u8; 32], &Delta> = HashMap::new();
        for delta in &sm.deltas {
            let entry = latest.entry(delta.header.hashed_key).or_insert(delta);
            if delta.header.sequence > entry.header.sequence {
                *entry = delta;
            }
        }

        let surviving: Vec<Delta> = latest
            .into_values()
            .filter(|d| !(d.header.tombstone && d.header.sequence < gc_boundary))
            .cloned()
            .collect();

        let after = surviving.len() as u64;
        sm.deltas = surviving;
        sm.deltas.sort_by_key(|d| d.header.sequence);
        sm.info.delta_count = after;

        Ok(before.saturating_sub(after))
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        Self::create_shard(self, shard_id, tenant_id, node_id, config);
    }

    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        if let Some(sm) = inner.shards.get_mut(&shard_id) {
            sm.info.range_start = range_start;
            sm.info.range_end = range_end;
        }
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        if let Some(sm) = inner.shards.get_mut(&shard_id) {
            sm.info.state = state;
        }
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        if let Some(sm) = inner.shards.get_mut(&shard_id) {
            sm.info.config = config;
        }
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        sm.watermarks.register(consumer, position);
        Ok(())
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let mut inner = self.inner.lock().lock_or_die("raft_store.inner");
        let sm = inner
            .shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        sm.watermarks.advance(consumer, position);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::OperationType;

    /// Wire-format guard (ADR-047 phase 5a / adversary finding F-P5a-1).
    ///
    /// The Raft log (`kiseki-raft::fjall_log_store`) and the network
    /// (`tcp_transport`) encode `LogCommand` with **postcard** — a positional,
    /// non-self-describing format. The enum discriminant is a varint of the
    /// variant's DECLARATION INDEX and struct fields carry no names, so two
    /// rules keep a pre-upgrade persisted log decodable by a post-upgrade
    /// binary (and mixed-version replication safe):
    ///
    ///   1. NEVER reorder or insert variants — only **append** (existing
    ///      indices stay byte-identical). `#[serde(default)]` does NOT help —
    ///      postcard ignores it.
    ///   2. NEVER add/remove a field on an existing variant — add a **new
    ///      variant** (this is why `IncorporateIntent` is a variant, not a
    ///      field on `ChunkAndDelta`).
    ///
    /// This test pins the discriminants of the load-bearing variants. If it
    /// fails, a change has shifted the postcard wire format and WILL corrupt
    /// every pre-upgrade Raft log entry on the next deploy. Fix by appending,
    /// not reordering.
    #[test]
    fn logcommand_postcard_discriminants_are_stable() {
        let disc = |c: &LogCommand| postcard::to_stdvec(c).expect("encode")[0];
        assert_eq!(
            disc(&LogCommand::AppendDelta {
                tenant_id_bytes: [0; 16],
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![],
                payload: vec![],
                has_inline_data: false,
            }),
            0,
            "AppendDelta must stay variant 0"
        );
        assert_eq!(
            disc(&LogCommand::ChunkAndDelta {
                tenant_id_bytes: [0; 16],
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![],
                inline_payloads: vec![],
            }),
            1,
            "ChunkAndDelta must stay variant 1"
        );
        // IncorporateIntent was appended at ADR-047 phase 5a — index 9.
        assert_eq!(
            disc(&LogCommand::IncorporateIntent {
                tenant_id_bytes: [0; 16],
                operation: 0,
                hashed_key: [0; 32],
                chunk_refs: vec![],
                payload: vec![],
                has_inline_data: false,
                new_chunks: vec![],
                perspective_seq: kiseki_common::time::HybridLogicalClock::zero(NodeId(0)),
                inline_payloads: vec![],
            }),
            9,
            "IncorporateIntent index pinned at 9 since ADR-047 phase 5a"
        );
        // PART 8 §U — IncorporateIntents appended last; the next addition
        // must come after this one to keep the wire format stable.
        assert_eq!(
            disc(&LogCommand::IncorporateIntents { items: vec![] }),
            10,
            "IncorporateIntents (PART 8) is variant 10 — append-only beyond it"
        );
        // D28k: RelocateChunkFragment appended after it.
        assert_eq!(
            disc(&LogCommand::RelocateChunkFragment {
                tenant_id_bytes: [0; 16],
                chunk_id: [0; 32],
                slot: 0,
                from: 0,
                to: 0,
            }),
            11,
            "RelocateChunkFragment (D28k) is variant 11 — append-only beyond it"
        );
    }

    /// PART 8 — `IncorporateIntents` round-trips through postcard with each
    /// item's `perspective_seq` intact. Mirrors the single-variant test.
    #[test]
    fn incorporate_intents_postcard_round_trips() {
        use crate::raft_store::IncorporateItem;
        let seq_a = kiseki_common::time::HybridLogicalClock {
            physical_ms: 42,
            logical: 7,
            node_id: NodeId(3),
        };
        let seq_b = kiseki_common::time::HybridLogicalClock {
            physical_ms: 43,
            logical: 0,
            node_id: NodeId(3),
        };
        let cmd = LogCommand::IncorporateIntents {
            items: vec![
                IncorporateItem {
                    tenant_id_bytes: [0xAB; 16],
                    operation: 1,
                    hashed_key: [0xCD; 32],
                    chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(
                        kiseki_common::ids::ChunkId([0xEE; 32]),
                    )],
                    payload: vec![1, 2, 3],
                    has_inline_data: true,
                    new_chunks: vec![],
                    perspective_seq: seq_a,
                    inline_payloads: vec![],
                },
                IncorporateItem {
                    tenant_id_bytes: [0xAB; 16],
                    operation: 0,
                    hashed_key: [0xFE; 32],
                    chunk_refs: vec![],
                    payload: vec![],
                    has_inline_data: false,
                    new_chunks: vec![],
                    perspective_seq: seq_b,
                    inline_payloads: vec![],
                },
            ],
        };
        let bytes = postcard::to_stdvec(&cmd).expect("encode");
        let back: LogCommand = postcard::from_bytes(&bytes).expect("decode");
        match back {
            LogCommand::IncorporateIntents { items } => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].perspective_seq, seq_a);
                assert_eq!(items[1].perspective_seq, seq_b);
            }
            other => panic!("expected IncorporateIntents, got {other}"),
        }
    }

    /// `IncorporateIntent` round-trips through postcard with its
    /// `perspective_seq` intact (the F-2 floor the state machine records).
    #[test]
    fn incorporate_intent_postcard_round_trips() {
        let seq = kiseki_common::time::HybridLogicalClock {
            physical_ms: 42,
            logical: 7,
            node_id: NodeId(3),
        };
        let cmd = LogCommand::IncorporateIntent {
            tenant_id_bytes: [0xAB; 16],
            operation: 1,
            hashed_key: [0xCD; 32],
            chunk_refs: vec![kiseki_common::ids::ChunkRef::without_secret(
                kiseki_common::ids::ChunkId([0xEE; 32]),
            )],
            payload: vec![1, 2, 3],
            has_inline_data: true,
            new_chunks: vec![],
            perspective_seq: seq,
            inline_payloads: vec![],
        };
        let bytes = postcard::to_stdvec(&cmd).expect("encode");
        let back: LogCommand = postcard::from_bytes(&bytes).expect("decode");
        match back {
            LogCommand::IncorporateIntent {
                perspective_seq, ..
            } => assert_eq!(perspective_seq, seq),
            other => panic!("expected IncorporateIntent, got {other}"),
        }
    }

    fn test_shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }

    fn test_tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(100))
    }

    fn make_req(shard_id: ShardId, key_byte: u8) -> AppendDeltaRequest {
        AppendDeltaRequest {
            shard_id,
            tenant_id: test_tenant(),
            operation: OperationType::Create,
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc: kiseki_common::time::HybridLogicalClock {
                    physical_ms: 1000,
                    logical: 0,
                    node_id: NodeId(1),
                },
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 1000,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            hashed_key: [key_byte; 32],
            chunk_refs: vec![],
            payload: vec![0xab; 64],
            has_inline_data: false,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn append_via_command_log() {
        let store = RaftLogStore::new();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        let seq = store.append_delta(make_req(test_shard(), 0x50)).await;
        assert!(seq.is_ok());
        assert_eq!(seq.unwrap_or_else(|_| unreachable!()), SequenceNumber(1));
        assert_eq!(store.log_length(test_shard()), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn total_order_via_command_log() {
        let store = RaftLogStore::new();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        for i in 0u8..5 {
            let key = (i * 20 + 10) % 255;
            store
                .append_delta(make_req(test_shard(), key))
                .await
                .unwrap_or_else(|_| unreachable!());
        }

        let deltas = store
            .read_deltas(ReadDeltasRequest {
                shard_id: test_shard(),
                from: SequenceNumber(1),
                to: SequenceNumber(5),
            })
            .await
            .unwrap_or_else(|_| unreachable!());

        assert_eq!(deltas.len(), 5);
        for (i, d) in deltas.iter().enumerate() {
            assert_eq!(d.header.sequence, SequenceNumber(i as u64 + 1));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn maintenance_via_command_log() {
        let store = RaftLogStore::new();
        store.create_shard(
            test_shard(),
            test_tenant(),
            NodeId(1),
            ShardConfig::default(),
        );

        store
            .set_maintenance(test_shard(), true)
            .await
            .unwrap_or_else(|_| unreachable!());

        let result = store.append_delta(make_req(test_shard(), 0x50)).await;
        assert!(result.is_err());

        let health = store
            .shard_health(test_shard())
            .await
            .unwrap_or_else(|_| unreachable!());
        assert_eq!(health.state, ShardState::Maintenance);
    }
}
