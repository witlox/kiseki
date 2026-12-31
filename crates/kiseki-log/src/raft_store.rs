//! The log's replicated command types: [`LogCommand`] and its payload
//! structs, shared by the production store (`raft::openraft_store`) and its
//! state machine (`raft::state_machine`), which applies them.
//!
//! This file also held `RaftLogStore`, an in-memory command-log store with
//! its own apply. No production code or test outside this file used it, and
//! its apply had drifted from the real one (no I-O6 refusal at apply), so it
//! was removed on 2026-12-20.

use kiseki_common::ids::ShardId;
use serde::{Deserialize, Serialize};

use crate::splitting::Child;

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
    /// [`Self::IncorporateIntent`] variant (dedup by sequence +
    /// atomic `chunk_meta` + delta append). Replaces the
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
    /// ADR-047 R3-2: every sequence at or below `floor` is in the log, or was
    /// never acknowledged and never will be. Applies only while the last
    /// applied membership is the one at `membership_index`, with which the
    /// leader counted the answers.
    SettleFloor {
        /// The new floor.
        floor: kiseki_common::time::HybridLogicalClock,
        /// Log index of the membership.
        membership_index: u64,
    },
    /// ADR-047 R3-2: how many voters must hold an intent of this shard before
    /// it is acknowledged. The first one counts, and it never changes: every
    /// round is sized by it.
    SetMinAcks {
        /// The number of voters.
        min_acks: u32,
    },
    /// ADR-033 §3a: split `number` begins. The shard is `Splitting` until its
    /// [`Self::EndSplit`] or [`Self::AbortSplit`].
    BeginSplit {
        /// Its number; a later split of the shard has a higher one.
        number: u64,
        /// The new shard, which exists and has a leader.
        child: ShardId,
        /// The first key that goes to it.
        midpoint: [u8; 32],
    },
    /// ADR-033 §3a: split `number` does not happen, whether it has begun or
    /// not. Refused once it is cut.
    AbortSplit {
        /// The split's number.
        number: u64,
    },
    /// ADR-033 §3a: the upper half is the new shard's from here on. Applies
    /// only under the membership with which the leader counted the voters that
    /// stopped taking intents for it.
    CutSplit {
        /// The split's number.
        number: u64,
        /// Log index of the membership.
        membership_index: u64,
    },
    /// ADR-033 §3a: the new shard has its place in the map, and split `number`
    /// is over.
    EndSplit {
        /// The split's number.
        number: u64,
    },
    /// ADR-033 §3a: the first command of a shard that a split made. A second
    /// one changes nothing.
    Birth {
        /// The part it takes over, as the shard that was split recorded it.
        part: Child,
    },
    /// ADR-034 §2a: split `number` begins, which gives the whole range to the
    /// shard above. It goes on as any other.
    BeginMerge {
        /// Its number.
        number: u64,
        /// The shard above.
        into: ShardId,
    },
    /// ADR-034 §2a: the shard takes over all that the one below it had. A
    /// second one changes nothing.
    Join {
        /// The part, as the shard below recorded it.
        part: Child,
    },
    /// `I-L16`: an append whose sender waits for it, and sends it again if it
    /// hears nothing. It enters the log once. Unlike an intent it was not
    /// acknowledged before, so it can be refused.
    Once {
        /// The append, and the sequence that all its sends have.
        item: IncorporateItem,
    },
    /// Make these read pins (`I-V4`, ADR-060). They have one position, the tip. In every state
    /// of the shard: it goes on counting references when it was merged into another one.
    MakePins {
        /// What is asked for.
        asked: Vec<crate::pins::AskedPin>,
    },
    /// End these read pins, each if the tenant beside it has it.
    ReleasePins {
        /// Whose, and which.
        which: Vec<(kiseki_common::ids::OrgId, crate::pins::PinId)>,
    },
    /// The read pins are so much older.
    AgePins {
        /// The number of the addition before this one.
        after: u64,
        /// What the leader's clock says.
        ms: u64,
    },
    /// Do this with a lease on a file (`I-NG10`, ADR-042 §9.1).
    Lease {
        /// What.
        change: crate::leases::LeaseChange,
        /// The number of the shard's last cut when the leader found the file here.
        cut: Option<u64>,
    },
    /// The leases are so much older.
    AgeLeases {
        /// The number of the addition before this one.
        after: u64,
        /// What the leader's clock says.
        ms: u64,
    },
    /// [`Self::Once`], for a change that is made under leases (`I-NG12`). The shard judges them
    /// before it looks whether it has the change (`I-NG18`).
    FencedOnce {
        /// The append.
        item: IncorporateItem,
        /// One for each file that it changes.
        proofs: Vec<crate::leases::LeaseProof>,
    },
    /// [`Self::Birth`], with the leases.
    BirthWithLeases {
        /// The part.
        part: Child,
        /// The leases of all files of the shard that was split.
        leases: crate::leases::GivenLeases,
    },
    /// [`Self::Join`], with the leases.
    JoinWithLeases {
        /// The part.
        part: Child,
        /// The leases of the shard below.
        leases: crate::leases::GivenLeases,
    },
    /// [`Self::JoinWithLeases`], and the counts of the shard below follow (ADR-034 §2b): this one
    /// takes them by [`Self::TakeCounts`], and changes nothing about itself until it has the last.
    JoinWithCounts {
        /// The part.
        part: Child,
        /// The leases of the shard below.
        leases: crate::leases::GivenLeases,
    },
    /// The shard was merged into another one, which now reads its counts: it gives up no
    /// reference any more.
    SealCounts {
        /// The merge's number.
        number: u64,
    },
    /// Take the next counts of the shard that was merged into this one.
    TakeCounts {
        /// The rows.
        part: crate::counts::CountsPart,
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
            Self::SettleFloor { floor, .. } => write!(f, "SettleFloor({floor:?})"),
            Self::SetMinAcks { min_acks } => write!(f, "SetMinAcks({min_acks})"),
            Self::BeginSplit { number, child, .. } => {
                write!(f, "BeginSplit({number}, child={})", child.0)
            }
            Self::AbortSplit { number } => write!(f, "AbortSplit({number})"),
            Self::CutSplit { number, .. } => write!(f, "CutSplit({number})"),
            Self::EndSplit { number } => write!(f, "EndSplit({number})"),
            Self::Birth { part } => write!(f, "Birth(split={}, cut={})", part.number, part.cut.0),
            Self::BeginMerge { number, into } => write!(f, "BeginMerge({number}, into={})", into.0),
            Self::Once { item } => write!(f, "Once(op={})", item.operation),
            Self::MakePins { asked } => write!(f, "MakePins({})", asked.len()),
            Self::ReleasePins { which } => write!(f, "ReleasePins({})", which.len()),
            Self::AgePins { after, ms } => write!(f, "AgePins(after={after}, ms={ms})"),
            Self::Lease { cut, .. } => write!(f, "Lease(cut={cut:?})"),
            Self::AgeLeases { after, ms } => write!(f, "AgeLeases(after={after}, ms={ms})"),
            Self::FencedOnce { item, proofs } => {
                let (op, proofs) = (item.operation, proofs.len());
                write!(f, "FencedOnce(op={op}, proofs={proofs})")
            }
            Self::BirthWithLeases { part, .. } => {
                write!(
                    f,
                    "BirthWithLeases(split={}, cut={})",
                    part.number, part.cut.0
                )
            }
            Self::JoinWithLeases { part, .. } => {
                write!(
                    f,
                    "JoinWithLeases(merge={}, cut={})",
                    part.number, part.cut.0
                )
            }
            Self::Join { part } => write!(f, "Join(merge={}, cut={})", part.number, part.cut.0),
            Self::JoinWithCounts { part, .. } => {
                write!(
                    f,
                    "JoinWithCounts(merge={}, cut={})",
                    part.number, part.cut.0
                )
            }
            Self::SealCounts { number } => write!(f, "SealCounts(merge={number})"),
            Self::TakeCounts { part } => {
                let (rows, last) = (part.rows.len(), part.last);
                write!(f, "TakeCounts(rows={rows}, last={last})")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kiseki_common::ids::NodeId;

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
        // ADR-047 Rev-3.
        let floor = LogCommand::SettleFloor {
            floor: kiseki_common::time::HybridLogicalClock::zero(NodeId(0)),
            membership_index: 0,
        };
        assert_eq!(disc(&floor), 12);
        assert_eq!(disc(&LogCommand::SetMinAcks { min_acks: 2 }), 13);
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
}
