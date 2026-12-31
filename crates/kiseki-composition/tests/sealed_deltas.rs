#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 4 (I-K3): every delta payload is sealed before it
//! reaches the log, and the hydrator opens it before decoding.
//!
//! The codec here is a test double over the real
//! `kiseki_crypto::delta_payload` (a dev-dependency: composition's
//! production graph has no crypto edge). It lets each test make a
//! tenant's key unavailable or shredded.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::NamespaceSizeBandPools;
use kiseki_composition::sealing::{DeltaCodecError, DeltaPayloadCodec, SealedForwarder, SealedLog};
use kiseki_composition::{
    encode_composition_create_payload, CompositionHydrator, CompositionOps, Namespace,
};
use kiseki_crypto::aead::Aead;
use kiseki_crypto::delta_payload::{open_delta_payload, parse_sealed_delta, seal_delta_payload};
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_log::delta::OperationType;
use kiseki_log::error::LogError;
use kiseki_log::instrumented::InstrumentedLogOps;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::maintenance::InMaintenance;
use kiseki_log::metrics::LogMetrics;
use kiseki_log::raft_shard_store::RaftShardStore;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, AppendForwarder, LogOps, Placed,
    ReadDeltasRequest,
};
use kiseki_log::MemShardStore;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));
const NAME: &str = "board-minutes-confidential.pdf";

#[derive(Default)]
struct TestCodec {
    unavailable: Mutex<HashSet<OrgId>>,
    /// Tenants for which this node has another key.
    wrong: Mutex<HashSet<OrgId>>,
    shredded: Mutex<HashSet<OrgId>>,
}

impl TestCodec {
    fn keys(&self, tenant: OrgId) -> Result<(SystemMasterKey, TenantKek), DeltaCodecError> {
        if self.shredded.lock().unwrap().contains(&tenant) {
            return Err(DeltaCodecError::TenantShredded);
        }
        if self.unavailable.lock().unwrap().contains(&tenant) {
            return Err(DeltaCodecError::KeyUnavailable);
        }
        let wrong = self.wrong.lock().unwrap().contains(&tenant);
        let t = tenant.0.as_bytes()[15] ^ u8::from(wrong);
        Ok((
            SystemMasterKey::new([9; 32], KeyEpoch(1)),
            TenantKek::new([t; 32], KeyEpoch(1)),
        ))
    }
}

#[async_trait::async_trait]
impl DeltaPayloadCodec for TestCodec {
    async fn seal(&self, tenant: OrgId, plaintext: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        let (m, k) = self.keys(tenant)?;
        seal_delta_payload(&Aead::new(), &m, &k, plaintext)
            .map_err(|_| DeltaCodecError::KeyUnavailable)
    }

    async fn open(&self, tenant: OrgId, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        parse_sealed_delta(sealed).map_err(|_| DeltaCodecError::NotSealed)?;
        let (m, k) = self.keys(tenant)?;
        open_delta_payload(&Aead::new(), &m, &k, sealed).map_err(|_| DeltaCodecError::Undecryptable)
    }
}

fn setup() -> (
    Arc<MemShardStore>,
    Arc<TestCodec>,
    SealedLog,
    Arc<CompositionStore>,
) {
    let inner = Arc::new(MemShardStore::new());
    inner.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let codec = Arc::new(TestCodec::default());
    let sealed = SealedLog::new(
        Arc::clone(&inner) as Arc<dyn LogOps>,
        Arc::clone(&codec) as Arc<dyn DeltaPayloadCodec>,
    );
    let store = CompositionStore::new();
    store.add_namespace(Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: SHARD,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    (inner, codec, sealed, Arc::new(store))
}

fn create_req(comp: CompositionId) -> AppendDeltaRequest {
    AppendDeltaRequest {
        shard_id: SHARD,
        tenant_id: TENANT,
        operation: OperationType::Create,
        timestamp: DeltaTimestamp {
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
        },
        hashed_key: [3; 32],
        chunk_refs: vec![],
        payload: encode_composition_create_payload(comp, NS, 100, Some(NAME), &[], None),
        has_inline_data: false,
    }
}

async fn raw_payload(inner: &MemShardStore, seq: u64) -> Vec<u8> {
    inner
        .read_deltas(ReadDeltasRequest {
            shard_id: SHARD,
            from: SequenceNumber(seq),
            to: SequenceNumber(seq),
        })
        .await
        .unwrap()
        .remove(0)
        .payload
        .ciphertext
}

fn hydrator(store: &Arc<CompositionStore>, codec: &Arc<TestCodec>) -> CompositionHydrator {
    CompositionHydrator::new(Arc::clone(store), SHARD)
        .with_codec(Arc::clone(codec) as Arc<dyn DeltaPayloadCodec>)
        .with_name_keys(common::name_key::source())
}

fn last_applied(store: &CompositionStore) -> u64 {
    store.with_storage_locked(|s| s.last_applied_seq(SHARD).unwrap().0)
}

/// I-K3: the log holds only sealed bytes (the file name is not in them),
/// and a hydrator holding the tenant's keys installs the composition.
#[tokio::test]
async fn appends_and_intents_are_sealed_and_hydrate() {
    let (inner, codec, log, store) = setup();
    let (a, b) = (
        CompositionId(uuid::Uuid::new_v4()),
        CompositionId(uuid::Uuid::new_v4()),
    );
    log.append_delta(create_req(a)).await.unwrap();
    log.put_intent_and_fan(
        SHARD,
        WriteIntent {
            perspective_seq: kiseki_log::intent::PerspectiveSeq(HybridLogicalClock {
                physical_ms: 2000,
                logical: 0,
                node_id: NodeId(1),
            }),
            idempotency_key: None,
            append: AppendChunkAndDeltaRequest {
                delta: create_req(b),
                new_chunks: vec![],
                inline_payloads: vec![],
            },
        },
    )
    .await
    .unwrap();

    for seq in [1, 2] {
        let raw = raw_payload(&inner, seq).await;
        assert!(parse_sealed_delta(&raw).is_ok(), "delta {seq} not sealed");
        assert!(
            !raw.windows(NAME.len()).any(|w| w == NAME.as_bytes()),
            "delta {seq} carries the file name in the clear"
        );
    }

    let mut h = hydrator(&store, &codec);
    assert_eq!(h.poll(inner.as_ref()).await, 2);
    assert_eq!(store.get(a).unwrap().size, 100);
    assert_eq!(store.get(b).unwrap().size, 100);
}

/// Fail closed on write: no tenant key, no append.
#[tokio::test]
async fn an_append_without_the_tenant_key_is_refused() {
    let (inner, codec, log, _store) = setup();
    codec.unavailable.lock().unwrap().insert(TENANT);
    let err = log
        .append_delta(create_req(CompositionId(uuid::Uuid::new_v4())))
        .await
        .unwrap_err();
    assert!(
        matches!(err, LogError::TenantKeyUnavailable(t) if t == TENANT),
        "{err:?}"
    );
    codec.unavailable.lock().unwrap().clear();
    codec.shredded.lock().unwrap().insert(TENANT);
    let err = log
        .append_delta(create_req(CompositionId(uuid::Uuid::new_v4())))
        .await
        .unwrap_err();
    assert!(
        matches!(err, LogError::TenantShredded(t) if t == TENANT),
        "{err:?}"
    );
    assert_eq!(
        inner.shard_health(SHARD).await.unwrap().tip.0,
        0,
        "something reached the log"
    );
}

/// No migration: an unsealed payload (written past the decorator) is a
/// permanent skip, never decoded as plaintext.
#[tokio::test]
async fn the_hydrator_refuses_an_unsealed_payload() {
    let (inner, codec, _log, store) = setup();
    let comp = CompositionId(uuid::Uuid::new_v4());
    inner.append_delta(create_req(comp)).await.unwrap();

    let mut h = hydrator(&store, &codec);
    assert_eq!(h.poll(inner.as_ref()).await, 0);
    assert_eq!(
        last_applied(&store),
        1,
        "an undecodable delta is a permanent skip"
    );
    assert!(store.get(comp).is_err(), "an unsealed payload was decoded");
}

/// A tenant key the node cannot get is a stall, never a skip: the
/// delta applies once the key is back (I-CP6, G35c).
#[tokio::test]
async fn an_unavailable_tenant_key_stalls_the_hydrator() {
    let (inner, codec, log, store) = setup();
    let comp = CompositionId(uuid::Uuid::new_v4());
    log.append_delta(create_req(comp)).await.unwrap();

    codec.unavailable.lock().unwrap().insert(TENANT);
    let mut h = hydrator(&store, &codec);
    for _ in 0..3 {
        assert_eq!(h.poll(inner.as_ref()).await, 0);
        assert_eq!(last_applied(&store), 0, "advanced without the key");
    }
    codec.unavailable.lock().unwrap().clear();
    assert_eq!(h.poll(inner.as_ref()).await, 1);
    assert!(store.get(comp).is_ok());
}

/// @lemma I-V2. A node with a wrong key does not pass what it cannot read:
/// other nodes read it, and the write was acknowledged (I-CP6).
#[tokio::test]
async fn an_entry_this_node_cannot_decrypt_stalls_the_hydrator() {
    let (inner, codec, log, store) = setup();
    let comp = CompositionId(uuid::Uuid::new_v4());
    log.append_delta(create_req(comp)).await.unwrap();

    codec.wrong.lock().unwrap().insert(TENANT);
    let mut h = hydrator(&store, &codec);
    for _ in 0..3 {
        assert_eq!(h.poll(inner.as_ref()).await, 0);
        assert_eq!(last_applied(&store), 0, "passed what it cannot read");
    }
    codec.wrong.lock().unwrap().clear();
    assert_eq!(h.poll(inner.as_ref()).await, 1);
    assert!(store.get(comp).is_ok());
}

/// After crypto-shred the tenant's deltas are unreadable by design: a
/// permanent skip, so the shard does not stall forever.
#[tokio::test]
async fn a_shredded_tenants_deltas_are_skipped() {
    let (inner, codec, log, store) = setup();
    let comp = CompositionId(uuid::Uuid::new_v4());
    log.append_delta(create_req(comp)).await.unwrap();

    codec.shredded.lock().unwrap().insert(TENANT);
    let mut h = hydrator(&store, &codec);
    assert_eq!(h.poll(inner.as_ref()).await, 0);
    assert_eq!(last_applied(&store), 1);
    assert!(store.get(comp).is_err());
}

#[derive(Default)]
struct RecordingForwarder {
    forwarded: Mutex<Vec<AppendChunkAndDeltaRequest>>,
    once: Mutex<Vec<PerspectiveSeq>>,
}

#[async_trait::async_trait]
impl AppendForwarder for RecordingForwarder {
    async fn forward_append(
        &self,
        _leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.forwarded.lock().unwrap().push(req);
        Ok(SequenceNumber(1))
    }

    async fn forward_once(
        &self,
        leader_node: NodeId,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        _under: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<Placed, LogError> {
        self.once.lock().unwrap().push(seq);
        let at = self.forward_append(leader_node, req).await?;
        Ok(Placed::In(at))
    }

    async fn forward_decrement_chunk_refcount(
        &self,
        _leader_node: NodeId,
        _shard_id: ShardId,
        _tenant_id: OrgId,
        _chunk_id: kiseki_common::ids::ChunkId,
    ) -> Result<bool, LogError> {
        Ok(false)
    }
}

/// A follower re-issues a write to the shard leader with the request it
/// built, not the one `SealedLog` sealed; the leader's log service
/// stores what it receives. The forwarder seals too, so a forwarded
/// payload reaches the leader sealed.
#[tokio::test]
async fn a_forwarded_append_reaches_the_leader_sealed() {
    let (_inner, codec, _sealed, _store) = setup();
    let recorder = Arc::new(RecordingForwarder::default());
    let fwd = SealedForwarder::new(
        Arc::clone(&recorder) as Arc<dyn AppendForwarder>,
        Arc::clone(&codec) as Arc<dyn DeltaPayloadCodec>,
    );
    let req = create_req(CompositionId(uuid::Uuid::from_u128(7)));
    let plaintext = req.payload.clone();
    fwd.forward_append(
        NodeId(2),
        AppendChunkAndDeltaRequest {
            delta: req,
            new_chunks: vec![],
            inline_payloads: vec![],
        },
    )
    .await
    .unwrap();
    let sent = recorder.forwarded.lock().unwrap().remove(0).delta.payload;
    assert!(
        parse_sealed_delta(&sent).is_ok(),
        "forwarded payload is sealed"
    );
    assert_eq!(codec.open(TENANT, &sent).await.unwrap(), plaintext);

    codec.unavailable.lock().unwrap().insert(TENANT);
    let refused = fwd
        .forward_append(
            NodeId(2),
            AppendChunkAndDeltaRequest {
                delta: create_req(CompositionId(uuid::Uuid::from_u128(8))),
                new_chunks: vec![],
                inline_payloads: vec![],
            },
        )
        .await;
    assert!(matches!(refused, Err(LogError::TenantKeyUnavailable(t)) if t == TENANT));
    assert!(
        recorder.forwarded.lock().unwrap().is_empty(),
        "nothing forwarded unsealed"
    );
}

/// `I-L16`: an append that enters once does so through everything that is
/// before the log on a node. A layer that lost its sequence would let the
/// second send in.
#[tokio::test(flavor = "multi_thread")]
async fn an_append_that_enters_once_keeps_its_sequence_on_its_way() {
    let raft = Arc::new(RaftShardStore::new(1, BTreeMap::new(), None));
    raft.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default(), None);
    raft.initialize_shard_async(SHARD).await.unwrap();
    while raft.shard_leader(SHARD).is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let codec = Arc::new(TestCodec::default());
    let metrics = LogMetrics::register(&prometheus::Registry::new()).unwrap();
    let metered = InstrumentedLogOps::new(Arc::clone(&raft) as _, Arc::new(metrics));
    let sealed = SealedLog::new(Arc::new(metered), Arc::clone(&codec) as _);
    let append = || AppendChunkAndDeltaRequest {
        delta: create_req(CompositionId(uuid::Uuid::from_u128(7))),
        new_chunks: vec![],
        inline_payloads: vec![],
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let seq = PerspectiveSeq(HybridLogicalClock {
        physical_ms: u64::try_from(now.unwrap().as_millis()).unwrap(),
        logical: 0,
        node_id: NodeId(1),
    });
    let first = sealed.append_once(append(), seq, Vec::new()).await.unwrap();
    let again = sealed.append_once(append(), seq, Vec::new()).await.unwrap();
    assert_eq!([first, again], [Placed::In(SequenceNumber(1)); 2]);
    let info = raft.shard_health(SHARD).await.unwrap();
    assert_eq!(info.delta_count, 1);

    let recorder = Arc::new(RecordingForwarder::default());
    let fwd = SealedForwarder::new(Arc::clone(&recorder) as _, codec);
    fwd.forward_once(NodeId(2), append(), seq, Vec::new())
        .await
        .unwrap();
    let sent = recorder.forwarded.lock().unwrap().remove(0).delta.payload;
    assert!(parse_sealed_delta(&sent).is_ok());
    assert_eq!(*recorder.once.lock().unwrap(), [seq]);
    // Its runtimes must not end in async code.
    std::mem::forget(raft);
}

/// `I-O6`, ADR-025 W2: in maintenance a node takes no new write on any way into the log, also while
/// it cannot tell. What a server holds of a file is stored all the same, or nobody could read the
/// file, and what another node forwards to this one was taken there.
#[tokio::test(flavor = "multi_thread")]
async fn maintenance_takes_no_new_write() {
    static RECENT: AtomicBool = AtomicBool::new(true);
    std::env::set_var("KISEKI_MIN_ACKS", "1");
    let dir = tempfile::tempdir().unwrap();
    let kept = Some(dir.path().to_path_buf());
    let raft = Arc::new(RaftShardStore::new(1, BTreeMap::new(), kept));
    raft.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default(), None);
    raft.initialize_shard_async(SHARD).await.unwrap();
    while raft.shard_leader(SHARD).is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let metrics = LogMetrics::register(&prometheus::Registry::new()).unwrap();
    let metered = InstrumentedLogOps::new(Arc::clone(&raft) as _, Arc::new(metrics));
    let sealed = SealedLog::new(Arc::new(metered), Arc::new(TestCodec::default()));
    let mark = sealed.maintenance().expect("the store has one");
    mark.go_by(|| RECENT.load(Ordering::SeqCst));

    let next = AtomicU32::new(0);
    let append = |operation, tenant| {
        let mut delta = create_req(CompositionId(uuid::Uuid::new_v4()));
        (delta.operation, delta.tenant_id) = (operation, tenant);
        AppendChunkAndDeltaRequest {
            delta,
            new_chunks: vec![],
            inline_payloads: vec![],
        }
    };
    let seq = || {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        PerspectiveSeq(HybridLogicalClock {
            physical_ms: u64::try_from(now.unwrap().as_millis()).unwrap(),
            logical: next.fetch_add(1, Ordering::SeqCst),
            node_id: NodeId(1),
        })
    };
    let put = |tenant| {
        let intent = WriteIntent {
            perspective_seq: seq(),
            idempotency_key: None,
            append: append(OperationType::Create, tenant),
        };
        sealed.put_intent_and_fan(SHARD, intent)
    };
    let once = |operation| sealed.append_once(append(operation, TENANT), seq(), Vec::new());
    let set = |all, shards: &[ShardId]| {
        let shards = shards.iter().map(|s| s.0).collect();
        mark.set(InMaintenance { all, shards });
    };
    let begins: [&dyn Fn(); 3] = [
        &|| RECENT.store(false, Ordering::SeqCst),
        &|| set(true, &[]),
        &|| set(false, &[SHARD]),
    ];
    for begin in begins {
        put(TENANT).await.expect("before");
        begin();
        let request = append(OperationType::Create, TENANT);
        let refused = [
            put(TENANT).await,
            once(OperationType::Delete).await.map(|_| ()),
            sealed.append_delta(request.delta.clone()).await.map(|_| ()),
            (sealed
                .append_delta_with_forwarding(request.delta.clone())
                .await)
                .map(|_| ()),
            (sealed.append_chunk_and_delta(request.clone()).await).map(|_| ()),
            (sealed
                .append_chunk_and_delta_with_forwarding(request.clone())
                .await)
                .map(|_| ()),
        ];
        for (way, answer) in refused.iter().enumerate() {
            let is = matches!(answer, Err(LogError::MaintenanceMode(SHARD)));
            assert!(is, "way {way}: {answer:?}");
        }
        once(OperationType::Create)
            .await
            .expect("the next version of a file");
        put(OrgId::CLUSTER).await.expect("the audit log's own");
        raft.append_chunk_and_delta(request)
            .await
            .expect("a forwarded one");
        assert!(!mark.is_any_on_its_way());
        RECENT.store(true, Ordering::SeqCst);
        set(false, &[]);
    }
    set(false, &[ShardId(uuid::Uuid::from_u128(77))]);
    put(TENANT).await.expect("another shard is in maintenance");
    // Its runtimes must not end in async code.
    std::mem::forget((raft, sealed));
}
