#![allow(clippy::unwrap_used, clippy::expect_used)]
//! ADR-047 decoupled-ack — gateway producer wiring.
//!
//! Decoupled-ack is THE write path for async-eligible surfaces (S3, Native) —
//! the capability gate is gone (pre-production). `write_impl` mints a
//! perspective-seq, records the intent on a quorum via `put_intent_and_fan`,
//! and fast-acks. On a `put_intent_and_fan` error the gateway propagates the
//! failure to the client (NO synchronous fallback). POSIX surfaces (NFS, FUSE)
//! are NEVER decoupled — `WriteSurface::is_async_ack_eligible` returns false
//! for them and they take the synchronous emit (ADR-013 close-to-open).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadSurface, WriteRequest, WriteSurface};
use kiseki_log::error::LogError;
use kiseki_log::intent::WriteIntent;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, ReadDeltasRequest,
};

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn test_namespace() -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(200))
}

fn test_shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(1))
}

/// A multi-node-capable log stub: `put_intent_and_fan` is required (no
/// default impl) and `intent_ok` toggles the quorum outcome; both intent
/// calls and the synchronous-emit calls are counted so a test can assert
/// which path ran.
#[derive(Default)]
struct DecoupledSpyLog {
    /// `true` → `put_intent_and_fan` returns Ok (quorum durable);
    /// `false` → returns Err (shortfall) so the gateway surfaces the
    /// failure to the client (no fallback in this build).
    intent_ok: AtomicBool,
    /// How many times `put_intent_and_fan` was invoked.
    intent_calls: AtomicUsize,
    /// Recorded intents (so a test can inspect the minted perspective-seq).
    intents: Mutex<Vec<WriteIntent>>,
    /// How many times the synchronous `append_*` emit was invoked.
    sync_calls: AtomicUsize,
    /// I-V3: the position `read_barrier` reports (the shard leader's tip
    /// once every acked intent is incorporated).
    barrier: AtomicU64,
    /// I-CS2: the tip `read_index` reports, and how often it was asked.
    index: AtomicU64,
    index_calls: AtomicUsize,
    /// I-CS2: per-shard overrides of `index`.
    index_of: Mutex<std::collections::HashMap<ShardId, u64>>,
    /// I-CS2: run once, on the next `read_index` (a delta applied while
    /// the read confirms a shard).
    on_index: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DecoupledSpyLog {
    fn with_intent_ok(ok: bool) -> Self {
        let s = Self::default();
        s.intent_ok.store(ok, Ordering::SeqCst);
        s
    }
}

#[async_trait::async_trait]
impl LogOps for DecoupledSpyLog {
    async fn read_barrier(&self, _shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        Ok(SequenceNumber(self.barrier.load(Ordering::SeqCst)))
    }

    async fn read_index(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        self.index_calls.fetch_add(1, Ordering::SeqCst);
        let hook = self.on_index.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if let Some(i) = self.index_of.lock().unwrap().get(&shard_id) {
            return Ok(SequenceNumber(*i));
        }
        Ok(SequenceNumber(self.index.load(Ordering::SeqCst)))
    }

    async fn put_intent_and_fan(
        &self,
        _shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        self.intent_calls.fetch_add(1, Ordering::SeqCst);
        self.intents.lock().unwrap().push(intent);
        if self.intent_ok.load(Ordering::SeqCst) {
            Ok(())
        } else {
            // Quorum shortfall — the gateway must NOT ack on this; the
            // caller (test) asserts the gateway surfaces the failure
            // instead of falling back to a synchronous emit.
            Err(LogError::Unavailable)
        }
    }

    async fn append_delta(&self, _req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SequenceNumber(1))
    }

    async fn append_delta_with_forwarding(
        &self,
        _req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SequenceNumber(1))
    }

    async fn append_chunk_and_delta(
        &self,
        _req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SequenceNumber(1))
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        _req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        Ok(SequenceNumber(1))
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

/// Build a gateway attached to `log`. Decoupled-ack is THE write path for
/// async-eligible surfaces — no capability flag.
fn setup(log: Arc<dyn LogOps + Send + Sync>) -> InMemoryGateway {
    setup_with_staleness(log, None, Vec::new())
}

fn setup_with_staleness(
    log: Arc<dyn LogOps + Send + Sync>,
    read_staleness_pref_ms: Option<u64>,
    compliance_tags: Vec<kiseki_composition::namespace::ComplianceTag>,
) -> InMemoryGateway {
    let compositions = CompositionStore::new().with_log(log);
    compositions.add_namespace(Namespace {
        id: test_namespace(),
        tenant_id: test_tenant(),
        shard_id: test_shard(),
        read_only: false,
        versioning_enabled: false,
        compliance_tags,
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms,
    });
    let chunks = ChunkStore::new();
    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    InMemoryGateway::new(compositions, kiseki_chunk::arc_async(chunks), master_key)
        .with_node_id(7)
        .with_cluster_placement(vec![1, 2, 3])
        .with_target_copies(3)
}

fn write_req(surface: WriteSurface, data: Vec<u8>) -> WriteRequest {
    WriteRequest {
        tenant_id: test_tenant(),
        namespace_id: test_namespace(),
        data,
        name: Some("obj".to_owned()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        forwarded_from_node: None,
        comp_id_override: None,
        tier: None,
        surface,
        base_composition_id: None,
        base_bytes: 0,
    }
}

/// Surface eligibility — the predicate that selects the decoupled path.
#[test]
fn surface_async_eligibility() {
    assert!(WriteSurface::S3.is_async_ack_eligible());
    assert!(WriteSurface::Native.is_async_ack_eligible());
    assert!(!WriteSurface::Nfs.is_async_ack_eligible());
    assert!(!WriteSurface::Fuse.is_async_ack_eligible());
}

/// S3 with quorum Ok: the gateway fast-acks via `put_intent_and_fan` (no
/// synchronous emit) and the data is read-your-writes readable on the SAME
/// gateway.
#[tokio::test(flavor = "multi_thread")]
async fn s3_decoupled_fast_acks_and_is_read_your_writes() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0xABu8; 4096];
    let resp = gw
        .write(write_req(WriteSurface::S3, plaintext.clone()))
        .await
        .expect("S3 write must fast-ack");

    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        1,
        "S3 write must record exactly one intent"
    );
    assert_eq!(
        log.sync_calls.load(Ordering::SeqCst),
        0,
        "fast-ack must NOT take the synchronous emit path"
    );
    // The minted perspective-seq must carry this node's id (the tie-break).
    let minted_node = {
        let intents = log.intents.lock().unwrap();
        assert_eq!(intents.len(), 1);
        intents[0].perspective_seq.0.node_id
    };
    assert_eq!(minted_node, NodeId(7));

    // Read-your-writes on the same gateway: the composition was created
    // locally before the intent, so the GET resolves without the Raft
    // delta having been incorporated.
    let read = gw
        .read(ReadRequest {
            tenant_id: test_tenant(),
            namespace_id: test_namespace(),
            composition_id: resp.composition_id,
            offset: 0,
            length: plaintext.len() as u64,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("read-your-writes must resolve the locally-created composition");
    assert_eq!(read.data, plaintext, "decoupled write must round-trip");
}

/// I-V3: a POSIX read is answered only once this node's composition store
/// has applied the shard leader's read barrier. An S3 write is fast-acked
/// before it is incorporated, so a POSIX read through this node while the
/// barrier is ahead of the hydrator answers unavailable (NFS: DELAY), never
/// a state that may miss the acked write. An object read is not gated.
#[tokio::test]
async fn posix_read_waits_for_the_leaders_barrier() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let plaintext = vec![0x5Au8; 1024];
    let resp = gw
        .write(write_req(WriteSurface::S3, plaintext.clone()))
        .await
        .expect("S3 write must fast-ack");
    let read = |surface| ReadRequest {
        tenant_id: test_tenant(),
        namespace_id: test_namespace(),
        composition_id: resp.composition_id,
        offset: 0,
        length: plaintext.len() as u64,
        surface,
    };

    // The leader's barrier is ahead of this node's hydrator (nothing applied).
    log.barrier.store(5, Ordering::SeqCst);
    match gw.read(read(ReadSurface::Posix)).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a POSIX read below the barrier must wait, got {other:?}"),
    }
    assert!(
        matches!(
            gw.posix_read_floor(test_namespace()).await,
            Err(GatewayError::ServiceUnavailable(_))
        ),
        "LOOKUP/GETATTR/READDIR's floor must refuse below the barrier"
    );
    let object = gw.read(read(ReadSurface::Object)).await;
    assert!(object.is_ok(), "an object read is not gated: {object:?}");

    // Barrier met: the POSIX read is served.
    log.barrier.store(0, Ordering::SeqCst);
    let posix = gw
        .read(read(ReadSurface::Posix))
        .await
        .expect("a POSIX read at the barrier is served");
    assert_eq!(posix.data, plaintext);
}

/// I-V3 (FUSE escalation): the FUSE client reaches the server over the
/// native tcp-framed transport. Its `_posix` verbs must not be fast-acked
/// (ADR-047 F-3: POSIX never acks ahead of the commit) and must meet the
/// POSIX read floor; the object verbs keep their object semantics.
#[tokio::test(flavor = "multi_thread")]
async fn native_posix_verbs_are_not_fast_acked_and_meet_the_read_floor() {
    use kiseki_gateway::native::tcp_framed::dispatch::dispatch_verb;
    use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
    use kiseki_proto::v1::native as np;

    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let signing = Arc::new(kiseki_gateway::native::SigningKeys::new(
        &SystemMasterKey::new([0x42; 32], KeyEpoch(1)),
        60_000,
    ));
    let server =
        kiseki_gateway::native::ServerImpl::new(Arc::new(gw) as Arc<dyn GatewayOps>, signing);
    let principal = kiseki_gateway::native::tcp_framed::TcpFramedPrincipal::new(
        "",
        kiseki_proto::native_contract::ConnectionId(0),
    );
    let ctrl = |key: u8| np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId {
            value: test_tenant().0.to_string(),
        }),
        idempotency_key: vec![key; 16],
        workflow_ref: String::new(),
        cache_hint: None,
        conditional: None,
        forwarded_from_node: None,
    };
    let ns = || {
        Some(kiseki_proto::v1::NamespaceId {
            value: test_namespace().0.to_string(),
        })
    };
    let put = |name: &str, key: u8| {
        postcard::to_allocvec(&np::PutObjectRequest {
            control: Some(ctrl(key)),
            namespace_id: ns(),
            name: name.to_owned(),
            data: Vec::new(),
        })
        .unwrap()
    };

    // A POSIX put commits before it is acknowledged.
    let (st, meta, _) = dispatch_verb(
        &server,
        &principal,
        "put_object_posix",
        &put("fuse-file", 1),
        b"posix",
    )
    .await;
    assert_eq!(st, WireStatus::Ok, "{}", String::from_utf8_lossy(&meta));
    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        0,
        "a POSIX put was fast-acked"
    );
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 1);
    let comp = postcard::from_bytes::<np::PutObjectResponse>(&meta)
        .unwrap()
        .composition_id;

    // The object verb keeps the fast ack.
    let (st, _, _) =
        dispatch_verb(&server, &principal, "put_object", &put("s3-key", 2), b"obj").await;
    assert_eq!(st, WireStatus::Ok);
    assert_eq!(log.intent_calls.load(Ordering::SeqCst), 1);

    // A POSIX get below the leader's barrier is not served.
    let get = postcard::to_allocvec(&np::GetObjectRequest {
        control: Some(ctrl(3)),
        namespace_id: ns(),
        range_start: 0,
        range_end: 0,
        key: Some(np::get_object_request::Key::CompositionId(comp.unwrap())),
    })
    .unwrap();
    log.barrier.store(9, Ordering::SeqCst);
    let (st, _, _) = dispatch_verb(&server, &principal, "get_object_posix", &get, b"").await;
    assert_ne!(
        st,
        WireStatus::Ok,
        "a POSIX get below the barrier was served"
    );
    log.barrier.store(0, Ordering::SeqCst);
    let (st, _, bulk) = dispatch_verb(&server, &principal, "get_object_posix", &get, b"").await;
    assert_eq!(st, WireStatus::Ok);
    assert_eq!(bulk, b"posix");
}

/// I-CS2: an object read is served only from a store confirmed, within the
/// namespace's effective staleness bound, to cover the shard's log. The
/// verified `is_within_staleness_bound` decides whether to refresh the
/// confirmation (a `ReadIndex` tip, applied here), judged at the latest
/// instant the read can be answered (the check time plus twice the read
/// budget), not at the check.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_read_refreshes_once_its_confirmation_is_older_than_the_bound() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup_with_staleness(
        Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>,
        // Above the floor's answer margin (2 × the 1 s read budget): a bound
        // at or below it refreshes on every read.
        Some(2300),
        Vec::new(),
    );
    let plaintext = vec![0x3Cu8; 512];
    let resp = gw
        .write(write_req(WriteSurface::S3, plaintext.clone()))
        .await
        .expect("S3 write must fast-ack");
    let read = || ReadRequest {
        tenant_id: test_tenant(),
        namespace_id: test_namespace(),
        composition_id: resp.composition_id,
        offset: 0,
        length: plaintext.len() as u64,
        surface: ReadSurface::Object,
    };
    let calls = || log.index_calls.load(Ordering::SeqCst);

    // No confirmation yet: the first read asks the leader.
    assert_eq!(gw.read(read()).await.expect("served").data, plaintext);
    assert_eq!(calls(), 1, "an unconfirmed shard is refreshed");
    // Within the bound: served from the confirmation.
    gw.read(read()).await.expect("served");
    assert_eq!(calls(), 1, "a confirmation within the bound is reused");
    // Older than the bound once the answer margin is counted: refreshed.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    gw.read(read()).await.expect("served");
    assert_eq!(
        calls(),
        2,
        "a confirmation older than the bound is refreshed"
    );
    // The leader's confirmed tip is ahead of this node's store: refused,
    // never served stale.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;
    log.index.store(5, Ordering::SeqCst);
    match gw.read(read()).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a store behind the confirmed tip must not serve, got {other:?}"),
    }
}

/// I-CS2 (re-review N1): a write falls back to the namespace's own shard
/// when the shard map has no entry for it, so a read must confirm that
/// shard too, not only the mapped ones. Here the map names another shard;
/// the namespace's own shard is behind its tip, and the read must not be
/// answered.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_read_confirms_the_namespace_shard_as_well_as_the_mapped_ones() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let mapped = ShardId(uuid::Uuid::from_u128(0x5eed));
    let map = Arc::new(kiseki_control::shard_topology::NamespaceShardMapStore::new());
    map.register_namespace_with_shards(
        &test_namespace().0.to_string(),
        test_tenant(),
        vec![kiseki_control::shard_topology::ShardRange {
            shard_id: mapped,
            range_start: [0; 32],
            range_end: [0xff; 32],
            leader_node: NodeId(1),
            members: vec![NodeId(1)],
        }],
    )
    .expect("register");
    gw.set_shard_map(map);
    log.index_of.lock().unwrap().insert(mapped, 0);
    log.index_of.lock().unwrap().insert(test_shard(), 4);

    match gw
        .lookup_object_by_name(test_tenant(), test_namespace(), "k")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed namespace shard must not answer, got {other:?}"),
    }
    log.index_of.lock().unwrap().insert(test_shard(), 0);
    let found = gw
        .lookup_object_by_name(test_tenant(), test_namespace(), "k")
        .await
        .expect("confirmed on both shards");
    assert_eq!(found, None);
}

/// I-CS2: a namespace the bootstrap shard's confirmation brings in (its
/// first-touch `NamespaceCreate`) is read through its own shards' floor,
/// not reported absent and not answered unconfirmed.
#[tokio::test(flavor = "multi_thread")]
async fn a_namespace_learned_during_the_bootstrap_confirm_meets_its_own_floor() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let late = NamespaceId(uuid::Uuid::from_u128(0x1a7e));
    let own = ShardId(uuid::Uuid::from_u128(0xbeef));
    let comps = gw.compositions_handle();
    *log.on_index.lock().unwrap() = Some(Box::new(move || {
        comps.add_namespace(Namespace {
            id: late,
            tenant_id: test_tenant(),
            shard_id: own,
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
    }));
    log.index_of.lock().unwrap().insert(own, 4);

    match gw.lookup_object_by_name(test_tenant(), late, "k").await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a namespace behind on its own shard must not answer, got {other:?}"),
    }
}

/// A control plane whose confirmed index and applied index the test sets.
#[derive(Default)]
struct SpyControl {
    index: AtomicU64,
    applied: AtomicU64,
}

#[async_trait::async_trait]
impl kiseki_gateway::mem_gateway::ControlReadIndex for SpyControl {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(self.index.load(Ordering::SeqCst))
    }
    fn applied_index(&self) -> u64 {
        self.applied.load(Ordering::SeqCst)
    }
}

/// I-CS2 (adversary review #1): "not found" is an answer too. A namespace
/// this node does not know is reported absent only once the control plane
/// (namespace registry, shard map) and the bootstrap shard (first-touch
/// `NamespaceCreate` deltas) are confirmed within the bound.
#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_namespace_is_absent_only_once_confirmed() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    let unknown = kiseki_common::ids::NamespaceId(uuid::Uuid::from_u128(0xdead));

    // The control-plane leader has committed past what this node applied.
    control.index.store(3, Ordering::SeqCst);
    match gw.lookup_object_by_name(test_tenant(), unknown, "k").await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed registry must not report absence, got {other:?}"),
    }

    // Control plane confirmed, but the bootstrap shard is behind its tip.
    control.applied.store(3, Ordering::SeqCst);
    log.index.store(5, Ordering::SeqCst);
    match gw.lookup_object_by_name(test_tenant(), unknown, "k").await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed bootstrap shard must not report absence, got {other:?}"),
    }

    // Both confirmed: the absence is backed.
    log.index.store(0, Ordering::SeqCst);
    let found = gw
        .lookup_object_by_name(test_tenant(), unknown, "k")
        .await
        .expect("a confirmed absence is answered");
    assert_eq!(found, None);
}

/// S3 with quorum Err: the gateway surfaces the failure to the client.
/// Pre-production — there is NO synchronous fallback. The synchronous
/// emit must NOT be called and the write must fail loud.
#[tokio::test(flavor = "multi_thread")]
async fn s3_propagates_intent_error_no_fallback() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(false));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0xCDu8; 4096];
    let err = gw
        .write(write_req(WriteSurface::S3, plaintext))
        .await
        .expect_err("S3 write MUST fail when put_intent_and_fan errors");
    // Surface the typed error string so a regression of the legacy
    // fallback resurrects loudly.
    let err_str = err.to_string();
    assert!(
        err_str.contains("intent quorum"),
        "error must surface the intent-quorum failure (got: {err_str})",
    );

    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        1,
        "the gateway attempts the intent once"
    );
    assert_eq!(
        log.sync_calls.load(Ordering::SeqCst),
        0,
        "on intent failure the synchronous emit MUST NOT run (no fallback)"
    );
}

/// NFS surface is NEVER decoupled. POSIX close-to-open (ADR-013) requires
/// the synchronous commit. The gateway must NOT call `put_intent_and_fan`
/// and must take the synchronous emit instead.
#[tokio::test(flavor = "multi_thread")]
async fn nfs_surface_never_decoupled() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0xEFu8; 4096];
    gw.write(write_req(WriteSurface::Nfs, plaintext))
        .await
        .expect("NFS write");

    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        0,
        "NFS (POSIX) must NEVER take the decoupled intent path"
    );
    assert_eq!(
        log.sync_calls.load(Ordering::SeqCst),
        1,
        "NFS must take the synchronous emit"
    );
}

/// FUSE surface is NEVER decoupled (same close-to-open contract as NFS).
#[tokio::test(flavor = "multi_thread")]
async fn fuse_surface_never_decoupled() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0x77u8; 4096];
    gw.write(write_req(WriteSurface::Fuse, plaintext))
        .await
        .expect("FUSE write");

    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        0,
        "FUSE (POSIX) must NEVER take the decoupled intent path"
    );
    assert_eq!(
        log.sync_calls.load(Ordering::SeqCst),
        1,
        "FUSE must take the synchronous emit"
    );
}

// --- P4 (#226): volatile composition overlay on the async path ----------

/// Async PUT: the composition row + name binding are created in the
/// volatile overlay only — invisible to raw storage (the hydrator
/// materializes durably later) — yet immediately served on GET-by-id
/// and S3-style name lookup pre-hydration.
#[tokio::test(flavor = "multi_thread")]
async fn s3_volatile_create_served_pre_hydration() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let plaintext = vec![0x5Au8; 4096];
    let resp = gw
        .write(write_req(WriteSurface::S3, plaintext.clone()))
        .await
        .expect("S3 write must fast-ack");

    let comps = gw.compositions_handle();
    // Overlay-only: the raw storage backend (the hydrator's view)
    // must NOT have the row — durable materialization rides the
    // hydrator's Create-delta apply.
    assert!(
        comps
            .with_storage_locked(|s| s.get(resp.composition_id).unwrap())
            .is_none(),
        "async PUT must not write the composition row through to storage",
    );
    assert_eq!(comps.pending_len(), 1, "the row lives in the overlay");

    // GET-by-id pre-hydration.
    let read = gw
        .read(ReadRequest {
            tenant_id: test_tenant(),
            namespace_id: test_namespace(),
            composition_id: resp.composition_id,
            offset: 0,
            length: plaintext.len() as u64,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("GET-by-id must be served from the overlay pre-hydration");
    assert_eq!(read.data, plaintext);

    // S3-style name lookup pre-hydration (lookup_by_name + get both
    // consult the overlay).
    let by_name = gw
        .lookup_object_by_name(test_tenant(), test_namespace(), "obj")
        .await
        .expect("name lookup must not error");
    assert_eq!(
        by_name,
        Some(resp.composition_id),
        "S3 name lookup must resolve the pending binding pre-hydration",
    );
}

/// POSIX surfaces stay durable write-through: an NFS write must land
/// in raw storage immediately and leave the overlay untouched.
#[tokio::test(flavor = "multi_thread")]
async fn nfs_write_stays_durable_write_through() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    let resp = gw
        .write(write_req(WriteSurface::Nfs, vec![0x33u8; 4096]))
        .await
        .expect("NFS write");

    let comps = gw.compositions_handle();
    assert_eq!(
        comps.pending_len(),
        0,
        "POSIX surface must NOT use the volatile overlay"
    );
    assert!(
        comps
            .with_storage_locked(|s| s.get(resp.composition_id).unwrap())
            .is_some(),
        "NFS write must be durable write-through at ack",
    );
}

/// Failed fan: the rollback discards the volatile row + name binding
/// (nothing durable, nothing pending, name unresolvable).
#[tokio::test(flavor = "multi_thread")]
async fn failed_fan_discards_volatile_row() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(false));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);

    gw.write(write_req(WriteSurface::S3, vec![0x44u8; 4096]))
        .await
        .expect_err("write MUST fail when the intent fan errors");

    let comps = gw.compositions_handle();
    assert_eq!(
        comps.pending_len(),
        0,
        "rollback must discard the volatile row from the overlay"
    );
    assert_eq!(
        comps.lookup_by_name(test_namespace(), "obj").unwrap(),
        None,
        "rollback must drop the pending name binding"
    );
    assert_eq!(
        comps.count().unwrap(),
        0,
        "nothing may have been written through to storage"
    );
}
