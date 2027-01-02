//! In-memory shard store — reference implementation of [`LogOps`].
//!
//! Demonstrates all Log semantics without Raft. Production use will
//! replace this with a Raft-backed store using `openraft`.
//!
//! Uses `Mutex` for interior mutability so that `LogOps` methods can
//! take `&self` (required for Raft-backed implementations where
//! mutations go through the consensus layer).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::inline_store::{derive_inline_key, InlineStore};

use crate::delta::{Delta, DeltaHeader, DeltaPayload};
use crate::error::LogError;
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::traits::{AppendDeltaRequest, LogOps, ReadDeltasRequest};
use crate::watermark::ConsumerWatermarks;
use kiseki_common::locks::LockOrDie;

/// A single in-memory shard.
struct MemShard {
    info: ShardInfo,
    deltas: Vec<Delta>,
    watermarks: ConsumerWatermarks,
    /// Lowest sequence still stored (deltas below this were GC'd).
    gc_floor: SequenceNumber,
    /// W4 maintenance, an overlay on the lifecycle state as in the Raft
    /// store (#374 item 5): clearing it restores the lifecycle state
    /// rather than forcing Healthy.
    maintenance: bool,
}

impl MemShard {
    /// The state a caller sees: Maintenance over the lifecycle state.
    fn reported_state(&self) -> ShardState {
        if self.maintenance {
            ShardState::Maintenance
        } else {
            self.info.state
        }
    }
}

/// In-memory store managing multiple shards.
///
/// No Raft, no persistence — for unit testing and development.
/// Interior mutability via `Mutex` matches the `&self` `LogOps` trait.
pub struct MemShardStore {
    shards: Mutex<HashMap<ShardId, MemShard>>,
    /// Optional inline store — when set, deltas with `has_inline_data: true`
    /// have their payload offloaded on apply (I-SF5, ADR-030).
    inline_store: OnceLock<Arc<dyn InlineStore>>,
    /// Source shard → destination shard during a Splitting cutover.
    /// Out-of-range writes against the source are buffered and replayed
    /// against the target on `drain_split_buffer`.
    split_targets: Mutex<HashMap<ShardId, ShardId>>,
    /// Per-source buffer of writes accumulated during cutover.
    split_buffer: Mutex<HashMap<ShardId, Vec<AppendDeltaRequest>>>,
    /// `I-O6`: whether new writes are taken.
    maintenance: Arc<crate::maintenance::Maintenance>,
}

impl MemShardStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            shards: Mutex::new(HashMap::new()),
            maintenance: Arc::default(),
            inline_store: OnceLock::new(),
            split_targets: Mutex::new(HashMap::new()),
            split_buffer: Mutex::new(HashMap::new()),
        }
    }

    /// Attach an inline store. Subsequent `append_delta` calls with
    /// `has_inline_data: true` will offload payloads via `InlineStore::put`.
    /// Returns `Err` with the supplied store if one was already attached.
    pub fn set_inline_store(
        &self,
        store: Arc<dyn InlineStore>,
    ) -> Result<(), Arc<dyn InlineStore>> {
        self.inline_store.set(store)
    }

    /// Link a Splitting source shard to its eventual destination shard.
    /// While the source is in `ShardState::Splitting`, out-of-range writes
    /// (key beyond the source's current `range_end`) are buffered for
    /// later replay against the destination.
    pub fn set_split_target(&self, source: ShardId, target: ShardId) {
        self.split_targets
            .lock()
            .lock_or_die("store.split_targets")
            .insert(source, target);
    }

    /// Number of buffered writes for a source shard's split cutover.
    #[must_use]
    pub fn split_buffer_len(&self, source: ShardId) -> usize {
        self.split_buffer
            .lock()
            .lock_or_die("store.split_buffer")
            .get(&source)
            .map_or(0, Vec::len)
    }

    /// Replay all buffered writes for `source` against its split target.
    /// Returns the number of replayed deltas.
    pub async fn drain_split_buffer(&self, source: ShardId) -> Result<usize, LogError> {
        let target = self
            .split_targets
            .lock()
            .lock_or_die("store.split_targets")
            .get(&source)
            .copied()
            .ok_or(LogError::ShardNotFound(source))?;

        let buffered: Vec<AppendDeltaRequest> = self
            .split_buffer
            .lock()
            .lock_or_die("store.split_buffer")
            .remove(&source)
            .unwrap_or_default();

        let count = buffered.len();
        for mut req in buffered {
            req.shard_id = target;
            self.append_delta(req).await?;
        }
        Ok(count)
    }

    /// Create a new shard with the given parameters.
    pub fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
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
            born: Vec::new(),
            children: Vec::new(),
        };
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        // Idempotent: don't overwrite if the shard already exists
        // (e.g. restored from the persistent store).
        shards.entry(shard_id).or_insert(MemShard {
            info,
            deltas: Vec::new(),
            watermarks: ConsumerWatermarks::new(),
            gc_floor: SequenceNumber(0),
            maintenance: false,
        });
    }

    /// Synchronous snapshot of a shard's record, or `None` if the shard
    /// does not exist. Same read as the async `LogOps::shard_health`,
    /// for callers that are not in an async context — the persistent
    /// store's `&self` metadata setters persist the updated record from
    /// here.
    #[must_use]
    pub fn shard_info(&self, shard_id: ShardId) -> Option<ShardInfo> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        shards.get(&shard_id).map(|s| s.info.clone())
    }

    /// Update a shard's split thresholds (for testing auto-split).
    pub fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        if let Some(shard) = shards.get_mut(&shard_id) {
            shard.info.config = config;
        }
    }

    /// Set a shard's lifecycle state (ADR-034: merge state transitions).
    pub fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        if let Some(shard) = shards.get_mut(&shard_id) {
            shard.info.state = state;
        }
    }

    /// Update a shard's key range (used during split).
    pub fn update_shard_range(
        &self,
        shard_id: ShardId,
        range_start: [u8; 32],
        range_end: [u8; 32],
    ) {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        if let Some(shard) = shards.get_mut(&shard_id) {
            shard.info.range_start = range_start;
            shard.info.range_end = range_end;
        }
    }

    /// Register a consumer on a shard's watermark tracker.
    pub fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        shard.watermarks.register(consumer, position);
        Ok(())
    }

    /// Advance a consumer's watermark.
    pub fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        // Guard against the buffered-write sentinel returned by
        // `append_delta` when a write was deferred to a split-cutover
        // buffer. Advancing past it would collapse the GC boundary to
        // u64::MAX and discard everything.
        if position.is_buffered_sentinel() {
            return Err(LogError::InvalidRange(shard_id));
        }
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        shard.watermarks.advance(consumer, position);
        Ok(())
    }

    /// Check if the shard should split based on its config (I-L6).
    #[must_use]
    pub fn should_split(&self, shard_id: ShardId) -> bool {
        let shards = self.shards.lock().lock_or_die("store.shards");
        shards.get(&shard_id).is_some_and(|s| {
            s.info.delta_count >= s.info.config.max_delta_count
                || s.info.byte_size >= s.info.config.max_byte_size
        })
    }

    /// Perform a shard split at the midpoint of the key range.
    pub fn split_shard(
        &self,
        shard_id: ShardId,
        new_shard_id: ShardId,
        node_id: NodeId,
    ) -> Result<ShardId, LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        shard.reported_state().admit_split(shard_id)?;

        // I-L6 split point. Previously computed per byte
        // (`start[i]/2 + end[i]/2`), which drops the carry between bytes:
        // the error compounds as ranges narrow, and three successive
        // lower-half splits from a default 64-shard topology land the
        // "midpoint" exactly on `range_start` while the range is still
        // 2^248 wide. Nothing checked for that, so the source shard was
        // left with an empty range and every delta moved to the new shard.
        //
        // `compute_midpoint` is the Anneal-verified full-width
        // `(start + end) / 2` with carry propagation, and returns `None`
        // precisely when no interior point exists.
        let midpoint =
            crate::auto_split::compute_midpoint(&shard.info.range_start, &shard.info.range_end)
                .ok_or(LogError::ShardRangeIndivisible(shard_id))?;

        let old_end = shard.info.range_end;
        shard.info.range_end = midpoint;

        // I-L3: the upper half is copied, as the Raft path's
        // `redistribute_upper_half` replays it; the source's committed log
        // stays as it was (review of the I-L3 build, H2). Routing by the
        // narrowed range decides which shard serves a key from here on.
        let new_deltas: Vec<Delta> = shard
            .deltas
            .iter()
            .filter(|d| d.header.operation.goes_by_key() && d.header.hashed_key >= midpoint)
            .cloned()
            .collect();

        let tenant_id = shard.info.tenant_id;
        let config = shard.info.config.clone();

        // I-L1 (total order within a shard): the moved deltas keep their
        // original `header.sequence`, so the new shard's tip must be the
        // highest sequence it actually holds — not the number of deltas
        // moved. Seeding it from the count re-issues a live sequence
        // whenever the moved set is non-contiguous or does not start at 1:
        // moving seqs {1, 3} gave `tip = 2`, so the next append was handed
        // sequence 3, which delta 3 already owned.
        //
        // `max` (not the source's pre-split tip) keeps `tip` equal to the
        // highest sequence present in this log, which is what the
        // composition hydrator's gap detection assumes (an empty read with
        // `tip > last_applied` is read as a compaction gap).
        let new_tip = new_deltas
            .iter()
            .map(|d| d.header.sequence)
            .max()
            .unwrap_or(SequenceNumber(0));

        let new_info = ShardInfo {
            shard_id: new_shard_id,
            tenant_id,
            raft_members: vec![node_id],
            voters: vec![node_id],
            leader: Some(node_id),
            tip: new_tip,
            delta_count: new_deltas.len() as u64,
            byte_size: new_deltas
                .iter()
                .map(|d| u64::from(d.header.payload_size) + 128)
                .sum(),
            state: ShardState::Healthy,
            config,
            range_start: midpoint,
            range_end: old_end,
            born: Vec::new(),
            children: Vec::new(),
        };

        shards.insert(
            new_shard_id,
            MemShard {
                info: new_info,
                deltas: new_deltas,
                watermarks: ConsumerWatermarks::new(),
                gc_floor: SequenceNumber(0),
                maintenance: false,
            },
        );

        Ok(new_shard_id)
    }
}

impl Default for MemShardStore {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl LogOps for MemShardStore {
    fn maintenance(&self) -> Option<Arc<crate::maintenance::Maintenance>> {
        Some(Arc::clone(&self.maintenance))
    }

    async fn append_once(
        &self,
        req: crate::traits::AppendChunkAndDeltaRequest,
        _seq: crate::intent::PerspectiveSeq,
        under: Vec<crate::leases::LeaseProof>,
    ) -> Result<crate::traits::Placed, crate::error::LogError> {
        if !under.is_empty() {
            // This store gives no leases, so nobody can have one.
            return Err(crate::error::LogError::LeaseFenced {
                current: 0,
                taken_before: crate::leases::TakenBefore::No,
            });
        }
        let at = self.append_chunk_and_delta_with_forwarding(req).await?;
        Ok(crate::traits::Placed::In(at))
    }

    /// ADR-047: single-node `MemShardStore` has no peers and no per-shard
    /// `IntentStore` — `min_acks = 1` is satisfied by appending the
    /// intent's delta locally. Single-node decoupled-ack collapses to a
    /// synchronous append (there is nothing to decouple against).
    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.append_chunk_and_delta(intent.append).await.map(|_| ())
    }

    /// This store appends before it answers, so nothing is open afterwards.
    async fn settled_at(
        &self,
        shard_id: ShardId,
        _seq: crate::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        Ok(Some(self.shard_health(shard_id).await?.tip))
    }

    async fn append_chunk_and_delta(
        &self,
        req: crate::traits::AppendChunkAndDeltaRequest,
    ) -> Result<kiseki_common::ids::SequenceNumber, crate::error::LogError> {
        // This store keeps no rows of chunks, and no payloads of small objects.
        self.append_delta(req.delta).await
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&req.shard_id)
            .ok_or(LogError::ShardNotFound(req.shard_id))?;

        shard.reported_state().admit_write(req.shard_id)?;

        if req.operation.goes_by_key()
            && !kiseki_common::shard_range::key_in_shard_range_bytes32(
                &req.hashed_key,
                &shard.info.range_start,
                &shard.info.range_end,
            )
        {
            // ADR-034: during a split cutover, out-of-range writes that fall
            // into the eventual target's range are buffered, not rejected.
            // Drained by `drain_split_buffer` once the target is ready.
            if shard.info.state == ShardState::Splitting
                && self
                    .split_targets
                    .lock()
                    .lock_or_die("store.split_targets")
                    .contains_key(&req.shard_id)
            {
                let source = req.shard_id;
                drop(shards);
                self.split_buffer
                    .lock()
                    .lock_or_die("store.split_buffer")
                    .entry(source)
                    .or_default()
                    .push(req);
                // Return the canonical buffered-write sentinel
                // (`SequenceNumber::BUFFERED == u64::MAX`). Advancing
                // a watermark with it is a programming error and is
                // explicitly rejected by `advance_watermark` below.
                return Ok(SequenceNumber::BUFFERED);
            }
            return Err(LogError::KeyOutOfRange(req.shard_id));
        }

        // I-L3: the single-node apply takes its sequence from the same
        // proven kernel as the Raft apply (review of the I-L3 build, H2).
        let next_seq = SequenceNumber(crate::shard_kernel::next_delta_sequence(shard.info.tip.0));
        #[allow(clippy::cast_possible_truncation)]
        let payload_size = req.payload.len() as u32;

        // I-SF5 / ADR-030: offload inline payloads on apply BEFORE the
        // delta lands in the in-memory log. The shards lock is held
        // across the inline put: SmallObjectStore is a leaf with its
        // own Mutex and never calls back into MemShardStore, so the
        // hold is deadlock-free and keeps the (next_seq, key, push)
        // sequence atomic from a concurrent append's perspective.
        let in_memory_ciphertext = if req.has_inline_data {
            if let Some(inline) = self.inline_store.get() {
                let key = derive_inline_key(req.shard_id, &req.hashed_key, next_seq.0);
                inline.put(&key, &req.payload).map_err(LogError::Io)?;
                // Mirror the Raft state machine: drop the in-memory
                // ciphertext now that it lives durably in the inline store.
                Vec::new()
            } else {
                req.payload.clone()
            }
        } else {
            req.payload.clone()
        };

        let delta = Delta {
            header: DeltaHeader {
                sequence: next_seq,
                shard_id: req.shard_id,
                tenant_id: req.tenant_id,
                operation: req.operation,
                timestamp: req.timestamp,
                hashed_key: req.hashed_key,
                tombstone: req.operation == crate::delta::OperationType::Delete,
                chunk_refs: req.chunk_refs,
                payload_size,
                has_inline_data: req.has_inline_data,
            },
            payload: DeltaPayload {
                ciphertext: in_memory_ciphertext,
                auth_tag: Vec::new(),
                nonce: Vec::new(),
                system_epoch: None,
                tenant_epoch: None,
                tenant_wrapped_material: Vec::new(),
            },
        };

        shard.info.tip = next_seq;
        shard.info.delta_count += 1;
        shard.info.byte_size += u64::from(payload_size) + 128;
        shard.deltas.push(delta);

        Ok(next_seq)
    }

    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get(&req.shard_id)
            .ok_or(LogError::ShardNotFound(req.shard_id))?;

        if req.from > req.to {
            return Err(LogError::InvalidRange(req.shard_id));
        }

        Ok(shard
            .deltas
            .iter()
            .filter(|d| d.header.sequence >= req.from && d.header.sequence <= req.to)
            .cloned()
            .collect())
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        shards
            .get(&shard_id)
            .map(|s| ShardInfo {
                state: s.reported_state(),
                ..s.info.clone()
            })
            .ok_or(LogError::ShardNotFound(shard_id))
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        shard.maintenance = enabled;
        Ok(())
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;

        let gc_boundary = shard.watermarks.gc_boundary().unwrap_or(SequenceNumber(0));

        // I-SF6: delete inline payloads of deltas being GC'd. Use the
        // canonical key derivation so the entries match what was put on
        // append. Errors are swallowed because GC is best-effort —
        // a stuck inline entry is recoverable but a stalled GC isn't.
        if let Some(inline) = self.inline_store.get() {
            for d in &shard.deltas {
                if d.header.sequence < gc_boundary && d.header.has_inline_data {
                    let key = derive_inline_key(
                        d.header.shard_id,
                        &d.header.hashed_key,
                        d.header.sequence.0,
                    );
                    let _ = inline.delete(&key);
                }
            }
        }

        shard.deltas.retain(|d| d.header.sequence >= gc_boundary);
        shard.gc_floor = gc_boundary;

        Ok(gc_boundary)
    }

    async fn gc_boundary(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;
        // `gc_floor` is the boundary `truncate_log` actually pruned at
        // — the precise refusal signal for full-replay lifecycle ops.
        Ok(shard.gc_floor)
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        let shard = shards
            .get_mut(&shard_id)
            .ok_or(LogError::ShardNotFound(shard_id))?;

        let before_count = shard.deltas.len() as u64;
        let gc_boundary = shard.watermarks.gc_boundary().unwrap_or(SequenceNumber(0));

        let mut latest: std::collections::HashMap<[u8; 32], &Delta> =
            std::collections::HashMap::new();
        for delta in &shard.deltas {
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

        // I-SF6: delete inline payloads for deltas that did not survive
        // compaction. Canonical key derivation matches the apply path.
        if let Some(inline) = self.inline_store.get() {
            let surviving_seqs: std::collections::HashSet<u64> =
                surviving.iter().map(|d| d.header.sequence.0).collect();
            for d in &shard.deltas {
                if d.header.has_inline_data && !surviving_seqs.contains(&d.header.sequence.0) {
                    let key = derive_inline_key(
                        d.header.shard_id,
                        &d.header.hashed_key,
                        d.header.sequence.0,
                    );
                    let _ = inline.delete(&key);
                }
            }
        }

        let after_count = surviving.len() as u64;
        shard.deltas = surviving;
        shard.deltas.sort_by_key(|d| d.header.sequence);
        shard.info.delta_count = after_count;

        Ok(before_count.saturating_sub(after_count))
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        // Delegate to inherent method.
        Self::create_shard(self, shard_id, tenant_id, node_id, config);
    }

    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        Self::update_shard_range(self, shard_id, range_start, range_end);
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        Self::set_shard_state(self, shard_id, state);
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        Self::set_shard_config(self, shard_id, config);
    }

    fn split_shard(
        &self,
        shard_id: ShardId,
        new_shard_id: ShardId,
        node_id: NodeId,
    ) -> Result<ShardId, LogError> {
        Self::split_shard(self, shard_id, new_shard_id, node_id)
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        Self::register_consumer(self, shard_id, consumer, position)
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        Self::advance_watermark(self, shard_id, consumer, position)
    }

    /// Single-node: the local position IS the global position, so a
    /// node-local report advances the shard's watermark machinery
    /// directly (register-if-absent + monotonic advance — the same
    /// `ConsumerWatermarks::advance` the async path uses). Infallible
    /// by contract: an unknown shard or the buffered-write sentinel
    /// (which `advance_watermark` rejects as `InvalidRange`) is a
    /// silent no-op.
    fn report_consumer_position(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) {
        if position.is_buffered_sentinel() {
            return;
        }
        let mut shards = self.shards.lock().lock_or_die("store.shards");
        if let Some(shard) = shards.get_mut(&shard_id) {
            shard.watermarks.advance(consumer, position);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta::OperationType;
    use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};

    fn test_timestamp() -> DeltaTimestamp {
        DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1000,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1000,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        }
    }

    /// #374 item 4: a split is admitted only on a Healthy shard (I-O6,
    /// ADR-034 §5). Before, a shard in maintenance or mid-merge split.
    #[tokio::test]
    async fn split_is_refused_unless_the_shard_is_healthy() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        store.create_shard(
            shard_id,
            OrgId(uuid::Uuid::from_u128(100)),
            NodeId(1),
            ShardConfig::default(),
        );

        store.set_maintenance(shard_id, true).await.unwrap();
        let r = store.split_shard(shard_id, ShardId(uuid::Uuid::from_u128(2)), NodeId(1));
        assert!(matches!(r, Err(LogError::MaintenanceMode(_))), "{r:?}");
        store.set_maintenance(shard_id, false).await.unwrap();

        store.set_shard_state(shard_id, ShardState::Merging);
        let r = store.split_shard(shard_id, ShardId(uuid::Uuid::from_u128(3)), NodeId(1));
        assert!(matches!(r, Err(LogError::ShardBusy { .. })), "{r:?}");

        store.set_shard_state(shard_id, ShardState::Healthy);
        let r = store.split_shard(shard_id, ShardId(uuid::Uuid::from_u128(4)), NodeId(1));
        assert!(r.is_ok(), "a Healthy shard splits: {r:?}");
    }

    /// #374 item 5: clearing maintenance restores the lifecycle state.
    /// Before, `set_maintenance(false)` forced Healthy, so a Retiring
    /// shard accepted writes again.
    #[tokio::test]
    async fn clearing_maintenance_keeps_the_lifecycle_state_374() {
        let store = MemShardStore::new();
        let id = ShardId(uuid::Uuid::from_u128(1));
        store.create_shard(
            id,
            OrgId(uuid::Uuid::from_u128(100)),
            NodeId(1),
            ShardConfig::default(),
        );
        store
            .shards
            .lock()
            .lock_or_die("test")
            .get_mut(&id)
            .unwrap()
            .info
            .state = ShardState::Retiring;
        store.set_maintenance(id, true).await.unwrap();
        assert_eq!(
            store.shard_health(id).await.unwrap().state,
            ShardState::Maintenance
        );
        store.set_maintenance(id, false).await.unwrap();
        assert_eq!(
            store.shard_health(id).await.unwrap().state,
            ShardState::Retiring
        );
    }

    // --- log.feature @unit: "Maintenance mode rejects writes" ---

    #[tokio::test]
    async fn maintenance_mode_rejects_writes() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Enter maintenance mode.
        store.set_maintenance(shard_id, true).await.unwrap();

        // Verify shard is in maintenance state.
        let info = store.shard_health(shard_id).await.unwrap();
        assert_eq!(info.state, ShardState::Maintenance);

        // AppendDelta should be rejected with MaintenanceMode error.
        let req = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: [0x10u8; 32],
            chunk_refs: vec![],
            payload: vec![0xAA; 100],
            has_inline_data: false,
        };
        let result = store.append_delta(req).await;
        assert!(
            matches!(result, Err(crate::error::LogError::MaintenanceMode(_))),
            "writes must be rejected in maintenance mode"
        );

        // ReadDeltas should continue to work.
        let read_result = store
            .read_deltas(crate::traits::ReadDeltasRequest {
                shard_id,
                from: SequenceNumber(0),
                to: SequenceNumber(100),
            })
            .await;
        assert!(
            read_result.is_ok(),
            "reads must continue in maintenance mode"
        );

        // ShardHealth should continue to work.
        let health_result = store.shard_health(shard_id).await;
        assert!(
            health_result.is_ok(),
            "health queries must continue in maintenance mode"
        );
    }

    // --- log.feature @unit: "Exiting maintenance mode resumes writes" ---

    #[tokio::test]
    async fn exiting_maintenance_resumes_writes() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Enter then exit maintenance mode.
        store.set_maintenance(shard_id, true).await.unwrap();
        store.set_maintenance(shard_id, false).await.unwrap();

        // Verify shard is healthy again.
        let info = store.shard_health(shard_id).await.unwrap();
        assert_eq!(info.state, ShardState::Healthy);

        // AppendDelta should be accepted again.
        let req = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: [0x10u8; 32],
            chunk_refs: vec![],
            payload: vec![0xAA; 100],
            has_inline_data: false,
        };
        let result = store.append_delta(req).await;
        assert!(
            result.is_ok(),
            "writes must resume after maintenance clears"
        );
    }

    // --- log.feature @unit: "Stream processor reads delta range" ---

    #[tokio::test]
    async fn stream_processor_reads_delta_range() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Append 50 deltas (seq 1..=50).
        for i in 0u8..50 {
            let req = AppendDeltaRequest {
                shard_id,
                tenant_id,
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [i; 32],
                chunk_refs: vec![],
                payload: vec![0xAA; 64],
                has_inline_data: false,
            };
            store.append_delta(req).await.unwrap();
        }

        // Read range [40, 50] — simulating a stream processor reading
        // from position 40 to 50.
        let deltas = store
            .read_deltas(crate::traits::ReadDeltasRequest {
                shard_id,
                from: SequenceNumber(40),
                to: SequenceNumber(50),
            })
            .await
            .unwrap();

        // Should receive 11 deltas [40..=50] in order.
        assert_eq!(deltas.len(), 11);
        for (i, delta) in deltas.iter().enumerate() {
            assert_eq!(
                delta.header.sequence,
                SequenceNumber(40 + i as u64),
                "deltas must be in order"
            );
            // Each delta includes the full envelope (header + encrypted payload).
            assert!(
                !delta.payload.ciphertext.is_empty(),
                "payload must be present"
            );
        }
    }

    // --- log.feature @unit: "Phase marker { checkpoint } may inform compaction pacing" ---
    // The log works correctly regardless of advisory state. Phase markers
    // are MAY heuristics — they never affect delta ordering, durability,
    // or GC correctness (I-WA1). This test proves compaction works
    // without any advisory signal.

    #[tokio::test]
    async fn compaction_works_without_advisory_phase_markers() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Append multiple versions of the same key (simulating checkpoint burst).
        for i in 0..5 {
            let req = AppendDeltaRequest {
                shard_id,
                tenant_id,
                operation: if i == 0 {
                    OperationType::Create
                } else {
                    OperationType::Update
                },
                timestamp: test_timestamp(),
                hashed_key: [0xAA; 32], // same key
                chunk_refs: vec![],
                payload: vec![0xBB; 100],
                has_inline_data: false,
            };
            store.append_delta(req).await.unwrap();
        }

        // Compact without any advisory/phase-marker signal.
        // Compaction MUST honour its configured thresholds regardless of hints (I-L6).
        let removed = store.compact_shard(shard_id).await.unwrap();
        assert!(
            removed > 0,
            "compaction must remove superseded deltas without advisory"
        );

        // Delta ordering is preserved after compaction.
        let remaining = store
            .read_deltas(crate::traits::ReadDeltasRequest {
                shard_id,
                from: SequenceNumber(0),
                to: SequenceNumber(u64::MAX),
            })
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1, "only latest version should survive");
    }

    // --- log.feature @unit: "Shard saturation telemetry is caller-scoped" ---
    // The log produces per-shard metrics. This test verifies that shard
    // health (the basis for backpressure signals) is available per-shard
    // and reports the shard's own metrics independently.

    #[tokio::test]
    async fn shard_health_reports_independent_metrics() {
        let store = MemShardStore::new();
        let tenant_a = OrgId(uuid::Uuid::from_u128(100));
        let _tenant_b = OrgId(uuid::Uuid::from_u128(200));
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_a, node_id, ShardConfig::default());

        // Append deltas from tenant_a.
        for _ in 0..5 {
            let req = AppendDeltaRequest {
                shard_id,
                tenant_id: tenant_a,
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [0x10; 32],
                chunk_refs: vec![],
                payload: vec![0xAA; 100],
                has_inline_data: false,
            };
            store.append_delta(req).await.unwrap();
        }

        // Shard health reports metrics for the shard (basis for
        // caller-scoped telemetry at the gateway level).
        let info = store.shard_health(shard_id).await.unwrap();
        assert_eq!(info.delta_count, 5);
        assert!(info.byte_size > 0);

        // Requesting health for a nonexistent shard returns an error
        // (same shape — I-WA6).
        let nonexistent = ShardId(uuid::Uuid::from_u128(999));
        let result = store.shard_health(nonexistent).await;
        assert!(
            result.is_err(),
            "nonexistent shard must return the same error shape"
        );
    }

    // --- log.feature @unit: "Advisory disabled — log serves all tenants normally" ---
    // When advisory is disabled cluster-wide, all Log operations succeed
    // with full correctness and durability (I-WA2). No compaction pacing
    // heuristic uses absent advisory signals.

    #[tokio::test]
    async fn advisory_disabled_log_operates_normally() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Append deltas — no advisory signals present.
        for i in 0u8..10 {
            let req = AppendDeltaRequest {
                shard_id,
                tenant_id,
                operation: OperationType::Create,
                timestamp: test_timestamp(),
                hashed_key: [i; 32],
                chunk_refs: vec![],
                payload: vec![0xCC; 50],
                has_inline_data: false,
            };
            store.append_delta(req).await.unwrap();
        }

        // Read deltas — all 10 present.
        let deltas = store
            .read_deltas(crate::traits::ReadDeltasRequest {
                shard_id,
                from: SequenceNumber(0),
                to: SequenceNumber(u64::MAX),
            })
            .await
            .unwrap();
        assert_eq!(deltas.len(), 10);

        // Compact — works without advisory.
        let removed = store.compact_shard(shard_id).await.unwrap();
        // All keys are unique, so nothing is removed.
        assert_eq!(removed, 0);

        // Truncation works without advisory.
        store
            .register_consumer(shard_id, "sp-nfs", SequenceNumber(5))
            .unwrap();
        let boundary = store.truncate_log(shard_id).await.unwrap();
        assert_eq!(boundary, SequenceNumber(5));

        // Shard health is available.
        let info = store.shard_health(shard_id).await.unwrap();
        assert_eq!(info.state, ShardState::Healthy);
    }

    /// Inline threshold changes are prospective only (I-L9): the Log layer
    /// (`append_delta`) accepts payloads of any size. Threshold enforcement
    /// happens at the Gateway, not the Log. This test proves that both a
    /// 4 KB and an 8 KB delta succeed regardless of the shard's configured
    /// inline threshold (default 4096 bytes).
    #[tokio::test]
    async fn append_delta_accepts_any_payload_size() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(1));
        let tenant_id = OrgId(uuid::Uuid::from_u128(100));
        let node_id = NodeId(1);

        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        let hashed_key = [0x10u8; 32]; // within default range [0x00, 0xff]

        // 4 KB payload — below default inline threshold (4096).
        let payload_4k = vec![0xAA; 4096];
        let req_4k = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key,
            chunk_refs: vec![],
            payload: payload_4k,
            has_inline_data: true,
        };
        let seq1 = store
            .append_delta(req_4k)
            .await
            .expect("4KB delta should succeed");
        assert_eq!(seq1, SequenceNumber(1));

        // 8 KB payload — above default inline threshold (4096).
        let payload_8k = vec![0xBB; 8192];
        let req_8k = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Update,
            timestamp: test_timestamp(),
            hashed_key,
            chunk_refs: vec![],
            payload: payload_8k,
            has_inline_data: false,
        };
        let seq2 = store
            .append_delta(req_8k)
            .await
            .expect("8KB delta should succeed");
        assert_eq!(seq2, SequenceNumber(2));
    }

    /// I-SF5 / ADR-030: when an inline store is attached, deltas with
    /// `has_inline_data: true` have their payload offloaded on apply.
    #[derive(Default)]
    struct CapturingInline {
        puts: std::sync::Mutex<Vec<(kiseki_common::inline_store::InlineKey, Vec<u8>)>>,
    }
    impl InlineStore for CapturingInline {
        fn put(
            &self,
            k: &kiseki_common::inline_store::InlineKey,
            data: &[u8],
        ) -> std::io::Result<bool> {
            self.puts.lock().unwrap().push((*k, data.to_vec()));
            Ok(true)
        }
        fn get(
            &self,
            _k: &kiseki_common::inline_store::InlineKey,
        ) -> std::io::Result<Option<Vec<u8>>> {
            Ok(None)
        }
        fn delete(&self, _k: &kiseki_common::inline_store::InlineKey) -> std::io::Result<bool> {
            Ok(false)
        }
    }

    /// `advance_watermark` MUST reject `SequenceNumber::BUFFERED` so a
    /// buggy consumer that mistakes the buffered-write sentinel for a
    /// real sequence cannot collapse the GC boundary to `u64::MAX`.
    #[tokio::test]
    async fn advance_watermark_rejects_buffered_sentinel() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(99));
        let tenant_id = OrgId(uuid::Uuid::from_u128(99));
        store.create_shard(shard_id, tenant_id, NodeId(1), ShardConfig::default());
        store
            .register_consumer(shard_id, "sp-test", SequenceNumber(0))
            .unwrap();

        // Real sequence advances are accepted.
        store
            .advance_watermark(shard_id, "sp-test", SequenceNumber(5))
            .unwrap();

        // The sentinel is rejected — caller cannot leak it into the
        // watermark and collapse GC.
        let err = store
            .advance_watermark(shard_id, "sp-test", SequenceNumber::BUFFERED)
            .unwrap_err();
        assert!(matches!(err, LogError::InvalidRange(_)));
    }

    /// ADR-034: out-of-range writes against a Splitting source are buffered
    /// and replayed against the linked target shard.
    #[tokio::test]
    async fn split_buffer_holds_out_of_range_writes_then_drains_to_target() {
        let store = MemShardStore::new();
        let source = ShardId(uuid::Uuid::from_u128(50));
        let target = ShardId(uuid::Uuid::from_u128(51));
        let tenant_id = OrgId(uuid::Uuid::from_u128(102));
        let node_id = NodeId(1);

        store.create_shard(source, tenant_id, node_id, ShardConfig::default());
        store.create_shard(target, tenant_id, node_id, ShardConfig::default());
        // Source shrinks to [0x00, 0x80); target inherits [0x80, 0xff].
        let mut mid = [0u8; 32];
        mid[0] = 0x80;
        store.update_shard_range(source, [0u8; 32], mid);
        store.update_shard_range(target, mid, [0xffu8; 32]);
        store.set_shard_state(source, ShardState::Splitting);
        store.set_split_target(source, target);

        // Out-of-range write — buffered (key 0x90 ≥ 0x80 source range_end).
        let req = AppendDeltaRequest {
            shard_id: source,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: [0x90u8; 32],
            chunk_refs: vec![],
            payload: vec![0xAB; 64],
            has_inline_data: false,
        };
        let seq = store
            .append_delta(req)
            .await
            .expect("split-buffered write must succeed");
        assert_eq!(
            seq,
            SequenceNumber::BUFFERED,
            "buffered writes return the typed sentinel, not a real sequence"
        );
        assert!(seq.is_buffered_sentinel());
        assert_eq!(store.split_buffer_len(source), 1);

        // Drain — the buffered request commits to the target shard.
        let drained = store.drain_split_buffer(source).await.unwrap();
        assert_eq!(drained, 1);
        assert_eq!(store.split_buffer_len(source), 0);

        let target_health = store.shard_health(target).await.unwrap();
        assert_eq!(
            target_health.delta_count, 1,
            "buffered delta must land in target shard"
        );
    }

    #[tokio::test]
    async fn append_delta_offloads_inline_payload_on_apply() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(2));
        let tenant_id = OrgId(uuid::Uuid::from_u128(101));
        let node_id = NodeId(1);
        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        let inline = Arc::new(CapturingInline::default());
        store
            .set_inline_store(Arc::clone(&inline) as Arc<dyn InlineStore>)
            .map_err(|_| ())
            .expect("inline store can be set once");

        let req = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: [0x11u8; 32],
            chunk_refs: vec![],
            payload: vec![0xCD; 1024],
            has_inline_data: true,
        };
        store
            .append_delta(req)
            .await
            .expect("inline delta should succeed");

        let puts = inline.puts.lock().unwrap();
        assert_eq!(puts.len(), 1, "inline store must receive one put");
        // Sequence is 1 here (first append).
        let expected_key = derive_inline_key(shard_id, &[0x11u8; 32], 1);
        assert_eq!(puts[0].0, expected_key, "key uses canonical derivation");
        assert_eq!(puts[0].1.len(), 1024, "payload offloaded verbatim");
    }

    /// Inline put failure must not produce a phantom delta — the delta
    /// is only pushed to the in-memory log if `inline.put` succeeded.
    #[tokio::test]
    async fn append_delta_rejects_when_inline_put_fails() {
        struct FailingInline;
        impl InlineStore for FailingInline {
            fn put(
                &self,
                _k: &kiseki_common::inline_store::InlineKey,
                _data: &[u8],
            ) -> std::io::Result<bool> {
                Err(std::io::Error::other("disk full"))
            }
            fn get(
                &self,
                _k: &kiseki_common::inline_store::InlineKey,
            ) -> std::io::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            fn delete(&self, _k: &kiseki_common::inline_store::InlineKey) -> std::io::Result<bool> {
                Ok(false)
            }
        }
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(3));
        let tenant_id = OrgId(uuid::Uuid::from_u128(102));
        store.create_shard(shard_id, tenant_id, NodeId(1), ShardConfig::default());
        store
            .set_inline_store(Arc::new(FailingInline) as Arc<dyn InlineStore>)
            .map_err(|_| ())
            .expect("inline store can be set once");

        let req = AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key: [0x22u8; 32],
            chunk_refs: vec![],
            payload: vec![0xEE; 256],
            has_inline_data: true,
        };
        let res = store.append_delta(req).await;
        assert!(
            matches!(res, Err(LogError::Io(_))),
            "inline-put failure surfaces"
        );

        // Phantom-delta check: the shard tip must not have advanced.
        let health = store.shard_health(shard_id).await.unwrap();
        assert_eq!(health.tip, SequenceNumber(0));
        assert_eq!(health.delta_count, 0);
    }

    /// The other half of the fix: a range with no interior point must be
    /// refused, not split into an empty half. The per-byte form had no such
    /// check and would have produced `midpoint == range_start` here.
    #[test]
    fn scenario_split_refuses_a_range_with_no_interior_point() {
        // Adjacent keys: nothing lies strictly between them.
        let range_start = [0u8; 32];
        let mut range_end = [0u8; 32];
        range_end[31] = 0x01;

        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(0x00AD_ACE1));
        store.create_shard(
            shard_id,
            OrgId(uuid::Uuid::from_u128(1)),
            NodeId(1),
            ShardConfig::default(),
        );
        store.update_shard_range(shard_id, range_start, range_end);

        let err = store
            .split_shard(
                shard_id,
                ShardId(uuid::Uuid::from_u128(0x00AD_ACE2)),
                NodeId(1),
            )
            .expect_err("an indivisible range must be refused");
        assert!(
            matches!(err, LogError::ShardRangeIndivisible(id) if id == shard_id),
            "expected ShardRangeIndivisible, got {err:?}",
        );

        // And the source shard must be untouched by the refusal.
        let shards = store.shards.lock().lock_or_die("test.shards");
        let src = &shards.get(&shard_id).expect("source shard").info;
        assert_eq!(
            src.range_start, range_start,
            "refusal must not mutate range"
        );
        assert_eq!(src.range_end, range_end, "refusal must not mutate range");
    }

    /// Regression: `split_shard` computed its midpoint per byte
    /// (`start[i]/2 + end[i]/2`), which drops the carry between bytes. The
    /// error compounds as ranges narrow, and after three successive splits
    /// of a shard's lower half -- starting from a default 64-shard topology
    /// -- the computed "midpoint" lands exactly on `range_start` while the
    /// range is still 2^248 wide and the true midpoint is 2^247 away.
    ///
    /// Nothing checked for that, so the source shard's range became
    /// `[start, start)` -- empty -- and the redistribution predicate
    /// (`hashed_key >= midpoint`) sent every delta to the new shard. With
    /// the I-L15 range pre-check now live on the Raft append path, the
    /// source shard then refuses every write routed to it.
    ///
    /// `auto_split::compute_midpoint` does the full 256-bit `(start+end)/2`
    /// with carry propagation and returns `None` when a range genuinely
    /// cannot be divided, which is what this path must use.
    #[test]
    fn scenario_split_midpoint_is_strictly_inside_a_narrow_range() {
        // The range a shard holds after three lower-half splits of shard 0
        // in a 64-shard topology: [0x00…, 0x01 00…).
        let range_start = [0u8; 32];
        let mut range_end = [0u8; 32];
        range_end[0] = 0x01;

        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(0x0BAD_111D));
        let tenant_id = OrgId(uuid::Uuid::from_u128(1));
        let node_id = NodeId(1);
        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());
        store.update_shard_range(shard_id, range_start, range_end);

        let new_shard_id = ShardId(uuid::Uuid::from_u128(0x0BAD_111E));
        store
            .split_shard(shard_id, new_shard_id, node_id)
            .expect("a 2^248-wide range is splittable");

        let shards = store.shards.lock().lock_or_die("test.shards");
        let src = &shards.get(&shard_id).expect("source shard").info;
        let dst = &shards.get(&new_shard_id).expect("new shard").info;

        // The source must keep a non-empty range.
        assert!(
            src.range_start < src.range_end,
            "source shard left with an empty range [{:?}, {:?})",
            &src.range_start[..4],
            &src.range_end[..4],
        );
        // And the split point must be strictly inside the original range,
        // not pinned to either edge.
        assert!(
            src.range_end > range_start && src.range_end < range_end,
            "split point {:?} is not strictly inside [{:?}, {:?})",
            &src.range_end[..4],
            &range_start[..4],
            &range_end[..4],
        );
        // The two halves must tile the original range exactly.
        assert_eq!(dst.range_start, src.range_end, "halves must be adjacent");
        assert_eq!(dst.range_end, range_end, "upper half must keep the old end");
    }

    /// Build an append request for a shard at a given key.
    fn append_req(shard_id: ShardId, tenant_id: OrgId, hashed_key: [u8; 32]) -> AppendDeltaRequest {
        AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation: OperationType::Create,
            timestamp: test_timestamp(),
            hashed_key,
            chunk_refs: vec![],
            payload: vec![0xAA; 16],
            has_inline_data: false,
        }
    }

    /// Every sequence number in a shard's log, in storage order.
    async fn shard_sequences(store: &MemShardStore, shard_id: ShardId) -> Vec<u64> {
        store
            .read_deltas(ReadDeltasRequest {
                shard_id,
                from: SequenceNumber(0),
                to: SequenceNumber(u64::MAX),
            })
            .await
            .expect("read_deltas")
            .iter()
            .map(|d| d.header.sequence.0)
            .collect()
    }

    /// I-L1 (total order within a shard): `split_shard` moves the upper-half
    /// deltas to the new shard **keeping their original `header.sequence`**,
    /// but seeds the new shard's `tip` from the moved *count*. Appends issue
    /// `tip + 1`, so when the moved sequences are non-contiguous the first
    /// append to the split-off shard re-issues a sequence an existing delta
    /// already owns: two distinct deltas, one sequence, no total order.
    ///
    /// Source keys are interleaved so the upper half carries sequences
    /// {1, 3} — count 2, so `tip = 2` and the next append is 3.
    #[tokio::test]
    async fn scenario_split_does_not_reissue_a_live_sequence_number() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0001));
        let new_shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0002));
        let tenant_id = OrgId(uuid::Uuid::from_u128(1));
        let node_id = NodeId(1);
        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        // Default range is [0x00…, 0xff…), midpoint 0x7fff…ff: keys with a
        // leading byte >= 0x80 land in the upper half.
        let upper_a = [0x80u8; 32];
        let lower = [0x10u8; 32];
        let upper_b = [0x90u8; 32];

        let s1 = store
            .append_delta(append_req(shard_id, tenant_id, upper_a))
            .await
            .expect("append 1");
        let s2 = store
            .append_delta(append_req(shard_id, tenant_id, lower))
            .await
            .expect("append 2");
        let s3 = store
            .append_delta(append_req(shard_id, tenant_id, upper_b))
            .await
            .expect("append 3");
        assert_eq!((s1.0, s2.0, s3.0), (1, 2, 3), "pre-split sequencing");

        store
            .split_shard(shard_id, new_shard_id, node_id)
            .expect("default range is splittable");

        let moved = shard_sequences(&store, new_shard_id).await;
        assert_eq!(moved, vec![1, 3], "upper half must carry seqs 1 and 3");

        // One more write routed to the split-off shard.
        let next = store
            .append_delta(append_req(new_shard_id, tenant_id, [0xA0u8; 32]))
            .await
            .expect("append to split-off shard");

        let after = shard_sequences(&store, new_shard_id).await;
        let mut unique = after.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            after.len(),
            "I-L1: duplicate sequence in shard log after split + append: \
             {after:?} (append returned {next:?})",
        );
        assert!(
            !moved.contains(&next.0),
            "I-L1: append re-issued sequence {} which a moved delta already owns \
             (moved: {moved:?})",
            next.0,
        );
    }

    /// I-L3 (review of the I-L3 build, H2): a split copies the upper half
    /// to the new shard, as the Raft path's `redistribute_upper_half` does,
    /// and leaves the source's committed log as it was. Draining it removed
    /// committed deltas from the source shard's log.
    #[tokio::test]
    async fn a_split_keeps_the_source_shards_committed_log() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0021));
        let new_shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0022));
        let tenant_id = OrgId(uuid::Uuid::from_u128(1));
        let node_id = NodeId(1);
        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());
        for key in [[0x80u8; 32], [0x10u8; 32], [0x90u8; 32]] {
            store
                .append_delta(append_req(shard_id, tenant_id, key))
                .await
                .expect("pre-split append");
        }
        // Stays: it is about the namespace, whose shard this is.
        let mut of_namespace = append_req(shard_id, tenant_id, [0xB0; 32]);
        of_namespace.operation = OperationType::NamespaceCreate;
        store.append_delta(of_namespace).await.expect("append");
        let before = shard_sequences(&store, shard_id).await;
        store
            .split_shard(shard_id, new_shard_id, node_id)
            .expect("default range is splittable");
        assert_eq!(
            shard_sequences(&store, shard_id).await,
            before,
            "I-L3: the split removed committed deltas from the source"
        );
        assert_eq!(shard_sequences(&store, new_shard_id).await, vec![1, 3]);
    }

    /// The contiguous counterpart: when the whole log moves to the upper
    /// half, the moved sequences are 1..=n and `tip = n`, so the next append
    /// gets n+1 and nothing collides. Kept as the control case so a fix to
    /// the interleaved scenario above cannot regress the simple one.
    #[tokio::test]
    async fn scenario_split_contiguous_upper_half_keeps_sequences_unique() {
        let store = MemShardStore::new();
        let shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0011));
        let new_shard_id = ShardId(uuid::Uuid::from_u128(0x5EC0_0012));
        let tenant_id = OrgId(uuid::Uuid::from_u128(1));
        let node_id = NodeId(1);
        store.create_shard(shard_id, tenant_id, node_id, ShardConfig::default());

        for key in [[0x80u8; 32], [0x90u8; 32], [0xA0u8; 32]] {
            store
                .append_delta(append_req(shard_id, tenant_id, key))
                .await
                .expect("pre-split append");
        }

        store
            .split_shard(shard_id, new_shard_id, node_id)
            .expect("default range is splittable");

        let moved = shard_sequences(&store, new_shard_id).await;
        assert_eq!(
            moved,
            vec![1, 2, 3],
            "whole log must move to the upper half"
        );

        let next = store
            .append_delta(append_req(new_shard_id, tenant_id, [0xB0u8; 32]))
            .await
            .expect("append to split-off shard");

        let after = shard_sequences(&store, new_shard_id).await;
        let mut unique = after.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            unique.len(),
            after.len(),
            "I-L1: duplicate sequence in shard log: {after:?} (append returned {next:?})",
        );
    }
}
