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
use kiseki_log::delta::Delta;
use kiseki_log::error::LogError;
use kiseki_log::intent::WriteIntent;
use kiseki_log::raft::state_machine::ClusterChunkStateEntry;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest,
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
}

impl SealedLog {
    /// Seal appends to `inner` with `codec`.
    #[must_use]
    pub fn new(inner: Arc<dyn LogOps>, codec: Arc<dyn DeltaPayloadCodec>) -> Self {
        Self { inner, codec }
    }

    async fn seal(&self, mut req: AppendDeltaRequest) -> Result<AppendDeltaRequest, LogError> {
        req.payload = self
            .codec
            .seal(req.tenant_id, &req.payload)
            .await
            .map_err(|e| match e {
                DeltaCodecError::TenantShredded => LogError::TenantShredded(req.tenant_id),
                _ => LogError::TenantKeyUnavailable(req.tenant_id),
            })?;
        Ok(req)
    }

    async fn seal_chunk_and_delta(
        &self,
        mut req: AppendChunkAndDeltaRequest,
    ) -> Result<AppendChunkAndDeltaRequest, LogError> {
        req.delta = self.seal(req.delta).await?;
        Ok(req)
    }
}

#[async_trait::async_trait]
impl LogOps for SealedLog {
    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        let req = self.seal(req).await?;
        self.inner.append_delta(req).await
    }

    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let req = self.seal(req).await?;
        self.inner.append_delta_with_forwarding(req).await
    }

    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let req = self.seal_chunk_and_delta(req).await?;
        self.inner.append_chunk_and_delta(req).await
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let req = self.seal_chunk_and_delta(req).await?;
        self.inner.append_chunk_and_delta_with_forwarding(req).await
    }

    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        mut intent: WriteIntent,
    ) -> Result<(), LogError> {
        intent.append = self.seal_chunk_and_delta(intent.append).await?;
        self.inner.put_intent_and_fan(shard_id, intent).await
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

    fn merge_shards(
        &self,
        target_shard_id: ShardId,
        source_shard_id: ShardId,
    ) -> Result<(), LogError> {
        self.inner.merge_shards(target_shard_id, source_shard_id)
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

    async fn cluster_chunk_state_iter(
        &self,
        shard_id: ShardId,
    ) -> Result<Vec<(OrgId, ChunkId, ClusterChunkStateEntry)>, LogError> {
        self.inner.cluster_chunk_state_iter(shard_id).await
    }
}
