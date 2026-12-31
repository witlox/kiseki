//! `LogOps` trait — the public API of the Log context.
//!
//! Spec: `api-contracts.md` §Log, `data-models/log.rs`.

use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::DeltaTimestamp;

use crate::delta::{Delta, OperationType};
use crate::error::LogError;
use crate::intent::PerspectiveSeq;
use crate::leases::LeaseProof;
use crate::old_keys::StillOld;
use crate::raft::state_machine::ClusterChunkStateEntry;
use crate::raft_shard_store::{LeaseCall, LeaseSaid};
use crate::raft_store::NewChunkMeta;
use crate::shard::{ShardConfig, ShardInfo, ShardState};

/// Request to append a delta to a shard.
#[derive(Clone, Debug)]
pub struct AppendDeltaRequest {
    /// Target shard.
    pub shard_id: ShardId,
    /// Tenant.
    pub tenant_id: OrgId,
    /// Operation type.
    pub operation: OperationType,
    /// Timestamp for the delta.
    pub timestamp: DeltaTimestamp,
    /// Routing key — `sha256(parent_dir_id || name)`.
    pub hashed_key: [u8; 32],
    /// Chunk references (empty for inline data).
    pub chunk_refs: Vec<kiseki_common::ids::ChunkRef>,
    /// Encrypted payload (opaque to the Log).
    pub payload: Vec<u8>,
    /// Whether payload includes inline data.
    pub has_inline_data: bool,
}

/// Combined "create `cluster_chunk_state` entries + append delta"
/// request (Phase 16b — gateway emits this whenever the delta
/// references newly-created chunks). Applied atomically by the
/// per-shard Raft state machine: `cluster_chunk_state` entries are
/// created BEFORE the delta is appended, so any reader observing the
/// delta is guaranteed to find the matching `cluster_chunk_state` row
/// (D-4).
#[derive(Clone, Debug)]
pub struct AppendChunkAndDeltaRequest {
    /// The delta side — same fields as [`AppendDeltaRequest`].
    pub delta: AppendDeltaRequest,
    /// Newly created chunks for this delta. Each entry seeds a
    /// `cluster_chunk_state[(tenant, chunk_id)]` row with refcount=1
    /// and the leader-side placement list.
    pub new_chunks: Vec<NewChunkMeta>,
    /// #129 — inline small-file payloads to write to each
    /// replica's `InlineStore` (ADR-022 rev-5 fjall-backed
    /// `SmallObjectStore`) at apply time. `(chunk_id, env_bytes)`
    /// per entry; the gateway read path resolves `chunk_refs[i]`
    /// via `small_store.get(&chunk_id.0)` first before falling
    /// back to the chunk store. Empty for non-inline writes;
    /// every pre-#129 emitter passes `Vec::new()` and pre-prod
    /// wipe-and-redeploy clears persisted history of the legacy
    /// `has_inline_data` offload path. Keyed by `chunk_id` per
    /// ADR-030 §2 (replaces the pre-#129
    /// `derive_inline_key(hashed_key, seq)` shape).
    pub inline_payloads: Vec<(ChunkId, Vec<u8>)>,
}

/// Where an append is that enters the log once ([`LogOps::append_once`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Placed {
    /// In the log, at or before this position.
    In(SequenceNumber),
    /// Too old to tell: in the log, at or before this position, or in no log,
    /// and then it never will be.
    RuledOut(SequenceNumber),
}

/// Forwards an already-built `ChunkAndDelta` append to the shard's
/// Raft **leader** on another node (#111).
///
/// When the local node is a follower for the target shard,
/// `append_chunk_and_delta_with_forwarding` returns
/// [`LogError::ForwardToLeader`]. Rather than surface that to the
/// client (the old behaviour — a 500 on S3/NFS), the gateway re-issues
/// the *same* built append to the leader through this trait; the leader
/// `client_write`s it locally and replicates back to all members.
///
/// One mechanism covers every metadata mutation — write, delete,
/// multipart-complete — because they all funnel through the shard's
/// append. The delete path's cluster refcount decrement is the one
/// mutation that does NOT ride an append (it is its own Raft command,
/// issued per released chunk AFTER the local delete), so it gets its
/// own forward verb. The production impl dials the leader's
/// `LogService`; tests use a mock.
#[async_trait::async_trait]
pub trait AppendForwarder: Send + Sync {
    /// Re-issue `req` against `leader_node`'s shard log and return the
    /// assigned sequence. The implementation MUST be loop-safe (it dials
    /// the leader's `LogService`, which commits locally and does not
    /// re-forward).
    async fn forward_append(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError>;

    /// [`LogOps::append_once`] at `leader_node`. As loop-safe as
    /// [`Self::forward_append`].
    async fn forward_once(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<LeaseProof>,
    ) -> Result<Placed, LogError>;

    /// Phase 16c / I-C2 (#111, delete half): re-issue a
    /// `cluster_chunk_state` refcount decrement against `leader_node`.
    /// Returns the leader's tombstone signal (`true` iff the decrement
    /// transitioned the entry to refcount 0). Same loop-safety contract
    /// as [`Self::forward_append`].
    async fn forward_decrement_chunk_refcount(
        &self,
        leader_node: NodeId,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError>;
}

/// Canonical consumer name for the composition hydrator's delta-log
/// watermark (P3 / I-L4). Each node's hydrator reports its position
/// under this ONE name via [`LogOps::report_consumer_position`]; the
/// per-NODE distinction happens at the gather layer (the shard
/// leader's supervisor collects every voter's local position and
/// proposes `min` as the replicated watermark), not in the name.
pub const HYDRATOR_CONSUMER: &str = "hydrator";

/// I-V1: the prefix of a derived view's consumer name. A view reports its
/// watermark under [`view_consumer`] through
/// [`LogOps::report_consumer_position`], so the GC boundary, the minimum
/// over consumers, never passes it.
pub const VIEW_CONSUMER_PREFIX: &str = "view:";

/// The consumer name a derived view reports under.
#[must_use]
pub fn view_consumer(view_id: kiseki_common::ids::ViewId) -> String {
    format!("{VIEW_CONSUMER_PREFIX}{}", view_id.0)
}

/// Request to read a range of deltas.
#[derive(Clone, Debug)]
pub struct ReadDeltasRequest {
    /// Shard to read from.
    pub shard_id: ShardId,
    /// Start position (inclusive).
    pub from: SequenceNumber,
    /// End position (inclusive).
    pub to: SequenceNumber,
}

/// The Log context API.
///
/// All mutation methods take `&self` (not `&mut self`) because the
/// Raft-backed implementation uses interior mutability — mutations go
/// through the consensus layer, not direct field access. In-memory
/// implementations use `Mutex` or `RefCell` internally.
///
/// Implementations: `MemShardStore` (in-memory, for testing),
/// `RaftShardStore` (production, with openraft).
///
/// All methods are async (ADR-032) to avoid thread starvation when
/// bridging to the Raft consensus layer under concurrent load.
#[async_trait::async_trait]
pub trait LogOps: Send + Sync {
    /// Append a delta to a shard. Returns the assigned sequence number.
    ///
    /// Fails if the shard is in maintenance mode, splitting (for
    /// out-of-range keys), or has lost Raft quorum.
    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError>;

    /// Append a delta, surfacing the openraft `ForwardToLeader` hint
    /// (ADR-042 §4). Callers that opt into
    /// client-side leader hints use this method; others stay on
    /// [`Self::append_delta`] which collapses the hint onto
    /// `LeaderUnavailable` for backwards compatibility.
    ///
    /// Default impl forwards to `append_delta` so in-memory stores
    /// (which always behave as their own leader) need no change.
    /// The openraft-backed store overrides with the
    /// hint-preserving mapping.
    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.append_delta(req).await
    }

    /// Atomic "create `cluster_chunk_state` + append delta" — Phase 16b
    /// D-4 contract. Same failure modes as `append_delta`. Default
    /// impl forwards to `append_delta` and ignores `new_chunks` (used
    /// by the in-memory store and by tests that don't care about
    /// cluster-wide refcount metadata); the Raft-backed
    /// implementation overrides this with an atomic `ChunkAndDelta`
    /// proposal.
    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.append_delta(req.delta).await
    }

    /// ADR-042 §4 — `append_chunk_and_delta` with `ForwardToLeader`
    /// hint preserved. Default impl drops `new_chunks` and forwards
    /// to `append_delta_with_forwarding` (the same simplification
    /// as `append_chunk_and_delta` itself); the Raft-backed store
    /// overrides with an atomic `ChunkAndDelta` proposal that maps
    /// the openraft hint if nothing was proposed here.
    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.append_delta_with_forwarding(req.delta).await
    }

    /// `I-L16`: append `req` once, however often it is sent as `seq`. Whoever
    /// sends it again because it heard nothing sends it with the same `seq`,
    /// to another shard too, if that has the key by now.
    ///
    /// `under`: the leases that it is made under (`I-NG12`). It is refused with
    /// [`LogError::LeaseFenced`] if one of them is not that of its file.
    ///
    /// There is no default: a wrapper that forgot this would lose `seq`. A log in
    /// this process can drop it: its append has an answer, or nobody is left who
    /// could send it again.
    ///
    /// # Errors
    /// As [`Self::append_chunk_and_delta_with_forwarding`]. Only
    /// [`LogError::Unavailable`] can mean that it is in the log.
    async fn append_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<LeaseProof>,
    ) -> Result<Placed, LogError>;

    /// Bump a chunk's `cluster_chunk_state` refcount on an existing
    /// entry — Phase 16b. No-op default (in-memory store does not
    /// track `cluster_chunk_state`). Production override proposes
    /// `IncrementChunkRefcount`.
    async fn increment_chunk_refcount(
        &self,
        _shard_id: ShardId,
        _tenant_id: OrgId,
        _chunk_id: ChunkId,
    ) -> Result<(), LogError> {
        Ok(())
    }

    /// Decrement a chunk's `cluster_chunk_state` refcount — Phase 16b.
    /// On reaching zero the entry is tombstoned, and each node's reclaim
    /// sweep hears of it ([`Self::take_tombstoned_chunks`]).
    /// Phase 16c returns `true` iff this call transitioned the entry
    /// to tombstoned; default `Ok(false)` keeps existing in-memory
    /// implementations side-effect-free.
    async fn decrement_chunk_refcount(
        &self,
        _shard_id: ShardId,
        _tenant_id: OrgId,
        _chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        Ok(false)
    }

    /// The shard that the counts of `shard_id` went to with a merge (ADR-034 §2b), as far as
    /// this node knows. That one can have given them on since. `None`: it counts itself.
    ///
    /// # Errors
    /// This node does not have the shard.
    async fn counts_went_to(&self, shard_id: ShardId) -> Result<Option<ShardId>, LogError> {
        let _ = shard_id;
        Ok(None)
    }

    /// What is left of the shard, if its log is gone. Every other question about such a shard
    /// is answered as for one that never was: whoever goes from shard to shard asks this first.
    fn closed(&self, shard_id: ShardId) -> Option<crate::counts::ClosedShard> {
        let _ = shard_id;
        None
    }

    /// Wait until the shard can take another intent (#261 backpressure). It
    /// never fails, and waits a bounded time. Call it before the write gets
    /// its sequence: one that waits under it can find the settled floor above
    /// it (ADR-047 R3-4).
    async fn await_intent_room(&self, shard_id: ShardId) {
        let _ = shard_id;
    }

    /// The wall-clock time that the settled floors of this node's shards have
    /// reached (ADR-047 R3-4), `0` without one. A node whose clock is behind
    /// it must count from it, or its writes would be refused.
    fn settled_ms(&self) -> u64 {
        0
    }

    /// The position by which this node's log has decided on the intent `seq`:
    /// it is at or before it, or never enters the log. `None` while it still
    /// can. Without an answer nobody may take the write for failed
    /// (ADR-047 R3-6).
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`] if this node does not have the shard.
    async fn settled_at(
        &self,
        shard_id: ShardId,
        seq: crate::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        let _ = (shard_id, seq);
        Ok(None)
    }

    /// Nobody will send the intent `seq` again: let the log decide on it even
    /// if nothing else is written (ADR-047 R3-6). That does nothing in its
    /// first 10 s, and may get lost: ask again until [`Self::settled_at`]
    /// tells.
    async fn give_up(&self, shard_id: ShardId, seq: crate::intent::PerspectiveSeq) {
        let _ = (shard_id, seq);
    }

    /// Whether no intent stamped up to `wall_ms` can get into the log here any
    /// more, and those that did are applied here. A node that comes back can
    /// bring one that nobody acknowledged, and [`Self::read_barrier`] does not
    /// wait for that: whoever is about to free bytes asks this too. `false`
    /// asks the leader to decide, which takes 10 s from the time that is asked
    /// for: ask again.
    ///
    /// # Errors
    /// [`LogError::ShardNotFound`] if this node does not have the shard.
    async fn is_decided_up_to(&self, shard_id: ShardId, wall_ms: u64) -> Result<bool, LogError> {
        let last = crate::round::last_of(wall_ms);
        let decided = self.settled_at(shard_id, last).await?.is_some();
        if !decided {
            self.give_up(shard_id, last).await;
        }
        Ok(decided)
    }

    /// Seal `intent` as [`Self::put_intent_and_fan`] would, for a caller that
    /// may have to send the same bytes again: sealed twice, they differ.
    ///
    /// # Errors
    /// The tenant's key is gone or cannot be had.
    async fn seal_intent(
        &self,
        intent: crate::intent::WriteIntent,
    ) -> Result<crate::intent::WriteIntent, LogError> {
        Ok(intent)
    }

    /// [`Self::put_intent_and_fan`] of what [`Self::seal_intent`] gave.
    ///
    /// # Errors
    /// As [`Self::put_intent_and_fan`].
    async fn put_sealed_intent(
        &self,
        shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.put_intent_and_fan(shard_id, intent).await
    }

    /// ADR-047 decoupled-ack: durably record `intent` on a quorum so the
    /// gateway can fast-ack a write BEFORE the synchronous Raft round.
    ///
    /// This is THE write path for async-eligible surfaces (S3, Native) —
    /// no capability gate. Implementations must record the local per-shard
    /// intent store (one durable copy) and fan the intent to the shard's
    /// voter peers in parallel, returning `Ok` ONLY once the total durable
    /// copies reach `min_acks`. On a shortfall they return `Err` and the
    /// gateway propagates the failure to the client — an acked write is
    /// guaranteed on `≥ min_acks` replicas (no-loss, I-L2/I-CS1).
    ///
    /// Single-node stores ([`crate::MemShardStore`],
    /// [`crate::PersistentShardStore`]) satisfy `min_acks = 1` with a
    /// synchronous local append (no peers to fan to). The Raft-backed
    /// [`crate::RaftShardStore`] does the real quorum intent-write.
    ///
    /// # Errors
    /// [`LogError::Unavailable`] when the shard's intent store is non-durable
    /// (e.g. an in-memory test cluster) or the local store write fails;
    /// [`LogError::QuorumLost`] when durable copies fall short of `min_acks`;
    /// otherwise a shard-lookup or transport error.
    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError>;

    /// Read deltas in `[from, to]` inclusive from a shard.
    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError>;

    /// Get shard health and metadata.
    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError>;

    /// I-V3: the position a store must have applied before it answers a
    /// POSIX read on `shard_id`: the shard tip once every write acked
    /// before the call is in the log. The Raft store asks the shard
    /// leader (drain its pending intents, confirm by `ReadIndex`).
    ///
    /// Default: this store's own tip, which is right for a store with no Raft
    /// group. It is its only replica and appends before it acknowledges, but
    /// its composition store follows through the hydrator as any other does.
    ///
    /// # Errors
    /// Shard lookup failure, or no leader able to give a barrier.
    async fn read_barrier(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(self.shard_health(shard_id).await?.tip)
    }

    /// ADR-059 D7: the position a store must have applied before it judges a
    /// change by the names with these `hashed_key`s. It has every change about
    /// them that was acknowledged before the call.
    ///
    /// Default: this store's own tip, as for [`Self::read_barrier`].
    ///
    /// # Errors
    /// As [`Self::read_barrier`], and [`LogError::KeyOutOfRange`] when the
    /// shard does not have one of the keys: the caller has to route them anew.
    async fn rights_barrier(
        &self,
        shard_id: ShardId,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        let shard = self.shard_health(shard_id).await?;
        let (start, end) = (&shard.range_start, &shard.range_end);
        let has = |key| kiseki_common::shard_range::key_in_shard_range_bytes32(key, start, end);
        if !keys.iter().all(has) {
            return Err(LogError::KeyOutOfRange(shard_id));
        }
        Ok(shard.tip)
    }

    /// I-CS2: a shard tip confirmed by the shard leader at a moment after
    /// this call began (openraft `ReadIndex`): every entry in the log when
    /// the call began is at or below it. Unlike [`Self::read_barrier`] it
    /// drains no pending intents.
    ///
    /// Default: this store's own tip, as for [`Self::read_barrier`].
    ///
    /// # Errors
    /// Shard lookup failure, or no leader able to confirm a tip.
    async fn read_index(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(self.shard_health(shard_id).await?.tip)
    }

    /// I-V4: make, release or look for read pins at the shard's leader (ADR-060).
    ///
    /// Default: none can be made. A store with no Raft group has nobody who counts their age.
    ///
    /// # Errors
    /// Shard lookup failure, or no leader able to answer. A pin that was asked for may be
    /// there all the same, until its time is over.
    async fn pin_call(
        &self,
        shard_id: ShardId,
        call: crate::pins::PinCall,
    ) -> Result<crate::pins::PinAnswer, LogError> {
        let _ = (shard_id, call);
        Err(LogError::Unavailable)
    }

    /// `I-NG10`: get, keep, give back or look at a lease at the shard's leader (ADR-042 §9.1).
    ///
    /// Default: none is given. A store with no Raft group has nobody who counts their age.
    ///
    /// # Errors
    /// Shard lookup failure, or no leader able to answer. What was asked for may be done all
    /// the same.
    async fn lease_call(&self, shard_id: ShardId, call: LeaseCall) -> Result<LeaseSaid, LogError> {
        let _ = (shard_id, call);
        Err(LogError::Unavailable)
    }

    /// I-V4: the read pins of the shard, as far as this node has applied its log.
    ///
    /// # Errors
    /// Shard lookup failure.
    async fn pins_here(&self, shard_id: ShardId) -> Result<Vec<crate::pins::PinEntry>, LogError> {
        let _ = shard_id;
        Ok(Vec::new())
    }

    /// I-V4: the lowest position that a pin of the shard holds, as far as this node has applied its
    /// log. One that ended a moment ago counts: a node that was cut off may still read by it.
    ///
    /// # Errors
    /// Shard lookup failure.
    async fn lowest_pin(&self, shard_id: ShardId) -> Result<Option<SequenceNumber>, LogError> {
        let _ = shard_id;
        Ok(None)
    }

    /// The lowest sequence number still visible to readers of this
    /// shard's delta log, after any truncate/compact GC. Returns
    /// `SequenceNumber(0)` for a shard that has either never accepted
    /// any deltas (fresh provisioning) or whose entire delta history
    /// has been GC'd away — both are "no compaction-gap evidence",
    /// distinct from a non-zero earliest visible sequence which is
    /// positive proof that earlier deltas are gone.
    ///
    /// Required by the composition hydrator's gap-detection rule
    /// (ADR-040 §D6.3, amended for issue #87). The default impl
    /// returns `Ok(SequenceNumber(0))` so test doubles and in-memory
    /// stores that don't GC don't need to implement it; production
    /// log backends override.
    async fn earliest_visible_seq(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }

    /// Ask `shard_id`'s leader — which must be this node — to hand Raft
    /// leadership to node `to`. Test seam behind the server's test knobs:
    /// it lets a scenario separate a shard's leader from the control-plane
    /// leader (Phase 24 step 0, split routing). Backends without per-shard
    /// Raft return [`LogError::Unavailable`].
    async fn transfer_shard_leader(&self, shard_id: ShardId, to: u64) -> Result<(), LogError> {
        let _ = (shard_id, to);
        Err(LogError::Unavailable)
    }

    /// The shard's consumer GC boundary (I-L4): deltas with
    /// `sequence < boundary` may have been pruned — by the Raft state
    /// machine's watermark-advance GC (P3a) or an explicit
    /// `truncate_log`. Full-history replay operations (split
    /// redistribution, merge copy) MUST refuse with
    /// [`LogError::DeltaLogPruned`] when this exceeds 1: they replay
    /// from sequence 1 and would silently lose pruned keys.
    ///
    /// Default `0` (= never pruned) so test doubles that don't GC
    /// need no override; backends that prune override.
    async fn gc_boundary(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }

    /// Set or clear maintenance mode on a shard (I-O6).
    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError>;

    /// Run GC: truncate deltas below the minimum consumer watermark.
    /// Returns the new GC boundary.
    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError>;

    /// Run compaction on a shard: merge deltas by `(hashed_key, sequence)`.
    ///
    /// Newer deltas (higher sequence) supersede older ones for the same
    /// `hashed_key`. Tombstones are removed if all consumers have
    /// advanced past them. Payloads are carried opaquely — never
    /// decrypted (I-L7). Returns the number of deltas removed.
    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError>;

    // --- Shard management (ADR-036) ---

    /// Create a new shard with the given parameters.
    ///
    /// Idempotent: if the shard already exists, this is a no-op.
    /// Sync because shard metadata is local state (control plane Raft
    /// handles distributed coordination separately).
    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    );

    /// Update a shard's key range (used during split/merge, ADR-033/034).
    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]);

    /// Transition a shard's lifecycle state (ADR-034 merge protocol).
    fn set_shard_state(&self, shard_id: ShardId, state: ShardState);

    /// Update a shard's split thresholds.
    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig);

    /// Split a shard at the midpoint of its key range, returning
    /// the id of the newly created shard. Mirrors
    /// `LogStore::split_shard` so the storage admin RPC has a
    /// trait-level seam (ADR-025 W5 — `SplitShard`). Default impl
    /// returns `Err(LogError::ShardNotFound)` so stores that don't
    /// implement split signal the gap clearly.
    fn split_shard(
        &self,
        shard_id: ShardId,
        new_shard_id: ShardId,
        node_id: NodeId,
    ) -> Result<ShardId, LogError> {
        let _ = (new_shard_id, node_id);
        Err(LogError::ShardNotFound(shard_id))
    }

    // --- Consumer watermarks (ADR-036, I-L4) ---

    /// Register a consumer at a starting position.
    ///
    /// Async because on Raft-backed stores, consumer state is part of
    /// the replicated state machine.
    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError>;

    /// Advance a consumer's watermark. Only moves forward.
    ///
    /// Callers advance watermarks BEFORE calling `truncate_log` — GC
    /// uses `min(all watermarks)` as the boundary (I-L4).
    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError>;

    /// Report this NODE's local consumption position for `consumer`
    /// on `shard_id` (P3 delta pruning, I-L4). Synchronous and
    /// infallible by design: consumers (the composition hydrator)
    /// call it after every poll, and a node-local record must never
    /// fail or block on consensus — on a Raft-backed store the
    /// register/advance path forwards to the leader and FAILS forever
    /// on followers, which is exactly the trap this seam exists to
    /// avoid (the leader's supervisor gathers every voter's reported
    /// position and proposes `min` as the replicated watermark).
    ///
    /// Positions are monotonic per `(shard, consumer)`: a lower
    /// report than the recorded maximum is ignored.
    ///
    /// Default no-op so test doubles and stores that never prune need
    /// no override; [`crate::RaftShardStore`] records into its
    /// node-local map, [`crate::MemShardStore`] advances its local
    /// watermark machinery directly (single-node: the local position
    /// IS the global position).
    fn report_consumer_position(
        &self,
        _shard_id: ShardId,
        _consumer: &str,
        _position: SequenceNumber,
    ) {
    }

    /// Phase 16c step 3: read a single `cluster_chunk_state` row.
    /// Used by the search for orphaned chunks (does this chunk have any
    /// metadata?) and the under-replication scrub (is this entry
    /// tombstoned? what's its placement?). Default returns `None`
    /// so in-memory stores stay pass-through.
    async fn cluster_chunk_state_get(
        &self,
        _shard_id: ShardId,
        _tenant_id: OrgId,
        _chunk_id: ChunkId,
    ) -> Result<Option<ClusterChunkStateEntry>, LogError> {
        Ok(None)
    }

    /// Whether this log counts chunk references per shard. Where it does,
    /// only its rows decide what a node may free (I-C2). Where it does not,
    /// the chunk store's own refcount does.
    fn counts_chunk_references(&self) -> bool {
        false
    }

    /// `I-O6`: whether this node takes new writes (ADR-025, W2). `None`: always. An append does not
    /// ask: it can be another node's. Who takes a write asks, before anything is stored for it.
    fn maintenance(&self) -> Option<std::sync::Arc<crate::maintenance::Maintenance>> {
        None
    }

    /// Whether this log can have read pins (`I-V4`, ADR-060).
    fn keeps_pins(&self) -> bool {
        false
    }

    /// The chunks whose row on this node's replica of the shard lost its
    /// last reference since the last call. After a restart, all of them.
    ///
    /// # Errors
    /// Shard lookup failure.
    async fn take_tombstoned_chunks(
        &self,
        _shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId)>, LogError> {
        Ok(Vec::new())
    }

    /// Phase 16c step 3: iterate every `cluster_chunk_state` row on
    /// the given shard. Used by the under-replication scrub to walk
    /// the metadata layer and confirm each row's placement is still
    /// healthy.
    async fn cluster_chunk_state_iter(
        &self,
        _shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        Ok(Vec::new())
    }

    /// The chunks that a row of the shard needs: those that live, and those that
    /// a read pin keeps.
    async fn needed_chunks(&self, shard_id: ShardId) -> Result<Vec<ChunkId>, LogError> {
        let rows = self.cluster_chunk_state_iter(shard_id).await?.into_iter();
        let needed = rows.filter(|(_, _, row)| !row.tombstoned);
        Ok(needed.map(|(_, id, _)| id).collect())
    }

    /// The last entry that this node's Raft log of the shard no longer has, and
    /// the last one that it has. `None` without a Raft log.
    fn raft_log_range(&self, _shard_id: ShardId) -> Option<(u64, u64)> {
        None
    }

    /// What this node's copy of the shard's log still has under the system keys up to `up_to`, and a
    /// step that brings it nearer to nothing (ADR-003 Rev 3, "Retiring an epoch", step 5). `has_room`:
    /// the disk has room for a snapshot of the shard; without one the other steps are done.
    ///
    /// # Errors
    /// The shard is not hosted here, or its log never lets anything go: that of a server alone.
    async fn let_go(
        &self,
        _shard_id: ShardId,
        _up_to: u64,
        _has_room: bool,
    ) -> Result<StillOld, LogError> {
        Err(LogError::Unavailable)
    }

    /// Whether a change of the shard's voters is half made, as this node knows, or this node lost its
    /// disk and knows only the voters from before. Until that is over the shard can need every one.
    fn voters_change(&self, _shard_id: ShardId) -> bool {
        false
    }

    /// I-SF5: up to which delta position this node may lack the bytes of small
    /// objects; `None` if it has them all.
    fn payloads_owed(&self, _shard_id: ShardId) -> Option<u64> {
        None
    }

    /// I-SF5: note durably that this node may lack the bytes of small objects up
    /// to `upto`, so that it asks the shard's other members for them.
    ///
    /// # Errors
    /// The shard is not hosted here, or the note cannot be stored.
    fn owe_payloads(&self, _shard_id: ShardId, _upto: SequenceNumber) -> Result<(), LogError> {
        Ok(())
    }

    /// I-SF5: how often [`Self::payloads_owed`] was noted since this node started. Rows that did not
    /// come through the shard's log are noted before they come.
    fn payloads_noted(&self, _shard_id: ShardId) -> u64 {
        0
    }

    /// I-SF5: how many small objects' bytes other members have sent this node
    /// since it started.
    fn payloads_fetched(&self, _shard_id: ShardId) -> u64 {
        0
    }

    /// I-SF5: the bytes of a small object that this node's store did not
    /// have a moment ago. Another member of the shard is asked for them if any
    /// may be missing here, and what it sends is kept. `None` if they are not
    /// here after that. `lost`: there is a row that needs them, so a member is asked in any case, and
    /// if it had them, more may be missing here.
    async fn fetch_inline_payload(
        &self,
        _shard_id: ShardId,
        _chunk_id: ChunkId,
        _lost: bool,
    ) -> Result<Option<Vec<u8>>, LogError> {
        Ok(None)
    }
}
