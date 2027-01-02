#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Phase 16b step 1 — gateway-side `ChunkAndDelta` emission.
//!
//! Verifies that when a chunk is freshly written through the gateway,
//! the resulting log proposal is `ChunkAndDelta` (carrying the new
//! `cluster_chunk_state` row) rather than a plain `AppendDelta`.
//! Without this, the `cluster_chunk_state` Raft table stays empty and
//! cluster-wide GC + repair scrub have no metadata to operate on.
//!
//! These tests are RED before step 1 wires the gateway path.

#[path = "common/hydrate.rs"]
mod hydrate;
#[path = "common/nodes.rs"]
mod nodes;

use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};

#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::Requester;
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{AsyncChunkOps, ChunkError};
use kiseki_chunk_cluster::ec::EcStrategy;
use kiseki_common::ids::{
    ChunkId, CompositionId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId,
};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_crypto::envelope::Envelope;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{GatewayOps, WriteRequest};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, AppendForwarder, LogOps, ReadDeltasRequest,
};

use nodes::Nodes;

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn test_namespace() -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(200))
}

fn test_shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(1))
}

/// Records every `LogOps` proposal so the gateway flow can be asserted.
#[derive(Default)]
#[allow(clippy::struct_field_names)]
struct RecordingLog {
    plain_calls: Mutex<Vec<AppendDeltaRequest>>,
    chunk_and_delta_calls: Mutex<Vec<AppendChunkAndDeltaRequest>>,
    decrement_calls: Mutex<Vec<(ShardId, OrgId, ChunkId)>>,
    increment_calls: Mutex<Vec<(ShardId, OrgId, ChunkId)>>,
    /// Phase 16c: what the mock decrement should report. Tests that
    /// want to exercise the fan-out branch set this to `true`.
    tombstone_response: Mutex<bool>,
    /// I-C2 (#111, delete half): when `Some(leader)`, the mock
    /// decrement refuses with `ForwardToLeader` — simulating a
    /// follower-ingress DELETE whose cluster refcount decrement can
    /// only commit on the shard leader.
    decrement_forward_to: Mutex<Option<u64>>,
    /// What becomes of the nodes once a chunk's row is appended.
    then: Mutex<Option<(Arc<Nodes>, Then)>>,
    /// A chunk that two nodes free while a write waits for room in the log.
    lost_in_the_queue: Mutex<Option<(Arc<Nodes>, ChunkId)>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Then {
    /// Only node 0 answers.
    Alone,
    /// So many other nodes have freed the chunk.
    Freed(usize),
    /// Every node has, and has no space left.
    Full,
}

impl RecordingLog {
    async fn appended(&self) {
        let then = self.then.lock().unwrap().clone();
        let Some((nodes, then)) = then else { return };
        if then == Then::Alone {
            return nodes.only(&[0]);
        }
        let named = {
            let calls = self.chunk_and_delta_calls.lock().unwrap();
            calls.last().unwrap().delta.chunk_refs[0].chunk_id
        };
        match then {
            Then::Alone => {}
            Then::Freed(n) => {
                for at in 1..=n {
                    nodes.free(at, &named).await;
                }
            }
            Then::Full => {
                for at in 0..3 {
                    nodes.free(at, &named).await;
                }
                nodes.fill().await;
            }
        }
    }
}

#[async_trait::async_trait]
impl LogOps for RecordingLog {
    async fn await_intent_room(&self, _shard_id: ShardId) {
        let lost = self.lost_in_the_queue.lock().unwrap().take();
        if let Some((nodes, chunk)) = lost {
            nodes.free(1, &chunk).await;
            nodes.free(2, &chunk).await;
        }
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

    fn counts_chunk_references(&self) -> bool {
        true
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        // A delete follows the write of its object.
        let seq = if req.operation == OperationType::Delete {
            2
        } else {
            1
        };
        self.plain_calls.lock().unwrap().push(req);
        Ok(SequenceNumber(seq))
    }

    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.chunk_and_delta_calls.lock().unwrap().push(req);
        self.appended().await;
        Ok(SequenceNumber(1))
    }

    // The gateway now routes through the forward-aware emit (#111), which
    // calls the `_with_forwarding` variants. Production's variants do the
    // same `client_write` as their plain siblings (only the error mapping
    // differs), so the mock records them identically.
    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        // A delete follows the write of its object.
        let seq = if req.operation == OperationType::Delete {
            2
        } else {
            1
        };
        self.plain_calls.lock().unwrap().push(req);
        Ok(SequenceNumber(seq))
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.chunk_and_delta_calls.lock().unwrap().push(req);
        self.appended().await;
        Ok(SequenceNumber(1))
    }

    /// ADR-047: decoupled-ack is THE write path for S3/Native — the
    /// gateway now calls `put_intent_and_fan` instead of the synchronous
    /// `append_chunk_and_delta`. Mirror the bridge's empty-new-chunks
    /// routing rule so dedup-hit writes (empty `new_chunks`) land in
    /// `plain_calls` and fresh-chunk writes land in `chunk_and_delta_calls`
    /// — the same accounting the existing assertions rely on.
    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: kiseki_log::intent::WriteIntent,
    ) -> Result<(), LogError> {
        let req = intent.append;
        if req.new_chunks.is_empty() {
            self.plain_calls.lock().unwrap().push(req.delta);
        } else {
            self.chunk_and_delta_calls.lock().unwrap().push(req);
        }
        self.appended().await;
        Ok(())
    }

    async fn increment_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<(), LogError> {
        self.increment_calls
            .lock()
            .unwrap()
            .push((shard_id, tenant_id, chunk_id));
        Ok(())
    }

    async fn decrement_chunk_refcount(
        &self,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        self.decrement_calls
            .lock()
            .unwrap()
            .push((shard_id, tenant_id, chunk_id));
        // I-C2 follower simulation: the decrement is a Raft
        // `client_write` — on a follower it surfaces the typed
        // forward hint instead of committing.
        if let Some(leader) = *self.decrement_forward_to.lock().unwrap() {
            return Err(LogError::ForwardToLeader {
                shard_id,
                leader_node_id: NodeId(leader),
            });
        }
        // Test default: no tombstone. Specific tests override via a
        // separate field.
        Ok(*self.tombstone_response.lock().unwrap())
    }

    async fn read_deltas(
        &self,
        _req: ReadDeltasRequest,
    ) -> Result<Vec<kiseki_log::delta::Delta>, LogError> {
        Ok(vec![])
    }

    async fn shard_health(&self, _shard_id: ShardId) -> Result<ShardInfo, LogError> {
        Err(LogError::Unavailable)
    }

    /// These tests apply a write from a log of their own, so nothing here is
    /// ever behind.
    async fn read_barrier(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }

    async fn rights_barrier(
        &self,
        _shard_id: ShardId,
        _keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }

    async fn read_index(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }

    async fn set_maintenance(&self, _shard_id: ShardId, _enabled: bool) -> Result<(), LogError> {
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

    fn update_shard_range(&self, _shard_id: ShardId, _range_start: [u8; 32], _range_end: [u8; 32]) {
    }

    fn set_shard_state(&self, _shard_id: ShardId, _state: ShardState) {}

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

fn setup(log: Arc<dyn LogOps + Send + Sync>) -> InMemoryGateway {
    setup_with_placement(log, vec![])
}

fn setup_with_placement(
    log: Arc<dyn LogOps + Send + Sync>,
    placement: Vec<u64>,
) -> InMemoryGateway {
    let n = placement.len();
    setup_with_placement_and_target(log, placement, n)
}

fn setup_with_placement_and_target(
    log: Arc<dyn LogOps + Send + Sync>,
    placement: Vec<u64>,
    target_copies: usize,
) -> InMemoryGateway {
    let compositions = CompositionStore::new().with_log(log);
    compositions.add_namespace(Namespace {
        id: test_namespace(),
        tenant_id: test_tenant(),
        shard_id: test_shard(),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });

    let chunks = ChunkStore::new();
    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    InMemoryGateway::new(compositions, kiseki_chunk::arc_async(chunks), master_key)
        .with_tenant_keys(hydrate::tenant_keys())
        .with_cluster_placement(placement)
        .with_target_copies(target_copies)
}

/// RED test #1: a fresh write (no prior dedup) of a chunk-sized
/// payload must surface as a `ChunkAndDelta` proposal carrying the
/// new chunk's id in `new_chunks`. Today the gateway emits
/// `AppendDelta` so this fails GREEN until step 1 wires the path.
#[tokio::test(flavor = "multi_thread")]
async fn fresh_chunk_write_emits_chunk_and_delta_proposal() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    // Use a payload large enough to force the chunk path (not inline).
    let plaintext = vec![0xABu8; 4096];
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: plaintext,
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write");

    let chunk_calls = log.chunk_and_delta_calls.lock().unwrap();
    let plain_calls = log.plain_calls.lock().unwrap();
    assert_eq!(
        chunk_calls.len(),
        1,
        "fresh chunk write must produce exactly one ChunkAndDelta proposal"
    );
    assert!(
        plain_calls.is_empty(),
        "fresh chunk write must NOT take the plain AppendDelta path"
    );
    let proposal = &chunk_calls[0];
    assert_eq!(
        proposal.new_chunks.len(),
        1,
        "exactly one new chunk should be reported"
    );
    assert_eq!(
        proposal.delta.chunk_refs.len(),
        1,
        "delta must reference the new chunk"
    );
    assert_eq!(
        proposal.delta.chunk_refs[0].chunk_id.0, proposal.new_chunks[0].chunk_id,
        "chunk_refs and new_chunks must agree on the chunk id"
    );
}

/// A write of content this node already has names its chunk in the log too:
/// the row may be another shard's, or missing because the write that stored
/// the chunk failed. The state machine adds a reference to a row that exists.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_write_names_its_chunk_in_the_log() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0xCDu8; 4096];

    // First write: creates chunk + cluster_chunk_state.
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: plaintext.clone(),
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write 1");

    // Second write of the SAME bytes: dedup hit.
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: plaintext,
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write 2");

    let chunk_calls = log.chunk_and_delta_calls.lock().unwrap();
    let plain_calls = log.plain_calls.lock().unwrap();

    assert!(plain_calls.is_empty());
    let chunks: Vec<_> = chunk_calls.iter().map(|c| &c.new_chunks).collect();
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), 1);
    let row = |i: usize| {
        let c = &chunks[i][0];
        (c.chunk_id, c.original_len, c.placement.clone())
    };
    assert_eq!(row(0), row(1), "the same chunk, length and nodes");
}

// === Phase 16b step 2: placement plumbing + decrement on delete ===

/// RED: a gateway configured with a non-empty placement list must
/// surface that placement in the `ChunkAndDelta` proposal so the
/// `cluster_chunk_state[(tenant, chunk_id)]` row records who holds
/// the fragments — required by step 4's repair scrub and the
/// cross-cluster GC fan-out (step 2 follow-up).
#[tokio::test(flavor = "multi_thread")]
async fn fresh_chunk_write_carries_configured_placement() {
    let log = Arc::new(RecordingLog::default());
    let placement = vec![1u64, 2, 3];
    let gw = setup_with_placement(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        placement.clone(),
    );

    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: vec![0xEEu8; 4096],
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write");

    let calls = log.chunk_and_delta_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    let proposal = &calls[0];
    assert_eq!(
        proposal.new_chunks[0].placement, placement,
        "ChunkAndDelta must carry the configured cluster placement"
    );
}

/// A new chunk goes to the nodes there are when it is written, and how many get a piece
/// goes by how many they are.
#[tokio::test(flavor = "multi_thread")]
async fn the_place_of_a_new_chunk_follows_the_nodes() {
    use kiseki_common::cluster_nodes::{ClusterNodes, NodeAddresses};
    let list = |n: u64| (1..=n).map(|id| (id, NodeAddresses::default())).collect();
    let log = Arc::new(RecordingLog::default());
    let nodes = ClusterNodes::new(list(5));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let gw = gw.with_cluster_nodes(nodes.clone());
    let write = |byte: u8| {
        let plain = kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![byte; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        };
        gw.write(plain)
    };
    write(0xC2).await.expect("write");
    nodes.replace(list(6));
    write(0xC3).await.expect("write");
    let calls = log.chunk_and_delta_calls.lock().unwrap();
    let place = |call: usize| &calls[call].new_chunks[0].placement;
    assert_eq!(place(0).len(), 3, "three copies on five nodes");
    assert!(!place(0).contains(&6));
    let mut six = place(1).clone();
    six.sort_unstable();
    assert_eq!(six, [1, 2, 3, 4, 5, 6], "a fragment on each of six");
}

/// Phase 16c step 2: when the cluster has more nodes than the
/// `target_copies` knob allows, the gateway must pick exactly
/// `target_copies` of them (via deterministic CRUSH-style hashing)
/// and put only those in `NewChunkMeta.placement`.
#[tokio::test(flavor = "multi_thread")]
async fn placement_is_capped_at_target_copies_when_cluster_is_larger() {
    let log = Arc::new(RecordingLog::default());
    // 6-node cluster, but Replication-3 ⇒ each chunk lives on 3.
    let gw = setup_with_placement_and_target(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        vec![1, 2, 3, 4, 5, 6],
        3,
    );

    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: vec![0xC1u8; 4096],
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write");

    let calls = log.chunk_and_delta_calls.lock().unwrap();
    let placement = &calls[0].new_chunks[0].placement;
    assert_eq!(
        placement.len(),
        3,
        "6-node cluster + target_copies=3 must yield exactly 3 placement entries; got {placement:?}"
    );
    // All entries must be from the cluster set.
    for n in placement {
        assert!(
            [1u64, 2, 3, 4, 5, 6].contains(n),
            "placement node {n} not in cluster"
        );
    }
}

/// RED: a gateway with an empty placement list (single-node mode)
/// emits `ChunkAndDelta` with empty placement — same as before this
/// step, but pinned now so a future regression doesn't accidentally
/// fill it with bogus values.
#[tokio::test(flavor = "multi_thread")]
async fn single_node_gateway_emits_empty_placement() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data: vec![0x77u8; 4096],
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,

        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    })
    .await
    .expect("write");

    let calls = log.chunk_and_delta_calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(
        calls[0].new_chunks[0].placement.is_empty(),
        "single-node gateway must emit empty placement"
    );
}

/// Delete the object, beside a hydrator that applies the Delete.
async fn delete(log: &RecordingLog, gw: &InMemoryGateway, id: CompositionId) {
    let hydrator = async {
        let delete = loop {
            let last = log.plain_calls.lock().unwrap().last().cloned();
            match last.filter(|d| d.operation == OperationType::Delete) {
                Some(delete) => break delete,
                None => tokio::time::sleep(std::time::Duration::from_millis(2)).await,
            }
        };
        let delete = AppendChunkAndDeltaRequest {
            delta: delete,
            new_chunks: Vec::new(),
            inline_payloads: Vec::new(),
        };
        hydrate::apply_at(gw, delete, 2).await;
    };
    let (deleted, ()) = tokio::join!(
        gw.delete(unidentified(test_tenant()), test_namespace(), id),
        hydrator
    );
    deleted.expect("delete");
}

/// RED: composition delete must emit `decrement_chunk_refcount` for
/// every chunk the composition referenced. This is the cluster-wide
/// counterpart to the local refcount drop the gateway already does;
/// without it `cluster_chunk_state` never tombstones and step 4's
/// scrub has no signal to act on.
#[tokio::test(flavor = "multi_thread")]
async fn composition_delete_emits_decrement_for_each_chunk() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup_with_placement(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        vec![1, 2, 3],
    );

    let resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![0xAAu8; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .expect("write");

    // Sanity check that the write produced exactly one new chunk.
    let chunk_id = log.chunk_and_delta_calls.lock().unwrap()[0].new_chunks[0].chunk_id;

    let write = log.chunk_and_delta_calls.lock().unwrap()[0].clone();
    hydrate::apply(&gw, write).await;
    delete(&log, &gw, resp.composition_id).await;

    let dec_calls = log.decrement_calls.lock().unwrap();
    assert_eq!(
        dec_calls.len(),
        1,
        "composition delete must emit one decrement per referenced chunk"
    );
    let (shard, tenant, cid) = dec_calls[0];
    assert_eq!(shard, test_shard(), "shard id matches the composition");
    assert_eq!(tenant, test_tenant(), "tenant id matches");
    assert_eq!(cid.0, chunk_id, "decrement targets the right chunk");
}

// === Phase 16c step 1: DeleteFragment fan-out on tombstone ===============

/// `AsyncChunkOps` wrapper that records `delete_distributed` calls so
/// the gateway test can assert the tombstone branch was taken.
struct RecordingChunks {
    inner: Arc<dyn AsyncChunkOps>,
    fanout_calls: Mutex<Vec<(ChunkId, OrgId)>>,
    /// Whether the row of a chunk says another place at every look.
    rows_change: bool,
    looks: std::sync::atomic::AtomicU64,
    /// The places it was told, with what it was asked.
    told: Mutex<Vec<(&'static str, Vec<u64>)>>,
}

impl RecordingChunks {
    fn new() -> Arc<Self> {
        Self::with_rows(false)
    }

    fn with_rows(rows_change: bool) -> Arc<Self> {
        Arc::new(Self {
            inner: kiseki_chunk::arc_async(ChunkStore::new()),
            fanout_calls: Mutex::new(Vec::new()),
            rows_change,
            looks: std::sync::atomic::AtomicU64::new(0),
            told: Mutex::default(),
        })
    }
}

#[async_trait::async_trait]
impl AsyncChunkOps for RecordingChunks {
    fn placed_elsewhere(&self, _id: &ChunkId) -> Option<Vec<u64>> {
        let look = 1 + self.looks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.rows_change.then(|| vec![3, 1, 100 + look])
    }
    async fn write_chunk_at(
        &self,
        env: Envelope,
        pool: &str,
        place: &[u64],
    ) -> Result<bool, ChunkError> {
        self.told.lock().unwrap().push(("write", place.to_vec()));
        self.write_chunk(env, pool).await
    }
    async fn is_held_at(&self, id: &ChunkId, place: &[u64]) -> kiseki_chunk::Held {
        self.told.lock().unwrap().push(("held", place.to_vec()));
        self.is_held(id).await
    }
    async fn try_increment_at(
        &self,
        id: &ChunkId,
        place: &[u64],
    ) -> Result<Option<u64>, ChunkError> {
        self.told.lock().unwrap().push(("again", place.to_vec()));
        self.try_increment_if_exists(id).await
    }
    async fn write_chunk(&self, env: Envelope, pool: &str) -> Result<bool, ChunkError> {
        self.inner.write_chunk(env, pool).await
    }
    async fn read_chunk(
        &self,
        id: &ChunkId,
        original_len: Option<u64>,
    ) -> Result<Envelope, ChunkError> {
        self.inner.read_chunk(id, original_len).await
    }
    async fn increment_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.increment_refcount(id).await
    }
    async fn try_increment_if_exists(&self, id: &ChunkId) -> Result<Option<u64>, ChunkError> {
        self.inner.try_increment_if_exists(id).await
    }
    async fn decrement_refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.decrement_refcount(id).await
    }
    async fn set_retention_hold(&self, id: &ChunkId, hold: &str) -> Result<(), ChunkError> {
        self.inner.set_retention_hold(id, hold).await
    }
    async fn release_retention_hold(&self, id: &ChunkId, hold: &str) -> Result<(), ChunkError> {
        self.inner.release_retention_hold(id, hold).await
    }
    async fn gc(&self) -> u64 {
        self.inner.gc().await
    }
    async fn refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.refcount(id).await
    }
    async fn delete_distributed(
        &self,
        chunk_id: &ChunkId,
        tenant_id: OrgId,
    ) -> Result<(), ChunkError> {
        self.fanout_calls
            .lock()
            .unwrap()
            .push((*chunk_id, tenant_id));
        Ok(())
    }
}

fn setup_with_chunks(
    log: Arc<dyn LogOps + Send + Sync>,
    chunks: Arc<dyn AsyncChunkOps>,
    placement: Vec<u64>,
) -> InMemoryGateway {
    let compositions = CompositionStore::new().with_log(log);
    compositions.add_namespace(Namespace {
        id: test_namespace(),
        tenant_id: test_tenant(),
        shard_id: test_shard(),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });

    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    InMemoryGateway::new(compositions, chunks, master_key)
        .with_tenant_keys(hydrate::tenant_keys())
        .with_cluster_placement(placement)
}

/// I-L5: content that was stored before the cluster grew is where its row says.
/// The write that names it again, and the completion, look once: they store it,
/// look whether it is held, and tell the log, all of the same place. The row can
/// have died by then, and takes the place that they say.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_looks_once_where_a_chunk_belongs() {
    let log = Arc::new(RecordingLog::default());
    let chunks = RecordingChunks::with_rows(true);
    let nodes = (1..=6).collect();
    // Without a grace period, every write asks whether its chunks are held.
    let gw = setup_with_chunks(Arc::clone(&log) as _, Arc::clone(&chunks) as _, nodes)
        .with_target_copies(6)
        .with_reclaim_grace(std::time::Duration::ZERO);
    let one_place = |asked: &[&str]| {
        let calls = std::mem::take(&mut *log.chunk_and_delta_calls.lock().unwrap());
        let said: Vec<_> = calls.iter().flat_map(|c| &c.new_chunks).collect();
        assert_eq!(said.len(), 1);
        let told = std::mem::take(&mut *chunks.told.lock().unwrap());
        let mut kinds: Vec<_> = told.iter().map(|t| t.0).collect();
        kinds.dedup();
        assert_eq!(kinds, asked);
        assert_eq!(said[0].placement[..2], [3, 1]);
        let same = told.iter().all(|t| t.1 == said[0].placement);
        assert!(same, "{told:?}, and the row says {:?}", said[0].placement);
    };
    gw.write(put(vec![7; 4096])).await.expect("write");
    one_place(&["again", "write", "held"]);
    gw.write(put(vec![7; 4096])).await.expect("write again");
    one_place(&["again", "held"]);

    let upload = gw
        .start_multipart_internal(unidentified(test_tenant()), test_namespace(), "obj")
        .await;
    let upload = upload.expect("start");
    let part = gw.upload_part_internal(&upload, 1, &[8; 4096]).await;
    part.expect("part");
    chunks.told.lock().unwrap().clear();
    let done = gw.complete_multipart_internal(&upload, Some("obj")).await;
    done.expect("complete");
    one_place(&["held"]);
}

/// I-C2: that one shard's row lost its last reference says nothing about the
/// other shards, and a node's own count nothing about the other nodes. The
/// delete gives up the reference and touches no bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_leaves_the_bytes_to_each_node() {
    let log = Arc::new(RecordingLog::default());
    *log.tombstone_response.lock().unwrap() = true;
    let chunks = RecordingChunks::new();
    let gw = setup_with_chunks(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        Arc::clone(&chunks) as Arc<dyn AsyncChunkOps>,
        vec![1, 2, 3],
    );

    let resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![0xAFu8; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .expect("write");
    let chunk_id = log.chunk_and_delta_calls.lock().unwrap()[0].new_chunks[0].chunk_id;

    let write = log.chunk_and_delta_calls.lock().unwrap()[0].clone();
    hydrate::apply(&gw, write).await;
    delete(&log, &gw, resp.composition_id).await;

    let released = log.decrement_calls.lock().unwrap().clone();
    let expected = (test_shard(), test_tenant(), ChunkId(chunk_id));
    assert_eq!(released, vec![expected]);
    assert!(chunks.fanout_calls.lock().unwrap().is_empty());
    assert_eq!(chunks.refcount(&ChunkId(chunk_id)).await.unwrap(), 1);
}

/// I-C2 regression (chunk-storage.feature:141, bdd.yml run
/// 27310159008): a DELETE landing on a node that does NOT lead the
/// shard used to silently DROP the cluster refcount decrement — the
/// raw `client_write` fails `ForwardToLeader` on a follower and the
/// old `unwrap_or(false)` swallowed it, so the leader's
/// `cluster_chunk_state` refcount never dropped and the chunk never
/// tombstoned. The fix forwards the decrement via the #111
/// `AppendForwarder` exactly like the Delete delta itself; this pins
/// that path end to end: forwarded once, to the hinted leader, with
/// the right ids, and the leader's tombstone signal still drives the
/// `delete_distributed` fan-out.
#[tokio::test(flavor = "multi_thread")]
async fn delete_on_follower_forwards_refcount_decrement_to_leader() {
    let log = Arc::new(RecordingLog::default());
    *log.decrement_forward_to.lock().unwrap() = Some(2);
    let chunks = RecordingChunks::new();
    let forwarder = Arc::new(MockForwarder {
        dec_tombstoned: true,
        ..MockForwarder::default()
    });
    let gw = setup_with_chunks(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        Arc::clone(&chunks) as Arc<dyn AsyncChunkOps>,
        vec![1, 2, 3],
    )
    .with_append_forwarder(Arc::clone(&forwarder) as Arc<dyn AppendForwarder>);

    let resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![0xC1u8; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .expect("write");
    let chunk_id = log.chunk_and_delta_calls.lock().unwrap()[0].new_chunks[0].chunk_id;

    let write = log.chunk_and_delta_calls.lock().unwrap()[0].clone();
    hydrate::apply(&gw, write).await;
    delete(&log, &gw, resp.composition_id).await;

    // The local attempt was made (and refused with the forward hint)...
    assert_eq!(
        log.decrement_calls.lock().unwrap().len(),
        1,
        "local decrement attempted once"
    );
    // ...then forwarded to the hinted leader with the same ids.
    let dec = forwarder.dec_calls.lock().unwrap();
    assert_eq!(
        dec.len(),
        1,
        "follower DELETE must forward the refcount decrement to the leader, \
         not drop it"
    );
    let (leader, shard, tenant, cid) = dec[0];
    assert_eq!(leader, 2, "forwarded to the hinted leader node-2");
    assert_eq!(shard, test_shard());
    assert_eq!(tenant, test_tenant());
    assert_eq!(cid.0, chunk_id, "decrement targets the released chunk");
    // I-C2: the bytes are left to each node's own sweep.
    assert!(chunks.fanout_calls.lock().unwrap().is_empty());
}

/// RED: when the log reports `tombstoned=false` (another composition
/// still references the chunk), the gateway must NOT fan out — that
/// would reclaim a still-live chunk and break I-C2.
#[tokio::test(flavor = "multi_thread")]
async fn non_tombstone_decrement_does_not_fan_out() {
    let log = Arc::new(RecordingLog::default());
    // tombstone_response defaults to false → no fan-out expected.
    let chunks = RecordingChunks::new();
    let gw = setup_with_chunks(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        Arc::clone(&chunks) as Arc<dyn AsyncChunkOps>,
        vec![1, 2, 3],
    );

    let resp = gw
        .write(kiseki_gateway::WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![0xB0u8; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,

            comp_id_override: None,
            tier: None,
            surface: kiseki_gateway::WriteSurface::S3,
            continues: None,
            content_type: None,
        })
        .await
        .expect("write");

    let write = log.chunk_and_delta_calls.lock().unwrap()[0].clone();
    hydrate::apply(&gw, write).await;
    delete(&log, &gw, resp.composition_id).await;

    assert!(
        chunks.fanout_calls.lock().unwrap().is_empty(),
        "non-tombstone decrement must NOT trigger fan-out — would break I-C2",
    );
}

/// GH #107 (scrub side): `complete_multipart` must record each new
/// chunk's REAL plaintext/ciphertext length in `NewChunkMeta.original_len`,
/// never the old `0` punt. That length flows into `cluster_chunk_state`
/// and is the decode length the EC scrub/repair path feeds to
/// `ec::decode` — a `0` there reconstructs the chunk EMPTY and writes a
/// corrupt repaired fragment.
#[tokio::test]
async fn multipart_complete_records_real_original_len_for_scrub() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let upload_id = gw
        .start_multipart_internal(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .expect("start multipart");

    // Two parts, distinct content (both `was_new`, not dedup hits) and
    // distinct sizes — those exact sizes must be the recorded lengths.
    let part1 = vec![0x11u8; 4096];
    let part2 = vec![0x22u8; 5000];
    gw.upload_part_internal(&upload_id, 1, &part1)
        .await
        .expect("upload part 1");
    gw.upload_part_internal(&upload_id, 2, &part2)
        .await
        .expect("upload part 2");

    gw.complete_multipart_internal(&upload_id, Some("obj"))
        .await
        .expect("complete multipart");

    let chunk_calls = log.chunk_and_delta_calls.lock().unwrap();
    assert_eq!(
        chunk_calls.len(),
        1,
        "complete_multipart emits exactly one ChunkAndDelta proposal"
    );
    let lens: Vec<u64> = chunk_calls[0]
        .new_chunks
        .iter()
        .map(|c| c.original_len)
        .collect();
    assert_eq!(lens.len(), 2, "two new parts → two new chunks: {lens:?}");
    assert!(
        !lens.contains(&0),
        "no chunk may carry original_len == 0 (would make scrub decode empty): {lens:?}"
    );
    assert!(
        lens.contains(&4096),
        "part 1's length must be recorded: {lens:?}"
    );
    assert!(
        lens.contains(&5000),
        "part 2's length must be recorded: {lens:?}"
    );
}

// ---------------------------------------------------------------------
// #111: gateway-internal write forwarding to the shard leader.
//
// A log whose forwarding-aware append returns `ForwardToLeader` (this
// node is a follower for the target shard). With a `WriteForwarder`
// wired, the gateway must re-issue the write to the leader and return
// the leader's outcome — instead of surfacing the `ForwardToLeader`
// error. This is what makes distributed-multi-shard writes work for
// S3/NFS (which call `write()`), not just the native proxy path.
// ---------------------------------------------------------------------

/// `LogOps` whose `append_chunk_and_delta_with_forwarding` always reports
/// the shard's leader is `leader`. Other methods are inert.
struct ForwardToLeaderLog {
    shard: ShardId,
    leader: u64,
}

#[async_trait::async_trait]
impl LogOps for ForwardToLeaderLog {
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
        // This stub focuses on the synchronous forward-to-leader path; the
        // test driving it uses a POSIX surface so the gateway skips the
        // decoupled path. If a future test exercises async forwarding it
        // should return the leader hint here too.
        Err(LogError::Unavailable)
    }

    async fn append_delta(&self, _req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(1))
    }
    async fn append_chunk_and_delta(
        &self,
        _req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(1))
    }
    async fn append_chunk_and_delta_with_forwarding(
        &self,
        _req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        Err(LogError::ForwardToLeader {
            shard_id: self.shard,
            leader_node_id: NodeId(self.leader),
        })
    }
    async fn read_barrier(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }
    async fn rights_barrier(
        &self,
        _shard_id: ShardId,
        _keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }
    async fn increment_chunk_refcount(
        &self,
        _s: ShardId,
        _t: OrgId,
        _c: ChunkId,
    ) -> Result<(), LogError> {
        Ok(())
    }
    async fn decrement_chunk_refcount(
        &self,
        _s: ShardId,
        _t: OrgId,
        _c: ChunkId,
    ) -> Result<bool, LogError> {
        Ok(false)
    }
    async fn read_deltas(
        &self,
        _req: ReadDeltasRequest,
    ) -> Result<Vec<kiseki_log::delta::Delta>, LogError> {
        Ok(vec![])
    }
    async fn shard_health(&self, _s: ShardId) -> Result<ShardInfo, LogError> {
        Err(LogError::Unavailable)
    }
    async fn set_maintenance(&self, _s: ShardId, _e: bool) -> Result<(), LogError> {
        Ok(())
    }
    async fn truncate_log(&self, _s: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(0))
    }
    async fn compact_shard(&self, _s: ShardId) -> Result<u64, LogError> {
        Ok(0)
    }
    fn create_shard(&self, _s: ShardId, _t: OrgId, _n: NodeId, _c: ShardConfig) {}
    fn update_shard_range(&self, _s: ShardId, _a: [u8; 32], _b: [u8; 32]) {}
    fn set_shard_state(&self, _s: ShardId, _st: ShardState) {}
    fn set_shard_config(&self, _s: ShardId, _c: ShardConfig) {}
    async fn register_consumer(
        &self,
        _s: ShardId,
        _c: &str,
        _p: SequenceNumber,
    ) -> Result<(), LogError> {
        Ok(())
    }
    async fn advance_watermark(
        &self,
        _s: ShardId,
        _c: &str,
        _p: SequenceNumber,
    ) -> Result<(), LogError> {
        Ok(())
    }
}

/// Records every `forward_append` call and returns a canned sequence.
#[derive(Default)]
struct MockForwarder {
    calls: Mutex<Vec<(u64, usize)>>, // (leader_node, new_chunks count)
    /// I-C2 (#111, delete half): forwarded refcount decrements.
    dec_calls: Mutex<Vec<(u64, ShardId, OrgId, ChunkId)>>,
    /// Canned tombstone signal for forwarded decrements.
    dec_tombstoned: bool,
}

#[async_trait::async_trait]
impl AppendForwarder for MockForwarder {
    async fn forward_append(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.calls
            .lock()
            .unwrap()
            .push((leader_node.0, req.new_chunks.len()));
        Ok(SequenceNumber(42))
    }

    async fn forward_once(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
        _seq: kiseki_log::intent::PerspectiveSeq,
        _under: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<kiseki_log::traits::Placed, LogError> {
        let at = self.forward_append(leader_node, req).await?;
        Ok(kiseki_log::traits::Placed::In(at))
    }

    async fn forward_decrement_chunk_refcount(
        &self,
        leader_node: NodeId,
        shard_id: ShardId,
        tenant_id: OrgId,
        chunk_id: ChunkId,
    ) -> Result<bool, LogError> {
        self.dec_calls
            .lock()
            .unwrap()
            .push((leader_node.0, shard_id, tenant_id, chunk_id));
        Ok(self.dec_tombstoned)
    }
}

/// #111 RED→GREEN: a write that hits a shard this node doesn't lead is
/// transparently re-issued (the built append) to the leader via the
/// wired forwarder, and the gateway returns success — NOT a
/// `ForwardToLeader` error.
#[tokio::test(flavor = "multi_thread")]
async fn write_to_remote_led_shard_forwards_to_leader() {
    let log: Arc<dyn LogOps + Send + Sync> = Arc::new(ForwardToLeaderLog {
        shard: test_shard(),
        leader: 2,
    });
    let compositions = CompositionStore::new().with_log(Arc::clone(&log));
    compositions.add_namespace(Namespace {
        id: test_namespace(),
        tenant_id: test_tenant(),
        shard_id: test_shard(),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = ChunkStore::new();
    let forwarder = Arc::new(MockForwarder::default());
    let gw = InMemoryGateway::new(
        compositions,
        kiseki_chunk::arc_async(chunks),
        SystemMasterKey::new([0x42; 32], KeyEpoch(1)),
    )
    .with_cluster_placement(vec![1, 2])
    .with_target_copies(1)
    .with_append_forwarder(Arc::clone(&forwarder) as Arc<dyn AppendForwarder>);

    let resp = gw
        .write(WriteRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            data: vec![0xABu8; 4096],
            name: Some(uuid::Uuid::new_v4().to_string()),
            conditional: None,
            workflow_ref: None,
            idempotency_key: None,
            comp_id_override: None,
            tier: None,
            // Drive the synchronous forward-to-leader path: POSIX surfaces
            // are NEVER decoupled (ADR-013), so the gateway emits via
            // `emit_chunk_and_delta_forwarding_to` and exercises the
            // `AppendForwarder` we wire above.
            surface: kiseki_gateway::WriteSurface::Nfs,
            continues: None,
            content_type: None,
        })
        .await
        .expect("write must succeed via leader append-forward, not ForwardToLeader error");

    assert_eq!(resp.bytes_written, 4096);
    let calls = forwarder.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "forwarded exactly once");
    assert_eq!(calls[0].0, 2, "forwarded to leader node-2");
    assert_eq!(
        calls[0].1, 1,
        "the write's single new chunk rides the forwarded append"
    );
}

fn put(data: Vec<u8>) -> WriteRequest {
    WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data,
        name: Some(uuid::Uuid::new_v4().to_string()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface: kiseki_gateway::WriteSurface::S3,
        continues: None,
        content_type: None,
    }
}

/// The gateway of node `at`.
fn gateway_of(nodes: &Nodes, at: usize, log: &Arc<RecordingLog>) -> InMemoryGateway {
    let (store, ids) = nodes.store(at);
    setup_with_chunks(Arc::clone(log) as _, store, ids)
}

/// I-L5: a write that lost its chunk quorum and is tried again, at the same
/// node or another, is acknowledged only with its quorum, and the log knows
/// the chunk, so that it can be repaired.
async fn a_retry_gets_its_quorum(nodes: &Nodes, reached: usize, retry_at: usize, fill: u8) {
    let log = Arc::new(RecordingLog::default());
    nodes.only(&[reached]);
    let data = vec![fill; 64 * 1024];
    for at in [0, retry_at] {
        let write = gateway_of(nodes, at, &log).write(put(data.clone())).await;
        let retry_later = matches!(write, Err(GatewayError::ServiceUnavailable(_)));
        assert!(retry_later, "too few nodes have it: {write:?}");
        let sent = log.chunk_and_delta_calls.lock().unwrap().len();
        let sent = sent + log.plain_calls.lock().unwrap().len();
        assert_eq!(sent, 0, "the log refers to a chunk without a quorum");
    }

    nodes.all();
    let retry = gateway_of(nodes, retry_at, &log).write(put(data)).await;
    retry.expect("every node is back");
    let calls = log.chunk_and_delta_calls.lock().unwrap().clone();
    let new = calls.last().map(|c| c.new_chunks.len());
    let plain = log.plain_calls.lock().unwrap().clone();
    let id = match (calls.last(), plain.last()) {
        (Some(call), _) => call.delta.chunk_refs[0].chunk_id,
        (None, Some(call)) => call.chunk_refs[0].chunk_id,
        (None, None) => panic!("no delta"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let holders = nodes.holders(&id).await;
    assert!(holders >= nodes.min_acks, "acknowledged on {holders} nodes");
    assert_eq!(new, Some(1), "the log does not know the chunk");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replicated_write_that_is_tried_again_gets_its_quorum() {
    let nodes = Nodes::new(3, 2, EcStrategy::Replication { copies: 3 });
    a_retry_gets_its_quorum(&nodes, 0, 0, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_erasure_coded_write_that_is_tried_again_elsewhere_gets_its_quorum() {
    let ec = EcStrategy::Ec { data: 4, parity: 2 };
    let nodes = Nodes::new(6, 4, ec);
    // The fragments' places follow from the content.
    for fill in 0..15 {
        let reached = 1 + usize::from(fill) % 5;
        a_retry_gets_its_quorum(&nodes, reached, reached, fill).await;
    }
}

/// Content that enough nodes hold is not sent to them again, also while one
/// of them is away.
#[tokio::test(flavor = "multi_thread")]
async fn a_duplicate_is_not_sent_again() {
    let ec = EcStrategy::Ec { data: 4, parity: 2 };
    let replicas = EcStrategy::Replication { copies: 3 };
    for (n, min_acks, strategy) in [(3, 2, replicas), (6, 4, ec)] {
        let nodes = Nodes::new(n, min_acks, strategy);
        let log = Arc::new(RecordingLog::default());
        let gw = gateway_of(&nodes, 0, &log);
        gw.write(put(vec![7; 64 * 1024])).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let sent = nodes.puts.load(SeqCst);
        let there: Vec<usize> = (0..n - 1).collect();
        for reached in [(0..n).collect(), there] {
            nodes.only(&reached);
            gw.write(put(vec![7; 64 * 1024])).await.unwrap();
        }
        assert_eq!(nodes.puts.load(SeqCst), sent, "{strategy:?}");
    }
}

/// A part of a multipart upload is no exception.
#[tokio::test(flavor = "multi_thread")]
async fn a_part_that_is_tried_again_gets_its_quorum() {
    let nodes = Nodes::new(3, 2, EcStrategy::Replication { copies: 3 });
    let log = Arc::new(RecordingLog::default());
    let gw = gateway_of(&nodes, 0, &log);
    let upload = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    nodes.only(&[0]);
    let first = gw.upload_part(&upload, 1, &[9; 4096]).await;
    let retry_later = matches!(first, Err(GatewayError::ServiceUnavailable(_)));
    assert!(retry_later, "{first:?}");
    nodes.all();
    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    gw.complete_multipart(&upload, None).await.unwrap();
    let calls = log.chunk_and_delta_calls.lock().unwrap().clone();
    assert_eq!(calls.last().map(|c| c.new_chunks.len()), Some(1));
}

/// I-C2: the parts of an upload have no row yet. If their bytes are gone when
/// it completes, there is no object. If too few nodes answer, the client asks
/// again later.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_completes_only_if_its_parts_are_held() {
    let nodes = Nodes::new(3, 2, EcStrategy::Replication { copies: 3 });
    let log = Arc::new(RecordingLog::default());
    let gw = gateway_of(&nodes, 0, &log);
    let upload = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let part = gw.compositions_handle().multipart_parts(&upload.id)[0].chunk_id;

    nodes.only(&[0]);
    let done = gw.complete_multipart(&upload, None).await;
    let later = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
    assert!(later, "{done:?}");

    nodes.all();
    nodes.free(1, &part).await;
    nodes.free(2, &part).await;
    let done = gw.complete_multipart(&upload, None).await;
    let gone = matches!(done, Err(GatewayError::InvalidArgument(_)));
    assert!(gone, "{done:?}");
    assert!(log.chunk_and_delta_calls.lock().unwrap().is_empty());

    gw.upload_part(&upload, 2, &[9; 4096]).await.unwrap();
    gw.complete_multipart(&upload, None).await.unwrap();
}

/// @lemma I-L16 (ADR-047 R3-6), I-L5. A completion that got into the log
/// although it was refused is acknowledged later only while its parts are
/// held. If one is gone, the client is asked for it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_in_the_log_is_acknowledged_only_whole() {
    let nodes = Arc::new(Nodes::new(3, 2, EcStrategy::Replication { copies: 3 }));
    let log = Arc::new(RecordingLog::default());
    let gw = gateway_of(&nodes, 0, &log).with_reclaim_grace(std::time::Duration::ZERO);
    let upload = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let part = gw.compositions_handle().multipart_parts(&upload.id)[0].chunk_id;
    *log.then.lock().unwrap() = Some((Arc::clone(&nodes), Then::Alone));
    gw.complete_multipart(&upload, None).await.unwrap_err();
    let written = log.chunk_and_delta_calls.lock().unwrap()[0].clone();
    hydrate::apply(&gw, written).await;

    let done = gw.complete_multipart(&upload, None).await;
    let later = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
    assert!(later, "{done:?}");
    nodes.all();
    nodes.free(1, &part).await;
    nodes.free(2, &part).await;
    let done = gw.complete_multipart(&upload, None).await;
    let gone = matches!(done, Err(GatewayError::InvalidArgument(_)));
    assert!(gone, "{done:?}");

    *log.then.lock().unwrap() = None;
    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    gw.complete_multipart(&upload, None).await.unwrap();
    assert_eq!(log.chunk_and_delta_calls.lock().unwrap().len(), 2);
}

/// I-C2: nodes keep a chunk for a grace period after they said they have it. A
/// write whose row took longer to get into the log asks them again, and sends
/// its data again if it must: its object can be found already.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_write_is_acknowledged_only_whole() {
    use kiseki_gateway::WriteSurface;
    let replicas = (3, 2, EcStrategy::Replication { copies: 3 });
    let ec = (6, 4, EcStrategy::Ec { data: 4, parity: 2 });
    let cases = [
        // Not slow: nothing is asked.
        (300, replicas, Then::Alone, true),
        (0, replicas, Then::Alone, false),
        (0, replicas, Then::Freed(2), true),
        (0, ec, Then::Freed(3), true),
        // The client, or an NFS buffer, keeps the data.
        (0, replicas, Then::Full, false),
    ];
    for surface in [WriteSurface::S3, WriteSurface::Nfs] {
        for (grace, (n, min_acks, strategy), then, acknowledged) in cases {
            let nodes = Arc::new(Nodes::new(n, min_acks, strategy));
            let log = Arc::new(RecordingLog::default());
            let gw = gateway_of(&nodes, 0, &log)
                .with_reclaim_grace(std::time::Duration::from_secs(grace));
            let write = || {
                let mut w = put(vec![5; 64 * 1024]);
                w.surface = surface;
                gw.write(w)
            };
            write().await.expect("every node has it");
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            *log.then.lock().unwrap() = Some((Arc::clone(&nodes), then));
            let slow = write().await;
            let as_expected = match &slow {
                Ok(_) => acknowledged,
                Err(e) => !acknowledged && matches!(e, GatewayError::ServiceUnavailable(_)),
            };
            assert!(as_expected, "{surface:?} {then:?} {slow:?}");
            let id = {
                let calls = log.chunk_and_delta_calls.lock().unwrap();
                assert_eq!(calls.len(), 2, "both are in the log");
                calls[1].delta.chunk_refs[0].chunk_id
            };
            let holders = nodes.holders(&id).await;
            let whole = holders >= min_acks || !acknowledged;
            assert!(whole, "{strategy:?} {then:?}: on {holders}");
        }
    }
}

/// @lemma I-L5, I-C2. A chunk can be gone again before the write gets to the
/// log. A slow write looks before it tells the log anything, and sends the
/// chunk again. If that does not help either, the log hears nothing of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_write_tells_the_log_only_of_chunks_that_are_held() {
    use kiseki_gateway::WriteSurface;
    for surface in [WriteSurface::S3, WriteSurface::Nfs] {
        // The two peers' first copies, or all that they are sent.
        for (freed, whole) in [(2, true), (100, false)] {
            let nodes = Arc::new(Nodes::new(3, 2, EcStrategy::Replication { copies: 3 }));
            let log = Arc::new(RecordingLog::default());
            let gw = gateway_of(&nodes, 0, &log).with_reclaim_grace(std::time::Duration::ZERO);
            *nodes.freed_soon.lock().unwrap() = freed;
            let mut w = put(vec![5; 64 * 1024]);
            w.surface = surface;
            let done = gw.write(w).await;
            let logged = log.chunk_and_delta_calls.lock().unwrap().len();
            if whole {
                done.unwrap();
                assert_eq!(logged, 1, "{surface:?}");
                // A write does not wait for the last node's answer.
                let sent = async {
                    while nodes.puts.load(SeqCst) < 4 {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                };
                let sent = tokio::time::timeout(std::time::Duration::from_secs(5), sent).await;
                assert!(sent.is_ok(), "{surface:?}: not sent again");
            } else {
                let later = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
                assert!(later, "{surface:?} {done:?}");
                assert_eq!(logged, 0, "{surface:?}: the log names a chunk on one node");
            }
        }
    }
}

/// A multipart upload's data is with the client, who has to ask again.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_completion_asks_again_before_it_is_acknowledged() {
    for then in [Then::Alone, Then::Freed(2)] {
        let nodes = Arc::new(Nodes::new(3, 2, EcStrategy::Replication { copies: 3 }));
        let log = Arc::new(RecordingLog::default());
        let gw = gateway_of(&nodes, 0, &log).with_reclaim_grace(std::time::Duration::ZERO);
        let upload = gw
            .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
            .await
            .unwrap();
        gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        *log.then.lock().unwrap() = Some((Arc::clone(&nodes), then));
        let done = gw.complete_multipart(&upload, None).await;
        let later = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
        assert!(later, "{then:?} {done:?}");
    }
}

/// @lemma I-L5, I-C2. As `a_slow_write_tells_the_log_only_of_chunks_that_are_held`
/// for a completion, which has no data to send again.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_completion_tells_the_log_only_of_parts_that_are_held() {
    let nodes = Arc::new(Nodes::new(3, 2, EcStrategy::Replication { copies: 3 }));
    let log = Arc::new(RecordingLog::default());
    let gw = gateway_of(&nodes, 0, &log).with_reclaim_grace(std::time::Duration::ZERO);
    let upload = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    let part = gw.compositions_handle().multipart_parts(&upload.id)[0].chunk_id;
    *log.lost_in_the_queue.lock().unwrap() = Some((Arc::clone(&nodes), part));
    let done = gw.complete_multipart(&upload, None).await;
    let later = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
    assert!(later, "{done:?}");
    let logged = || log.chunk_and_delta_calls.lock().unwrap().len();
    assert_eq!(logged(), 0, "the log names a part on one node");

    gw.upload_part(&upload, 1, &[9; 4096]).await.unwrap();
    gw.complete_multipart(&upload, None).await.unwrap();
    assert_eq!(logged(), 1);
}

/// A control plane that has everything compressed.
struct Compresses;

#[async_trait::async_trait]
impl kiseki_gateway::mem_gateway::ControlReadIndex for Compresses {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(
        &self,
        _: NamespaceId,
        _: OrgId,
    ) -> kiseki_gateway::mem_gateway::StalenessTerms {
        kiseki_gateway::mem_gateway::StalenessTerms::default()
    }
    async fn compresses(&self, _: NamespaceId, _: OrgId) -> bool {
        true
    }
}

/// I-K14, ADR-044 C1: what the nodes have, the log's row, and what is sent again after a slow
/// write are all the compressed chunk. It is read back as long as it was stored, whole copies
/// and fragments alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_compressed_chunk_is_stored_sent_again_and_read_like_any_other() {
    use kiseki_composition::composition::CompositionOps as _;
    let replicas = (3, 2, EcStrategy::Replication { copies: 3 });
    let ec = (6, 4, EcStrategy::Ec { data: 4, parity: 2 });
    // Its stripes do not come out even: whoever reads must know how long the chunk is.
    let uneven = (5, 4, EcStrategy::Ec { data: 3, parity: 2 });
    let line = b"one line of a log, and the same line again, and again\n";
    for (n, min_acks, strategy) in [replicas, ec, uneven] {
        // How many first copies are freed at once: none, or those of the other nodes.
        for freed in [0, n - 1] {
            let nodes = Arc::new(Nodes::new(n, min_acks, strategy));
            let log = Arc::new(RecordingLog::default());
            let gw = gateway_of(&nodes, 0, &log)
                // No row is there to say where it is, so where it belongs.
                .with_target_copies(n)
                .with_dedup_policy(kiseki_common::tenancy::DedupPolicy::TenantIsolated)
                .with_decrypt_cache_ttl(std::time::Duration::ZERO)
                .with_reclaim_grace(std::time::Duration::ZERO);
            gw.set_control_read_index(Arc::new(Compresses));
            *nodes.freed_soon.lock().unwrap() = freed;
            let data: Vec<u8> = line.iter().copied().cycle().take(300_000).collect();
            let done = gw.write(put(data.clone())).await.unwrap();
            assert_eq!(done.bytes_written, 300_000);

            let (row, named) = {
                let calls = log.chunk_and_delta_calls.lock().unwrap();
                assert_eq!(calls[0].new_chunks.len(), 1);
                let named = calls[0].delta.chunk_refs.clone();
                (calls[0].new_chunks[0].clone(), named)
            };
            // This log applies nothing: what it was told is the object.
            let compositions = gw.compositions_handle();
            let object = compositions.create(test_namespace(), named, 300_000);
            assert!(row.original_len < 30_000, "{}", row.original_len);
            assert_eq!(row.original_len % 4096, 0);
            let mut held = 0;
            for _ in 0..200 {
                held = nodes.holders(&ChunkId(row.chunk_id)).await;
                if held >= min_acks {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert!(held >= min_acks, "{strategy:?}, {freed} freed: on {held}");
            let read = gw.read(kiseki_gateway::ReadRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                composition_id: object.unwrap(),
                offset: 0,
                length: u64::MAX,
                surface: kiseki_gateway::ops::ReadSurface::Object,
            });
            assert_eq!(read.await.unwrap().data, data, "{strategy:?}, {freed}");
        }
    }
}

/// ADR-044 C1: the log's row of a part has the length that is stored. Repair, drains and the
/// re-sealing put fragments together by it, and the row shows it to whoever has the log.
#[tokio::test]
async fn the_row_of_a_compressed_part_has_the_stored_length() {
    let log = Arc::new(RecordingLog::default());
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>)
        .with_dedup_policy(kiseki_common::tenancy::DedupPolicy::TenantIsolated);
    gw.set_control_read_index(Arc::new(Compresses));
    let who = unidentified(test_tenant());
    let upload = gw.start_multipart(who, test_namespace(), "obj").await;
    let upload = upload.unwrap();
    for (n, len) in [(1, 300_000), (2, 5000), (3, 100)] {
        gw.upload_part(&upload, n, &vec![7; len]).await.unwrap();
    }
    gw.complete_multipart(&upload, Some("obj")).await.unwrap();
    let calls = log.chunk_and_delta_calls.lock().unwrap();
    let lens: Vec<u64> = calls[0].new_chunks.iter().map(|c| c.original_len).collect();
    assert_eq!(lens, [4096, 4096, 100]);
}

/// The row of an object has 32 bits for the length of a part. Of a longer one the rest could not
/// be read again, and it is refused before anything is stored.
#[tokio::test]
async fn a_part_of_4_gib_is_refused() {
    let gw = setup(Arc::new(RecordingLog::default()) as Arc<dyn LogOps + Send + Sync>);
    let who = unidentified(test_tenant());
    let upload = gw.start_multipart(who, test_namespace(), "obj").await;
    // Zeros that nobody looks at take no memory.
    let part = vec![0; 1 << 32];
    let refused = gw
        .upload_part(&upload.unwrap(), 1, &part)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, GatewayError::InvalidArgument(_)),
        "{refused}"
    );
}
