//! Delta payload sealing at the composition boundary (I-K3; GH #332
//! phase 4).
//!
//! Every delta payload is sealed for its tenant before it reaches the
//! log, and opened by the hydrator before it is decoded. The log stores,
//! replicates and compacts the sealed bytes without reading them.
//!
//! This module is crypto-free (`module-graph.md`: composition depends on
//! common, log and chunk). The cipher is behind [`DeltaPayloadCodec`];
//! the Rev 2 implementation lives in `kiseki-gateway`.

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_log::delta::{Delta, OperationType};
use kiseki_log::error::LogError;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::maintenance::{Maintenance, Taken};
use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, AppendForwarder, LogOps, Placed,
    ReadDeltasRequest,
};

/// Why a payload could not be sealed or opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DeltaCodecError {
    /// The tenant's KEK (or the master key) is not available here now.
    /// May clear: the hydrator retries, a writer fails retriably.
    #[error("tenant key unavailable")]
    KeyUnavailable,
    /// The tenant was crypto-shredded; its keys are gone for good.
    #[error("tenant crypto-shredded")]
    TenantShredded,
    /// The bytes are not a sealed payload (no migration from plaintext).
    #[error("payload not sealed")]
    NotSealed,
    /// Sealed, but did not authenticate under the tenant's keys.
    #[error("payload did not authenticate")]
    Undecryptable,
}

/// Seals and opens delta payloads for a tenant.
#[async_trait::async_trait]
pub trait DeltaPayloadCodec: Send + Sync {
    /// Seal `plaintext` for `tenant`.
    async fn seal(&self, tenant: OrgId, plaintext: &[u8]) -> Result<Vec<u8>, DeltaCodecError>;
    /// Open a payload sealed for `tenant`.
    async fn open(&self, tenant: OrgId, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError>;
}

/// A [`LogOps`] that seals every delta payload on the way in.
///
/// All append paths (plain, forwarding, chunk-and-delta, intents) seal
/// with the request's own tenant; a seal failure fails the append and
/// nothing reaches the log. Every other method is forwarded to the inner
/// log explicitly, so none of the trait's defaults stands in for it.
pub struct SealedLog {
    inner: Arc<dyn LogOps>,
    codec: Arc<dyn DeltaPayloadCodec>,
    maintenance: Option<Arc<Maintenance>>,
}

impl SealedLog {
    /// Seal appends to `inner` with `codec`.
    #[must_use]
    pub fn new(inner: Arc<dyn LogOps>, codec: Arc<dyn DeltaPayloadCodec>) -> Self {
        let maintenance = inner.maintenance();
        Self {
            inner,
            codec,
            maintenance,
        }
    }

    /// `I-O6`: every write that this node takes passes here, and what another node forwards to it
    /// does not.
    fn take(&self, shard: ShardId, tenant: OrgId) -> Result<Option<Taken>, LogError> {
        let taken = |m: &Arc<Maintenance>| m.take(shard, tenant);
        self.maintenance.as_ref().map(taken).transpose()
    }

    async fn seal(&self, req: AppendDeltaRequest) -> Result<AppendDeltaRequest, LogError> {
        seal_request(self.codec.as_ref(), req).await
    }

    async fn seal_chunk_and_delta(
        &self,
        mut req: AppendChunkAndDeltaRequest,
    ) -> Result<AppendChunkAndDeltaRequest, LogError> {
        req.delta = self.seal(req.delta).await?;
        Ok(req)
    }
}

/// Seal `req`'s payload for its tenant. A seal failure becomes the
/// typed log error and nothing is appended.
async fn seal_request(
    codec: &dyn DeltaPayloadCodec,
    mut req: AppendDeltaRequest,
) -> Result<AppendDeltaRequest, LogError> {
    req.payload = codec
        .seal(req.tenant_id, &req.payload)
        .await
        .map_err(|e| match e {
            DeltaCodecError::TenantShredded => LogError::TenantShredded(req.tenant_id),
            _ => LogError::TenantKeyUnavailable(req.tenant_id),
        })?;
    Ok(req)
}

/// An [`AppendForwarder`] that seals before forwarding.
///
/// A follower re-issues a write to the shard leader with the request it
/// built (`log_bridge::emit_chunk_and_delta_forwarding_to` clones it
/// before the local attempt), not the copy [`SealedLog`] sealed, and the
/// leader's log service stores what it receives. Without this the
/// forwarded payload would be committed unsealed.
pub struct SealedForwarder {
    inner: Arc<dyn AppendForwarder>,
    codec: Arc<dyn DeltaPayloadCodec>,
}

impl SealedForwarder {
    /// Seal appends forwarded through `inner` with `codec`.
    #[must_use]
    pub fn new(inner: Arc<dyn AppendForwarder>, codec: Arc<dyn DeltaPayloadCodec>) -> Self {
        Self { inner, codec }
    }
}

#[async_trait::async_trait]
impl AppendForwarder for SealedForwarder {
    async fn forward_append(
        &self,
        leader_node: NodeId,
        mut req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        req.delta = seal_request(self.codec.as_ref(), req.delta).await?;
        self.inner.forward_append(leader_node, req).await
    }

    async fn forward_once(
        &self,
        leader_node: NodeId,
        mut req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<Placed, LogError> {
        req.delta = seal_request(self.codec.as_ref(), req.delta).await?;
        self.inner.forward_once(leader_node, req, seq, under).await
    }

    async fn forward_decrement_chunk_refcount(
        &self,
        leader_node: NodeId,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        self.inner
            .forward_decrement_chunk_refcount(leader_node, shard_id, tenant_id, chunk_id)
            .await
    }
}

#[async_trait::async_trait]
impl LogOps for SealedLog {
    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        let _taken = self.take(req.shard_id, req.tenant_id)?;
        let req = self.seal(req).await?;
        self.inner.append_delta(req).await
    }

    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let _taken = self.take(req.shard_id, req.tenant_id)?;
        let req = self.seal(req).await?;
        self.inner.append_delta_with_forwarding(req).await
    }

    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let _taken = self.take(req.delta.shard_id, req.delta.tenant_id)?;
        let req = self.seal_chunk_and_delta(req).await?;
        self.inner.append_chunk_and_delta(req).await
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let _taken = self.take(req.delta.shard_id, req.delta.tenant_id)?;
        let req = self.seal_chunk_and_delta(req).await?;
        self.inner.append_chunk_and_delta_with_forwarding(req).await
    }

    async fn append_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<Placed, LogError> {
        // Such a `Create` is the next version of a file (ADR-025, W2). The server that has its data
        // asked before it took them, and nobody can read the file before they are stored.
        let _taken = if req.delta.operation == OperationType::Create {
            self.maintenance.as_ref().map(|m| m.goes_on())
        } else {
            self.take(req.delta.shard_id, req.delta.tenant_id)?
        };
        let req = self.seal_chunk_and_delta(req).await?;
        self.inner.append_once(req, seq, under).await
    }

    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        let sealed = self.seal_intent(intent).await?;
        self.put_sealed_intent(shard_id, sealed).await
    }

    async fn is_decided_up_to(&self, shard_id: ShardId, wall_ms: u64) -> Result<bool, LogError> {
        self.inner.is_decided_up_to(shard_id, wall_ms).await
    }

    async fn give_up(&self, shard_id: ShardId, seq: kiseki_log::intent::PerspectiveSeq) {
        self.inner.give_up(shard_id, seq).await;
    }

    async fn seal_intent(&self, mut intent: WriteIntent) -> Result<WriteIntent, LogError> {
        intent.append = self.seal_chunk_and_delta(intent.append).await?;
        Ok(intent)
    }

    async fn put_sealed_intent(
        &self,
        shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        let _taken = self.take(shard_id, intent.append.delta.tenant_id)?;
        self.inner.put_intent_and_fan(shard_id, intent).await
    }

    async fn await_intent_room(&self, shard_id: ShardId) {
        self.inner.await_intent_room(shard_id).await;
    }

    fn settled_ms(&self) -> u64 {
        self.inner.settled_ms()
    }

    async fn settled_at(
        &self,
        shard_id: ShardId,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        self.inner.settled_at(shard_id, seq).await
    }

    async fn increment_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<(), LogError> {
        self.inner
            .increment_chunk_refcount(shard_id, tenant_id, chunk_id)
            .await
    }

    async fn decrement_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        self.inner
            .decrement_chunk_refcount(shard_id, tenant_id, chunk_id)
            .await
    }

    async fn counts_went_to(&self, shard_id: ShardId) -> Result<Option<ShardId>, LogError> {
        self.inner.counts_went_to(shard_id).await
    }

    fn closed(&self, shard_id: ShardId) -> Option<kiseki_log::counts::ClosedShard> {
        self.inner.closed(shard_id)
    }

    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        self.inner.read_deltas(req).await
    }

    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        self.inner.shard_health(shard_id).await
    }

    async fn earliest_visible_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.earliest_visible_seq(shard_id).await
    }

    async fn transfer_shard_leader(&self, shard_id: ShardId, to: u64) -> Result<(), LogError> {
        self.inner.transfer_shard_leader(shard_id, to).await
    }

    async fn gc_boundary(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.gc_boundary(shard_id).await
    }

    async fn read_barrier(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.read_barrier(shard_id).await
    }

    async fn rights_barrier(
        &self,
        shard_id: ShardId,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        self.inner.rights_barrier(shard_id, keys).await
    }

    async fn read_index(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.read_index(shard_id).await
    }

    async fn lease_call(
        &self,
        shard_id: ShardId,
        call: kiseki_log::raft_shard_store::LeaseCall,
    ) -> Result<kiseki_log::raft_shard_store::LeaseSaid, LogError> {
        self.inner.lease_call(shard_id, call).await
    }

    async fn pin_call(
        &self,
        shard_id: ShardId,
        call: kiseki_log::pins::PinCall,
    ) -> Result<kiseki_log::pins::PinAnswer, LogError> {
        self.inner.pin_call(shard_id, call).await
    }

    async fn pins_here(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<kiseki_log::pins::PinEntry>, LogError> {
        self.inner.pins_here(shard_id).await
    }

    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        self.inner.set_maintenance(shard_id, enabled).await
    }

    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.truncate_log(shard_id).await
    }

    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        self.inner.compact_shard(shard_id).await
    }

    fn create_shard(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        node_id: NodeId,
        config: ShardConfig,
    ) {
        self.inner
            .create_shard(shard_id, tenant_id, node_id, config);
    }

    fn update_shard_range(&self, shard_id: ShardId, range_start: [u8; 32], range_end: [u8; 32]) {
        self.inner
            .update_shard_range(shard_id, range_start, range_end);
    }

    fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
        self.inner.set_shard_state(shard_id, state);
    }

    fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
        self.inner.set_shard_config(shard_id, config);
    }

    fn split_shard(
        &self,
        shard_id: ShardId,
        new_shard_id: ShardId,
        node_id: NodeId,
    ) -> Result<ShardId, LogError> {
        self.inner.split_shard(shard_id, new_shard_id, node_id)
    }

    async fn register_consumer(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.inner
            .register_consumer(shard_id, consumer, position)
            .await
    }

    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        self.inner
            .advance_watermark(shard_id, consumer, position)
            .await
    }

    fn report_consumer_position(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) {
        self.inner
            .report_consumer_position(shard_id, consumer, position);
    }

    async fn cluster_chunk_state_get(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<Option<ClusterChunkStateEntry>, LogError> {
        self.inner
            .cluster_chunk_state_get(shard_id, tenant_id, chunk_id)
            .await
    }

    fn counts_chunk_references(&self) -> bool {
        self.inner.counts_chunk_references()
    }

    fn maintenance(&self) -> Option<Arc<Maintenance>> {
        self.maintenance.clone()
    }

    fn keeps_pins(&self) -> bool {
        self.inner.keeps_pins()
    }

    async fn take_tombstoned_chunks(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId)>, LogError> {
        self.inner.take_tombstoned_chunks(shard_id).await
    }

    async fn cluster_chunk_state_iter(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        self.inner.cluster_chunk_state_iter(shard_id).await
    }

    async fn needed_chunks(&self, shard_id: ShardId) -> Result<Vec<ChunkId>, LogError> {
        self.inner.needed_chunks(shard_id).await
    }

    fn raft_log_range(&self, shard_id: ShardId) -> Option<(u64, u64)> {
        self.inner.raft_log_range(shard_id)
    }

    async fn let_go(
        &self,
        shard_id: ShardId,
        up_to: u64,
        has_room: bool,
    ) -> Result<kiseki_log::old_keys::StillOld, LogError> {
        self.inner.let_go(shard_id, up_to, has_room).await
    }

    fn payloads_owed(&self, shard_id: ShardId) -> Option<u64> {
        self.inner.payloads_owed(shard_id)
    }

    fn payloads_noted(&self, shard_id: ShardId) -> u64 {
        self.inner.payloads_noted(shard_id)
    }

    async fn lowest_pin(&self, shard_id: ShardId) -> Result<Option<SequenceNumber>, LogError> {
        self.inner.lowest_pin(shard_id).await
    }

    fn owe_payloads(&self, shard_id: ShardId, upto: SequenceNumber) -> Result<(), LogError> {
        self.inner.owe_payloads(shard_id, upto)
    }

    fn payloads_fetched(&self, shard_id: ShardId) -> u64 {
        self.inner.payloads_fetched(shard_id)
    }

    async fn fetch_inline_payload(
        &self,
        shard_id: ShardId,
        chunk_id: ChunkId,
        lost: bool,
    ) -> Result<Option<Vec<u8>>, LogError> {
        self.inner
            .fetch_inline_payload(shard_id, chunk_id, lost)
            .await
    }
}
