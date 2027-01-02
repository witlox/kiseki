//! Instrumented `LogOps` wrapper — records prometheus metrics and
//! emits tracing spans around every trait method call.
//!
//! Wraps any concrete `LogOps` impl (`MemShardStore`,
//! `PersistentShardStore`, `RaftShardStore`) so metric recording
//! and span emission live in one place rather than being repeated
//! across every implementation. The runtime wraps its production
//! shard store with this before handing the `Arc<dyn LogOps>` out
//! to gRPC handlers.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use kiseki_common::ids::{ChunkId, NodeId, OrgId, SequenceNumber, ShardId};

use crate::delta::Delta;
use crate::error::LogError;
use crate::intent::PerspectiveSeq;
use crate::leases::LeaseProof;
use crate::metrics::{outcome, LogMetrics};
use crate::old_keys::StillOld;
use crate::raft::state_machine::ClusterChunkStateEntry;
use crate::shard::{ShardConfig, ShardInfo, ShardState};
use crate::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, Placed, ReadDeltasRequest,
};

/// Maps a `LogError` variant to its metric `outcome` label.
fn outcome_for(err: &LogError) -> &'static str {
    match err {
        LogError::ShardNotFound(_) => outcome::SHARD_NOT_FOUND,
        LogError::ForwardToLeader { .. } => outcome::FORWARD_TO_LEADER,
        _ => outcome::ERROR,
    }
}

/// `LogOps` wrapper that records `LogMetrics` and emits tracing
/// spans on every call.
///
/// Holds the inner store as `Arc<dyn LogOps>` so the wrapper is
/// non-generic and can be erased into the same trait object the
/// rest of the runtime threads around. Concrete-type access
/// (e.g. `RaftShardStore::initialize_shard` for split's leader-
/// side init) goes through a separate typed `Arc` the runtime
/// keeps alongside.
pub struct InstrumentedLogOps {
    inner: Arc<dyn LogOps + Send + Sync>,
    metrics: Arc<LogMetrics>,
}

impl InstrumentedLogOps {
    /// Build a new wrapper.
    pub fn new(inner: Arc<dyn LogOps + Send + Sync>, metrics: Arc<LogMetrics>) -> Self {
        Self { inner, metrics }
    }
}

#[async_trait]
impl LogOps for InstrumentedLogOps {
    // Hot-path methods (`append_delta`, `append_chunk_and_delta`,
    // `read_deltas`, `shard_health`, `set_maintenance`,
    // `truncate_log`, `register_consumer`, `advance_watermark`) use
    // `level = "debug"` so production runs at `RUST_LOG=warn` /
    // `info` short-circuit span creation entirely — the macro emits
    // a level check before evaluating the `fields(...)` arguments,
    // so neither the span nor its UUID-format strings are
    // materialized on the data path. Rare lifecycle methods
    // (`split_shard`) stay at the default INFO so
    // they show up in the production trace stream.
    #[tracing::instrument(level = "debug", skip(self, req), fields(shard_id = %req.shard_id.0, op = ?req.operation))]
    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        let shard = req.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.append_delta(req).await;
        let label = match &result {
            Ok(_) => outcome::OK,
            Err(e) => outcome_for(e),
        };
        self.metrics.record_append(&shard, label, started.elapsed());
        result
    }

    /// ADR-042 §4 — mirror of `append_delta` with the
    /// `ForwardToLeader` hint preserved. Same metric histogram
    /// bucket as `append_delta` (the slot tracks the openraft
    /// `client_write` latency, not the variant).
    #[tracing::instrument(level = "debug", skip(self, req), fields(shard_id = %req.shard_id.0, op = ?req.operation))]
    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let shard = req.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.append_delta_with_forwarding(req).await;
        let label = match &result {
            Ok(_) => outcome::OK,
            Err(e) => outcome_for(e),
        };
        self.metrics.record_append(&shard, label, started.elapsed());
        result
    }

    #[tracing::instrument(level = "debug", skip(self, req), fields(shard_id = %req.delta.shard_id.0))]
    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let shard = req.delta.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.append_chunk_and_delta(req).await;
        let label = match &result {
            Ok(_) => outcome::OK,
            Err(e) => outcome_for(e),
        };
        // Same histogram bucket as plain append — the atomic
        // chunk+delta path is in the same SLO bucket as a regular
        // append (Phase 16b §"Performance").
        self.metrics.record_append(&shard, label, started.elapsed());
        result
    }

    /// ADR-042 §4 forwarding-aware sibling of `append_chunk_and_delta`.
    /// Same metrics bucket; the new outcome label `forward_to_leader`
    /// distinguishes the gate-1 C-M3 case in the time series.
    #[tracing::instrument(level = "debug", skip(self, req), fields(shard_id = %req.delta.shard_id.0))]
    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let shard = req.delta.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.append_chunk_and_delta_with_forwarding(req).await;
        let label = match &result {
            Ok(_) => outcome::OK,
            Err(e) => outcome_for(e),
        };
        self.metrics.record_append(&shard, label, started.elapsed());
        result
    }

    async fn append_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        under: Vec<LeaseProof>,
    ) -> Result<Placed, LogError> {
        let shard = req.delta.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.append_once(req, seq, under).await;
        let label = result.as_ref().map_or_else(outcome_for, |_| outcome::OK);
        self.metrics.record_append(&shard, label, started.elapsed());
        result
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

    fn closed(&self, shard_id: ShardId) -> Option<crate::counts::ClosedShard> {
        self.inner.closed(shard_id)
    }

    /// ADR-047 decoupled-ack quorum intent-write — delegate to the inner
    /// store so a wrapped [`crate::RaftShardStore`] still reaches its real
    /// implementation (the trait default would otherwise mask it as
    /// `Unavailable`). Not metered: the quorum-write is on the gateway's
    /// fast-ack path, which the gateway times separately.
    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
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
        seq: crate::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        self.inner.settled_at(shard_id, seq).await
    }

    async fn is_decided_up_to(&self, shard_id: ShardId, wall_ms: u64) -> Result<bool, LogError> {
        self.inner.is_decided_up_to(shard_id, wall_ms).await
    }

    async fn give_up(&self, shard_id: ShardId, seq: crate::intent::PerspectiveSeq) {
        self.inner.give_up(shard_id, seq).await;
    }

    async fn seal_intent(
        &self,
        intent: crate::intent::WriteIntent,
    ) -> Result<crate::intent::WriteIntent, LogError> {
        self.inner.seal_intent(intent).await
    }

    async fn put_sealed_intent(
        &self,
        shard_id: ShardId,
        intent: crate::intent::WriteIntent,
    ) -> Result<(), LogError> {
        self.inner.put_sealed_intent(shard_id, intent).await
    }

    #[tracing::instrument(level = "debug", skip(self, req), fields(shard_id = %req.shard_id.0, from = req.from.0, to = req.to.0))]
    async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
        let shard = req.shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.read_deltas(req).await;
        let label = match &result {
            Ok(_) => outcome::OK,
            Err(e) => outcome_for(e),
        };
        self.metrics.record_read(&shard, label, started.elapsed());
        result
    }

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
    async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
        self.inner.shard_health(shard_id).await
    }

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
    async fn set_maintenance(&self, shard_id: ShardId, enabled: bool) -> Result<(), LogError> {
        self.inner.set_maintenance(shard_id, enabled).await
    }

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
    async fn truncate_log(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let result = self.inner.truncate_log(shard_id).await;
        if let Ok(seq) = &result {
            self.metrics
                .set_truncate_boundary(&shard_id.0.to_string(), seq.0);
        }
        result
    }

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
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
        call: crate::raft_shard_store::LeaseCall,
    ) -> Result<crate::raft_shard_store::LeaseSaid, LogError> {
        self.inner.lease_call(shard_id, call).await
    }

    async fn pin_call(
        &self,
        shard_id: ShardId,
        call: crate::pins::PinCall,
    ) -> Result<crate::pins::PinAnswer, LogError> {
        self.inner.pin_call(shard_id, call).await
    }

    async fn pins_here(&self, shard_id: ShardId) -> Result<Vec<crate::pins::PinEntry>, LogError> {
        self.inner.pins_here(shard_id).await
    }

    async fn transfer_shard_leader(&self, shard_id: ShardId, to: u64) -> Result<(), LogError> {
        self.inner.transfer_shard_leader(shard_id, to).await
    }

    /// Delegate to the inner store (ADR-040 §D6.3). Not metered, same as
    /// `gc_boundary`: a per-poll read is too cheap for a histogram slot.
    ///
    /// Without this override the wrapper fell through to the trait default
    /// (`SequenceNumber(0)` — `traits.rs`), and because this wrapper is on
    /// by default (`KISEKI_OBSERVABILITY` != `off`) the composition
    /// hydrator's compaction-gap detection — which halts only when
    /// `earliest_visible_seq > from` — could never fire in the default
    /// configuration, whatever the inner `RaftShardStore` reported.
    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
    async fn earliest_visible_seq(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.inner.earliest_visible_seq(shard_id).await
    }

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0))]
    async fn compact_shard(&self, shard_id: ShardId) -> Result<u64, LogError> {
        let shard = shard_id.0.to_string();
        let started = Instant::now();
        let result = self.inner.compact_shard(shard_id).await;
        let (label, removed) = match &result {
            Ok(n) => (outcome::OK, *n),
            Err(e) => (outcome_for(e), 0),
        };
        self.metrics
            .record_compaction(&shard, label, started.elapsed(), removed);
        result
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

    #[tracing::instrument(skip(self), fields(shard_id = %shard_id.0, new_shard_id = %new_shard_id.0))]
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

    #[tracing::instrument(level = "debug", skip(self), fields(shard_id = %shard_id.0, consumer, position = position.0))]
    async fn advance_watermark(
        &self,
        shard_id: ShardId,
        consumer: &str,
        position: SequenceNumber,
    ) -> Result<(), LogError> {
        let result = self
            .inner
            .advance_watermark(shard_id, consumer, position)
            .await;
        if result.is_ok() {
            self.metrics
                .record_watermark_advance(&shard_id.0.to_string(), consumer);
        }
        result
    }

    /// Node-local position report (P3 / I-L4) — delegate to the inner
    /// store so a wrapped [`crate::RaftShardStore`] /
    /// [`crate::MemShardStore`] still reaches its real implementation
    /// (the trait default would silently drop the report). Not
    /// metered: a per-poll map insert is too cheap to be worth a
    /// histogram slot.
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

    fn maintenance(&self) -> Option<Arc<crate::maintenance::Maintenance>> {
        self.inner.maintenance()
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

    fn voters_change(&self, shard_id: ShardId) -> bool {
        self.inner.voters_change(shard_id)
    }

    async fn let_go(
        &self,
        shard_id: ShardId,
        up_to: u64,
        has_room: bool,
    ) -> Result<StillOld, LogError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemShardStore;

    /// A `LogOps` that GCs: it reports a non-zero `earliest_visible_seq`,
    /// exactly as `RaftShardStore` does after a watermark-advance prune
    /// (`raft_shard_store.rs:1992`). Everything else delegates to a plain
    /// `MemShardStore`, so the only thing this double adds is the one
    /// override under test.
    fn test_metrics() -> LogMetrics {
        LogMetrics::register(&prometheus::Registry::new()).expect("register log metrics")
    }

    struct GcingLog {
        inner: MemShardStore,
        earliest: SequenceNumber,
    }

    #[async_trait]
    impl LogOps for GcingLog {
        async fn append_once(
            &self,
            _req: crate::traits::AppendChunkAndDeltaRequest,
            seq: crate::intent::PerspectiveSeq,
            under: Vec<crate::leases::LeaseProof>,
        ) -> Result<crate::traits::Placed, crate::error::LogError> {
            let asked = seq.0.physical_ms * 10 + under.len() as u64;
            Ok(crate::traits::Placed::RuledOut(SequenceNumber(asked)))
        }

        async fn earliest_visible_seq(
            &self,
            _shard_id: ShardId,
        ) -> Result<SequenceNumber, LogError> {
            Ok(self.earliest)
        }

        async fn put_intent_and_fan(
            &self,
            shard_id: ShardId,
            intent: crate::intent::WriteIntent,
        ) -> Result<(), LogError> {
            self.inner.put_intent_and_fan(shard_id, intent).await
        }

        async fn append_chunk_and_delta(
            &self,
            req: crate::traits::AppendChunkAndDeltaRequest,
        ) -> Result<kiseki_common::ids::SequenceNumber, crate::error::LogError> {
            self.inner.append_chunk_and_delta(req).await
        }

        async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
            self.inner.append_delta(req).await
        }

        async fn read_deltas(&self, req: ReadDeltasRequest) -> Result<Vec<Delta>, LogError> {
            self.inner.read_deltas(req).await
        }

        async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
            self.inner.shard_health(shard_id).await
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
            LogOps::create_shard(&self.inner, shard_id, tenant_id, node_id, config);
        }

        fn update_shard_range(
            &self,
            shard_id: ShardId,
            range_start: [u8; 32],
            range_end: [u8; 32],
        ) {
            LogOps::update_shard_range(&self.inner, shard_id, range_start, range_end);
        }

        fn set_shard_state(&self, shard_id: ShardId, state: ShardState) {
            LogOps::set_shard_state(&self.inner, shard_id, state);
        }

        fn set_shard_config(&self, shard_id: ShardId, config: ShardConfig) {
            LogOps::set_shard_config(&self.inner, shard_id, config);
        }

        async fn register_consumer(
            &self,
            shard_id: ShardId,
            consumer: &str,
            position: SequenceNumber,
        ) -> Result<(), LogError> {
            self.inner.register_consumer(shard_id, consumer, position)
        }

        async fn advance_watermark(
            &self,
            shard_id: ShardId,
            consumer: &str,
            position: SequenceNumber,
        ) -> Result<(), LogError> {
            self.inner.advance_watermark(shard_id, consumer, position)
        }
    }

    /// ADR-040 §D6.3: the composition hydrator halts on a compaction gap
    /// only when the log reports `earliest_visible_seq > from`
    /// (`kiseki-composition/src/hydrator.rs:377`). `InstrumentedLogOps` is
    /// the default production wrapper (observability is on unless
    /// `KISEKI_OBSERVABILITY=off` — `kiseki-server/src/runtime.rs:1174`),
    /// so if it falls through to the trait default (`SequenceNumber(0)`,
    /// `traits.rs:264`) the gap can never be detected in the default
    /// configuration: `0 > from` is false for every `from >= 1`.
    ///
    /// `gc_boundary` is forwarded (`instrumented.rs`), which is why the
    /// missing sibling reads as an oversight rather than a decision.
    /// What the caller says of the write reaches the log, and the log's answer the caller (I-L16).
    #[tokio::test]
    async fn a_write_that_is_made_once_keeps_its_sequence_and_its_leases() {
        let shard = ShardId(uuid::Uuid::from_u128(0xEA_111E_5102));
        let log = GcingLog {
            inner: MemShardStore::new(),
            earliest: SequenceNumber(1),
        };
        let log = InstrumentedLogOps::new(Arc::new(log), Arc::new(test_metrics()));
        let hlc = kiseki_common::time::HybridLogicalClock {
            physical_ms: 7,
            logical: 0,
            node_id: kiseki_common::ids::NodeId(1),
        };
        let delta = AppendDeltaRequest {
            shard_id: shard,
            tenant_id: OrgId(uuid::Uuid::from_u128(1)),
            operation: crate::delta::OperationType::Create,
            timestamp: kiseki_common::time::DeltaTimestamp {
                hlc,
                wall: kiseki_common::time::WallTime {
                    millis_since_epoch: 7,
                    timezone: "UTC".into(),
                },
                quality: kiseki_common::time::ClockQuality::Ntp,
            },
            hashed_key: [0; 32],
            chunk_refs: vec![],
            payload: vec![],
            has_inline_data: false,
        };
        let write = AppendChunkAndDeltaRequest {
            delta,
            new_chunks: vec![],
            inline_payloads: vec![],
        };
        let id = uuid::Uuid::from_u128(3);
        let lease = LeaseProof {
            file: crate::leases::LeasedFile {
                namespace: id,
                file: id,
            },
            id,
            token: 1,
        };
        let said = log
            .append_once(write, PerspectiveSeq(hlc), vec![lease])
            .await;
        assert_eq!(said.unwrap(), Placed::RuledOut(SequenceNumber(71)));
    }

    #[tokio::test]
    async fn instrumented_forwards_earliest_visible_seq() {
        let shard_id = ShardId(uuid::Uuid::from_u128(0xEA_111E_5100));
        let inner = GcingLog {
            inner: MemShardStore::new(),
            earliest: SequenceNumber(42),
        };
        let wrapped = InstrumentedLogOps::new(Arc::new(inner), Arc::new(test_metrics()));

        let got = wrapped
            .earliest_visible_seq(shard_id)
            .await
            .expect("earliest_visible_seq");
        assert_eq!(
            got,
            SequenceNumber(42),
            "InstrumentedLogOps must forward earliest_visible_seq to the \
             inner store; falling through to the trait default (0) makes \
             the ADR-040 compaction-gap check at hydrator.rs:377 dead in \
             the default configuration",
        );
    }

    /// The consequence, stated as the hydrator states it: with a GC'd log
    /// reporting `earliest_visible_seq = 42` and the hydrator expecting
    /// `from = 5`, the wrapper must preserve the `earliest > from`
    /// evidence that drives `enter_halt_mode`.
    #[tokio::test]
    async fn instrumented_preserves_compaction_gap_evidence() {
        let shard_id = ShardId(uuid::Uuid::from_u128(0xEA_111E_5101));
        let from = SequenceNumber(5);
        let wrapped = InstrumentedLogOps::new(
            Arc::new(GcingLog {
                inner: MemShardStore::new(),
                earliest: SequenceNumber(42),
            }),
            Arc::new(test_metrics()),
        );

        let earliest = wrapped
            .earliest_visible_seq(shard_id)
            .await
            .expect("earliest_visible_seq");
        assert!(
            earliest.0 > from.0,
            "I-CS2 / ADR-040 §D6.3: wrapped log reported earliest={} for \
             from={}, so the hydrator's gap detection cannot fire",
            earliest.0,
            from.0,
        );
    }
}
