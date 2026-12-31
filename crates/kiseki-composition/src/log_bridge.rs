//! Bridge between Composition and Log contexts.
//!
//! Delta-emission helpers for the **gateway**. `CompositionOps` is
//! synchronous and in-memory only; it does not write to the log. Log
//! emission is the gateway's responsibility per ADR-032 and
//! `specs/architecture/api-contracts.md:38`, and
//! `tests/pipeline_integration.rs::composition_does_not_emit_deltas_to_log`
//! asserts it.
//!
//! This doc previously said composition mutations "emit deltas to the log
//! shard … per api-contracts.md", citing as authority the one file that
//! says the opposite. Five of the seven helpers here are live and called
//! from the gateway; `emit_delta` and `emit_chunk_and_delta_with_forwarding`
//! are left over from the superseded Composition → Log design and have no
//! callers.

use kiseki_common::ids::{ChunkId, ChunkRef, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::intent::PerspectiveSeq;
use kiseki_log::leases::LeaseProof;
use kiseki_log::raft_store::NewChunkMeta;
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, AppendForwarder, LogOps, Placed,
};

/// Emit a delta to the log for a composition mutation.
///
/// **No callers.** Left over from the superseded Composition → Log design;
/// `CompositionStore` does not call this and must not — see the module doc.
/// The payload is the composition ID serialized as bytes (opaque to
/// the log per I-L7).
///
/// Returns the assigned `SequenceNumber` on success, or the `LogError`
/// on failure (e.g., `KeyOutOfRange` for stale shard map routing).
pub async fn emit_delta<L: LogOps + ?Sized>(
    log: &L,
    shard_id: ShardId,
    tenant_id: OrgId,
    operation: OperationType,
    hashed_key: [u8; 32],
    chunk_refs: Vec<ChunkRef>,
    payload: Vec<u8>,
) -> Result<SequenceNumber, LogError> {
    let timestamp = now_timestamp();
    let req = AppendDeltaRequest {
        shard_id,
        tenant_id,
        operation,
        timestamp,
        hashed_key,
        chunk_refs,
        payload,
        has_inline_data: false,
    };
    log.append_delta(req).await
}

/// ADR-048 — emit a `MigrateChunkLocations` delta after the
/// slab-EC compactor has confirmed a slab is durable on `min_acks`
/// placement nodes. The hydrator-side apply mutates
/// `Composition.chunk_locations` and triggers hot-tier eviction on
/// the migrated chunks (I-SE1 + I-SE4).
///
/// `hashed_key` is the object's (`Composition::hashed_key`) and `shard_id` the
/// shard it is in: only there does this follow the object's Create (I-V2).
#[allow(clippy::too_many_arguments)]
pub async fn emit_migrate_chunk_locations<L: LogOps + ?Sized>(
    log: &L,
    shard_id: ShardId,
    tenant_id: OrgId,
    composition_id: kiseki_common::ids::CompositionId,
    hashed_key: [u8; 32],
    pool_name: &str,
    slab_id: kiseki_common::SlabId,
    entries: &[(u32, u64, u32)],
) -> Result<SequenceNumber, LogError> {
    let payload = crate::composition::encode_migrate_chunk_locations_payload(
        composition_id,
        pool_name,
        slab_id,
        entries,
    );
    emit_delta(
        log,
        shard_id,
        tenant_id,
        OperationType::MigrateChunkLocations,
        hashed_key,
        Vec::new(),
        payload,
    )
    .await
}

/// ADR-040 Phase 18 — emit a `NamespaceCreate` delta to replicate a
/// namespace registration to followers. The leader's caller has
/// already added the namespace locally (so the follow-on PUT of the
/// first object can succeed immediately on the leader); this delta
/// brings followers' in-memory namespace map up to date.
pub async fn emit_namespace_create<L: LogOps + ?Sized>(
    log: &L,
    shard_id: ShardId,
    tenant_id: OrgId,
    namespace: &crate::namespace::Namespace,
) -> Result<SequenceNumber, LogError> {
    // Hash the namespace_id as the delta's key. NamespaceCreate isn't
    // routed by hashed_key today (the hydrator applies it
    // unconditionally), but we set a stable value so compaction's
    // key-range invariants remain intact.
    let mut hashed_key = [0u8; 32];
    hashed_key[..16].copy_from_slice(namespace.id.0.as_bytes());
    let payload = crate::composition::encode_namespace_create_payload(namespace);
    emit_delta(
        log,
        shard_id,
        tenant_id,
        OperationType::NamespaceCreate,
        hashed_key,
        Vec::new(),
        payload,
    )
    .await
}

/// Phase 16b D-4: emit a `ChunkAndDelta` proposal so the
/// `cluster_chunk_state` rows for the new chunks land in the per-shard
/// Raft state machine atomically with the delta itself. Falls back to
/// plain `append_delta` when `new_chunks` is empty.
#[allow(clippy::too_many_arguments)]
pub async fn emit_chunk_and_delta<L: LogOps + ?Sized>(
    log: &L,
    shard_id: ShardId,
    tenant_id: OrgId,
    operation: OperationType,
    hashed_key: [u8; 32],
    chunk_refs: Vec<ChunkRef>,
    payload: Vec<u8>,
    new_chunks: Vec<NewChunkMeta>,
) -> Result<SequenceNumber, LogError> {
    let timestamp = now_timestamp();
    let delta = AppendDeltaRequest {
        shard_id,
        tenant_id,
        operation,
        timestamp,
        hashed_key,
        chunk_refs,
        payload,
        has_inline_data: false,
    };
    if new_chunks.is_empty() {
        log.append_delta(delta).await
    } else {
        log.append_chunk_and_delta(AppendChunkAndDeltaRequest {
            delta,
            new_chunks,
            inline_payloads: vec![],
        })
        .await
    }
}

/// ADR-042 §4 forwarding-aware sibling of [`emit_chunk_and_delta`].
/// Routes through the `*_with_forwarding` `LogOps` methods so an
/// openraft `ForwardToLeader` hint reaches the caller as
/// [`LogError::ForwardToLeader { leader_node_id, .. }`] instead of
/// being collapsed onto `LeaderUnavailable`.
#[allow(clippy::too_many_arguments)]
pub async fn emit_chunk_and_delta_with_forwarding<L: LogOps + ?Sized>(
    log: &L,
    shard_id: ShardId,
    tenant_id: OrgId,
    operation: OperationType,
    hashed_key: [u8; 32],
    chunk_refs: Vec<ChunkRef>,
    payload: Vec<u8>,
    new_chunks: Vec<NewChunkMeta>,
) -> Result<SequenceNumber, LogError> {
    let timestamp = now_timestamp();
    let delta = AppendDeltaRequest {
        shard_id,
        tenant_id,
        operation,
        timestamp,
        hashed_key,
        chunk_refs,
        payload,
        has_inline_data: false,
    };
    if new_chunks.is_empty() {
        log.append_delta_with_forwarding(delta).await
    } else {
        log.append_chunk_and_delta_with_forwarding(AppendChunkAndDeltaRequest {
            delta,
            new_chunks,
            inline_payloads: vec![],
        })
        .await
    }
}

/// Build the exact [`AppendChunkAndDeltaRequest`] that
/// [`emit_chunk_and_delta_forwarding_to`] would commit, stamping a fresh
/// HLC timestamp via [`now_timestamp`].
///
/// ADR-047 decoupled-ack: the gateway producer calls this to construct the
/// `append` field of a [`kiseki_log::intent::WriteIntent`] so the intent
/// carries byte-for-byte the same delta + `new_chunks` the synchronous
/// emit would — guaranteeing the async committer incorporates an identical
/// append. The `delta.timestamp` HLC here is independent of the intent's
/// `perspective_seq` (that ingress order is minted by the gateway's
/// per-node clock); this timestamp is the delta's own event time, exactly
/// as the synchronous path stamps it.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn build_chunk_and_delta_request(
    shard_id: ShardId,
    tenant_id: OrgId,
    operation: OperationType,
    hashed_key: [u8; 32],
    chunk_refs: Vec<ChunkRef>,
    payload: Vec<u8>,
    new_chunks: Vec<NewChunkMeta>,
) -> AppendChunkAndDeltaRequest {
    let timestamp = now_timestamp();
    AppendChunkAndDeltaRequest {
        delta: AppendDeltaRequest {
            shard_id,
            tenant_id,
            operation,
            timestamp,
            hashed_key,
            chunk_refs,
            payload,
            has_inline_data: false,
        },
        new_chunks,
        // #129 — populated by callers (the gateway sets this on the
        // inline-eligible write path); empty here so the existing
        // non-inline callers keep working.
        inline_payloads: vec![],
    }
}

/// #111: forward-aware emit. Builds the append, attempts the local
/// commit, and on `ForwardToLeader` re-issues the **same** built append
/// to the leader via `forwarder` (if present), so the write commits on
/// the shard leader regardless of which node the client hit. Covers
/// write / delete / multipart-complete uniformly. Local behaviour is
/// preserved (delta-only emits still use `append_delta`); only the
/// follower-forward path is new. With `forwarder == None` it degrades
/// to surfacing the `ForwardToLeader` hint (single-node / tests).
#[allow(clippy::too_many_arguments)]
pub async fn emit_chunk_and_delta_forwarding_to<L: LogOps + ?Sized>(
    log: &L,
    forwarder: Option<&dyn AppendForwarder>,
    shard_id: ShardId,
    tenant_id: OrgId,
    operation: OperationType,
    hashed_key: [u8; 32],
    chunk_refs: Vec<ChunkRef>,
    payload: Vec<u8>,
    new_chunks: Vec<NewChunkMeta>,
    inline_payloads: Vec<(ChunkId, Vec<u8>)>,
) -> Result<SequenceNumber, LogError> {
    let mut append = build_chunk_and_delta_request(
        shard_id, tenant_id, operation, hashed_key, chunk_refs, payload, new_chunks,
    );
    append.delta.has_inline_data = !inline_payloads.is_empty();
    append.inline_payloads = inline_payloads;
    append_forwarding_to(log, forwarder, &append).await
}

/// [`emit_chunk_and_delta_forwarding_to`] for an append that is built.
///
/// # Errors
/// Those of the local append, or of the leader it was forwarded to.
pub async fn append_forwarding_to<L: LogOps + ?Sized>(
    log: &L,
    forwarder: Option<&dyn AppendForwarder>,
    append: &AppendChunkAndDeltaRequest,
) -> Result<SequenceNumber, LogError> {
    let _on_its_way = log.maintenance().map(|m| m.goes_on());
    // The caller keeps the append for the forward path. The payload here is the
    // composition metadata, not the file data, so the clone is cheap.
    let AppendChunkAndDeltaRequest {
        delta,
        new_chunks,
        inline_payloads,
    } = append.clone();
    // #129 — when the inline path produced ciphertexts, every replica's
    // SM apply needs them, so route through `append_chunk_and_delta_*`
    // even if `new_chunks` is empty (small-file PUTs typically have no
    // new chunk fabric rows — the bytes live in SmallObjectStore only).
    let local = if new_chunks.is_empty() && inline_payloads.is_empty() {
        log.append_delta_with_forwarding(delta).await
    } else {
        log.append_chunk_and_delta_with_forwarding(AppendChunkAndDeltaRequest {
            delta,
            new_chunks,
            inline_payloads,
        })
        .await
    };
    match local {
        Err(LogError::ForwardToLeader {
            shard_id: sid,
            leader_node_id,
        }) => match forwarder {
            Some(fwd) => fwd.forward_append(leader_node_id, append.clone()).await,
            None => Err(LogError::ForwardToLeader {
                shard_id: sid,
                leader_node_id,
            }),
        },
        other => other,
    }
}

/// [`append_forwarding_to`] for an append that enters the log once
/// ([`LogOps::append_once`]).
///
/// # Errors
/// Those of the local append, or of the leader it was forwarded to.
pub async fn append_once_forwarding_to<L: LogOps + ?Sized>(
    log: &L,
    forwarder: Option<&dyn AppendForwarder>,
    append: &AppendChunkAndDeltaRequest,
    seq: PerspectiveSeq,
    under: &[LeaseProof],
) -> Result<Placed, LogError> {
    let _on_its_way = log.maintenance().map(|m| m.goes_on());
    let here = log.append_once(append.clone(), seq, under.to_vec()).await;
    match (here, forwarder) {
        (Err(LogError::ForwardToLeader { leader_node_id, .. }), Some(fwd)) => {
            fwd.forward_once(leader_node_id, append.clone(), seq, under.to_vec())
                .await
        }
        (here, _) => here,
    }
}

/// Monotonic logical counter for HLC tie-breaking (PIPE-ADV-2).
static HLC_LOGICAL: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn now_timestamp() -> DeltaTimestamp {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    let logical = HLC_LOGICAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    DeltaTimestamp {
        hlc: HybridLogicalClock {
            physical_ms: now_ms,
            logical,
            node_id: NodeId(0),
        },
        wall: WallTime {
            millis_since_epoch: now_ms,
            timezone: "UTC".into(),
        },
        quality: ClockQuality::Ntp,
    }
}

#[cfg(test)]
pub(crate) fn any_intent() -> kiseki_log::intent::WriteIntent {
    use kiseki_common::ids::NodeId;
    let hlc = kiseki_common::time::HybridLogicalClock {
        physical_ms: 1,
        logical: 0,
        node_id: NodeId(1),
    };
    kiseki_log::intent::WriteIntent {
        perspective_seq: kiseki_log::intent::PerspectiveSeq(hlc),
        idempotency_key: None,
        append: build_chunk_and_delta_request(
            ShardId(uuid::Uuid::from_u128(1)),
            OrgId(uuid::Uuid::from_u128(1)),
            OperationType::Create,
            [0; 32],
            vec![],
            vec![],
            vec![],
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use kiseki_log::maintenance::Maintenance;
    use kiseki_log::raft_store::NewChunkMeta;
    use kiseki_log::shard::{ShardConfig, ShardInfo};
    use kiseki_log::traits::{
        AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest,
    };

    use super::*;

    /// Records every `LogOps` call so tests can assert which path was
    /// taken. Returns `LogError::Unavailable` from any read/admin
    /// methods we don't care about — the gateway write path only
    /// touches `append_delta` / `append_chunk_and_delta`.
    #[derive(Default)]
    struct RecordingLog {
        plain_calls: Mutex<Vec<AppendDeltaRequest>>,
        chunk_and_delta_calls: Mutex<Vec<AppendChunkAndDeltaRequest>>,
        /// Somebody else leads, and this counts what is on its way.
        follows: Option<Arc<Maintenance>>,
    }

    #[async_trait::async_trait]
    impl LogOps for RecordingLog {
        fn maintenance(&self) -> Option<Arc<Maintenance>> {
            self.follows.clone()
        }

        async fn append_once(
            &self,
            req: kiseki_log::traits::AppendChunkAndDeltaRequest,
            _seq: kiseki_log::intent::PerspectiveSeq,
            _under: Vec<kiseki_log::leases::LeaseProof>,
        ) -> Result<kiseki_log::traits::Placed, kiseki_log::error::LogError> {
            let at = self.append_chunk_and_delta_with_forwarding(req).await?;
            Ok(kiseki_log::traits::Placed::In(at))
        }

        async fn put_intent_and_fan(
            &self,
            _shard_id: ShardId,
            _intent: kiseki_log::intent::WriteIntent,
        ) -> Result<(), LogError> {
            // log_bridge tests drive the synchronous emit path directly —
            // the decoupled-ack producer is in mem_gateway, not here.
            Err(LogError::Unavailable)
        }

        async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
            if self.follows.is_some() {
                return Err(LogError::ForwardToLeader {
                    shard_id: req.shard_id,
                    leader_node_id: NodeId(2),
                });
            }
            self.plain_calls.lock().unwrap().push(req);
            Ok(SequenceNumber(1))
        }

        async fn append_chunk_and_delta(
            &self,
            req: AppendChunkAndDeltaRequest,
        ) -> Result<SequenceNumber, LogError> {
            if self.follows.is_some() {
                return Err(LogError::ForwardToLeader {
                    shard_id: req.delta.shard_id,
                    leader_node_id: NodeId(2),
                });
            }
            self.chunk_and_delta_calls.lock().unwrap().push(req);
            Ok(SequenceNumber(1))
        }

        async fn read_deltas(
            &self,
            _req: ReadDeltasRequest,
        ) -> Result<Vec<kiseki_log::delta::Delta>, LogError> {
            Err(LogError::Unavailable)
        }

        async fn shard_health(&self, shard_id: ShardId) -> Result<ShardInfo, LogError> {
            Err(LogError::ShardNotFound(shard_id))
        }

        async fn set_maintenance(
            &self,
            _shard_id: ShardId,
            _enabled: bool,
        ) -> Result<(), LogError> {
            Ok(())
        }

        async fn truncate_log(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
            Ok(SequenceNumber(0))
        }

        async fn compact_shard(&self, _shard_id: ShardId) -> Result<u64, LogError> {
            Ok(0)
        }

        fn create_shard(
            &self,
            _shard_id: ShardId,
            _tenant_id: OrgId,
            _node_id: NodeId,
            _config: ShardConfig,
        ) {
        }

        fn update_shard_range(
            &self,
            _shard_id: ShardId,
            _range_start: [u8; 32],
            _range_end: [u8; 32],
        ) {
        }

        fn set_shard_state(&self, _shard_id: ShardId, _state: kiseki_log::shard::ShardState) {}

        fn set_shard_config(&self, _shard_id: ShardId, _config: ShardConfig) {}

        async fn register_consumer(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), LogError> {
            Ok(())
        }

        async fn advance_watermark(
            &self,
            _shard_id: ShardId,
            _consumer: &str,
            _position: SequenceNumber,
        ) -> Result<(), LogError> {
            Ok(())
        }
    }

    fn shard() -> ShardId {
        ShardId(uuid::Uuid::from_u128(1))
    }

    fn tenant() -> OrgId {
        OrgId(uuid::Uuid::from_u128(2))
    }

    /// Phase 16b step 1: when no new chunks are involved (e.g. an
    /// inline-only delta or a metadata-only update) the bridge takes
    /// the plain `append_delta` path — no `cluster_chunk_state`
    /// proposal is wasted.
    #[tokio::test]
    async fn empty_new_chunks_takes_plain_append_delta_path() {
        let log = RecordingLog::default();
        emit_chunk_and_delta(
            &log,
            shard(),
            tenant(),
            OperationType::Create,
            [0xAA; 32],
            vec![],
            b"payload".to_vec(),
            vec![],
        )
        .await
        .expect("ok");
        assert_eq!(
            log.plain_calls.lock().unwrap().len(),
            1,
            "empty new_chunks must take the plain path"
        );
        assert!(
            log.chunk_and_delta_calls.lock().unwrap().is_empty(),
            "empty new_chunks must NOT take the chunk-and-delta path"
        );
    }

    /// Phase 16b step 1, D-4: when new chunks are listed the bridge
    /// emits a single `ChunkAndDelta` proposal so the
    /// `cluster_chunk_state` row and the delta land atomically. The
    /// `new_chunks` payload is preserved end-to-end.
    #[tokio::test]
    async fn non_empty_new_chunks_takes_chunk_and_delta_path() {
        let log = RecordingLog::default();
        let chunk_a = ChunkId([0xC1; 32]);
        let chunk_b = ChunkId([0xC2; 32]);
        let new_chunks = vec![
            NewChunkMeta {
                chunk_id: chunk_a.0,
                placement: vec![1, 2, 3],
                original_len: 0,
            },
            NewChunkMeta {
                chunk_id: chunk_b.0,
                placement: vec![1, 2, 3],
                original_len: 0,
            },
        ];

        emit_chunk_and_delta(
            &log,
            shard(),
            tenant(),
            OperationType::Create,
            [0x77; 32],
            vec![
                kiseki_common::ids::ChunkRef::without_secret(chunk_a),
                kiseki_common::ids::ChunkRef::without_secret(chunk_b),
            ],
            b"payload".to_vec(),
            new_chunks.clone(),
        )
        .await
        .expect("ok");

        assert!(
            log.plain_calls.lock().unwrap().is_empty(),
            "non-empty new_chunks must NOT take the plain path"
        );
        let calls = log.chunk_and_delta_calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "exactly one ChunkAndDelta proposal");
        let got = &calls[0];
        assert_eq!(
            got.delta.chunk_refs,
            vec![
                kiseki_common::ids::ChunkRef::without_secret(chunk_a),
                kiseki_common::ids::ChunkRef::without_secret(chunk_b)
            ]
        );
        assert_eq!(got.new_chunks.len(), 2);
        assert_eq!(got.new_chunks[0].chunk_id, chunk_a.0);
        assert_eq!(got.new_chunks[1].chunk_id, chunk_b.0);
    }

    /// The shard's leader, which looks at the other node while a write is on its way here.
    struct Leader(Arc<Maintenance>, Mutex<Vec<bool>>);

    #[async_trait::async_trait]
    impl AppendForwarder for Leader {
        async fn forward_append(
            &self,
            _leader_node: NodeId,
            _req: AppendChunkAndDeltaRequest,
        ) -> Result<SequenceNumber, LogError> {
            self.1.lock().unwrap().push(self.0.is_any_on_its_way());
            Ok(SequenceNumber(1))
        }

        async fn forward_once(
            &self,
            leader_node: NodeId,
            req: AppendChunkAndDeltaRequest,
            _seq: PerspectiveSeq,
            _under: Vec<LeaseProof>,
        ) -> Result<Placed, LogError> {
            self.forward_append(leader_node, req).await.map(Placed::In)
        }

        async fn forward_decrement_chunk_refcount(
            &self,
            _leader_node: NodeId,
            _shard_id: ShardId,
            _tenant_id: OrgId,
            _chunk_id: ChunkId,
        ) -> Result<bool, LogError> {
            Ok(false)
        }
    }

    /// `I-O6`, ADR-025 W4: a node says that nothing is on its way into a log only when that is so,
    /// also for a write that it sends to another node.
    #[tokio::test]
    async fn a_forwarded_write_is_on_its_way_until_the_leader_answers() {
        let mark = Arc::new(Maintenance::default());
        let set = kiseki_log::maintenance::InMaintenance {
            all: true,
            ..Default::default()
        };
        mark.set(set);
        let log = RecordingLog {
            follows: Some(Arc::clone(&mark)),
            ..RecordingLog::default()
        };
        let leader = Leader(Arc::clone(&mark), Mutex::default());
        let append = build_chunk_and_delta_request(
            ShardId(uuid::Uuid::from_u128(1)),
            OrgId(uuid::Uuid::from_u128(2)),
            OperationType::Create,
            [0; 32],
            vec![],
            vec![],
            vec![],
        );
        append_forwarding_to(&log, Some(&leader), &append)
            .await
            .unwrap();
        let seq = PerspectiveSeq(append.delta.timestamp.hlc);
        append_once_forwarding_to(&log, Some(&leader), &append, seq, &[])
            .await
            .unwrap();
        assert_eq!(*leader.1.lock().unwrap(), [true, true]);
        assert!(!mark.is_any_on_its_way());
    }
}
