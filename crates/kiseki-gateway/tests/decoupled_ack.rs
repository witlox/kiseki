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

#[path = "common/hydrate.rs"]
mod hydrate;
#[path = "common/lists.rs"]
mod lists;

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[path = "common/who.rs"]
mod who;
use kiseki_common::rights::Requester;
use who::unidentified;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::{AsyncChunkOps, ChunkError};
use kiseki_common::ids::{ChunkId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_crypto::envelope::Envelope;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::mem_gateway::StalenessTerms;
use kiseki_gateway::ops::{
    GatewayOps, ReadRequest, ReadSurface, Sends, WriteConditional, WriteRequest, WriteSurface,
};
use kiseki_gateway::tenant_key_cache::{
    InProcessTenantKeys, TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial,
};
use kiseki_log::error::LogError;
use kiseki_log::intent::{PerspectiveSeq, WriteIntent};
use kiseki_log::settled::Settled;
use kiseki_log::shard::{ShardConfig, ShardInfo, ShardState};
use kiseki_log::traits::{
    AppendChunkAndDeltaRequest, AppendDeltaRequest, LogOps, Placed, ReadDeltasRequest,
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
    /// The synchronous appends that carry a composition.
    appended: Mutex<Vec<AppendChunkAndDeltaRequest>>,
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
    /// Runs once, inside the next `read_barrier`: what the barrier waits for.
    on_barrier: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The tenant key every append is refused for, as `SealedLog` refuses
    /// one whose key ran out after the gateway had checked it.
    keyless: AtomicBool,
    /// Run once, while somebody asks what became of a write.
    while_settling: Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
    /// Run once, while the next write is on its way into the log.
    on_commit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The next append gets into the log and its answer is lost.
    lost: AtomicBool,
    /// What of the appends that enter once is in the log.
    settled: Mutex<Settled>,
    /// The next append that enters once has no answer. It gets to the log right
    /// before the one after it, unless that is `dropped`.
    delay: AtomicBool,
    delayed: Mutex<Option<(AppendChunkAndDeltaRequest, PerspectiveSeq)>>,
    dropped: AtomicBool,
    /// Where each append that enters once was sent, and as what.
    sent_as: Mutex<Vec<(ShardId, PerspectiveSeq)>>,
    /// The floor passes the next one before the log judges it.
    overtaken: AtomicBool,
    /// Run once, right before the log judges the next one.
    on_judging: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// The intent quorum never answers.
    hung: AtomicBool,
    /// The shard does not take the next intent's key.
    out_of_range: AtomicBool,
    /// The sequences that nobody will send again.
    given_up: Mutex<Vec<kiseki_log::intent::PerspectiveSeq>>,
    /// `give_up` never returns.
    silent_leader: AtomicBool,
    /// Where synchronous appends go, for a gateway with a hydrator behind it.
    behind: std::sync::OnceLock<Arc<kiseki_log::MemShardStore>>,
    /// What the shards have settled, now and once there is room for an intent.
    settled_ms: AtomicU64,
    settled_after_wait: AtomicU64,
    /// The position by which every intent sent so far is decided on.
    decided: Mutex<Option<u64>>,
    /// But not on this one.
    undecided: Mutex<Option<kiseki_log::intent::PerspectiveSeq>>,
    /// The references given up, if the shards count them.
    released: Mutex<Vec<(ShardId, kiseki_common::ids::ChunkId)>>,
    counts: AtomicBool,
    /// Giving one up never ends.
    releases_hang: AtomicBool,
    /// The small objects another member of the shard has the bytes of.
    elsewhere: Mutex<Vec<(kiseki_common::ids::ChunkId, Vec<u8>)>>,
}

/// A position that no store here comes to.
const FAR: u64 = 1_000_000;

/// Where the spy's log has its `n`th synchronous append. The intents come
/// between them.
fn seq_of(n: usize) -> u64 {
    100 * n as u64
}

impl DecoupledSpyLog {
    fn with_intent_ok(ok: bool) -> Self {
        let s = Self::default();
        s.intent_ok.store(ok, Ordering::SeqCst);
        s
    }

    fn committing(&self) {
        let hook = self.on_commit.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// As the state machine of a shard judges it.
    async fn enter_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
    ) -> Result<Placed, LogError> {
        let tip = match self.behind.get() {
            Some(log) => log.read_index(req.delta.shard_id).await?,
            None => SequenceNumber(seq_of(self.appended.lock().unwrap().len())),
        };
        let before = {
            let mut settled = self.settled.lock().unwrap();
            let before = settled.clone();
            if before.is_below(seq) {
                return Ok(Placed::RuledOut(tip));
            }
            if !settled.enter(seq) {
                return Ok(Placed::In(tip));
            }
            before
        };
        let answer = self.sync_append(req).await;
        if !matches!(answer, Ok(_) | Err(LogError::Unavailable)) {
            *self.settled.lock().unwrap() = before;
        }
        answer.map(Placed::In)
    }

    async fn sync_append(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        let seq = {
            let mut appended = self.appended.lock().unwrap();
            appended.push(req.clone());
            seq_of(appended.len())
        };
        self.sync_calls.fetch_add(1, Ordering::SeqCst);
        self.committing();
        if self.keyless.load(Ordering::SeqCst) {
            return Err(LogError::TenantKeyUnavailable(test_tenant()));
        }
        if let Some(log) = self.behind.get() {
            let appended = log.append_chunk_and_delta(req).await;
            if self.lost.swap(false, Ordering::SeqCst) {
                return Err(LogError::Unavailable);
            }
            return appended;
        }
        Ok(SequenceNumber(seq))
    }
}

#[async_trait::async_trait]
impl LogOps for DecoupledSpyLog {
    fn counts_chunk_references(&self) -> bool {
        self.counts.load(Ordering::SeqCst)
    }

    async fn decrement_chunk_refcount(
        &self,
        shard_id: ShardId,
        _tenant_id: OrgId,
        chunk_id: kiseki_common::ids::ChunkId,
    ) -> Result<bool, LogError> {
        self.released.lock().unwrap().push((shard_id, chunk_id));
        if self.releases_hang.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        Ok(true)
    }

    async fn fetch_inline_payload(
        &self,
        shard_id: ShardId,
        chunk_id: kiseki_common::ids::ChunkId,
        lost: bool,
    ) -> Result<Option<Vec<u8>>, LogError> {
        assert_eq!(shard_id, test_shard());
        assert!(lost, "the row needs the bytes");
        let elsewhere = self.elsewhere.lock().unwrap();
        let found = elsewhere.iter().find(|(id, _)| *id == chunk_id);
        Ok(found.map(|(_, bytes)| bytes.clone()))
    }

    async fn read_barrier(&self, shard_id: ShardId) -> Result<SequenceNumber, LogError> {
        let hook = self.on_barrier.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if let Some(i) = self.index_of.lock().unwrap().get(&shard_id) {
            return Ok(SequenceNumber(*i));
        }
        if let Some(log) = self.behind.get() {
            return log.read_barrier(shard_id).await;
        }
        Ok(SequenceNumber(self.barrier.load(Ordering::SeqCst)))
    }

    /// What it takes to judge a write: as [`Self::read_barrier`], for some names.
    async fn rights_barrier(
        &self,
        shard_id: ShardId,
        keys: &[[u8; 32]],
    ) -> Result<SequenceNumber, LogError> {
        if let Some(log) = self.behind.get() {
            return log.rights_barrier(shard_id, keys).await;
        }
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
        if let Some(log) = self.behind.get() {
            return log.read_index(shard_id).await;
        }
        Ok(SequenceNumber(self.index.load(Ordering::SeqCst)))
    }

    async fn await_intent_room(&self, _shard_id: ShardId) {
        let settled = self.settled_after_wait.load(Ordering::SeqCst);
        self.settled_ms.fetch_max(settled, Ordering::SeqCst);
    }

    fn settled_ms(&self) -> u64 {
        self.settled_ms.load(Ordering::SeqCst)
    }

    async fn settled_at(
        &self,
        shard_id: ShardId,
        seq: kiseki_log::intent::PerspectiveSeq,
    ) -> Result<Option<SequenceNumber>, LogError> {
        assert_eq!(shard_id, test_shard());
        if *self.undecided.lock().unwrap() == Some(seq) {
            return Ok(None);
        }
        let meanwhile = self.while_settling.lock().unwrap().take();
        if let Some(meanwhile) = meanwhile {
            meanwhile.await;
        }
        Ok(self.decided.lock().unwrap().map(SequenceNumber))
    }

    async fn give_up(&self, _shard_id: ShardId, seq: kiseki_log::intent::PerspectiveSeq) {
        self.given_up.lock().unwrap().push(seq);
        if self.silent_leader.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
    }

    async fn put_intent_and_fan(
        &self,
        shard_id: ShardId,
        intent: WriteIntent,
    ) -> Result<(), LogError> {
        self.intent_calls.fetch_add(1, Ordering::SeqCst);
        let key = intent.append.delta.hashed_key;
        self.intents.lock().unwrap().push(intent);
        self.committing();
        if let Some(log) = self.behind.get() {
            let range = log.shard_health(shard_id).await?;
            if !(range.range_start..range.range_end).contains(&key) {
                return Err(LogError::KeyOutOfRange(shard_id));
            }
        }
        if self.out_of_range.swap(false, Ordering::SeqCst) {
            return Err(LogError::KeyOutOfRange(test_shard()));
        }
        if self.hung.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if self.intent_ok.load(Ordering::SeqCst) {
            Ok(())
        } else {
            // Quorum shortfall — the gateway must NOT ack on this; the
            // caller (test) asserts the gateway surfaces the failure
            // instead of falling back to a synchronous emit.
            Err(LogError::Unavailable)
        }
    }

    async fn append_delta(&self, req: AppendDeltaRequest) -> Result<SequenceNumber, LogError> {
        self.sync_append(AppendChunkAndDeltaRequest {
            delta: req,
            new_chunks: Vec::new(),
            inline_payloads: Vec::new(),
        })
        .await
    }

    async fn append_delta_with_forwarding(
        &self,
        req: AppendDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_append(AppendChunkAndDeltaRequest {
            delta: req,
            new_chunks: Vec::new(),
            inline_payloads: Vec::new(),
        })
        .await
    }

    async fn append_chunk_and_delta(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_append(req).await
    }

    async fn append_chunk_and_delta_with_forwarding(
        &self,
        req: AppendChunkAndDeltaRequest,
    ) -> Result<SequenceNumber, LogError> {
        self.sync_append(req).await
    }

    async fn append_once(
        &self,
        req: AppendChunkAndDeltaRequest,
        seq: PerspectiveSeq,
        _under: Vec<kiseki_log::leases::LeaseProof>,
    ) -> Result<Placed, LogError> {
        let sent = (req.delta.shard_id, seq);
        self.sent_as.lock().unwrap().push(sent);
        let before = self.delayed.lock().unwrap().take();
        if let Some((req, seq)) = before.filter(|_| !self.dropped.load(Ordering::SeqCst)) {
            self.enter_once(req, seq).await?;
        }
        if self.overtaken.swap(false, Ordering::SeqCst) {
            self.settled.lock().unwrap().settle(seq);
        }
        let hook = self.on_judging.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.delay.swap(false, Ordering::SeqCst) {
            *self.delayed.lock().unwrap() = Some((req, seq));
            return Err(LogError::Unavailable);
        }
        self.enter_once(req, seq).await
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
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    setup_over(log, chunks, read_staleness_pref_ms, compliance_tags)
}

fn setup_over(
    log: Arc<dyn LogOps + Send + Sync>,
    chunks: Arc<dyn AsyncChunkOps>,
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
    let master_key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    InMemoryGateway::new(compositions, chunks, master_key)
        .with_tenant_keys(hydrate::tenant_keys())
        .with_node_id(7, 1)
        .with_cluster_placement(vec![1, 2, 3])
        .with_target_copies(3)
}

/// The write of `id` enters the log, and the hydrator applies it. Until then
/// no read shows it (I-V2).
async fn incorporated(
    log: &DecoupledSpyLog,
    gw: &InMemoryGateway,
    id: kiseki_common::ids::CompositionId,
) {
    let intents = log.intents.lock().unwrap().clone();
    let mut writes = log.appended.lock().unwrap().clone();
    writes.extend(intents.into_iter().map(|i| i.append));
    let creates = |w: &AppendChunkAndDeltaRequest| {
        kiseki_composition::decode_composition_create_payload(&w.delta.payload)
            .is_some_and(|row| row.0 == id)
    };
    let write = writes.into_iter().rev().find(creates);
    hydrate::apply(gw, write.expect("the log was given this write")).await;
}

/// The hydrator applies what the log was given last.
async fn last_incorporated(log: &DecoupledSpyLog, gw: &InMemoryGateway) {
    let (last, seq) = {
        let appended = log.appended.lock().unwrap();
        (appended.last().unwrap().clone(), seq_of(appended.len()))
    };
    hydrate::apply_at(gw, last, seq).await;
}

/// `call` beside a hydrator that applies what the log is given from now on.
async fn hydrated<T>(
    log: &DecoupledSpyLog,
    gw: &InMemoryGateway,
    call: impl std::future::Future<Output = T>,
) -> T {
    let mut done = log.appended.lock().unwrap().len();
    let hydrator = async {
        loop {
            let next = log.appended.lock().unwrap().get(done).cloned();
            let Some(next) = next else {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                continue;
            };
            done += 1;
            hydrate::apply_at(gw, next, seq_of(done)).await;
        }
    };
    tokio::select! {
        answer = call => answer,
        () = hydrator => unreachable!(),
    }
}

/// A file that is stored over NFS and applied here.
async fn named(
    log: &DecoupledSpyLog,
    gw: &InMemoryGateway,
    name: &str,
    len: usize,
) -> kiseki_common::ids::CompositionId {
    let mut req = write_req(WriteSurface::Nfs, vec![1; len]);
    req.name = Some(name.into());
    let id = gw.write(req).await.unwrap().composition_id;
    incorporated(log, gw, id).await;
    id
}

fn write_req(surface: WriteSurface, data: Vec<u8>) -> WriteRequest {
    WriteRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        data,
        name: Some("obj".to_owned()),
        conditional: None,
        workflow_ref: None,
        idempotency_key: None,
        comp_id_override: None,
        tier: None,
        surface,
        continues: None,
        content_type: None,
    }
}

/// A request key that is used again must not cost a write. The intent store
/// keeps one intent per key, so the second write, which has an id of its own,
/// was acknowledged and never stored.
#[tokio::test]
async fn a_write_whose_request_key_is_used_again_is_kept() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let store = kiseki_log::intent::InMemIntentStore::new();
    for data in ["one", "two"] {
        let mut req = write_req(WriteSurface::Native, data.as_bytes().to_vec());
        req.idempotency_key = Some(vec![7; 16]);
        gw.write(req).await.expect("acknowledged");
        let sent = log.intents.lock().unwrap().last().unwrap().clone();
        let kept = kiseki_log::intent::IntentStore::put(&store, sent).unwrap();
        assert_eq!(kept, kiseki_log::intent::PutOutcome::Recorded, "{data}");
    }
}

/// @lemma I-Acc3. Whether a namespace is there is told to its tenant only, also by
/// a node that has no map of shards, which would say no by itself.
#[tokio::test]
async fn a_rights_barrier_is_for_the_tenants_own_namespaces() {
    let log = Arc::new(kiseki_log::MemShardStore::new());
    let config = ShardConfig::default();
    log.create_shard(test_shard(), test_tenant(), NodeId(1), config);
    let gw = setup(log as Arc<dyn LogOps + Send + Sync>);
    let own = gw.await_rights_barrier(test_tenant(), test_namespace(), "obj");
    own.await.unwrap();
    let foreign = OrgId(uuid::Uuid::from_u128(77));
    let refused = gw.await_rights_barrier(foreign, test_namespace(), "obj");
    let refused = refused.await;
    assert!(
        matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
        "{refused:?}"
    );
}

/// ADR-059 D7: the log takes an intent to be about the name of its key and about
/// no other, so that a write waits only for what is said about its own names. A new
/// version of a file goes by the file's first name, and the file may have another
/// by now: that is no intent, whatever the surface.
#[tokio::test(flavor = "multi_thread")]
async fn an_intent_goes_by_the_name_it_was_sent_to() {
    use kiseki_composition::naming::NameKeySource as _;
    use kiseki_gateway::ops::NextVersion;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let names = hydrate::tenant_keys().name_key(test_tenant()).await;
    let names = names.unwrap();
    let key = |name: &str| names.token(test_namespace(), name).0;
    let last = || {
        let intents = log.intents.lock().unwrap();
        intents.last().unwrap().append.delta.hashed_key
    };

    let put = gw.write(write_req(WriteSurface::S3, vec![1; 4])).await;
    let file = put.unwrap().composition_id;
    assert_eq!(last(), key("obj"));
    incorporated(&log, &gw, file).await;
    let up = gw.start_multipart(unidentified(test_tenant()), test_namespace(), "parts");
    let up = up.await.unwrap();
    gw.upload_part(&up, 1, &[2; 4]).await.unwrap();
    gw.complete_multipart(&up, Some("parts")).await.unwrap();
    assert_eq!(last(), key("parts"));

    let intents = log.intent_calls.load(Ordering::SeqCst);
    for surface in [WriteSurface::S3, WriteSurface::Native, WriteSurface::Nfs] {
        let mut next = write_req(surface, vec![3; 4]);
        next.name = Some("another".into());
        next.continues = Some(NextVersion {
            file,
            from: file,
            sends: Sends::default(),
        });
        let before = log.appended.lock().unwrap().len();
        // What the log makes of it is no matter here.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), gw.write(next)).await;
        let appended = log.appended.lock().unwrap();
        assert!(appended.len() > before, "{surface:?} sent nothing");
        assert_eq!(appended.last().unwrap().delta.hashed_key, key("obj"));
    }
    assert_eq!(log.intent_calls.load(Ordering::SeqCst), intents);
}

/// Surface eligibility — the predicate that selects the decoupled path.
#[test]
fn surface_async_eligibility() {
    assert!(WriteSurface::S3.is_async_ack_eligible());
    assert!(WriteSurface::Native.is_async_ack_eligible());
    assert!(!WriteSurface::Nfs.is_async_ack_eligible());
    assert!(!WriteSurface::Fuse.is_async_ack_eligible());
}

/// @lemma I-V2. The Content-Type of an S3 object is in its Create: a node that
/// did not take the PUT answers with it, too.
#[tokio::test(flavor = "multi_thread")]
async fn a_content_type_is_on_every_node() {
    use kiseki_gateway::s3::{GetObjectRequest, PutObjectRequest, S3Gateway};
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let spy = || Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>;
    let (here, there) = (Arc::new(setup(spy())), Arc::new(setup(spy())));
    for key in ["page", "other"] {
        let s3 = S3Gateway::new(Arc::clone(&here));
        let put = s3.put_object(PutObjectRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            body: Vec::new(),
            content_type: Some("text/html".into()),
            key: Some(key.to_owned()),
            conditional: None,
            workflow_ref: None,
        });
        let id = put.await.unwrap().etag.parse().unwrap();
        let id = kiseki_common::ids::CompositionId(id);
        for gw in [&here, &there] {
            incorporated(&log, gw, id).await;
            let s3 = S3Gateway::new(Arc::clone(gw));
            let get = s3.get_object(GetObjectRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                composition_id: id,
            });
            let content_type = get.await.unwrap().content_type;
            assert_eq!(content_type.as_deref(), Some("text/html"));
        }
    }
}

/// S3 with quorum Ok: the gateway fast-acks via `put_intent_and_fan` (no
/// synchronous emit), and the data is readable once the write is in the log.
#[tokio::test(flavor = "multi_thread")]
async fn s3_decoupled_fast_acks_and_is_readable_once_incorporated() {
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

    incorporated(&log, &gw, resp.composition_id).await;
    let read = gw
        .read(ReadRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            composition_id: resp.composition_id,
            offset: 0,
            length: plaintext.len() as u64,
            surface: kiseki_gateway::ops::ReadSurface::Object,
        })
        .await
        .expect("an incorporated write is readable");
    assert_eq!(read.data, plaintext, "decoupled write must round-trip");
}

/// I-V2: a listing waits for an acknowledged write that is not in the log yet, and
/// then tells what is. It has to do so before its time is up: rights are not judged
/// by what may be too old (ADR-059 D7).
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_does_without_a_write_that_stays_out_of_the_log() {
    use kiseki_common::rights::{AppliesTo, Entry, Rights, Who};
    use kiseki_gateway::ops::{FileRef, Tells};
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let applies_to = AppliesTo {
        itself: true,
        files: true,
        directories: true,
    };
    gw.set_rights_source(lists::Kept::stored(vec![Entry {
        who: Who::Anyone,
        allow: true,
        rights: Rights::ALL,
        applies_to,
    }]));
    let put = |name: &str| {
        let mut req = write_req(WriteSurface::S3, vec![1; 64]);
        req.name = Some(name.into());
        gw.write(req)
    };
    let first = put("first").await.unwrap().composition_id;
    incorporated(&log, &gw, first).await;
    put("second").await.unwrap();
    let who = unidentified(test_tenant());
    let names = gw.list_named(who, test_namespace(), None).await.unwrap();
    let names: Vec<_> = names.into_iter().map(|o| o.key).collect();
    assert_eq!(names, ["first"]);
    let ids = gw.list(who, test_namespace()).await.unwrap();
    assert_eq!(ids, [(first, 64)]);
    // The same for one name.
    put("first").await.unwrap();
    let now = gw.file_now(
        who,
        test_namespace(),
        FileRef::Name("first"),
        ReadSurface::PosixFloorMet,
        Tells::Attributes,
    );
    assert_eq!(now.await.unwrap().unwrap().object, first);
}

/// I-SF5: a node that caught up by a snapshot has an object's row and may not
/// have its bytes yet. A read gets them from another member, through the
/// sealing log that a server's gateway has.
#[tokio::test(flavor = "multi_thread")]
async fn a_read_asks_another_member_for_a_small_objects_bytes() {
    use kiseki_common::inline_store::InlineStore;
    let dir = tempfile::tempdir().unwrap();
    let small = |name: &str| {
        let store = kiseki_chunk::SmallObjectStore::open(&dir.path().join(name)).unwrap();
        Arc::new(store) as Arc<dyn InlineStore>
    };
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let node = || setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let writer = node().with_inline_threshold(4096, small("writer"));
    let sealed = kiseki_composition::sealing::SealedLog::new(
        Arc::clone(&log) as Arc<dyn LogOps>,
        Arc::new(kiseki_gateway::delta_codec::Rev2DeltaCodec::new(
            hydrate::tenant_keys(),
        )),
    );
    let reader = setup(Arc::new(sealed)).with_inline_threshold(4096, small("reader"));

    let req = write_req(WriteSurface::S3, b"few bytes".to_vec());
    let id = writer.write(req).await.unwrap().composition_id;
    incorporated(&log, &reader, id).await;
    let read = || {
        reader.read(ReadRequest {
            who: Requester::unidentified(test_tenant()),
            namespace_id: test_namespace(),
            composition_id: id,
            offset: 0,
            length: 100,
            surface: ReadSurface::Object,
        })
    };
    read().await.expect_err("no member has the bytes");

    let sent = log.intents.lock().unwrap()[0]
        .append
        .inline_payloads
        .clone();
    assert_eq!(sent.len(), 1, "the write is an inline one");
    *log.elsewhere.lock().unwrap() = sent;
    assert_eq!(read().await.unwrap().data, b"few bytes");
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
    incorporated(&log, &gw, resp.composition_id).await;
    let read = |surface| ReadRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        composition_id: resp.composition_id,
        offset: 0,
        length: plaintext.len() as u64,
        surface,
    };

    // The leader's barrier is ahead of this node's hydrator (nothing applied).
    log.barrier.store(FAR, Ordering::SeqCst);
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

/// I-V5: a read that presents a perspective sequence waits for the same
/// barrier, and first for the control plane of now: a stale shard map would
/// have it wait on a shard the write did not go to.
#[tokio::test]
async fn a_presented_sequence_waits_for_the_control_plane_and_the_barrier() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    let floor = || gw.presented_read_floor(test_namespace());
    let refused = |r| matches!(r, Err(GatewayError::ServiceUnavailable(_)));
    assert!(floor().await.is_ok(), "everything is applied");

    log.barrier.store(FAR, Ordering::SeqCst);
    assert!(refused(floor().await), "the shard is behind the barrier");
    log.barrier.store(0, Ordering::SeqCst);
    // Confirmed a moment ago, and that is not enough.
    control.index.store(5, Ordering::SeqCst);
    assert!(refused(floor().await), "the control plane is behind");
    control.applied.store(5, Ordering::SeqCst);
    assert!(floor().await.is_ok());
}

/// An acknowledged delete stays deleted: it waits for the leader's barrier,
/// which puts every write acknowledged before it into the log first. Without
/// that the Delete lands before the write, and the write brings the object
/// back on every node.
#[tokio::test]
async fn a_delete_waits_for_the_writes_before_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let (tenant, ns) = (test_tenant(), test_namespace());
    let put = gw.write(write_req(WriteSurface::S3, vec![1; 64]));
    let object = put.await.unwrap().composition_id;
    incorporated(&log, &gw, object).await;

    log.barrier.store(FAR, Ordering::SeqCst);
    let by_id = gw.delete(unidentified(tenant), ns, object).await;
    assert!(matches!(by_id, Err(GatewayError::ServiceUnavailable(_))));
    let by_name = gw.delete_by_name(unidentified(tenant), ns, "obj").await;
    assert!(matches!(by_name, Err(GatewayError::ServiceUnavailable(_))));
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 0, "no Delete landed");

    log.barrier.store(0, Ordering::SeqCst);
    let deleted = hydrated(
        &log,
        &gw,
        gw.delete_by_name(unidentified(tenant), ns, "obj"),
    );
    assert!(deleted.await.unwrap());
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 1);
}

/// So does a write that goes straight into the log under a name. A PUT of the
/// name that was acknowledged before it lands after it otherwise, and takes
/// the name back: the later write is lost.
#[tokio::test]
async fn a_synchronous_write_of_a_name_waits_for_the_writes_before_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    log.barrier.store(FAR, Ordering::SeqCst);
    for surface in [WriteSurface::Fuse, WriteSurface::Nfs] {
        let refused = gw.write(write_req(surface, vec![1; 64])).await;
        let refused = refused.map(|_| ());
        assert!(
            matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
            "{surface:?}: {refused:?}"
        );
    }
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 0, "nothing landed");
    log.barrier.store(0, Ordering::SeqCst);
    // The PUT may be on a shard that this node has not heard of.
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    control.index.store(3, Ordering::SeqCst);
    let behind = gw.write(write_req(WriteSurface::Fuse, vec![1; 64])).await;
    let behind = behind.map(|_| ());
    assert!(
        matches!(behind, Err(GatewayError::ServiceUnavailable(_))),
        "{behind:?}"
    );
    control.applied.store(3, Ordering::SeqCst);
    let stored = gw.write(write_req(WriteSurface::Fuse, vec![1; 64])).await;
    stored.expect("the barrier is met");
}

/// I-T1: a write waits for the barrier, and with that this node can learn of
/// the namespace that it did not know when the write began. That it is another
/// tenant's is judged then too: the object, its name and its audit trail
/// would be the owner's.
#[tokio::test]
async fn a_namespace_that_arrives_during_a_write_is_still_its_owners() {
    let theirs = NamespaceId(uuid::Uuid::from_u128(0x7E1));
    let owned = |tenant_id| Namespace {
        id: theirs,
        tenant_id,
        shard_id: test_shard(),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    };
    let absent = WriteConditional::IfNoneMatch;
    for (surface, conditional) in [
        (WriteSurface::Fuse, None),
        (WriteSurface::S3, Some(absent)),
        (WriteSurface::S3, None),
    ] {
        for owner in [OrgId(uuid::Uuid::from_u128(0x7E2)), test_tenant()] {
            let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
            let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
            let (learns, namespace) = (Arc::clone(&gw), owned(owner));
            *log.on_barrier.lock().unwrap() = Some(Box::new(move || {
                futures::executor::block_on(learns.add_namespace(namespace));
            }));
            let mut req = write_req(surface, vec![1; 64]);
            req.namespace_id = theirs;
            req.conditional.clone_from(&conditional);
            let answer = hydrated(&log, &gw, gw.write(req)).await.map(|_| ());
            let sent =
                log.sync_calls.load(Ordering::SeqCst) + log.intent_calls.load(Ordering::SeqCst);
            if owner == test_tenant() {
                answer.expect("their own");
                assert_eq!(sent, 1);
            } else {
                assert!(
                    matches!(answer, Err(GatewayError::NamespaceNotFound(_))),
                    "{surface:?}: {answer:?}"
                );
                assert_eq!(sent, 0, "{surface:?}: nothing goes to the log");
            }
        }
    }
}

/// The write a delete follows may be on a shard this node has not heard of
/// (a split, a new namespace). An earlier look at the control plane does not
/// tell: the delete asks again, and is refused while this node is behind.
#[tokio::test]
async fn a_delete_is_not_judged_on_an_older_shard_map() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let (tenant, ns) = (test_tenant(), test_namespace());
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    assert!(!gw
        .delete_by_name(unidentified(tenant), ns, "obj")
        .await
        .unwrap());

    control.index.store(3, Ordering::SeqCst);
    let behind = gw.delete_by_name(unidentified(tenant), ns, "obj").await;
    assert!(
        matches!(behind, Err(GatewayError::ServiceUnavailable(_))),
        "{behind:?}"
    );
    control.applied.store(3, Ordering::SeqCst);
    assert!(!gw
        .delete_by_name(unidentified(tenant), ns, "obj")
        .await
        .unwrap());
}

/// The hydrator can apply a Delete before the gateway that sent it gets to
/// its own store. The object is gone, which is what was asked.
#[tokio::test]
async fn a_delete_the_hydrator_applied_first_succeeds() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let put = gw.write(write_req(WriteSurface::Nfs, vec![1; 64])).await;
    let object = put.unwrap().composition_id;
    incorporated(&log, &gw, object).await;
    let (entering, hydrator) = (Arc::clone(&log), Arc::clone(&gw));
    *log.on_commit.lock().unwrap() = Some(Box::new(move || {
        futures::executor::block_on(last_incorporated(&entering, &hydrator));
    }));
    gw.delete(unidentified(test_tenant()), test_namespace(), object)
        .await
        .expect("deleted");
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 2, "PUT and DELETE");
}

/// I-V5: each presented sequence has the control plane asked after it
/// arrived, even within one millisecond, and those that wait together share
/// one question.
#[tokio::test]
async fn the_control_plane_is_asked_after_each_presented_sequence() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    for asked in 1..=50 {
        gw.presented_read_floor(test_namespace()).await.unwrap();
        assert_eq!(control.asked.load(Ordering::SeqCst), asked);
    }

    control.delay_ms.store(20, Ordering::SeqCst);
    let mut floors = tokio::task::JoinSet::new();
    for _ in 0..200 {
        let gw = Arc::clone(&gw);
        floors.spawn(async move { gw.presented_read_floor(test_namespace()).await });
    }
    while let Some(floor) = floors.join_next().await {
        floor.unwrap().unwrap();
    }
    let asked = control.asked.load(Ordering::SeqCst) - 50;
    assert!(asked <= 5, "200 waiting reads asked {asked} times");
}

/// Seals nothing.
struct NoCodec;

#[async_trait::async_trait]
impl kiseki_composition::sealing::DeltaPayloadCodec for NoCodec {
    async fn seal(&self, _: OrgId, plain: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        Ok(plain.to_vec())
    }

    async fn open(&self, _: OrgId, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        Ok(sealed.to_vec())
    }
}

/// I-L16, ADR-047 R3-4: a sequence that the shards have settled is refused.
/// So a node counts from what they have settled when its clock is behind that,
/// and a write that had to wait gets its sequence after the wait. The server
/// has the log in both wrappers.
#[tokio::test]
async fn a_write_is_sequenced_after_what_is_settled() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let metrics = kiseki_log::metrics::LogMetrics::register(&prometheus::Registry::new());
    let metered = kiseki_log::instrumented::InstrumentedLogOps::new(
        Arc::clone(&log) as Arc<dyn LogOps>,
        Arc::new(metrics.unwrap()),
    );
    let sealed = kiseki_composition::sealing::SealedLog::new(Arc::new(metered), Arc::new(NoCodec));
    let gw = setup(Arc::new(sealed));
    let ahead = gw.perspective_now().unwrap().0.physical_ms + 3_600_000;
    log.settled_after_wait.store(ahead, Ordering::SeqCst);
    gw.write(write_req(WriteSurface::S3, vec![1; 64]))
        .await
        .unwrap();
    let written = log.intents.lock().unwrap()[0].perspective_seq;
    assert!(written.0.physical_ms >= ahead, "{written} of {ahead}");
    // Another node's clock may be as far ahead of what is settled.
    let mut presented = written;
    presented.0.physical_ms += 2_000;
    gw.observe_perspective(presented).unwrap();
}

/// I-V5, ADR-047 §1: a write that presents a sequence is ordered after it,
/// though this node's clock is behind the one that gave it. One further
/// ahead than healthy clocks differ moves nothing.
#[tokio::test]
async fn a_write_is_sequenced_after_the_one_its_client_presents() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let mut presented = gw.perspective_now().unwrap();
    presented.0.physical_ms += 2_000;
    gw.observe_perspective(presented).unwrap();
    gw.write(write_req(WriteSurface::S3, vec![1; 64]))
        .await
        .unwrap();
    let written = log.intents.lock().unwrap()[0].perspective_seq;
    assert!(written > presented, "{written} <= {presented}");

    let mut far = presented;
    far.0.physical_ms += 3_600_000;
    let refused = gw.observe_perspective(far);
    assert!(matches!(refused, Err(GatewayError::ServiceUnavailable(_))));
    assert!(gw.perspective_now().unwrap() < far);
}

/// I-V5: the sequence handed out after a write is not below the write's own.
#[tokio::test]
async fn the_sequence_handed_out_covers_the_write_before_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    gw.write(write_req(WriteSurface::S3, vec![1; 64]))
        .await
        .unwrap();
    let given = gw.perspective_now().unwrap();
    let written = log.intents.lock().unwrap()[0].perspective_seq;
    assert!(given >= written, "{given} < {written}");
}

/// I-V1 (D5), I-V3, I-CS2: the read floor confirms the shards of the
/// namespace the request names, so an object must be answered only through
/// its own namespace. Naming another one, known or unknown, would serve the
/// object from a store that was never confirmed for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_is_not_read_through_a_namespace_it_is_not_in() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let other = NamespaceId(uuid::Uuid::from_u128(201));
    gw.add_namespace(Namespace {
        id: other,
        tenant_id: test_tenant(),
        shard_id: ShardId(uuid::Uuid::from_u128(2)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    })
    .await;
    let unknown = NamespaceId(uuid::Uuid::from_u128(202));
    let resp = gw
        .write(write_req(WriteSurface::S3, vec![0x5A; 1024]))
        .await
        .expect("S3 write must fast-ack");
    incorporated(&log, &gw, resp.composition_id).await;
    let read = |namespace_id, surface| ReadRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id,
        composition_id: resp.composition_id,
        offset: 0,
        length: 1024,
        surface,
    };
    // Its own shard's store is behind; the other namespace's is not.
    log.index_of.lock().unwrap().insert(test_shard(), FAR);
    for surface in [ReadSurface::Object, ReadSurface::Posix] {
        for ns in [other, unknown] {
            let got = gw.read(read(ns, surface)).await;
            assert!(
                got.is_err(),
                "{surface:?}: read through namespace {ns:?}, which does not hold the object"
            );
        }
    }
    // Through its own namespace, once its shard is caught up, it is served.
    log.index_of.lock().unwrap().clear();
    let own = gw.read(read(test_namespace(), ReadSurface::Object)).await;
    assert!(own.is_ok(), "{own:?}");
}

/// I-V1 (D5): a row survives a restart, its namespace's registration need
/// not. With the namespace unknown, no floor can name the shards that hold
/// the object, so nothing found under it is answered: not by id, not by
/// name, not in a listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_whose_namespace_is_not_registered_is_not_served() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let resp = gw
        .write(write_req(WriteSurface::S3, vec![0x5A; 1024]))
        .await
        .expect("S3 write must fast-ack");
    incorporated(&log, &gw, resp.composition_id).await;
    let read = |surface| ReadRequest {
        who: Requester::unidentified(test_tenant()),
        namespace_id: test_namespace(),
        composition_id: resp.composition_id,
        offset: 0,
        length: 1024,
        surface,
    };
    let ns = gw
        .compositions_handle()
        .remove_namespace(test_namespace())
        .expect("registered");
    for surface in [ReadSurface::Object, ReadSurface::Posix] {
        match gw.read(read(surface)).await {
            Err(GatewayError::ServiceUnavailable(_)) => {}
            other => panic!("{surface:?}: served with its namespace unknown: {other:?}"),
        }
    }
    match gw
        .lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "obj")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a name was answered with its namespace unknown: {other:?}"),
    }
    match gw
        .list_named(unidentified(test_tenant()), test_namespace(), None)
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a listing was answered with its namespace unknown: {other:?}"),
    }
    match gw.list(unidentified(test_tenant()), test_namespace()).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("ids were listed with their namespace unknown: {other:?}"),
    }
    match gw
        .delete(
            unidentified(test_tenant()),
            test_namespace(),
            resp.composition_id,
        )
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a delete ran with its namespace unknown: {other:?}"),
    }
    assert!(
        matches!(
            gw.posix_read_floor(test_namespace()).await,
            Err(GatewayError::ServiceUnavailable(_))
        ),
        "the POSIX floor of an unknown namespace is not met"
    );
    // Registered again, it is served.
    gw.add_namespace(ns).await;
    for surface in [ReadSurface::Object, ReadSurface::Posix] {
        gw.read(read(surface)).await.expect("served");
    }
}

/// I-CS2: a delete reports absence and acts on what it finds, so it meets
/// the floor of the namespace it names, and removes only an object of that
/// namespace.
#[tokio::test(flavor = "multi_thread")]
async fn a_delete_meets_the_floor_and_stays_in_its_namespace() {
    use kiseki_composition::CompositionOps;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let other = NamespaceId(uuid::Uuid::from_u128(201));
    gw.add_namespace(Namespace {
        id: other,
        tenant_id: test_tenant(),
        shard_id: ShardId(uuid::Uuid::from_u128(2)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    })
    .await;
    let id = gw
        .write(write_req(WriteSurface::S3, vec![1; 64]))
        .await
        .expect("S3 write must fast-ack")
        .composition_id;
    incorporated(&log, &gw, id).await;
    log.barrier.store(FAR, Ordering::SeqCst);
    let absent = kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(9));
    for target in [id, absent] {
        match gw
            .delete(unidentified(test_tenant()), test_namespace(), target)
            .await
        {
            Err(GatewayError::ServiceUnavailable(_)) => {}
            got => panic!("a delete was judged on a store behind the log: {got:?}"),
        }
    }
    log.barrier.store(0, Ordering::SeqCst);
    let got = gw.delete(unidentified(test_tenant()), other, id).await;
    assert!(
        matches!(&got, Err(e) if e.to_string().contains("not found")),
        "a delete through another namespace must answer as missing: {got:?}"
    );
    assert!(gw.compositions_handle().get(id).is_ok(), "it was deleted");
    hydrated(
        &log,
        &gw,
        gw.delete(unidentified(test_tenant()), test_namespace(), id),
    )
    .await
    .expect("deleted through its own namespace");
    assert!(gw.compositions_handle().get(id).is_err());
}

/// I-CS2: NFS meets the POSIX floor first, but its attributes, lookups and
/// listings then come from calls with the object floor, which also needs
/// the control plane. When that cannot be confirmed NFS must pass the
/// refusal on: not size 0, not "no such file", not a shorter listing.
#[tokio::test(flavor = "multi_thread")]
async fn nfs_passes_on_a_refusal_it_meets_after_its_own_floor() {
    use kiseki_gateway::nfs::NfsGateway;
    use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
    use kiseki_gateway::nfs_ops::NfsContext;
    use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let id = gw
        .write(write_req(WriteSurface::S3, vec![1; 64]))
        .await
        .expect("S3 write must fast-ack")
        .composition_id;
    incorporated(&log, &gw, id).await;
    let control = Arc::new(SpyControl::default());
    control.index.store(5, Ordering::SeqCst);
    gw.set_control_read_index(Arc::clone(&control) as _);
    let ctx = NfsContext::new(
        NfsGateway::new(Arc::clone(&gw)),
        Requester::unidentified(test_tenant()),
        test_namespace(),
    );
    // NFS's own floor confirms the control plane too, so it refuses before
    // an op of the same request changes anything.
    match ctx.posix_read_floor().await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        got => panic!("the POSIX floor was met without the control plane: {got:?}"),
    }
    let fh = kiseki_gateway::nfs_ops::file_handle(id);
    // SETATTR (2) is asked again. PATHCONF (20) has something to say without
    // the attributes, and leaves them out.
    let reply = |procedure: u32| {
        let mut call = XdrWriter::new();
        for word in [7, 0, 2, 100_003, 3, procedure, 0, 0, 0, 0] {
            call.write_u32(word); // xid, CALL, RPC v2, NFS v3, no auth
        }
        call.write_opaque(&fh);
        if procedure == 2 {
            (0..7).for_each(|_| call.write_u32(0)); // sattr3: set nothing
        }
        let call = call.into_bytes();
        let header = RpcCallHeader::decode(&mut XdrReader::new(&call)).expect("header");
        let ctx = &ctx;
        async move {
            let reply = handle_nfs3_first_message(&header, &call, ctx).await;
            let words = reply.chunks(4).skip(6);
            words
                .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(reply(2).await, [10_008, 0, 0], "status, then wcc_data");
    assert_eq!(reply(20).await, [0, 0, 1, 255, 1, 0, 0, 1]);
    match ctx.getattr(&fh).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        got => panic!("GETATTR answered without a confirmation: {got:?}"),
    }
    for name in ["obj", "nosuchfile"] {
        match ctx.lookup_by_name(name).await {
            Err(GatewayError::ServiceUnavailable(_)) => {}
            got => panic!("LOOKUP {name} answered without a confirmation: {got:?}"),
        }
    }
    match ctx.readdir(&ctx.handles.pseudo_root_handle()).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        got => panic!(
            "READDIR answered without a confirmation: {:?}",
            got.map(|e| e.len())
        ),
    }
    control.applied.store(5, Ordering::SeqCst);
    assert_eq!(ctx.getattr(&fh).await.expect("confirmed").size, 64);
    assert_eq!(reply(2).await[0], 0, "SETATTR once confirmed");
    let (_, attrs) = ctx.lookup_by_name("obj").await.unwrap().expect("found");
    assert_eq!(attrs.size, 64);
    assert_eq!(
        ctx.readdir(&ctx.handles.pseudo_root_handle())
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(ctx.lookup_by_name("nosuchfile").await.unwrap().is_none());
}

/// I-CS2: a mount that asks whether what it keeps is still the newest may be told something
/// old, and no older than an object read.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_is_not_told_of_a_version_by_a_store_behind_the_log() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let put = gw.write(write_req(WriteSurface::S3, vec![1; 64])).await;
    incorporated(
        &log,
        &gw,
        put.expect("S3 write must fast-ack").composition_id,
    )
    .await;
    let who = Requester::unidentified(test_tenant());
    log.index.store(FAR, Ordering::SeqCst);
    match gw.object_namespace(&who, test_namespace()).await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        got => panic!("answered on a store behind the log: {got:?}"),
    }
    log.index.store(0, Ordering::SeqCst);
    let up_to_date = gw.object_namespace(&who, test_namespace()).await;
    up_to_date.expect("it has what the log has");
}

/// I-V3: REMOVE says whether a file exists. On a store behind the log it
/// must ask the client to retry, never answer "no such file" or "removed".
#[tokio::test(flavor = "multi_thread")]
async fn an_nfs_remove_on_a_store_behind_the_log_is_not_answered() {
    use kiseki_gateway::nfs::NfsGateway;
    use kiseki_gateway::nfs3_server::handle_nfs3_first_message;
    use kiseki_gateway::nfs_ops::NfsContext;
    use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let put = gw.write(write_req(WriteSurface::S3, vec![1; 64])).await;
    incorporated(
        &log,
        &gw,
        put.expect("S3 write must fast-ack").composition_id,
    )
    .await;
    let ctx = NfsContext::new(
        NfsGateway::new(Arc::clone(&gw)),
        Requester::unidentified(test_tenant()),
        test_namespace(),
    );
    log.index.store(FAR, Ordering::SeqCst);
    for name in ["obj", "nosuchfile"] {
        match ctx.remove_file(name).await {
            Err(GatewayError::ServiceUnavailable(_)) => {}
            got => panic!("REMOVE {name} was answered on a store behind the log: {got:?}"),
        }
    }
    // On the wire (RFC 1813 §3.3.12): JUKEBOX, then an empty wcc_data.
    log.barrier.store(FAR, Ordering::SeqCst);
    let mut call = XdrWriter::new();
    for word in [7, 0, 2, 100_003, 3, 12, 0, 0, 0, 0] {
        call.write_u32(word); // xid, CALL, RPC v2, NFS v3 REMOVE, no auth
    }
    call.write_opaque(&ctx.handles.root_handle());
    call.write_string("obj");
    let call = call.into_bytes();
    let header = RpcCallHeader::decode(&mut XdrReader::new(&call)).expect("header");
    let reply = handle_nfs3_first_message(&header, &call, &ctx).await;
    let words: Vec<u32> = reply
        .chunks(4)
        .map(|w| u32::from_be_bytes(w.try_into().unwrap()))
        .collect();
    assert_eq!(words[6..], [10_008, 0, 0], "status, then wcc_data");
    log.barrier.store(0, Ordering::SeqCst);
    log.index.store(0, Ordering::SeqCst);
    // It is removed through the log, and not answered before it is applied.
    let wait = std::time::Duration::from_millis(100);
    let answer = tokio::time::timeout(wait, ctx.remove_file("obj")).await;
    assert!(answer.is_err(), "{answer:?}");
    last_incorporated(&log, &gw).await;
    ctx.remove_file("obj").await.expect("removed");
}

/// I-V1 (D5): a conditional write reads the name index to judge its
/// condition, so it meets the shard leader's barrier first. A store behind
/// the log (after losing it, or halted) would find no name and let
/// `If-None-Match: *` replace an object that exists.
#[tokio::test(flavor = "multi_thread")]
async fn a_conditional_write_is_not_judged_on_a_store_behind_the_log() {
    use kiseki_gateway::ops::WriteConditional;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let conditional = |cond| WriteRequest {
        conditional: Some(cond),
        ..write_req(WriteSurface::S3, vec![1; 64])
    };
    log.barrier.store(FAR, Ordering::SeqCst);
    for cond in [
        WriteConditional::IfNoneMatch,
        WriteConditional::IfMatch(kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(9))),
    ] {
        match gw.write(conditional(cond)).await {
            Err(GatewayError::ServiceUnavailable(_)) => {}
            other => panic!("a condition was judged on a store below the barrier: {other:?}"),
        }
    }
    assert_eq!(
        log.intent_calls.load(Ordering::SeqCst),
        0,
        "a refused write reached the log"
    );
    // A bucket confirmed unknown is reported as such, as one of another tenant is.
    log.barrier.store(0, Ordering::SeqCst);
    let unknown = NamespaceId(uuid::Uuid::from_u128(202));
    let mut answers = Vec::new();
    for theirs in [false, true] {
        if theirs {
            let namespace = Namespace {
                id: unknown,
                tenant_id: OrgId(uuid::Uuid::from_u128(0x7E2)),
                shard_id: test_shard(),
                read_only: false,
                versioning_enabled: false,
                compliance_tags: Vec::new(),
                tier_policy: Vec::new(),
                size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
                read_staleness_pref_ms: None,
            };
            gw.add_namespace(namespace).await;
        }
        for (surface, conditional) in [
            (WriteSurface::S3, Some(WriteConditional::IfNoneMatch)),
            (WriteSurface::S3, None),
            (WriteSurface::Native, None),
        ] {
            let write = WriteRequest {
                namespace_id: unknown,
                conditional,
                ..write_req(surface, vec![1; 64])
            };
            match gw.write(write).await {
                Err(GatewayError::NamespaceNotFound(told)) => answers.push(told),
                other => panic!("{surface:?}: {other:?}"),
            }
        }
    }
    assert!(
        answers.iter().all(|told| *told == answers[0]),
        "{answers:?}"
    );
    log.barrier.store(FAR, Ordering::SeqCst);
    // I-Acc3: whether it may be made is judged on what was acknowledged before it.
    let put = gw.write(write_req(WriteSurface::S3, vec![2; 64])).await;
    assert!(matches!(put, Err(GatewayError::ServiceUnavailable(_))));
    assert_eq!(log.intent_calls.load(Ordering::SeqCst), 0);
    // At the barrier the condition is judged on what is there.
    log.barrier.store(0, Ordering::SeqCst);
    let put = gw.write(write_req(WriteSurface::S3, vec![2; 64])).await;
    incorporated(&log, &gw, put.unwrap().composition_id).await;
    match gw.write(conditional(WriteConditional::IfNoneMatch)).await {
        Err(GatewayError::PreconditionFailed(_)) => {}
        other => panic!("the name exists, so If-None-Match must fail: {other:?}"),
    }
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
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let signing = Arc::new(kiseki_gateway::native::SigningKeys::new(
        &SystemMasterKey::new([0x42; 32], KeyEpoch(1)),
        60_000,
    ));
    let server =
        kiseki_gateway::native::ServerImpl::new(Arc::clone(&gw) as Arc<dyn GatewayOps>, signing);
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
    let id = comp.as_ref().unwrap().value.parse().unwrap();
    incorporated(&log, &gw, kiseki_common::ids::CompositionId(id)).await;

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
    log.barrier.store(FAR, Ordering::SeqCst);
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
    incorporated(&log, &gw, resp.composition_id).await;
    let read = || ReadRequest {
        who: Requester::unidentified(test_tenant()),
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
    log.index.store(FAR, Ordering::SeqCst);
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
    gw.set_shard_map(map, None);
    log.index_of.lock().unwrap().insert(mapped, 0);
    log.index_of.lock().unwrap().insert(test_shard(), FAR);

    match gw
        .lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "k")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed namespace shard must not answer, got {other:?}"),
    }
    log.index_of.lock().unwrap().insert(test_shard(), 0);
    let found = gw
        .lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "k")
        .await
        .expect("confirmed on both shards");
    assert_eq!(found, None);
}

/// I-CS2, I-L14: what was confirmed of a shard before it took the keys of
/// another one says nothing about those.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmation_from_before_a_merge_does_not_serve_the_keys_it_brought() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let [lower, upper] = [0x5eed, 0x5eee].map(|n| ShardId(uuid::Uuid::from_u128(n)));
    let shard = |shard_id, start: u8, end: u8| kiseki_control::shard_topology::ShardRange {
        shard_id,
        range_start: [start; 32],
        range_end: [end; 32],
        leader_node: NodeId(1),
        members: vec![NodeId(1)],
    };
    let map = Arc::new(kiseki_control::shard_topology::NamespaceShardMapStore::new());
    let shards = vec![shard(lower, 0, 0x80), shard(upper, 0x80, 0xff)];
    let ns = test_namespace().0.to_string();
    map.register_namespace_with_shards(&ns, test_tenant(), shards)
        .expect("register");
    gw.set_shard_map(Arc::clone(&map), None);
    for shard in [lower, upper, test_shard()] {
        log.index_of.lock().unwrap().insert(shard, 0);
    }
    let look = || gw.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "k");
    assert_eq!(look().await.expect("confirmed"), None);

    // The upper shard's hydrator is not at the join yet.
    log.index_of.lock().unwrap().insert(upper, FAR);
    assert_eq!(look().await.expect("still confirmed"), None);
    map.record_merge(lower, upper);
    match look().await {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("answered without the rows of the lower shard: {other:?}"),
    }
    log.index_of.lock().unwrap().insert(upper, 0);
    assert_eq!(look().await.expect("confirmed again"), None);
    let asked = log.index_calls.load(Ordering::SeqCst);
    look().await.expect("within the bound");
    assert_eq!(log.index_calls.load(Ordering::SeqCst), asked, "once");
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
    log.index_of.lock().unwrap().insert(own, FAR);

    match gw
        .lookup_object_by_name(unidentified(test_tenant()), late, "k")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("a namespace behind on its own shard must not answer, got {other:?}"),
    }
}

/// A control plane whose confirmed index and applied index the test sets.
#[derive(Default)]
struct SpyControl {
    index: AtomicU64,
    applied: AtomicU64,
    /// How often it was asked, and how long an answer takes.
    asked: AtomicU64,
    delay_ms: AtomicU64,
    /// What it says bounds the age of a read; the last one stays.
    terms: std::sync::Mutex<Vec<StalenessTerms>>,
}

#[async_trait::async_trait]
impl kiseki_gateway::mem_gateway::ControlReadIndex for SpyControl {
    async fn read_index(&self) -> Result<u64, String> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        Ok(self.index.load(Ordering::SeqCst))
    }
    fn applied_index(&self) -> u64 {
        self.applied.load(Ordering::SeqCst)
    }
    async fn staleness_terms(&self, namespace: NamespaceId, tenant: OrgId) -> StalenessTerms {
        assert_eq!((namespace, tenant), (test_namespace(), test_tenant()));
        let mut terms = self.terms.lock().unwrap();
        if terms.len() > 1 {
            return terms.remove(0);
        }
        terms.first().copied().unwrap_or_default()
    }
}

/// I-K9: the control plane says which compliance tags bind a namespace, not
/// this node's copy of it. With HIPAA no confirmation is old enough to be used
/// again, whatever the namespace prefers: 2 s is what a read may take to answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_tag_in_the_control_plane_bounds_every_read() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let control = Arc::new(SpyControl::default());
    gw.set_control_read_index(Arc::clone(&control) as _);
    let set = |terms: Vec<StalenessTerms>| *control.terms.lock().unwrap() = terms;
    let asked = || {
        (
            control.asked.load(Ordering::SeqCst),
            log.index_calls.load(Ordering::SeqCst),
        )
    };
    let read = || async {
        gw.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "k")
            .await
            .expect("answered");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let loose = StalenessTerms {
        preference_ms: Some(9_000),
        has_hipaa: false,
        longest_pin_ms: None,
    };
    let hipaa = StalenessTerms {
        has_hipaa: true,
        ..loose
    };

    set(vec![loose]);
    read().await;
    read().await;
    assert_eq!(asked(), (1, 1), "one confirmation serves both reads");
    set(vec![hipaa]);
    read().await;
    read().await;
    assert_eq!(asked(), (3, 3), "each read asks both leaders");
    // The rule arrives while the read is under way: what it confirmed on the
    // looser one is not enough.
    set(vec![loose, hipaa]);
    read().await;
    assert_eq!(asked(), (4, 4), "asked again on the stricter rule");

    // Nothing is known about it, so neither is that no tag binds it.
    let unknown = NamespaceId(uuid::Uuid::from_u128(0xdead));
    for _ in 0..2 {
        let found = gw
            .lookup_object_by_name(unidentified(test_tenant()), unknown, "k")
            .await;
        assert_eq!(found.expect("confirmed absent"), None);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(asked(), (6, 6), "each time");
}

/// Keys as the shared test cache has them, and whether the shard's leader had
/// been asked for its tip when they were fetched.
struct NotedKeys {
    keys: InProcessTenantKeys,
    log: Arc<DecoupledSpyLog>,
    after_the_floor: Mutex<Option<bool>>,
}

#[async_trait::async_trait]
impl TenantKeyFetcher for NotedKeys {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let asked = self.log.index_calls.load(Ordering::SeqCst) > 0;
        self.after_the_floor.lock().unwrap().get_or_insert(asked);
        self.keys.fetch(tenant).await
    }
}

/// A keyserver may take 10 s to answer. Asked after the floor, it would let a
/// read be answered from a confirmation older than its bound.
#[tokio::test(flavor = "multi_thread")]
async fn the_key_of_names_is_fetched_before_the_floor() {
    for call in ["look up", "list", "read"] {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let keys = Arc::new(NotedKeys {
            keys: InProcessTenantKeys::default(),
            log: Arc::clone(&log),
            after_the_floor: Mutex::new(None),
        });
        let ring = MasterKeyRing::single(SystemMasterKey::new([0x42; 32], KeyEpoch(1)));
        let ring = Arc::new(ring);
        let cache = TenantKeyCache::new(
            Arc::clone(&keys) as _,
            Arc::new(move || Some(Arc::clone(&ring))),
            std::time::Duration::from_secs(60),
        );
        let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>)
            .with_tenant_keys(Arc::new(cache));
        let (tenant, namespace) = (test_tenant(), test_namespace());
        match call {
            "look up" => {
                let found = gw
                    .lookup_object_by_name(unidentified(tenant), namespace, "k")
                    .await;
                found.expect("looked up");
            }
            "list" => {
                let listed = gw.list_named(unidentified(tenant), namespace, None).await;
                listed.expect("listed");
            }
            _ => {
                let read = gw.read(ReadRequest {
                    who: Requester::unidentified(tenant),
                    namespace_id: namespace,
                    composition_id: kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(1)),
                    offset: 0,
                    length: 1,
                    surface: ReadSurface::Object,
                });
                read.await.expect_err("there is no such object");
            }
        }
        assert!(log.index_calls.load(Ordering::SeqCst) > 0, "met the floor");
        let after = *keys.after_the_floor.lock().unwrap();
        assert_eq!(after, Some(false), "{call}");
    }
}

/// Reads at the strictest bound do not queue for a confirmation each: one
/// that began after they arrived serves all of them.
#[tokio::test(flavor = "multi_thread")]
async fn reads_at_the_strictest_bound_share_a_confirmation() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let control = Arc::new(SpyControl::default());
    *control.terms.lock().unwrap() = vec![StalenessTerms::UNKNOWN];
    control.delay_ms.store(100, Ordering::SeqCst);
    gw.set_control_read_index(Arc::clone(&control) as _);
    let reads: Vec<_> = (0..32)
        .map(|_| {
            let gw = Arc::clone(&gw);
            tokio::spawn(async move {
                gw.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "k")
                    .await
            })
        })
        .collect();
    for read in reads {
        read.await.unwrap().expect("answered");
    }
    let asked = control.asked.load(Ordering::SeqCst);
    assert!(asked <= 4, "32 reads asked {asked} times");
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
    match gw
        .lookup_object_by_name(unidentified(test_tenant()), unknown, "k")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed registry must not report absence, got {other:?}"),
    }

    // Control plane confirmed, but the bootstrap shard is behind its tip.
    control.applied.store(3, Ordering::SeqCst);
    log.index.store(FAR, Ordering::SeqCst);
    match gw
        .lookup_object_by_name(unidentified(test_tenant()), unknown, "k")
        .await
    {
        Err(GatewayError::ServiceUnavailable(_)) => {}
        other => panic!("an unconfirmed bootstrap shard must not report absence, got {other:?}"),
    }

    // Both confirmed: the absence is backed.
    log.index.store(0, Ordering::SeqCst);
    let found = gw
        .lookup_object_by_name(unidentified(test_tenant()), unknown, "k")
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

/// I-V2: a write that is acknowledged but not in the log is shown by no
/// read, and a read that asks for it waits for it.
#[tokio::test]
async fn a_read_waits_for_a_pending_write_and_never_shows_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let (tenant, ns) = (test_tenant(), test_namespace());
    let put = gw.write(write_req(WriteSurface::S3, vec![0x5A; 64])).await;
    let id = put.expect("S3 write must fast-ack").composition_id;
    let read = || {
        gw.read(ReadRequest {
            who: Requester::unidentified(tenant),
            namespace_id: ns,
            composition_id: id,
            offset: 0,
            length: 64,
            surface: ReadSurface::Object,
        })
    };
    let (by_id, by_name, names, ids) = tokio::join!(
        read(),
        gw.lookup_object_by_name(unidentified(tenant), ns, "obj"),
        gw.list_named(unidentified(tenant), ns, None),
        gw.list(unidentified(tenant), ns),
    );
    assert!(matches!(by_id, Err(GatewayError::NotFound(_))), "{by_id:?}");
    assert_eq!(by_name.unwrap(), None);
    assert_eq!(names.unwrap(), vec![]);
    assert_eq!(ids.unwrap(), vec![]);

    // It enters the log while they wait.
    let (hydrator, entering) = (Arc::clone(&gw), Arc::clone(&log));
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        incorporated(&entering, &hydrator, id).await;
    });
    let (by_id, by_name, names, ids) = tokio::join!(
        read(),
        gw.lookup_object_by_name(unidentified(tenant), ns, "obj"),
        gw.list_named(unidentified(tenant), ns, None),
        gw.list(unidentified(tenant), ns),
    );
    assert_eq!(by_id.unwrap().data, vec![0x5A; 64]);
    assert_eq!(by_name.unwrap(), Some(id));
    assert_eq!(names.unwrap().len(), 1);
    assert_eq!(ids.unwrap().len(), 1);
}

/// A pNFS client asks through a layout for the object that a name led to. A
/// write that took the name is acknowledged and not in the log yet.
#[tokio::test]
async fn an_object_is_not_current_once_its_replacement_is_acknowledged() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let (tenant, ns) = (test_tenant(), test_namespace());
    let put = |byte| gw.write(write_req(WriteSurface::S3, vec![byte; 64]));
    let old = put(1).await.unwrap().composition_id;
    incorporated(&log, &gw, old).await;
    let name = |id| gw.current_name(unidentified(tenant), ns, id, ReadSurface::Posix);
    assert_eq!(name(old).await.unwrap().as_deref(), Some("obj"));

    let new = put(2).await.unwrap().composition_id;
    let (hydrator, entering) = (Arc::clone(&gw), Arc::clone(&log));
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        incorporated(&entering, &hydrator, new).await;
    });
    assert_eq!(name(old).await.unwrap(), None);
    assert_eq!(name(new).await.unwrap().as_deref(), Some("obj"));
}

/// I-V2, on every write path: while a write is on its way into the log the
/// store has nothing of it, so one that is refused was never shown.
#[tokio::test]
async fn no_write_is_stored_before_the_log_has_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let stored = Arc::new(Mutex::new(Vec::new()));
    let watch = |path: &'static str| {
        let (store, stored) = (gw.compositions_handle(), Arc::clone(&stored));
        *log.on_commit.lock().unwrap() = Some(Box::new(move || {
            stored.lock().unwrap().push((path, store.count().unwrap()));
        }));
    };
    let flush = WriteRequest {
        name: Some(uuid::Uuid::new_v4().to_string()),
        comp_id_override: Some(kiseki_common::ids::CompositionId(uuid::Uuid::from_u128(77))),
        ..write_req(WriteSurface::Nfs, vec![1; 64])
    };
    for refuse in [true, false] {
        log.intent_ok.store(!refuse, Ordering::SeqCst);
        log.keyless.store(refuse, Ordering::SeqCst);
        watch("S3");
        let s3 = gw.write(write_req(WriteSurface::S3, vec![2; 64])).await;
        watch("multipart");
        let upload = gw
            .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
            .await
            .unwrap();
        gw.upload_part(&upload, 1, b"part").await.unwrap();
        let multipart = gw.complete_multipart(&upload, Some("obj")).await;
        watch("NFS flush");
        let nfs = gw.write(flush.clone()).await;
        let refused = [s3.is_err(), multipart.is_err(), nfs.is_err()];
        assert_eq!(refused, [refuse; 3]);
        if refuse {
            assert_eq!(gw.compositions_handle().pending_len(), 0, "left behind");
        }
    }
    let seen = stored.lock().unwrap().clone();
    let paths = ["S3", "multipart", "NFS flush"].map(|p| (p, 0));
    assert_eq!(seen, [paths, paths].concat());
    assert_eq!(gw.compositions_handle().count().unwrap(), 0);
}

/// A client that goes away in the middle of its write leaves nothing that a
/// reader of the name would wait for.
#[tokio::test]
async fn a_cancelled_write_leaves_nothing_pending() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    log.hung.store(true, Ordering::SeqCst);
    let write = gw.write(write_req(WriteSurface::S3, vec![1; 64]));
    let cut = tokio::time::timeout(std::time::Duration::from_millis(100), write).await;
    assert!(cut.is_err(), "the write must still have been running");
    assert_eq!(log.intent_calls.load(Ordering::SeqCst), 1);
    assert_eq!(gw.compositions_handle().pending_len(), 0);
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
        gw.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "obj")
            .await
            .unwrap(),
        None,
        "rollback must drop the pending name binding"
    );
    assert_eq!(
        comps.count().unwrap(),
        0,
        "nothing may have been written through to storage"
    );
}

/// A write the log refused for a reason that passes says so: a surface
/// keeps the client's data and asks for a retry only then. NFS `CLOSE`
/// would drop the buffered file and `REMOVE` report success otherwise.
#[tokio::test]
async fn an_append_refused_for_a_missing_key_is_retriable() {
    use kiseki_gateway::GatewayError::ServiceUnavailable;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let stored = gw
        .write(write_req(WriteSurface::Nfs, b"kept".to_vec()))
        .await
        .unwrap()
        .composition_id;
    incorporated(&log, &gw, stored).await;

    log.keyless.store(true, Ordering::SeqCst);
    let write = gw
        .write(write_req(WriteSurface::Nfs, b"new".to_vec()))
        .await;
    assert!(matches!(write, Err(ServiceUnavailable(_))), "{write:?}");
    let delete = gw
        .delete(unidentified(test_tenant()), test_namespace(), stored)
        .await;
    assert!(matches!(delete, Err(ServiceUnavailable(_))), "{delete:?}");

    log.intent_ok.store(false, Ordering::SeqCst);
    let put = gw.write(write_req(WriteSurface::S3, b"new".to_vec())).await;
    assert!(matches!(put, Err(ServiceUnavailable(_))), "{put:?}");
}

/// A completion the log refused leaves no object, gives the name back, and
/// can be tried again; the retry creates the object the first try named.
#[tokio::test]
async fn a_refused_multipart_completion_can_be_retried() {
    use kiseki_gateway::GatewayError::ServiceUnavailable;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let (tenant, ns) = (test_tenant(), test_namespace());
    let before = gw
        .write(write_req(WriteSurface::Nfs, b"before".to_vec()))
        .await
        .unwrap()
        .composition_id;
    incorporated(&log, &gw, before).await;
    let upload = gw
        .start_multipart(unidentified(test_tenant()), ns, "obj")
        .await
        .unwrap();
    gw.upload_part(&upload, 1, b"part").await.unwrap();

    log.intent_ok.store(false, Ordering::SeqCst);
    let refused = gw.complete_multipart(&upload, Some("obj")).await;
    assert!(matches!(refused, Err(ServiceUnavailable(_))), "{refused:?}");
    let held = gw
        .lookup_object_by_name(unidentified(tenant), ns, "obj")
        .await
        .unwrap();
    assert_eq!(held, Some(before), "the name's earlier object is back");
    assert_eq!(gw.list(unidentified(tenant), ns).await.unwrap().len(), 1);

    log.intent_ok.store(true, Ordering::SeqCst);
    let made = gw.complete_multipart(&upload, Some("obj")).await.unwrap();
    incorporated(&log, &gw, made).await;
    let held = gw
        .lookup_object_by_name(unidentified(tenant), ns, "obj")
        .await
        .unwrap();
    assert_eq!(held, Some(made));
    let ids: Vec<String> = log
        .intents
        .lock()
        .unwrap()
        .iter()
        .map(|i| format!("{:?}", i.append.delta.hashed_key))
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1], "both tries are the same object");
}

/// A completion whose quorum call failed although the intent survived, tried
/// again by the client: both deltas apply, the object is one object, nothing
/// stays held, and two deletes at once release its chunk once. Another
/// object with the same bytes keeps them.
#[tokio::test]
async fn a_retried_completion_is_one_object_and_is_released_once() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(false));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let (tenant, ns) = (test_tenant(), test_namespace());
    let survivor = || log.intents.lock().unwrap().last().unwrap().append.clone();

    let up = gw
        .start_multipart(unidentified(test_tenant()), ns, "obj")
        .await
        .unwrap();
    gw.upload_part(&up, 1, b"shared bytes").await.unwrap();
    gw.complete_multipart(&up, None).await.unwrap_err();
    hydrate::apply(&gw, survivor()).await;
    log.intent_ok.store(true, Ordering::SeqCst);
    let made = gw.complete_multipart(&up, None).await.unwrap();
    hydrate::apply(&gw, survivor()).await;
    assert_eq!(gw.compositions_handle().pending_len(), 0);

    let mut req = write_req(WriteSurface::S3, b"shared bytes".to_vec());
    req.name = Some("other".into());
    let other = gw.write(req).await.unwrap().composition_id;
    incorporated(&log, &gw, other).await;
    let both = async {
        tokio::join!(
            gw.delete(unidentified(tenant), ns, made),
            gw.delete(unidentified(tenant), ns, made)
        )
    };
    let (a, b) = hydrated(&log, &gw, both).await;
    assert!(a.is_ok() || b.is_ok(), "{a:?} {b:?}");
    let left = gw
        .read(ReadRequest {
            who: Requester::unidentified(tenant),
            namespace_id: ns,
            composition_id: other,
            offset: 0,
            length: 64,
            surface: ReadSurface::Object,
        })
        .await;
    assert_eq!(left.unwrap().data, b"shared bytes");
}

/// Seals with a new prefix each time, as a nonce does.
#[derive(Default)]
struct FreshCodec(std::sync::atomic::AtomicU8);

#[async_trait::async_trait]
impl kiseki_composition::sealing::DeltaPayloadCodec for FreshCodec {
    async fn seal(&self, _: OrgId, plain: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        let nonce = self.0.fetch_add(1, Ordering::SeqCst);
        Ok([&[nonce], plain].concat())
    }

    async fn open(&self, _: OrgId, sealed: &[u8]) -> Result<Vec<u8>, DeltaCodecError> {
        Ok(sealed[1..].to_vec())
    }
}

/// An upload of one part whose completion was refused, though the log was
/// given it.
async fn refused_completion(
    log: &DecoupledSpyLog,
    gw: &InMemoryGateway,
) -> kiseki_gateway::ops::Upload {
    let up = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&up, 1, b"part").await.unwrap();
    log.intent_ok.store(false, Ordering::SeqCst);
    let refused = gw.complete_multipart(&up, Some("obj")).await;
    assert!(
        matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
        "{refused:?}"
    );
    log.intent_ok.store(true, Ordering::SeqCst);
    up
}

/// The client lists the parts it means. A part that arrives while the
/// completion waits for its turn is not one of them.
#[tokio::test]
async fn a_part_that_arrives_during_a_completion_is_not_taken() {
    use kiseki_gateway::ops::ListedPart;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let up = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    let etag = gw.upload_part(&up, 1, b"meant").await.unwrap();
    let listed = [ListedPart { number: 1, etag }];
    log.intent_ok.store(false, Ordering::SeqCst);
    let refused = gw.complete_parts(&up, Some("obj"), Some(&listed)).await;
    refused.unwrap_err();
    log.intent_ok.store(true, Ordering::SeqCst);
    // The next one waits for the outcome of that one: not in the log.
    *log.decided.lock().unwrap() = Some(0);
    let late = (Arc::clone(&gw), up.clone());
    *log.while_settling.lock().unwrap() = Some(Box::pin(async move {
        late.0.upload_part(&late.1, 1, b"old").await.unwrap();
    }));
    let done = gw.complete_parts(&up, Some("obj"), Some(&listed)).await;
    let refused = matches!(done, Err(GatewayError::ServiceUnavailable(_)));
    assert!(refused, "{done:?}");
    assert_eq!(sent(&log).len(), 1, "only the try before it");
    let again = gw.complete_parts(&up, Some("obj"), Some(&listed)).await;
    let refused = matches!(again, Err(GatewayError::InvalidArgument(_)));
    assert!(refused, "{again:?}");
}

/// A completion with fewer parts is another one than that with all of them,
/// and sent again with its list it is the same one.
#[tokio::test]
async fn a_retried_list_sends_the_same_intent() {
    use kiseki_gateway::ops::ListedPart;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&up, 1, b"one").await.unwrap();
    let etag = gw.upload_part(&up, 2, b"two").await.unwrap();
    let two = [ListedPart { number: 2, etag }];
    for (listed, ok) in [(None, false), (Some(&two[..]), false), (Some(&two), true)] {
        log.intent_ok.store(ok, Ordering::SeqCst);
        let done = gw.complete_parts(&up, Some("obj"), listed).await;
        assert_eq!(done.is_ok(), ok, "{done:?}");
    }
    let tries: Vec<_> = sent(&log).iter().map(|i| i.perspective_seq).collect();
    assert_eq!(tries.len(), 3);
    assert_ne!(tries[0], tries[1], "another object than all parts made");
    assert_eq!(tries[1], tries[2]);
}

fn sent(log: &DecoupledSpyLog) -> Vec<WriteIntent> {
    log.intents.lock().unwrap().clone()
}

/// @lemma I-L16 (ADR-047 R3-6). While the first try can still get into the
/// log, the next one sends the same bytes under the same sequence, so the log
/// takes them once. The server has the log in both wrappers.
#[tokio::test]
async fn a_retried_completion_sends_the_same_intent() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let metrics = kiseki_log::metrics::LogMetrics::register(&prometheus::Registry::new());
    let metered = kiseki_log::instrumented::InstrumentedLogOps::new(
        Arc::clone(&log) as Arc<dyn LogOps>,
        Arc::new(metrics.unwrap()),
    );
    let codec = Arc::new(FreshCodec::default());
    let sealed = kiseki_composition::sealing::SealedLog::new(Arc::new(metered), codec);
    let gw = setup(Arc::new(sealed));
    let up = refused_completion(&log, &gw).await;
    gw.complete_multipart(&up, Some("obj")).await.unwrap();
    let [first, second] = &sent(&log)[..] else {
        panic!("{} intents", sent(&log).len());
    };
    assert_eq!(first.perspective_seq, second.perspective_seq);
    assert_eq!(first.append.delta.payload, second.append.delta.payload);

    // The same wrappers pass on what the log has decided.
    let up = refused_completion(&log, &gw).await;
    *log.decided.lock().unwrap() = Some(0);
    gw.complete_multipart(&up, Some("obj")).await.unwrap();
    let [.., first, second] = &sent(&log)[..] else {
        unreachable!()
    };
    assert!(first.perspective_seq < second.perspective_seq);
}

/// @lemma I-Acc9 (ADR-059 D7). What an open try says about rights was sealed with it. A
/// completion that is judged by something else is another write, and only one of the two
/// may get into the log.
#[tokio::test]
async fn a_retried_completion_says_what_it_was_judged_by() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    let anyone = kiseki_common::rights::Entry {
        rights: kiseki_common::rights::Rights::ALL,
        ..lists::entry(
            kiseki_common::rights::Who::Anyone,
            kiseki_common::rights::Right::Read,
            lists::ALL_OF_IT,
        )
    };
    gw.set_rights_source(lists::Kept::stored(vec![anyone]) as _);

    // The first try may still get into the log.
    let open = gw.complete_multipart(&up, Some("obj")).await;
    assert!(
        matches!(open, Err(GatewayError::ServiceUnavailable(_))),
        "{open:?}"
    );
    let first = sent(&log)[0].perspective_seq;
    assert_eq!(*log.given_up.lock().unwrap(), [first]);
    assert_eq!(sent(&log).len(), 1);
    // It cannot any more, which this completion finds out while it waits.
    let decided = Arc::clone(&log);
    let later = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        *decided.decided.lock().unwrap() = Some(0);
    });
    gw.complete_multipart(&up, Some("obj")).await.unwrap();
    later.await.unwrap();
    let [_, second] = &sent(&log)[..] else {
        panic!("{} intents", sent(&log).len());
    };
    assert!(first < second.perspective_seq);
}

/// @lemma I-L16 (ADR-047 R3-6). A try that got into the log is the
/// completion: the next one answers with it and writes nothing, also when the
/// object was deleted since. Before, that brought back an object whose data
/// was released.
#[tokio::test]
async fn a_completion_in_the_log_is_not_written_again() {
    for deleted in [false, true] {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
        let (tenant, ns) = (test_tenant(), test_namespace());
        let up = refused_completion(&log, &gw).await;
        hydrate::apply(&gw, sent(&log)[0].append.clone()).await;
        if deleted {
            let deleted = hydrated(
                &log,
                &gw,
                gw.delete_by_name(unidentified(tenant), ns, "obj"),
            );
            assert!(deleted.await.unwrap());
        }
        gw.complete_multipart(&up, Some("other")).await.unwrap_err();
        let made = gw.complete_multipart(&up, Some("obj")).await.unwrap();
        assert_eq!(sent(&log).len(), 1, "written again; deleted: {deleted}");
        assert_eq!(gw.compositions_handle().pending_len(), 0);
        let found = gw
            .lookup_object_by_name(unidentified(tenant), ns, "obj")
            .await
            .unwrap();
        assert_eq!(found, (!deleted).then_some(made));
        let again = gw.complete_multipart(&up, Some("obj")).await;
        assert!(matches!(again, Err(GatewayError::NotFound(_))), "{again:?}");
    }
}

/// @lemma I-L16 (ADR-047 R3-6). A try the log can no longer take is written
/// anew, as another object. While this node has not applied the log up to
/// where that was decided, it does not know, and refuses.
#[tokio::test]
async fn a_completion_the_log_never_took_is_a_new_write() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    *log.decided.lock().unwrap() = Some(5);
    let refused = gw.complete_multipart(&up, Some("obj")).await;
    assert!(
        matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
        "{refused:?}"
    );
    assert_eq!(sent(&log).len(), 1);

    *log.decided.lock().unwrap() = Some(0);
    let made = gw.complete_multipart(&up, Some("obj")).await.unwrap();
    let [first, second] = &sent(&log)[..] else {
        panic!("{} intents", sent(&log).len());
    };
    assert!(first.perspective_seq < second.perspective_seq);
    let object = |i: &WriteIntent| {
        kiseki_composition::decode_composition_create_payload(&i.append.delta.payload)
            .unwrap()
            .0
    };
    assert_ne!(object(first), object(second));
    assert_eq!(object(second), made);
}

/// @lemma I-L16 (ADR-040 D12). A base led this node past the completion, and has no row of its
/// object. It may have been made, and replaced since: made again, it would take the name from
/// what replaced it. An abort is fine, for nothing of it appears any more.
#[tokio::test]
async fn a_completion_that_a_base_led_past_is_not_a_new_write() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    gw.compositions_handle().base_installed(test_shard());
    // Sent again, it is still the one from before the base.
    log.intent_ok.store(false, Ordering::SeqCst);
    let again = gw.complete_multipart(&up, Some("obj")).await;
    assert!(again.is_err(), "{again:?}");
    log.intent_ok.store(true, Ordering::SeqCst);
    *log.decided.lock().unwrap() = Some(0);
    let before = sent(&log).len();
    for _ in 0..2 {
        let unknown = gw.complete_multipart(&up, Some("obj")).await;
        assert!(
            matches!(unknown, Err(GatewayError::ServiceUnavailable(_))),
            "{unknown:?}"
        );
    }
    assert_eq!(sent(&log).len(), before);
    gw.abort_multipart(&up).await.unwrap();
}

/// @lemma I-L16 (ADR-040 D12). The base of another shard led past nothing of this one, so a try
/// that is not there was never made.
#[tokio::test]
async fn a_base_of_another_shard_says_nothing_about_a_completion() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    let other = kiseki_common::ids::ShardId(uuid::Uuid::from_u128(77));
    gw.compositions_handle().base_installed(other);
    *log.decided.lock().unwrap() = Some(0);
    gw.complete_multipart(&up, Some("obj")).await.unwrap();
    assert_eq!(sent(&log).len(), 2, "a new write");
}

/// @lemma I-L16 (ADR-040 D12). While one try of an upload is open, it stays, whether its client
/// aborts it or left it; and so does what is known of the others. Without that, a completion
/// would be a new write.
#[tokio::test]
async fn an_upload_that_cannot_go_yet_forgets_no_try() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    let store = gw.compositions_handle();
    store.base_installed(test_shard());
    gw.upload_part(&up, 1, b"other").await.unwrap();
    log.intent_ok.store(false, Ordering::SeqCst);
    let other = gw.complete_multipart(&up, Some("obj")).await;
    assert!(other.is_err(), "{other:?}");
    let tries = || -> Vec<_> {
        let sent = store.completions_sent(kiseki_gateway::upload_id::read(&up.id).unwrap().0);
        sent.iter().map(|s| s.seq).collect()
    };
    let [unknown, open] = tries()[..] else {
        panic!("two tries: {:?}", tries());
    };
    *log.decided.lock().unwrap() = Some(0);
    *log.undecided.lock().unwrap() = Some(open);
    let aborted = gw.abort_multipart(&up).await;
    assert!(
        matches!(aborted, Err(GatewayError::ServiceUnavailable(_))),
        "{aborted:?}"
    );
    assert_eq!(tries(), [unknown, open]);
    gw.keep_open_uploads(std::time::Duration::ZERO).await;
    assert_eq!(tries(), [unknown, open]);
    *log.undecided.lock().unwrap() = None;
    gw.keep_open_uploads(std::time::Duration::ZERO).await;
    let gone = gw.abort_multipart(&up).await;
    assert!(matches!(gone, Err(GatewayError::NotFound(_))), "{gone:?}");
}

/// @lemma I-L16 (ADR-047 R3-6). An upload is aborted only when no try of its
/// completion can appear in the log any more, one with other parts included.
#[tokio::test]
async fn an_abort_waits_for_the_tries_before_it() {
    for changed in [false, true] {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
        let up = refused_completion(&log, &gw).await;
        let landed = refused_completion(&log, &gw).await;
        if changed {
            for up in [&up, &landed] {
                gw.upload_part(up, 1, b"other").await.unwrap();
            }
        }
        let open = gw.abort_multipart(&up).await;
        assert!(
            matches!(open, Err(GatewayError::ServiceUnavailable(_))),
            "{open:?}"
        );
        hydrate::apply(&gw, sent(&log)[1].append.clone()).await;
        let complete = gw.abort_multipart(&landed).await;
        assert!(
            matches!(complete, Err(GatewayError::NotFound(_))),
            "{complete:?}"
        );
        *log.decided.lock().unwrap() = Some(0);
        gw.abort_multipart(&up).await.unwrap();
        // Not the one that the log has.
        let given_up = log.given_up.lock().unwrap().clone();
        assert_eq!(given_up, [sent(&log)[0].perspective_seq]);
        for ended in [&up, &landed] {
            let made = gw.complete_multipart(ended, Some("obj")).await;
            assert!(matches!(made, Err(GatewayError::NotFound(_))), "{made:?}");
            let again = gw.abort_multipart(ended).await;
            assert!(matches!(again, Err(GatewayError::NotFound(_))), "{again:?}");
        }
    }
}

/// F-D7. An upload that its client left is given up after its time, but not while the log may still
/// take a try of its completion: the object would have lost its parts.
#[tokio::test]
async fn an_idle_upload_waits_for_the_tries_before_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    let landed = refused_completion(&log, &gw).await;
    hydrate::apply(&gw, sent(&log)[1].append.clone()).await;
    let idle = std::time::Duration::ZERO;
    gw.keep_open_uploads(idle).await;
    assert_eq!(
        gw.compositions_handle().open_parts().len(),
        1,
        "the first one's"
    );
    let gone = gw.abort_multipart(&landed).await;
    assert!(matches!(gone, Err(GatewayError::NotFound(_))), "{gone:?}");
    let asked = log.given_up.lock().unwrap().clone();
    assert_eq!(asked, [sent(&log)[0].perspective_seq]);

    *log.decided.lock().unwrap() = Some(0);
    gw.keep_open_uploads(idle).await;
    assert_eq!(gw.compositions_handle().open_parts().len(), 0);
    let gone = gw.abort_multipart(&up).await;
    assert!(matches!(gone, Err(GatewayError::NotFound(_))), "{gone:?}");
}

/// ADR-047 R3-6: a shard that does not take the key has stored nothing. The
/// upload does not wait for its log, and the next completion asks the map
/// again.
#[tokio::test]
async fn a_try_the_shard_did_not_take_is_forgotten() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    for aborted in [false, true] {
        let up = gw
            .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
            .await
            .unwrap();
        gw.upload_part(&up, 1, b"part").await.unwrap();
        log.out_of_range.store(true, Ordering::SeqCst);
        gw.complete_multipart(&up, Some("obj")).await.unwrap_err();
        if aborted {
            gw.abort_multipart(&up).await.unwrap();
        } else {
            gw.complete_multipart(&up, Some("obj")).await.unwrap();
            let [first, second] = &sent(&log)[..] else {
                panic!("{} intents", sent(&log).len());
            };
            assert!(first.perspective_seq < second.perspective_seq);
        }
    }
}

/// ADR-047 R3-6: the shard was split after a first try that it may have. It
/// refuses the second one, and without other writes nothing would tell what
/// became of the first.
#[tokio::test]
async fn a_repeated_try_the_shard_refuses_is_given_up() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    log.out_of_range.store(true, Ordering::SeqCst);
    gw.complete_multipart(&up, Some("obj")).await.unwrap_err();
    let first = sent(&log)[0].perspective_seq;
    assert_eq!(*log.given_up.lock().unwrap(), [first]);

    // A leader that does not answer costs no more than a read may wait.
    log.silent_leader.store(true, Ordering::SeqCst);
    let limit = std::time::Duration::from_secs(5);
    log.out_of_range.store(true, Ordering::SeqCst);
    let again = gw.complete_multipart(&up, Some("obj"));
    let again = tokio::time::timeout(limit, again).await;
    again.expect("the completion waits").unwrap_err();
    let abort = tokio::time::timeout(limit, gw.abort_multipart(&up)).await;
    abort.expect("the abort waits").unwrap_err();
    *log.decided.lock().unwrap() = Some(0);
    gw.complete_multipart(&up, Some("obj")).await.unwrap();
    assert!(sent(&log).last().unwrap().perspective_seq > first);
}

/// I-V3, ADR-047 R3-6: the store has the batch, and its hydrator has not
/// drained it yet. Nobody may rely on the position until then: an upload that
/// was completed would count as aborted.
#[tokio::test]
async fn a_position_counts_once_the_hydrator_is_done_with_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = refused_completion(&log, &gw).await;
    *log.decided.lock().unwrap() = Some(1);
    let store = gw.compositions_handle();
    store.applying(test_shard(), SequenceNumber(0));
    let batch =
        kiseki_composition::persistent::HydrationBatch::advance(test_shard(), SequenceNumber(1));
    store
        .with_storage_locked(|s| s.apply_hydration_batch(batch))
        .unwrap();
    let early = gw.abort_multipart(&up).await;
    assert!(
        matches!(early, Err(GatewayError::ServiceUnavailable(_))),
        "{early:?}"
    );
    store.set_applied(test_shard(), SequenceNumber(1));
    gw.abort_multipart(&up).await.unwrap();
}

/// I-V2: the ingress node does not store its own synchronous write. If it
/// did, it could undo a later delta its hydrator had applied meanwhile.
#[tokio::test]
async fn a_synchronous_write_is_stored_by_the_hydrator_only() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let put = gw.write(write_req(WriteSurface::Nfs, vec![1; 64])).await;
    let id = put.unwrap().composition_id;
    let stored = || {
        let row = gw.compositions_handle();
        row.with_storage_locked(|s| s.get(id).unwrap()).is_some()
    };
    assert!(!stored());
    incorporated(&log, &gw, id).await;
    assert!(stored());
}

/// I-C2: the client went away before this node had applied its delete. The log
/// removes the object all the same, and its reference goes.
#[tokio::test]
async fn a_delete_whose_client_went_away_releases_its_reference() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    log.counts.store(true, Ordering::SeqCst);
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let put = gw.write(write_req(WriteSurface::S3, vec![1; 64])).await;
    let id = put.unwrap().composition_id;
    incorporated(&log, &gw, id).await;
    let chunk = {
        use kiseki_composition::composition::CompositionOps as _;
        gw.compositions_handle().get(id).unwrap().chunks[0].chunk_id
    };
    let deleting = delete_in_the_log(&gw, id).await;
    deleting.abort();
    assert!(deleting.await.unwrap_err().is_cancelled());
    assert!(log.released.lock().unwrap().is_empty());
    last_incorporated(&log, &gw).await;
    for _ in 0..500 {
        if !log.released.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(*log.released.lock().unwrap(), [(test_shard(), chunk)]);
}

/// Delete `id`, and return when that is in the log.
async fn delete_in_the_log(
    gw: &Arc<InMemoryGateway>,
    id: kiseki_common::ids::CompositionId,
) -> tokio::task::JoinHandle<Result<(), GatewayError>> {
    let here = Arc::clone(gw);
    let deleting = tokio::spawn(async move {
        here.delete(unidentified(test_tenant()), test_namespace(), id)
            .await
    });
    while !gw.compositions_handle().awaits_delete(id) {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    deleting
}

/// I-V2: the node that serves a delete keeps the row until its hydrator has
/// applied the Delete, or its store would be ahead of older deltas. A read
/// that comes after the delete waits for that, whichever way it asks.
#[tokio::test]
async fn a_read_waits_for_an_acknowledged_delete() {
    for way in ["name", "size", "read", "list", "current", "delete"] {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
        let (tenant, ns) = (test_tenant(), test_namespace());
        let put = gw.write(write_req(WriteSurface::S3, vec![1; 64])).await;
        let id = put.unwrap().composition_id;
        incorporated(&log, &gw, id).await;
        let deleting = delete_in_the_log(&gw, id).await;
        let store = gw.compositions_handle();
        let stored = store.with_storage_locked(|s| s.get(id).unwrap());
        assert!(stored.is_some(), "removed ahead of the log");

        let (hydrator, entering) = (Arc::clone(&gw), Arc::clone(&log));
        let applying = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            last_incorporated(&entering, &hydrator).await;
        });
        let gone = match way {
            "name" => (gw
                .lookup_object_by_name(unidentified(tenant), ns, "obj")
                .await)
                .unwrap()
                .is_none(),
            "size" => {
                let gone = gw.attributes(unidentified(tenant), ns, id).await;
                matches!(gone, Err(GatewayError::NotFound(_)))
            }
            "list" => gw
                .list_named(unidentified(tenant), ns, None)
                .await
                .unwrap()
                .is_empty(),
            "delete" => !gw
                .delete_by_name(unidentified(tenant), ns, "obj")
                .await
                .unwrap(),
            "current" => {
                let name = gw.current_name(unidentified(tenant), ns, id, ReadSurface::Posix);
                name.await.unwrap().is_none()
            }
            _ => {
                let req = ReadRequest {
                    who: Requester::unidentified(tenant),
                    namespace_id: ns,
                    composition_id: id,
                    offset: 0,
                    length: 64,
                    surface: ReadSurface::Object,
                };
                matches!(gw.read(req).await, Err(GatewayError::NotFound(_)))
            }
        };
        assert!(gone, "{way} shows the deleted object");
        applying.await.unwrap();
        deleting.await.unwrap().unwrap();
    }
}

/// The node that said an object is gone does not show it again, however late
/// its hydrator is.
#[tokio::test]
async fn a_read_is_refused_while_a_delete_is_not_applied() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let (tenant, ns) = (test_tenant(), test_namespace());
    let put = gw.write(write_req(WriteSurface::S3, vec![1; 64])).await;
    let id = put.unwrap().composition_id;
    incorporated(&log, &gw, id).await;
    let deleting = delete_in_the_log(&gw, id).await;
    let read = ReadRequest {
        who: Requester::unidentified(tenant),
        namespace_id: ns,
        composition_id: id,
        offset: 0,
        length: 64,
        surface: ReadSurface::Object,
    };
    let (name, size, read, list) = tokio::join!(
        gw.lookup_object_by_name(unidentified(tenant), ns, "obj"),
        gw.attributes(unidentified(tenant), ns, id),
        gw.read(read),
        gw.list_named(unidentified(tenant), ns, None),
    );
    let got = [name.err(), size.err(), read.err(), list.err()];
    let refused = |e: &Option<_>| matches!(e, Some(GatewayError::ServiceUnavailable(_)));
    assert!(got.iter().all(refused), "{got:?}");
    assert!(!deleting.is_finished(), "answered before it was applied");
    deleting.abort();
}

/// A refused overwrite leaves the acknowledged write before it where it was:
/// a read of the name waits for that one.
#[tokio::test]
async fn a_refused_overwrite_does_not_hide_the_write_before_it() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let put = |byte| gw.write(write_req(WriteSurface::S3, vec![byte; 64]));
    let acked = put(1).await.unwrap().composition_id;
    log.intent_ok.store(false, Ordering::SeqCst);
    put(2).await.unwrap_err();
    let (hydrator, entering) = (Arc::clone(&gw), Arc::clone(&log));
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        incorporated(&entering, &hydrator, acked).await;
    });
    let got = gw.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "obj");
    assert_eq!(got.await.unwrap(), Some(acked));
}

/// A completion whose client went away can be tried again.
#[tokio::test]
async fn a_cancelled_completion_leaves_the_upload_open() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let up = gw
        .start_multipart(unidentified(test_tenant()), test_namespace(), "obj")
        .await
        .unwrap();
    gw.upload_part(&up, 1, b"part").await.unwrap();
    log.hung.store(true, Ordering::SeqCst);
    let gone = gw.complete_multipart(&up, None);
    tokio::time::timeout(std::time::Duration::from_millis(50), gone)
        .await
        .unwrap_err();
    log.hung.store(false, Ordering::SeqCst);
    gw.complete_multipart(&up, None).await.unwrap();
}

/// A write that is not acknowledged yet delays no reader.
#[tokio::test]
async fn a_slow_write_delays_no_listing_and_no_getattr() {
    use kiseki_gateway::nfs::NfsGateway;
    use kiseki_gateway::nfs_ops::NfsContext;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let nfs = NfsContext::new(
        NfsGateway::new(Arc::clone(&gw)),
        Requester::unidentified(test_tenant()),
        test_namespace(),
    );
    let fh = kiseki_gateway::nfs_ops::file_handle(named(&log, &gw, "other", 64).await);
    log.hung.store(true, Ordering::SeqCst);
    let slow = Arc::clone(&gw);
    let stuck = tokio::spawn(async move {
        let _ = slow.write(write_req(WriteSurface::S3, vec![2; 64])).await;
    });
    while gw.compositions_handle().pending_len() == 0 {
        tokio::task::yield_now().await;
    }
    let reads = async {
        let size = nfs.getattr(&fh).await.unwrap().size;
        (
            size,
            nfs.readdir(&nfs.handles.pseudo_root_handle())
                .await
                .unwrap()
                .len(),
        )
    };
    let quick = std::time::Duration::from_millis(500);
    let (size, listed) = tokio::time::timeout(quick, reads).await.expect("no wait");
    assert_eq!(size, 64);
    assert!(listed > 0);
    stuck.abort();
}

/// I-V2: an NFS rename is a delta in the log, not a change to this node's
/// store: the store has the new name once the hydrator applied it, and a
/// rename the log refused changed nothing.
#[tokio::test]
async fn an_nfs_rename_goes_through_the_log() {
    use kiseki_gateway::nfs::NfsGateway;
    use kiseki_gateway::nfs_ops::NfsContext;
    use kiseki_log::delta::OperationType;
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
    let nfs = || {
        NfsContext::new(
            NfsGateway::new(Arc::clone(&gw)),
            Requester::unidentified(test_tenant()),
            test_namespace(),
        )
    };
    let before = nfs();
    named(&log, &gw, "old", 64).await;

    log.keyless.store(true, Ordering::SeqCst);
    before.rename_file("old", "new").await.unwrap_err();
    assert!(before.lookup_by_name("old").await.unwrap().is_some());
    log.keyless.store(false, Ordering::SeqCst);

    // Without the hydrator this node's store never has it: no answer.
    let written = log.appended.lock().unwrap().len();
    let wait = std::time::Duration::from_millis(100);
    let answer = tokio::time::timeout(wait, before.rename_file("old", "new")).await;
    assert!(answer.is_err(), "{answer:?}");
    let renames = log.appended.lock().unwrap().split_off(written);
    assert_eq!(renames.len(), 1);
    assert_eq!(renames[0].delta.operation, OperationType::Rename);
    assert!(nfs().lookup_by_name("new").await.unwrap().is_none());

    log.appended.lock().unwrap().extend(renames);
    last_incorporated(&log, &gw).await;
    assert!(nfs().lookup_by_name("new").await.unwrap().is_some());
    assert!(nfs().lookup_by_name("old").await.unwrap().is_none());
}

/// A row that was acknowledged but whose delta never enters the log (a native
/// retry the intent store took for a duplicate) must not decide a condition:
/// the barrier the conditional write has met covers it.
#[tokio::test]
async fn a_condition_is_not_judged_on_a_write_that_never_entered_the_log() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    let (tenant, ns) = (test_tenant(), test_namespace());
    let put = |conditional| {
        let mut req = write_req(WriteSurface::S3, vec![1; 64]);
        req.conditional = conditional;
        gw.write(req)
    };
    let logged = put(None).await.unwrap().composition_id;
    let lost = put(None).await.unwrap().composition_id;
    incorporated(&log, &gw, logged).await;

    let on_lost = put(Some(WriteConditional::IfMatch(lost))).await;
    assert!(matches!(on_lost, Err(GatewayError::PreconditionFailed(_))));
    let on_logged = put(Some(WriteConditional::IfMatch(logged)));
    hydrated(&log, &gw, on_logged).await.unwrap();
    let deleted = hydrated(
        &log,
        &gw,
        gw.delete_by_name(unidentified(tenant), ns, "obj"),
    );
    assert!(deleted.await.unwrap());
    let on_none = put(Some(WriteConditional::IfNoneMatch));
    hydrated(&log, &gw, on_none).await.unwrap();
}

/// A node that gets a base while its write waits never judges that write. The
/// rows it got say what became of it, or nobody can tell.
#[tokio::test]
async fn a_conditional_write_that_this_node_did_not_judge() {
    let log = Arc::new(kiseki_log::MemShardStore::new());
    let shard = test_shard();
    log.create_shard(shard, test_tenant(), NodeId(1), ShardConfig::default());
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let node = || {
        let chunks = Meeting {
            inner: kiseki_chunk::arc_async(ChunkStore::new()),
            both: Arc::clone(&both),
        };
        setup_over(Arc::clone(&log) as _, Arc::new(chunks), None, Vec::new())
    };
    let (here, there) = (node(), node());
    let follower =
        kiseki_composition::HydratorRegistry::new(there.compositions_handle(), log.clone(), None);
    (follower.with_name_keys(hydrate::tenant_keys())).register(shard);
    let put = |gw, first: u8| {
        let mut req = write_req(WriteSurface::S3, vec![first; 64]);
        req.conditional = Some(WriteConditional::IfNoneMatch);
        let gw: &InMemoryGateway = gw;
        gw.write(req)
    };
    let bases = async {
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let from = there.compositions_handle();
            let base = from.with_storage_locked(|s| s.export_shard_base(shard));
            let (base, to) = (base.unwrap(), here.compositions_handle());
            let at = base.last_applied;
            to.with_storage_locked(|s| s.install_shard_base(base, &[]))
                .unwrap();
            to.base_installed(shard);
            to.set_applied(shard, at);
            to.hydration().notify_applied();
        }
    };
    let races = async {
        let (mut made, mut unknown) = (0, 0);
        for first in 0..10 {
            let (ours, theirs) = if first % 2 == 0 {
                tokio::join!(put(&here, first), put(&there, first))
            } else {
                let (theirs, ours) = tokio::join!(put(&there, first), put(&here, first));
                (ours, theirs)
            };
            let name =
                here.lookup_object_by_name(unidentified(test_tenant()), test_namespace(), "obj");
            let name = name.await.unwrap().expect("one of them has the name");
            match (ours, theirs) {
                (Ok(ours), Err(GatewayError::PreconditionFailed(_))) => {
                    assert_eq!(name, ours.composition_id);
                    made += 1;
                }
                (Err(GatewayError::ServiceUnavailable(_)), Ok(theirs)) => {
                    assert_eq!(name, theirs.composition_id);
                    unknown += 1;
                }
                other => panic!("race {first}: {other:?}"),
            }
            let gone = there.delete_by_name(unidentified(test_tenant()), test_namespace(), "obj");
            assert!(gone.await.unwrap());
        }
        (made, unknown)
    };
    let (made, unknown) = tokio::select! {
        () = bases => unreachable!(),
        counts = races => counts,
    };
    assert!(made > 0 && unknown > 0, "{made} made, {unknown} unknown");
}

/// Without a name there is nothing that the condition could hold for.
#[tokio::test]
async fn a_condition_without_a_name_is_refused() {
    let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    for on in [
        WriteConditional::IfNoneMatch,
        WriteConditional::IfMatch(kiseki_common::ids::CompositionId(uuid::Uuid::nil())),
    ] {
        let mut req = write_req(WriteSurface::Native, vec![1; 64]);
        (req.name, req.conditional) = (None, Some(on));
        let answer = gw.write(req).await;
        assert!(matches!(answer, Err(GatewayError::InvalidArgument(_))));
    }
    assert_eq!(log.sync_calls.load(Ordering::SeqCst), 0);
    assert_eq!(log.intent_calls.load(Ordering::SeqCst), 0);
}

/// A single node has no Raft and no intents to drain, but its store follows
/// its log through the hydrator all the same. A condition on an object that
/// was just acknowledged must see that object, applied here yet or not.
#[tokio::test]
async fn a_condition_without_raft_sees_the_write_acknowledged_before_it() {
    let log = Arc::new(kiseki_log::MemShardStore::new());
    log.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );
    let gw = setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>);
    kiseki_composition::HydratorRegistry::new(gw.compositions_handle(), log, None)
        .with_name_keys(hydrate::tenant_keys())
        .register(test_shard());
    let put = |name: String, conditional| {
        let mut req = write_req(WriteSurface::S3, vec![1; 64]);
        (req.name, req.conditional) = (Some(name), conditional);
        gw.write(req)
    };
    let refused = |r| matches!(r, Err(GatewayError::PreconditionFailed(_)));
    for i in 0..10 {
        let name = || format!("k{i}");
        let first = put(name(), None).await.unwrap().composition_id;
        assert!(refused(
            put(name(), Some(WriteConditional::IfNoneMatch)).await
        ));
        let on_first = || Some(WriteConditional::IfMatch(first));
        put(name(), on_first()).await.unwrap();
        assert!(refused(put(name(), on_first()).await));
    }
}

/// A node's chunks. A write of them waits until the other node writes some
/// too: both have looked at the name by then, and the log has neither.
struct Meeting {
    inner: Arc<dyn AsyncChunkOps>,
    both: Arc<tokio::sync::Barrier>,
}

#[async_trait::async_trait]
impl AsyncChunkOps for Meeting {
    async fn write_chunk(&self, envelope: Envelope, pool: &str) -> Result<bool, ChunkError> {
        self.both.wait().await;
        self.inner.write_chunk(envelope, pool).await
    }
    async fn read_chunk(&self, id: &ChunkId, len: Option<u64>) -> Result<Envelope, ChunkError> {
        self.inner.read_chunk(id, len).await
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
    async fn set_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.set_retention_hold(id, name).await
    }
    async fn release_retention_hold(&self, id: &ChunkId, name: &str) -> Result<(), ChunkError> {
        self.inner.release_retention_hold(id, name).await
    }
    async fn gc(&self) -> u64 {
        self.inner.gc().await
    }
    async fn refcount(&self, id: &ChunkId) -> Result<u64, ChunkError> {
        self.inner.refcount(id).await
    }
}

/// Two nodes judge a condition on one name at the same time, each on its own
/// store. Both find that it holds; the log's order says for whom.
#[tokio::test]
async fn of_two_conditional_writes_on_two_nodes_one_is_made() {
    let log = Arc::new(kiseki_log::MemShardStore::new());
    let (shard, owner) = (test_shard(), test_tenant());
    log.create_shard(shard, owner, NodeId(1), ShardConfig::default());
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let node = || {
        let chunks = Meeting {
            inner: kiseki_chunk::arc_async(ChunkStore::new()),
            both: Arc::clone(&both),
        };
        let gw = setup_over(Arc::clone(&log) as _, Arc::new(chunks), None, Vec::new());
        let registry =
            kiseki_composition::HydratorRegistry::new(gw.compositions_handle(), log.clone(), None);
        registry
            .with_name_keys(hydrate::tenant_keys())
            .register(shard);
        gw
    };
    let nodes = [node(), node()];
    let refused = |r: &Result<_, _>| matches!(r, Err(GatewayError::PreconditionFailed(_)));
    for i in 0..20_u8 {
        let mut on = WriteConditional::IfNoneMatch;
        for round in 0..3 {
            let data = vec![i * 3 + round; 64];
            let put = |gw| {
                let mut req = write_req(WriteSurface::S3, data.clone());
                (req.name, req.conditional) = (Some(format!("k{i}")), Some(on.clone()));
                let gw: &InMemoryGateway = gw;
                gw.write(req)
            };
            let both = tokio::join!(put(&nodes[0]), put(&nodes[1]));
            let made = match &both {
                (Ok(made), other) | (other, Ok(made)) if refused(other) => made.composition_id,
                _ => panic!("name {i}, round {round}: {both:?}"),
            };
            for gw in &nodes {
                let name = format!("k{i}");
                let named = gw.lookup_object_by_name(unidentified(owner), test_namespace(), &name);
                assert_eq!(named.await.unwrap(), Some(made), "name {i}, round {round}");
            }
            on = WriteConditional::IfMatch(made);
        }
    }
}

/// I-V2: what an NFS name leads to, when this node is not the only one that
/// changes it. Two `NfsContext`s over one store are two nodes.
mod nfs_names {
    use super::*;
    use kiseki_common::ids::CompositionId;
    use kiseki_composition::node::NamedChange;
    use kiseki_gateway::nfs::NfsGateway;
    use kiseki_gateway::nfs_ops::{CreateHow, NfsContext};
    use kiseki_gateway::ops::{FileRef, Tells};
    use kiseki_log::delta::OperationType;

    type Gw = Arc<InMemoryGateway>;
    type Node = Arc<NfsContext<Gw>>;

    fn env() -> (Arc<DecoupledSpyLog>, Gw) {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let gw = Arc::new(setup(Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>));
        (log, gw)
    }

    fn node(gw: &Gw) -> Node {
        let gateway = NfsGateway::new(Arc::clone(gw));
        Arc::new(NfsContext::new(
            gateway,
            Requester::unidentified(test_tenant()),
            test_namespace(),
        ))
    }

    /// As [`env`], with a log and a hydrator behind it: what is acknowledged
    /// is applied, and a barrier waits for it.
    fn live() -> (Arc<DecoupledSpyLog>, Gw) {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        let store = Arc::new(kiseki_log::MemShardStore::new());
        let config = ShardConfig::default();
        store.create_shard(test_shard(), test_tenant(), NodeId(1), config);
        assert!(log.behind.set(Arc::clone(&store)).is_ok());
        let ops = Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>;
        let gw = Arc::new(setup_with_staleness(ops, Some(0), Vec::new()));
        kiseki_composition::HydratorRegistry::new(gw.compositions_handle(), store, None)
            .with_name_keys(hydrate::tenant_keys())
            .register(test_shard());
        (log, gw)
    }

    type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

    /// Run `op` when the log gets to `hook`, which goes on when `op` ends, or
    /// after a while if `op` waits for it.
    fn beside<T: Send + 'static>(
        hook: &Hook,
        op: impl std::future::Future<Output = T> + Send + 'static,
    ) -> tokio::task::JoinHandle<T> {
        let (start, started) = tokio::sync::oneshot::channel::<()>();
        let (end, ended) = std::sync::mpsc::channel::<()>();
        *hook.lock().unwrap() = Some(Box::new(move || {
            start.send(()).unwrap();
            let wait = std::time::Duration::from_millis(100);
            tokio::task::block_in_place(|| ended.recv_timeout(wait)).ok();
        }));
        tokio::spawn(async move {
            started.await.unwrap();
            let result = op.await;
            end.send(()).ok();
            result
        })
    }

    /// Open `name`, empty or new, and store `data` in it. The handle stays
    /// open.
    async fn open(n: &Node, name: &str, data: &[u8]) -> [u8; 32] {
        let how = CreateHow::Unchecked { size: Some(0) };
        let fh = n.open_or_create(name, how).await.unwrap();
        write(n, &fh, 0, data).await;
        fh
    }

    async fn write(n: &Node, fh: &[u8; 32], offset: u64, data: &[u8]) {
        n.buffer_write(fh, offset, data).await.unwrap();
        n.flush_writes(fh).await.unwrap().unwrap();
        n.posix_read_floor().await.unwrap();
    }

    fn id_of(fh: &[u8; 32]) -> CompositionId {
        CompositionId(uuid::Uuid::from_slice(&fh[..16]).unwrap())
    }

    /// The name that the file of a handle has now.
    async fn name_of(n: &Node, fh: &[u8; 32]) -> Option<String> {
        let (tenant, ns, file) = (test_tenant(), test_namespace(), FileRef::Id(id_of(fh)));
        let now = n.gateway.file_now(
            unidentified(tenant),
            ns,
            file,
            ReadSurface::Posix,
            Tells::Nothing,
        );
        now.await.unwrap().map(|f| f.name)
    }

    async fn put(
        log: &DecoupledSpyLog,
        gw: &Gw,
        _: &Node,
        name: &str,
        len: usize,
    ) -> CompositionId {
        named(log, gw, name, len).await
    }

    fn operations(log: &DecoupledSpyLog) -> Vec<OperationType> {
        let appended = log.appended.lock().unwrap();
        appended.iter().map(|a| a.delta.operation).collect()
    }

    /// Apply the rename that was logged last.
    async fn apply_rename(log: &DecoupledSpyLog, gw: &Gw) {
        let last = log.appended.lock().unwrap().last().cloned().unwrap();
        assert_eq!(last.delta.operation, OperationType::Rename);
        assert_eq!(last.delta.shard_id, test_shard());
        last_incorporated(log, gw).await;
    }

    async fn size(n: &Node, name: &str) -> Option<u64> {
        let found = n.lookup_by_name(name).await.unwrap();
        found.map(|(_, attrs)| attrs.size)
    }

    fn stored(gw: &Gw, id: CompositionId) -> bool {
        let comps = gw.compositions_handle();
        comps.with_storage_locked(|s| s.get(id).unwrap()).is_some()
    }

    /// The log has the rename and only the answer was lost. The server asks
    /// for the retry itself, with `NFS4ERR_DELAY`.
    #[tokio::test]
    async fn a_repeated_rename_is_done() {
        let (log, gw) = env();
        let n = node(&gw);
        let id = put(&log, &gw, &n, "old", 64).await;
        log.keyless.store(true, Ordering::SeqCst);
        n.rename_file("old", "new").await.unwrap_err();
        log.keyless.store(false, Ordering::SeqCst);
        apply_rename(&log, &gw).await;
        let logged = operations(&log).len();
        n.rename_file("old", "new").await.unwrap();
        assert_eq!(operations(&log).len(), logged, "the retry logged something");
        assert!(stored(&gw, id));
        assert_eq!(size(&n, "new").await, Some(64));
        assert_eq!(size(&n, "old").await, None);
    }

    /// This node has come past the rename without judging it, as after it
    /// installed the shard's base. It does not know, so it does not say "done".
    #[tokio::test]
    async fn a_rename_that_this_node_did_not_judge_is_asked_again() {
        use kiseki_composition::persistent::HydrationBatch;
        let (log, gw) = env();
        let n = node(&gw);
        put(&log, &gw, &n, "old", 64).await;
        let comps = gw.compositions_handle();
        let base = HydrationBatch::advance(test_shard(), SequenceNumber(seq_of(2)));
        comps
            .with_storage_locked(|s| s.apply_hydration_batch(base))
            .unwrap();
        comps.set_applied(test_shard(), SequenceNumber(seq_of(2)));
        let unknown = n.rename_file("old", "new").await;
        assert!(matches!(unknown, Err(GatewayError::ServiceUnavailable(_))));
        apply_rename(&log, &gw).await;
        n.rename_file("old", "new").await.unwrap();
        assert_eq!(size(&n, "new").await, Some(64));
    }

    /// A change that this node has applied is answered, although others write
    /// on and this node falls behind the shard's end meanwhile: "ask again"
    /// would make the client find its own change and take it for another's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_known_outcome_is_answered_by_a_node_that_falls_behind() {
        let (log, gw) = live();
        let (tenant, ns) = (test_tenant(), test_namespace());
        let falls_behind = || {
            log.index_of.lock().unwrap().clear();
            let shard = Arc::clone(&log);
            *log.on_commit.lock().unwrap() = Some(Box::new(move || {
                shard.index_of.lock().unwrap().insert(test_shard(), FAR);
            }));
        };
        let node = kiseki_composition::node::NodeCreate {
            kind: kiseki_composition::node::NodeKind::Directory,
            ..Default::default()
        };
        falls_behind();
        let id = gw
            .create_node(unidentified(tenant), ns, "d", node)
            .await
            .unwrap();
        falls_behind();
        let change = |name: &str, to: Option<&str>| NamedChange {
            id: uuid::Uuid::new_v4(),
            namespace_id: ns,
            file: id,
            name: name.into(),
            to: to.map(str::to_owned),
        };
        gw.change_name(
            unidentified(tenant),
            change("d", Some("e")),
            &Sends::default(),
        )
        .await
        .unwrap();
        falls_behind();
        gw.change_name(unidentified(tenant), change("e", None), &Sends::default())
            .await
            .unwrap();
        assert!(!stored(&gw, id));
    }

    /// Another node renamed the file: its old name is gone here too, for
    /// every operation, although this node wrote the file.
    #[tokio::test]
    async fn a_name_that_another_node_renamed_is_gone() {
        let (_log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        let id = id_of(&a.write_named("old", vec![1; 64]).await.unwrap().0);
        let other = id_of(&b.write_named("other", vec![1; 32]).await.unwrap().0);
        b.rename_file("old", "new").await.unwrap();

        assert_eq!(size(&a, "old").await, None);
        let mut names: Vec<_> = a.readdir(&a.handles.pseudo_root_handle()).await.unwrap();
        names.sort_by(|x, y| x.name.cmp(&y.name));
        let names: Vec<_> = names.into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["new", "other"]);
        let gone = |r| matches!(r, Err(GatewayError::NotFound(_)));
        assert!(gone(a.rename_file("old", "other").await));
        assert!(gone(a.remove_file("old").await));
        // Not this client's change: of two that claim a file by renaming it,
        // one must see that the other has it.
        assert!(gone(a.rename_file("old", "new").await));
        assert!(stored(&gw, id) && stored(&gw, other));
        assert_eq!(size(&a, "other").await, Some(32));
        assert_eq!(size(&a, "new").await, Some(64));
    }

    #[tokio::test]
    async fn a_file_deleted_over_s3_cannot_be_renamed() {
        let (log, gw) = env();
        let a = node(&gw);
        put(&log, &gw, &a, "old", 64).await;
        let other = put(&log, &gw, &a, "other", 32).await;
        let (tenant, ns) = (test_tenant(), test_namespace());
        let deleted = hydrated(
            &log,
            &gw,
            gw.delete_by_name(unidentified(tenant), ns, "old"),
        );
        assert!(deleted.await.unwrap());
        let refused = a.rename_file("old", "other").await;
        assert!(matches!(refused, Err(GatewayError::NotFound(_))));
        assert!(stored(&gw, other));
    }

    /// Two nodes claim a file by renaming it, at the same time and to the same
    /// name or not: one of them has it, and the other is told.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_of_two_nodes_claims_a_file() {
        for (i, same) in [true, false].into_iter().enumerate() {
            let (log, gw) = live();
            let (a, b) = (node(&gw), node(&gw));
            let name = format!("job{i}");
            open(&a, &name, b"job").await;
            let theirs = if same { "mine" } else { "theirs" };
            let job = name.clone();
            let first = beside(
                &log.on_commit,
                async move { b.rename_file(&job, theirs).await },
            );
            let second = a.rename_file(&name, "mine").await;
            first.await.unwrap().unwrap();
            assert!(
                matches!(second, Err(GatewayError::NotFound(_))),
                "{second:?}"
            );
            assert_eq!(data(&a, theirs).await, b"job");
        }
    }

    /// A client that had no answer to its exclusive CREATE asks another node,
    /// while the first one still makes the file. It is told that it has it, and
    /// any other client that it does not.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn an_exclusive_create_asked_of_two_nodes_makes_one_file() {
        for (name, by, ours) in [("mine", 7, true), ("theirs", 8, false)] {
            let (log, gw) = live();
            let (a, b) = (node(&gw), node(&gw));
            let how = |v| CreateHow::Exclusive([v; 8]);
            let first = beside(&log.on_commit, async move {
                b.open_or_create(name, how(7)).await
            });
            let second = a.open_or_create(name, how(by)).await;
            let made = first.await.unwrap().unwrap();
            assert_eq!(second.ok(), ours.then_some(made));
        }
    }

    /// A file created on the old name while the rename is on its way is
    /// another file, and stays where it was created.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_created_on_the_old_name_meanwhile_stays_there() {
        let (log, gw) = live();
        let a = node(&gw);
        let writer = open(&a, "old", b"one").await;
        let c = Arc::clone(&a);
        let made = beside(&log.on_commit, async move {
            c.open_or_create("old", kiseki_gateway::nfs_ops::CreateHow::Guarded)
                .await
                .unwrap()
        });
        a.rename_file("old", "new").await.unwrap();
        let made = made.await.unwrap();
        write(&a, &made, 0, b"fresh").await;
        write(&a, &writer, 3, b" two three").await;
        assert_eq!(size(&a, "old").await, Some(5));
        assert_eq!(size(&a, "new").await, Some(13));
    }

    /// The new name is opened and written while the rename is on its way: that
    /// comes after it, and changes the renamed file. The handles agree.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_stored_on_the_new_name_meanwhile_agrees_with_the_log() {
        let (log, gw) = live();
        let a = node(&gw);
        let renamed = open(&a, "old", b"renamed").await;
        let c = Arc::clone(&a);
        let other = beside(
            &log.on_commit,
            async move { open(&c, "new", b"later").await },
        );
        a.rename_file("old", "new").await.unwrap();
        let other = other.await.unwrap();
        assert_eq!(size(&a, "new").await, Some(5));
        assert_eq!(name_of(&a, &other).await.as_deref(), Some("new"));
        assert_eq!(name_of(&a, &renamed).await.as_deref(), Some("new"));
        assert_eq!(size(&a, "old").await, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_files_renamed_onto_one_name_agree_with_the_log() {
        let (log, gw) = live();
        let a = node(&gw);
        let first = open(&a, "x", b"first").await;
        let last = open(&a, "y", b"last").await;
        let c = Arc::clone(&a);
        let other = beside(&log.on_commit, async move { c.rename_file("y", "n").await });
        a.rename_file("x", "n").await.unwrap();
        other.await.unwrap().unwrap();
        assert_eq!(size(&a, "n").await, Some(4));
        assert_eq!(name_of(&a, &last).await.as_deref(), Some("n"));
        assert_eq!(name_of(&a, &first).await, None);
        write(&a, &last, 4, b" and more").await;
        assert_eq!(size(&a, "n").await, Some(13));
    }

    /// A REMOVE and a rename of one file: one of them finds nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_remove_beside_a_rename_deletes_only_what_it_found() {
        let gone = |r: Result<(), _>| matches!(r, Err(GatewayError::NotFound(_)));
        for rename_first in [true, false] {
            let (log, gw) = live();
            let a = node(&gw);
            open(&a, "old", b"one").await;
            let c = Arc::clone(&a);
            let other = beside(&log.on_commit, async move {
                if rename_first {
                    c.remove_file("old").await
                } else {
                    c.rename_file("old", "new").await
                }
            });
            if rename_first {
                a.rename_file("old", "new").await.unwrap();
            } else {
                a.remove_file("old").await.unwrap();
            }
            assert!(gone(other.await.unwrap()));
            assert_eq!(size(&a, "new").await, rename_first.then_some(3));
            assert_eq!(size(&a, "old").await, None);
        }
    }

    /// A flush that ends after another file took the name leaves that file's
    /// handles alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_does_not_take_over_a_later_file() {
        let (log, gw) = live();
        let a = node(&gw);
        let writer = a
            .open_or_create("f", kiseki_gateway::nfs_ops::CreateHow::Guarded)
            .await
            .unwrap();
        a.buffer_write(&writer, 0, b"one").await.unwrap();
        let c = Arc::clone(&a);
        let later = beside(&log.on_commit, async move {
            c.remove_file("f").await.unwrap();
            c.open_or_create("f", kiseki_gateway::nfs_ops::CreateHow::Guarded)
                .await
                .unwrap()
        });
        let gone = a.flush_writes(&writer).await;
        assert!(matches!(gone, Err(GatewayError::NotFound(_))));
        let later = later.await.unwrap();
        assert_eq!(name_of(&a, &later).await.as_deref(), Some("f"));
        assert_eq!(name_of(&a, &writer).await, None);
        let (found, _) = a.lookup_by_name("f").await.unwrap().unwrap();
        assert_eq!(found, later);
        assert_eq!(size(&a, "f").await, Some(0));
    }

    /// What is written while a flush is on its way is stored by the next one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_write_during_a_flush_is_not_dropped() {
        let (log, gw) = live();
        let a = node(&gw);
        let fh = open(&a, "f", b"one").await;
        a.buffer_write(&fh, 3, b" two").await.unwrap();
        let c = Arc::clone(&a);
        let later = beside(&log.on_commit, async move {
            c.buffer_write(&fh, 7, b" three").await.unwrap();
        });
        a.flush_writes(&fh).await.unwrap();
        later.await.unwrap();
        assert_eq!(size(&a, "f").await, Some(7));
        a.flush_writes(&fh).await.unwrap();
        assert_eq!(size(&a, "f").await, Some(13));
    }

    /// Whichever comes first, the flush or the rename: what the flush stored
    /// is under the name the file has.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flush_and_a_rename_that_cross_agree_on_the_name() {
        for flush_first in [true, false] {
            let (log, gw) = live();
            let a = node(&gw);
            let fh = open(&a, "old", b"one ").await;
            let c = Arc::clone(&a);
            let other = beside(&log.on_commit, async move {
                if flush_first {
                    c.rename_file("old", "new").await.unwrap();
                } else {
                    c.buffer_write(&fh, 4, b"two ").await.unwrap();
                    c.flush_writes(&fh).await.unwrap().unwrap();
                }
            });
            if flush_first {
                a.buffer_write(&fh, 4, b"two ").await.unwrap();
                a.flush_writes(&fh).await.unwrap().unwrap();
            } else {
                a.rename_file("old", "new").await.unwrap();
            }
            other.await.unwrap();
            a.posix_read_floor().await.unwrap();
            assert_eq!(size(&a, "new").await, Some(8), "flush first: {flush_first}");
            assert_eq!(size(&a, "old").await, None);
            assert_eq!(name_of(&a, &fh).await.as_deref(), Some("new"));
        }
    }

    /// The client's next step, through any node, finds what is stored.
    async fn data(n: &Node, name: &str) -> Vec<u8> {
        n.posix_read_floor().await.unwrap();
        let (fh, _) = n.lookup_by_name(name).await.unwrap().unwrap();
        n.read(&fh, 0, 99).await.unwrap().data
    }

    /// The last write that was acknowledged gets into the log when the leader's
    /// barrier is asked for next, as it makes sure of.
    fn incorporate_at_the_barrier(log: &DecoupledSpyLog) {
        let store = Arc::clone(log.behind.get().unwrap());
        let write = log.intents.lock().unwrap().last().unwrap().append.clone();
        *log.on_barrier.lock().unwrap() = Some(Box::new(move || {
            let append = store.append_chunk_and_delta(write);
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(append).unwrap();
            });
        }));
    }

    /// Something gets into a directory while its removal is on the way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_directory_that_was_filled_meanwhile_stays() {
        let (log, gw) = live();
        let a = node(&gw);
        a.mkdir("d").await.unwrap();
        let mut put = write_req(WriteSurface::S3, b"put".to_vec());
        put.name = Some("d/x".into());
        gw.write(put).await.unwrap();
        incorporate_at_the_barrier(&log);
        let refused = a.rmdir("d").await;
        assert!(matches!(refused, Err(GatewayError::DirectoryNotEmpty)));
        assert_eq!(data(&a, "d/x").await, b"put");
    }

    /// Another node removes the file while a flush of it is on its way to the
    /// log. It stays removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_file_that_goes_during_its_flush_does_not_come_back() {
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        let fh = open(&a, "f", b"old").await;
        a.buffer_write(&fh, 0, b"new").await.unwrap();
        let removed = beside(&log.on_commit, async move { b.remove_file("f").await });
        let refused = a.flush_writes(&fh).await;
        removed.await.unwrap().unwrap();
        assert!(matches!(refused, Err(GatewayError::NotFound(_))));
        assert_eq!(size(&a, "f").await, None);
    }

    /// An S3 PUT is acknowledged before the log has it. A flush that starts
    /// after that stores the later content, and must keep the name.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_flush_comes_after_a_write_acknowledged_before_it() {
        let (log, gw) = live();
        let a = node(&gw);
        let fh = open(&a, "f", b"old").await;
        a.buffer_write(&fh, 0, b"flushed").await.unwrap();
        let mut put = write_req(WriteSurface::S3, b"put".to_vec());
        put.name = Some("f".into());
        gw.write(put).await.unwrap();
        incorporate_at_the_barrier(&log);
        a.flush_writes(&fh).await.unwrap().unwrap();
        assert!(log.on_barrier.lock().unwrap().is_none());
        assert_eq!(data(&a, "f").await, b"flushed");
    }

    /// The log has the flush and only the answer was lost. Another node has
    /// built on it since: the client's retry does not undo that.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_flush_does_not_replace_what_came_after_it() {
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        for (name, cut) in [("commit", false), ("cut", true), ("more", false)] {
            let fh = open(&a, name, b"old").await;
            a.buffer_write(&fh, 0, b"one ").await.unwrap();
            log.lost.store(true, Ordering::SeqCst);
            let lost = a.flush_writes(&fh).await;
            assert!(matches!(lost, Err(GatewayError::ServiceUnavailable(_))));
            b.posix_read_floor().await.unwrap();
            let (theirs, _) = b.lookup_by_name(name).await.unwrap().unwrap();
            write(&b, &theirs, 4, b"two").await;
            let logged = operations(&log).len();
            if cut {
                a.set_size(&fh, 6).await.unwrap();
                assert_eq!(data(&b, name).await, b"one tw");
                continue;
            }
            a.flush_writes(&fh).await.unwrap();
            assert_eq!(operations(&log).len(), logged);
            assert_eq!(data(&b, name).await, b"one two");
            // The next write starts from what is there now.
            write(&a, &fh, 7, b" three").await;
            assert_eq!(data(&b, name).await, b"one two three");
        }
    }

    /// Another node rotates the log, and somebody looks at the new one through
    /// this node: who has the old one open writes to the old one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_file_that_another_node_renamed_is_not_the_one_with_its_name_now() {
        let (_log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        for (i, (buffered, looked_up)) in
            [(true, true), (true, false), (false, true), (false, false)]
                .into_iter()
                .enumerate()
        {
            let (name, old) = (format!("log{i}"), format!("log{i}.1"));
            let fh = open(&a, &name, b"one ").await;
            if buffered {
                a.buffer_write(&fh, 4, b"two").await.unwrap();
            }
            b.posix_read_floor().await.unwrap();
            b.rename_file(name.as_str(), old.as_str()).await.unwrap();
            open(&b, &name, b"a new log").await;
            if looked_up {
                assert_eq!(data(&a, &name).await, b"a new log");
            }
            if !buffered {
                a.buffer_write(&fh, 4, b"two").await.unwrap();
            }
            a.flush_writes(&fh).await.unwrap().unwrap();
            for n in [&a, &b] {
                assert_eq!(data(n, &old).await, b"one two", "{buffered} {looked_up}");
                assert_eq!(data(n, &name).await, b"a new log");
            }
            assert_eq!(name_of(&a, &fh).await, Some(old));
        }
    }

    /// The log has the rename and only the answer was lost. Whoever looked at
    /// either name since, the retry is done, and a third one is a mistake.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_rename_is_done_after_others_looked() {
        let (log, gw) = live();
        let a = node(&gw);
        for look in ["old", "new"] {
            open(&a, "old", b"data").await;
            log.lost.store(true, Ordering::SeqCst);
            a.rename_file("old", "new").await.unwrap_err();
            a.posix_read_floor().await.unwrap();
            a.lookup_by_name(look).await.unwrap();
            a.rename_file("old", "new").await.unwrap();
            assert_eq!(data(&a, "new").await, b"data");
            let again = a.rename_file("old", "new").await;
            assert!(matches!(again, Err(GatewayError::NotFound(_))));
        }
    }

    /// Log rotation beside a slow flush: the rename, then a new file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_slow_flush_stays_with_its_file_when_the_log_is_rotated() {
        let (log, gw) = live();
        let a = node(&gw);
        let fh = open(&a, "log", b"one ").await;
        let c = Arc::clone(&a);
        let other = beside(&log.on_commit, async move {
            c.rename_file("log", "log.1").await.unwrap();
            open(&c, "log", b"a new file").await
        });
        a.buffer_write(&fh, 4, b"two ").await.unwrap();
        a.flush_writes(&fh).await.unwrap().unwrap();
        let fresh = other.await.unwrap();
        assert_eq!(size(&a, "log.1").await, Some(8));
        assert_eq!(size(&a, "log").await, Some(10));
        assert_eq!(name_of(&a, &fh).await.as_deref(), Some("log.1"));
        assert_eq!(name_of(&a, &fresh).await.as_deref(), Some("log"));
    }

    /// A LOOKUP that began before a flush ended must not take the name off
    /// the handle that is being written, nor put the older object back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_lookup_beside_a_flush_leaves_the_writer_its_name() {
        let (log, gw) = live();
        let a = node(&gw);
        let fh = open(&a, "f", b"one ").await;
        let c = Arc::clone(&a);
        let other = beside(&log.on_index, async move {
            c.buffer_write(&fh, 4, b"two ").await.unwrap();
            c.flush_writes(&fh).await.unwrap().unwrap();
        });
        a.lookup_by_name("f").await.unwrap().unwrap();
        other.await.unwrap();
        assert_eq!(size(&a, "f").await, Some(8));
        write(&a, &fh, 8, b"more").await;
        assert_eq!(size(&node(&gw), "f").await, Some(12));
    }

    /// A node whose store is behind its own flush must not find the older
    /// object under the name and rename or serve that one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_rename_straight_after_a_flush_moves_what_was_flushed() {
        let (_log, gw) = live();
        let a = node(&gw);
        for i in 0..20 {
            let (old, new) = (format!("old{i}"), format!("new{i}"));
            let fh = open(&a, &old, b"one ").await;
            a.buffer_write(&fh, 4, b"two ").await.unwrap();
            a.flush_writes(&fh).await.unwrap().unwrap();
            a.rename_file(&old, &new).await.unwrap();
            assert!(a.lookup_by_name(&old).await.unwrap().is_none());
            assert_eq!(size(&a, &new).await, Some(8));
        }
    }

    /// RFC 8881 §18.26.3.
    #[tokio::test]
    async fn a_file_does_not_replace_a_directory() {
        let (_log, gw) = live();
        let a = node(&gw);
        a.write_named("f", vec![1; 64]).await.unwrap();
        a.mkdir("d").await.unwrap();
        let refused = a.rename_file("f", "d").await;
        assert!(matches!(refused, Err(GatewayError::IsADirectory)));
        let refused = a.rename_file("d", "f").await;
        assert!(matches!(refused, Err(GatewayError::NotADirectory)));
        assert_eq!(size(&a, "f").await, Some(64));
    }

    /// What is written over data that a rename or a COMMIT has flushed is
    /// stored too, although the file does not grow.
    #[tokio::test]
    async fn an_update_in_place_after_a_rename_is_stored() {
        let (_log, gw) = live();
        let a = node(&gw);
        let fh = a
            .open_or_create("f", kiseki_gateway::nfs_ops::CreateHow::Guarded)
            .await
            .unwrap();
        a.buffer_write(&fh, 0, b"aaaa").await.unwrap();
        a.rename_file("f", "g").await.unwrap();
        for data in [b"bbbb", b"cccc"] {
            write(&a, &fh, 0, data).await;
            let (stored, _) = node(&gw).lookup_by_name("g").await.unwrap().unwrap();
            let read = node(&gw).read(&stored, 0, 4).await;
            assert_eq!(read.unwrap().data, data);
        }
        assert!(a.flush_writes(&fh).await.unwrap().is_none());
    }

    /// The answer to a rename was lost, and somebody looked the new name up
    /// before the retry: the handle they got still writes the file.
    #[tokio::test]
    async fn a_lookup_before_a_repeated_rename_gives_a_handle_with_a_name() {
        let (log, gw) = env();
        let n = node(&gw);
        put(&log, &gw, &n, "old", 64).await;
        log.keyless.store(true, Ordering::SeqCst);
        n.rename_file("old", "new").await.unwrap_err();
        log.keyless.store(false, Ordering::SeqCst);
        apply_rename(&log, &gw).await;
        let (fh, _) = n.lookup_by_name("new").await.unwrap().unwrap();
        n.rename_file("old", "new").await.unwrap();
        assert_eq!(name_of(&n, &fh).await.as_deref(), Some("new"));
        assert_eq!(size(&n, "new").await, Some(64));
    }

    /// Another node renames a file and back: the handle that is open here
    /// and the one a LOOKUP gives lead to the name it has.
    #[tokio::test]
    async fn a_handle_follows_a_rename_on_another_node_and_back() {
        let (_log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        let fh = open(&a, "f", b"data").await;
        for (from, to) in [("f", "g"), ("g", "f")] {
            b.rename_file(from, to).await.unwrap();
            assert_eq!(size(&a, to).await, Some(4));
            assert_eq!(size(&a, from).await, None);
            assert_eq!(name_of(&a, &fh).await.as_deref(), Some(to));
        }
        let (found, _) = a.lookup_by_name("f").await.unwrap().unwrap();
        write(&a, &found, 0, b"longer data").await;
        assert_eq!(size(&b, "f").await, Some(11));
        assert_eq!(size(&b, "g").await, None);
    }

    /// A file that another one replaced is gone, and nothing is written to
    /// either through its handle.
    #[tokio::test]
    async fn a_write_to_a_replaced_file_is_refused() {
        let (_log, gw) = live();
        let a = node(&gw);
        for made_with_its_data in [false, true] {
            let fh = if made_with_its_data {
                // Its first object is still stored when it is replaced.
                a.write_named("f", b"data".to_vec()).await.unwrap();
                a.lookup_by_name("f").await.unwrap().unwrap().0
            } else {
                open(&a, "f", b"data").await
            };
            a.buffer_write(&fh, 0, b"late").await.unwrap();
            open(&a, "other", b"another").await;
            a.rename_file("other", "f").await.unwrap();
            assert_eq!(name_of(&a, &fh).await, None);
            let gone = |failed| matches!(failed, Some(GatewayError::NotFound(_)));
            assert!(gone(a.flush_writes(&fh).await.err()));
            assert!(gone(a.buffer_write(&fh, 0, b"late").await.err()));
            assert!(gone(a.read(&fh, 0, 9).await.err()));
            assert_eq!(data(&a, "f").await, b"another");
            a.remove_file("f").await.unwrap();
        }
    }

    /// Log rotation twice in a row, on another node: whoever has a log open
    /// writes to that one, under whatever name it has by now.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_open_file_is_the_same_file_after_two_rotations() {
        let (_log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        let first = open(&a, "log", b"1").await;
        b.rename_file("log", "log.1").await.unwrap();
        let second = open(&b, "log", b"2").await;
        a.buffer_write(&second, 1, b"b").await.unwrap();
        a.buffer_write(&first, 1, b"a").await.unwrap();
        b.rename_file("log.1", "log.2").await.unwrap();
        b.rename_file("log", "log.1").await.unwrap();
        open(&b, "log", b"3").await;
        for fh in [&first, &second] {
            a.flush_writes(fh).await.unwrap().unwrap();
        }
        for (name, want) in [("log", "3"), ("log.1", "2b"), ("log.2", "1a")] {
            assert_eq!(data(&b, name).await, want.as_bytes(), "{name}");
        }
    }

    /// A stable WRITE and a new size are answered once they are stored. The
    /// client that had no answer repeats them, and the log has them already:
    /// what others stored since stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_repeated_stable_write_does_not_undo_what_came_after_it() {
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        for (name, stored, want) in [("write", "one ", "one two"), ("size", "ol", "ol\0\0two")] {
            let fh = open(&a, name, b"old ").await;
            let ask = async || match name {
                "write" => a.write_at(&fh, 0, b"one ", 2).await.map(|_| ()),
                _ => a.set_size(&fh, 2).await,
            };
            log.lost.store(true, Ordering::SeqCst);
            let lost = ask().await;
            assert!(matches!(lost, Err(GatewayError::ServiceUnavailable(_))));
            assert_eq!(data(&b, name).await, stored.as_bytes());
            write(&b, &fh, 4, b"two").await;
            let logged = operations(&log).len();
            ask().await.unwrap();
            assert_eq!(operations(&log).len(), logged);
            assert_eq!(data(&b, name).await, want.as_bytes());
        }
    }

    /// The log has the change and only the answer was lost. The retry is done,
    /// once, and leaves alone what has the name since. So it is if this node
    /// has forgotten what became of the change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_of_a_name_that_was_made_is_not_made_again() {
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        for (to, forgotten) in [
            (None, false),
            (None, true),
            (Some("g"), false),
            (Some("g"), true),
        ] {
            let ask = async || match to {
                Some(to) => a.rename_file("f", to).await,
                None => a.remove_file("f").await,
            };
            for made_anew in [false, true] {
                open(&a, "f", b"data").await;
                log.lost.store(true, Ordering::SeqCst);
                ask().await.unwrap_err();
                a.posix_read_floor().await.unwrap();
                if made_anew {
                    open(&b, "f", b"another").await;
                }
                if forgotten {
                    gw.compositions_handle().hydration().forget_outcomes();
                }
                ask().await.unwrap();
                if let Some(to) = to {
                    assert_eq!(data(&b, to).await, b"data");
                }
                if made_anew {
                    assert_eq!(data(&b, "f").await, b"another");
                    b.remove_file("f").await.unwrap();
                }
                assert!(matches!(ask().await, Err(GatewayError::NotFound(_))));
            }
        }
    }

    /// `I-L16`: the server asks for the retry (`NFS4ERR_DELAY`) while the first
    /// send is on its way to the log, or after that was lost. The floor may have
    /// passed it by then. The log has the change once, and it is made.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_is_sent_again_is_in_the_log_once() {
        let (log, gw) = live();
        let a = node(&gw);
        for (dropped, overtaken) in [(false, false), (false, true), (true, false), (true, true)] {
            for kind in ["flush", "rename", "remove"] {
                let case = format!("{kind} dropped={dropped} overtaken={overtaken}");
                let fh = open(&a, "f", b"old").await;
                a.buffer_write(&fh, 0, b"new").await.unwrap();
                if kind != "flush" {
                    a.flush_writes(&fh).await.unwrap();
                }
                let ask = async || match kind {
                    "flush" => a.flush_writes(&fh).await.map(|_| ()),
                    "rename" => a.rename_file("f", "g").await,
                    _ => a.remove_file("f").await,
                };
                let logged = operations(&log).len();
                log.dropped.store(dropped, Ordering::SeqCst);
                log.delay.store(true, Ordering::SeqCst);
                let first = ask().await;
                assert!(
                    matches!(first, Err(GatewayError::ServiceUnavailable(_))),
                    "{case}"
                );
                assert_eq!(operations(&log).len(), logged, "{case}");
                log.overtaken.store(overtaken, Ordering::SeqCst);
                ask().await.unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(operations(&log).len(), logged + 1, "{case}");
                let (kept, gone) = match kind {
                    "flush" => (Some("f"), None),
                    "rename" => (Some("g"), Some("f")),
                    _ => (None, Some("f")),
                };
                if let Some(name) = kept {
                    assert_eq!(data(&a, name).await, b"new", "{case}");
                    a.remove_file(name).await.unwrap();
                }
                if let Some(name) = gone {
                    assert_eq!(size(&a, name).await, None, "{case}");
                }
            }
        }
    }

    /// The first send got into the log late, and then somebody gave the file its
    /// old name back. The log can no longer tell that it has the change. This
    /// node can: it judged it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_change_that_was_undone_since_is_not_made_again() {
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        open(&a, "f", b"data").await;
        log.delay.store(true, Ordering::SeqCst);
        a.rename_file("f", "g").await.unwrap_err();
        log.overtaken.store(true, Ordering::SeqCst);
        let logged = operations(&log).len();
        let back = beside(
            &log.on_judging,
            async move { b.rename_file("g", "f").await },
        );
        a.rename_file("f", "g").await.unwrap();
        back.await.unwrap().unwrap();
        assert_eq!(operations(&log).len(), logged + 2, "there and back");
        assert_eq!(data(&a, "f").await, b"data");
    }

    /// The first send came to the log when the file had another name, and was
    /// refused. That is its answer, also when the log can no longer tell.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_was_refused_is_not_sent_as_another() {
        use kiseki_composition::node::NamedChange;
        let (log, gw) = live();
        let (a, b) = (node(&gw), node(&gw));
        let change = NamedChange {
            id: uuid::Uuid::new_v4(),
            namespace_id: a.namespace_id,
            file: id_of(&open(&a, "f", b"data").await),
            name: "f".into(),
            to: Some("g".into()),
        };
        let sends = Sends::default();
        log.delay.store(true, Ordering::SeqCst);
        let sent = gw
            .change_name(unidentified(a.tenant_id), change.clone(), &sends)
            .await;
        sent.unwrap_err();
        let (late, seq) = log.delayed.lock().unwrap().take().unwrap();
        b.rename_file("f", "h").await.unwrap();
        log.enter_once(late, seq).await.unwrap();
        b.rename_file("h", "f").await.unwrap();
        log.overtaken.store(true, Ordering::SeqCst);
        let logged = operations(&log).len();
        let again = gw
            .change_name(unidentified(a.tenant_id), change, &sends)
            .await;
        assert_eq!(operations(&log).len(), logged, "{again:?}");
        again.unwrap_err();
        assert_eq!(data(&a, "f").await, b"data");
    }

    /// Bring the first send to the log at the `nth` time from now that its
    /// leader is asked for something.
    fn deliver_at(log: &Arc<DecoupledSpyLog>, nth: usize) {
        for hook in [&log.on_barrier, &log.on_index] {
            let here = Arc::clone(log);
            *hook.lock().unwrap() = Some(Box::new(move || deliver_now_or_at(&here, nth)));
        }
    }

    fn deliver_now_or_at(here: &Arc<DecoupledSpyLog>, nth: usize) {
        if nth > 0 {
            return deliver_at(here, nth - 1);
        }
        let late = here.delayed.lock().unwrap().take();
        if let Some((req, seq)) = late {
            tokio::task::block_in_place(|| {
                let sent = here.enter_once(req, seq);
                tokio::runtime::Handle::current().block_on(sent).unwrap();
            });
        }
    }

    /// The first send gets into the log while the client's second request looks
    /// for the file. That is not "no such file": the change was made.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_change_that_is_made_while_it_is_asked_again_is_done() {
        for to in [Some("g"), None] {
            for nth in 0..12 {
                let (log, gw) = live();
                let a = node(&gw);
                open(&a, "f", b"data").await;
                let ask = async || match to {
                    Some(to) => a.rename_file("f", to).await,
                    None => a.remove_file("f").await,
                };
                let logged = operations(&log).len();
                log.delay.store(true, Ordering::SeqCst);
                ask().await.unwrap_err();
                deliver_at(&log, nth);
                let again = ask().await;
                assert!(again.is_ok(), "{to:?}, question {nth}: {again:?}");
                assert_eq!(operations(&log).len(), logged + 1, "{to:?} {nth}");
            }
        }
    }

    /// A node that takes its base from another one never hears what became of a
    /// change. The file tells: here somebody else made the same change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_only_the_file_tells_of_is_done() {
        use kiseki_composition::node::NamedChange;
        for to in [Some("g"), None] {
            let (log, gw) = live();
            let a = node(&gw);
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: a.namespace_id,
                file: id_of(&open(&a, "f", b"data").await),
                name: "f".into(),
                to: to.map(Into::into),
            };
            let sends = Sends::default();
            log.delay.store(true, Ordering::SeqCst);
            let sent = gw
                .change_name(unidentified(a.tenant_id), change.clone(), &sends)
                .await;
            sent.unwrap_err();
            log.dropped.store(true, Ordering::SeqCst);
            let same = NamedChange {
                id: uuid::Uuid::new_v4(),
                ..change.clone()
            };
            let made = gw
                .change_name(unidentified(a.tenant_id), same, &Sends::default())
                .await;
            made.unwrap();
            let logged = operations(&log).len();
            let new = Sends::default();
            let first = gw
                .change_name(unidentified(a.tenant_id), change.clone(), &new)
                .await;
            assert!(matches!(first, Err(GatewayError::NotFound(_))), "{first:?}");
            let again = gw
                .change_name(unidentified(a.tenant_id), change, &sends)
                .await;
            assert!(again.is_ok(), "{to:?}: {again:?}");
            assert_eq!(operations(&log).len(), logged, "{to:?}");
        }
    }

    /// The same change is sent twice, before the first is known to be made.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_is_sent_twice_is_made_once() {
        use kiseki_composition::node::NamedChange;
        let (log, gw) = live();
        let a = node(&gw);
        let file = id_of(&open(&a, "f", b"data").await);
        let change = NamedChange {
            id: uuid::Uuid::new_v4(),
            namespace_id: a.namespace_id,
            file,
            name: "f".into(),
            to: Some("g".into()),
        };
        let sends = Sends::default();
        gw.change_name(unidentified(a.tenant_id), change.clone(), &sends)
            .await
            .unwrap();
        let logged = operations(&log).len();
        gw.change_name(unidentified(a.tenant_id), change.clone(), &sends)
            .await
            .unwrap();
        assert_eq!(operations(&log).len(), logged);
        assert_eq!(size(&a, "g").await, Some(4));
        // Also when the file has gone on to another name.
        a.rename_file("g", "h").await.unwrap();
        gw.change_name(unidentified(a.tenant_id), change, &sends)
            .await
            .unwrap();
        assert_eq!(size(&a, "h").await, Some(4));
    }
}

/// ADR-033 §3a: a shard is cut while a change is on its way into its log.
mod across_a_cut {
    use super::*;
    use kiseki_common::ids::CompositionId;
    use kiseki_common::shard_range::key_in_shard_range_bytes32;
    use kiseki_composition::composition::CompositionOps as _;
    use kiseki_composition::hydration_signal::Judged;
    use kiseki_composition::naming::NameKeySource as _;
    use kiseki_composition::node::NamedChange;
    use kiseki_composition::persistent::GivenPart;
    use kiseki_control::shard_topology::{NamespaceShardMapStore, ShardRange};
    use kiseki_log::delta::OperationType;
    use kiseki_log::MemShardStore;

    const N: ShardId = ShardId(uuid::Uuid::from_u128(0x51));
    const MID: [u8; 32] = [0x80; 32];
    const END: [u8; 32] = [0xff; 32];
    /// The entry that cuts. Before it come a write and a rename.
    const CUT: SequenceNumber = SequenceNumber(3);

    struct Env {
        log: Arc<DecoupledSpyLog>,
        shards: Arc<MemShardStore>,
        gw: Arc<InMemoryGateway>,
        file: CompositionId,
        chunk: kiseki_common::ids::ChunkId,
        /// Names whose keys go to the new shard, and names that stay.
        upper: [String; 3],
        lower: [String; 2],
        /// The object's.
        name: String,
    }

    fn map_the_new_shard(gw: &InMemoryGateway) {
        map_shards(gw, &[(test_shard(), [0; 32], MID), (N, MID, END)]);
    }

    fn map_one_shard(gw: &InMemoryGateway) {
        map_shards(gw, &[(test_shard(), [0; 32], END)]);
    }

    fn map_shards(gw: &InMemoryGateway, shards: &[(ShardId, [u8; 32], [u8; 32])]) {
        let range = |&(shard_id, range_start, range_end): &_| ShardRange {
            shard_id,
            range_start,
            range_end,
            leader_node: NodeId(1),
            members: vec![NodeId(1)],
        };
        let ranges = shards.iter().map(range).collect();
        let map = Arc::new(NamespaceShardMapStore::new());
        let ns = test_namespace().0.to_string();
        map.register_namespace_with_shards(&ns, test_tenant(), ranges)
            .unwrap();
        gw.set_shard_map(map, None);
    }

    /// Say nothing at the next place of the shard's log.
    async fn say_nothing(shards: &MemShardStore, like: &AppendDeltaRequest, shard: ShardId) {
        let mut nothing = like.clone();
        (nothing.shard_id, nothing.operation) = (shard, OperationType::Finalize);
        nothing.payload.clear();
        nothing.chunk_refs.clear();
        shards.append_delta(nothing).await.unwrap();
    }

    /// An object that was made under a lower name and has an upper one now. Its
    /// changes go by the lower one until the cut.
    async fn env() -> Env {
        env_with(false, true).await
    }

    async fn env_with(made_upper: bool, upper_now: bool) -> Env {
        let log = Arc::new(DecoupledSpyLog::with_intent_ok(true));
        log.counts.store(true, Ordering::SeqCst);
        let shards = Arc::new(MemShardStore::new());
        for shard in [test_shard(), N] {
            let config = ShardConfig::default();
            shards.create_shard(shard, test_tenant(), NodeId(1), config);
        }
        assert!(log.behind.set(Arc::clone(&shards)).is_ok());
        let ops = Arc::clone(&log) as Arc<dyn LogOps + Send + Sync>;
        let gw = Arc::new(setup_with_staleness(ops, Some(0), Vec::new()));
        let store = Arc::clone(&shards) as _;
        let hydrators =
            kiseki_composition::HydratorRegistry::new(gw.compositions_handle(), store, None)
                .with_name_keys(hydrate::tenant_keys());
        hydrators.register(test_shard());
        hydrators.register(N);

        let key = hydrate::tenant_keys()
            .name_key(test_tenant())
            .await
            .unwrap();
        let is_upper = |name: &String| key.token(test_namespace(), name).0 >= MID;
        let names = || (0..).map(|n| format!("n{n}"));
        let mut upper = names().filter(is_upper);
        let upper = [0; 3].map(|_| upper.next().unwrap());
        let mut lower = names().filter(|name| !is_upper(name));
        let lower = [0; 2].map(|_| lower.next().unwrap());
        let made = [&lower[1], &upper[2]][usize::from(made_upper)].clone();
        let name = [&lower[0], &upper[0]][usize::from(upper_now)].clone();
        let mut req = write_req(WriteSurface::Nfs, vec![1; 64]);
        req.name = Some(made.clone());
        let file = gw.write(req).await.unwrap().composition_id;
        let like = log.appended.lock().unwrap()[0].delta.clone();
        for _ in 0..CUT.0 {
            say_nothing(&shards, &like, N).await;
        }
        let chunk = like.chunk_refs[0].chunk_id;
        let env = Env {
            log,
            shards,
            gw,
            file,
            chunk,
            upper,
            lower,
            name,
        };
        env.change(&made, Some(&env.name)).await.unwrap();
        env
    }

    impl Env {
        async fn change(&self, name: &str, to: Option<&str>) -> Result<(), GatewayError> {
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: test_namespace(),
                file: self.file,
                name: name.into(),
                to: to.map(str::to_owned),
            };
            self.gw
                .change_name(unidentified(test_tenant()), change, &Sends::default())
                .await
        }

        /// Cut the shard, and tell this node's map of it if `mapped`.
        fn cut(&self, mapped: bool) -> impl FnOnce() + Send + 'static {
            let (gw, shards) = (Arc::clone(&self.gw), Arc::clone(&self.shards));
            let like = self.log.appended.lock().unwrap()[0].delta.clone();
            move || {
                let part = GivenPart {
                    from: test_shard(),
                    to: N,
                    start: MID,
                    end: END,
                    cut: CUT,
                    at: Some(CUT),
                };
                let store = gw.compositions_handle();
                store.with_storage_locked(|s| s.give_rows(&part)).unwrap();
                store.clear_cache();
                store.set_applied(N, CUT);
                store.set_applied(test_shard(), CUT);
                futures::executor::block_on(say_nothing(&shards, &like, test_shard()));
                if mapped {
                    map_the_new_shard(&gw);
                }
            }
        }

        fn map_the_new_shard(&self) {
            map_the_new_shard(&self.gw);
        }

        /// Cut the shard once the next entry is on its way to it.
        fn cut_before_the_next_entry(&self) {
            *self.log.on_commit.lock().unwrap() = Some(Box::new(self.cut(true)));
        }

        /// Cut the shard once the next write is on its way to it. It refuses
        /// what is not its own from then on, and this node's map follows later.
        fn cut_and_refuse(&self, map_follows: bool) {
            let (cut, gw) = (self.cut(false), Arc::clone(&self.gw));
            let shards = Arc::clone(&self.shards);
            *self.log.on_commit.lock().unwrap() = Some(Box::new(move || {
                cut();
                shards.update_shard_range(test_shard(), [0; 32], MID);
                shards.update_shard_range(N, MID, END);
                if map_follows {
                    std::thread::spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        map_the_new_shard(&gw);
                    });
                }
            }));
        }

        /// The shards that were given an entry since the cut was prepared.
        fn sent_to(&self, before: usize) -> Vec<ShardId> {
            let appended = self.log.appended.lock().unwrap();
            appended[before..]
                .iter()
                .map(|a| a.delta.shard_id)
                .collect()
        }

        fn row(&self) -> Option<kiseki_composition::Composition> {
            self.gw.compositions_handle().get(self.file).ok()
        }
    }

    /// @lemma I-L17. The entry comes behind the cut, where it says nothing about
    /// the object. The delete goes on in the new shard, and gives the
    /// reference up where it was counted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_follows_its_object() {
        for by_id in [true, false] {
            let env = env().await;
            env.cut_before_the_next_entry();
            let before = env.log.appended.lock().unwrap().len();
            if by_id {
                let deleted =
                    env.gw
                        .delete(unidentified(test_tenant()), test_namespace(), env.file);
                deleted.await.unwrap();
            } else {
                env.change(&env.upper[0], None).await.unwrap();
            }
            assert_eq!(env.sent_to(before), [test_shard(), N], "by id: {by_id}");
            assert!(env.row().is_none());
            let released = env.log.released.lock().unwrap().clone();
            assert_eq!(released, [(test_shard(), env.chunk)], "by id: {by_id}");
        }
    }

    /// `I-L16`: a change that a shard refused goes to the next one as it is: a
    /// send before this one may be in the log that both know. What the first
    /// shard took, and could not judge, goes there as another.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_keeps_its_sequence_unless_a_log_has_it() {
        for (refuses, same) in [(true, true), (false, false)] {
            // The key of the object's Create decides which shard takes it.
            let env = env_with(refuses, true).await;
            if refuses {
                env.cut_and_refuse(true);
            } else {
                env.cut_before_the_next_entry();
            }
            let before = env.log.sent_as.lock().unwrap().len();
            env.change(&env.upper[0], Some(&env.upper[1]))
                .await
                .unwrap();
            let sent = env.log.sent_as.lock().unwrap().split_off(before);
            let (first, last) = (sent[0], sent[sent.len() - 1]);
            assert_eq!((first.0, last.0), (test_shard(), N), "{refuses} {sent:?}");
            assert_eq!(first.1 == last.1, same, "{refuses}");
        }
    }

    /// No log took the first send, and before the second one somebody else made
    /// the same change. It is theirs: two clients cannot both claim a file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_change_that_no_log_took_is_not_done_by_another() {
        for to in [None, Some(1)] {
            let env = env_with(true, true).await;
            let refuse = env.cut(true);
            let (gw, shards) = (Arc::clone(&env.gw), Arc::clone(&env.shards));
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: test_namespace(),
                file: env.file,
                name: env.upper[0].clone(),
                to: to.map(|n: usize| env.upper[n].clone()),
            };
            *env.log.on_commit.lock().unwrap() = Some(Box::new(move || {
                refuse();
                shards.update_shard_range(test_shard(), [0; 32], MID);
                shards.update_shard_range(N, MID, END);
                tokio::task::block_in_place(|| {
                    let sends = Sends::default();
                    let other = gw.change_name(unidentified(test_tenant()), change, &sends);
                    tokio::runtime::Handle::current().block_on(other).unwrap();
                });
            }));
            let to = to.map(|n| env.upper[n].as_str());
            let mine = env.change(&env.upper[0], to).await;
            let missing = matches!(mine, Err(GatewayError::NotFound(_)));
            assert!(missing, "{to:?}: {mine:?}");
        }
    }

    /// I-C2: the append of a removal had no answer, and the log has it. Its
    /// references go, once, whether the client asks again or not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_without_an_answer_gives_up_its_references() {
        for asks_again in [false, true] {
            let env = env().await;
            let change = NamedChange {
                id: uuid::Uuid::new_v4(),
                namespace_id: test_namespace(),
                file: env.file,
                name: env.upper[0].clone(),
                to: None,
            };
            let sends = Sends::default();
            env.log.delay.store(true, Ordering::SeqCst);
            let sent = env
                .gw
                .change_name(unidentified(test_tenant()), change.clone(), &sends);
            sent.await.unwrap_err();
            let (late, seq) = env.log.delayed.lock().unwrap().take().unwrap();
            env.log.enter_once(late, seq).await.unwrap();
            if asks_again {
                let again = env
                    .gw
                    .change_name(unidentified(test_tenant()), change, &sends);
                again.await.unwrap();
            }
            let released = || env.log.released.lock().unwrap().clone();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while released().is_empty() && std::time::Instant::now() < until {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            assert_eq!(released(), [(test_shard(), env.chunk)], "{asks_again}");
        }
    }

    /// `I-L16`: what the first shard said of a change is not said of the send
    /// that goes to the next one. If this node never judges that (its base came
    /// from another node), it must ask the rows, and not send it once more.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_a_shard_could_not_judge_says_nothing_of_the_next_send() {
        let env = env_with(false, true).await;
        env.cut_before_the_next_entry();
        let change = NamedChange {
            id: uuid::Uuid::new_v4(),
            namespace_id: test_namespace(),
            file: env.file,
            name: env.upper[0].clone(),
            to: Some(env.upper[1].clone()),
        };
        let known = Arc::new(Mutex::new(None));
        let (log, gw) = (Arc::clone(&env.log), Arc::clone(&env.gw));
        let (of, tell) = (Judged::Change(change.id), Arc::clone(&known));
        *env.log.on_judging.lock().unwrap() = Some(Box::new(move || {
            let second = move || {
                let outcome = gw.compositions_handle().hydration().outcome(of);
                *tell.lock().unwrap() = Some(outcome);
            };
            *log.on_judging.lock().unwrap() = Some(Box::new(second));
        }));
        let sends = Sends::default();
        let made = env
            .gw
            .change_name(unidentified(test_tenant()), change, &sends);
        made.await.unwrap();
        assert_eq!(*known.lock().unwrap(), Some(None));
    }

    /// I-C2. An object can have more references than can be given up while the
    /// client waits. It is gone all the same, and the answer says so.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_delete_does_not_fail_over_its_references() {
        let env = env().await;
        env.log.releases_hang.store(true, Ordering::SeqCst);
        let deleted = env
            .gw
            .delete(unidentified(test_tenant()), test_namespace(), env.file);
        deleted.await.unwrap();
        assert!(env.row().is_none());
        assert_eq!(env.log.released.lock().unwrap().len(), 1);
    }

    /// I-C2. The new shard counts the references of what is written there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_object_is_counted_in_the_new_shard() {
        let env = env().await;
        env.cut(true)();
        let mut req = write_req(WriteSurface::Nfs, vec![2; 64]);
        req.name = Some(env.upper[1].clone());
        let made = env.gw.write(req).await.unwrap().composition_id;
        let chunk = {
            let appended = env.log.appended.lock().unwrap();
            let made = &appended.last().unwrap().delta;
            assert_eq!(made.shard_id, N);
            made.chunk_refs[0].chunk_id
        };
        let deleted = env
            .gw
            .delete(unidentified(test_tenant()), test_namespace(), made);
        deleted.await.unwrap();
        let released = env.log.released.lock().unwrap().clone();
        assert_eq!(released, [(N, chunk)]);
    }

    /// I-C2. Two deletes found the object, and the log has one before the other.
    /// Both are answered, and the references go once.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_later_of_two_deletes_releases_nothing() {
        let env = env().await;
        let gw = Arc::clone(&env.gw);
        let file = env.file;
        *env.log.on_commit.lock().unwrap() = Some(Box::new(move || {
            let first = gw.delete(unidentified(test_tenant()), test_namespace(), file);
            // Its own task may be on this thread.
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(first).unwrap();
            });
        }));
        let later = env
            .gw
            .delete(unidentified(test_tenant()), test_namespace(), file);
        later.await.unwrap();
        let released = env.log.released.lock().unwrap().clone();
        assert_eq!(released, [(test_shard(), env.chunk)]);
    }

    /// It was made under a name of the upper half and has a lower one now, so it
    /// stays: what is done to it later goes to the old shard.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_object_that_stays_can_be_deleted() {
        for by_id in [true, false] {
            let env = env_with(true, false).await;
            env.cut(true)();
            let before = env.log.appended.lock().unwrap().len();
            if by_id {
                let deleted =
                    env.gw
                        .delete(unidentified(test_tenant()), test_namespace(), env.file);
                deleted.await.unwrap();
            } else {
                env.change(&env.name, None).await.unwrap();
            }
            assert_eq!(env.sent_to(before), [test_shard()], "by id: {by_id}");
            assert!(env.row().is_none());
        }
    }

    /// The map had the new shard before this node came to the cut. The row that
    /// the delete saw does not say that its reference is counted elsewhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reference_is_released_where_it_was_counted() {
        let env = env_with(true, true).await;
        env.map_the_new_shard();
        *env.log.on_commit.lock().unwrap() = Some(Box::new(env.cut(false)));
        let before = env.log.appended.lock().unwrap().len();
        let deleted = env
            .gw
            .delete(unidentified(test_tenant()), test_namespace(), env.file);
        deleted.await.unwrap();
        assert_eq!(env.sent_to(before), [N]);
        let released = env.log.released.lock().unwrap().clone();
        assert_eq!(released, [(test_shard(), env.chunk)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_follows_its_object() {
        let env = env().await;
        env.cut_before_the_next_entry();
        let before = env.log.appended.lock().unwrap().len();
        let [now, next, _] = &env.upper;
        env.change(now, Some(next)).await.unwrap();
        assert_eq!(env.sent_to(before), [test_shard(), N]);
        let row = env.row().unwrap();
        assert!(key_in_shard_range_bytes32(&row.hashed_key, &MID, &END));
        assert_eq!(row.refs_in, Some(test_shard()));
        let found = env
            .gw
            .lookup_object_by_name(unidentified(test_tenant()), test_namespace(), next)
            .await;
        assert_eq!(found.unwrap(), Some(env.file));
    }

    /// ADR-033 §3a: the old shard refuses what went to the new one. Whatever the
    /// client asked for waits for the map, and is done there.
    #[tokio::test(flavor = "multi_thread")]
    async fn what_the_old_shard_refuses_goes_to_the_new_one() {
        for what in 0..5 {
            let env = env().await;
            map_one_shard(&env.gw);
            let (before, intents) = {
                let appended = env.log.appended.lock().unwrap();
                (appended.len(), env.log.intents.lock().unwrap().len())
            };
            let upload = env
                .gw
                .start_multipart(unidentified(test_tenant()), test_namespace(), &env.upper[1])
                .await
                .unwrap();
            env.gw.upload_part(&upload, 1, b"part").await.unwrap();
            env.cut_and_refuse(true);
            let mut write = write_req(WriteSurface::Nfs, vec![2; 64]);
            write.name = Some(env.upper[1].clone());
            match what {
                0 => {
                    env.gw.write(write).await.unwrap();
                }
                1 => {
                    write.surface = WriteSurface::S3;
                    env.gw.write(write).await.unwrap();
                }
                2 => {
                    let done = env.gw.complete_multipart(&upload, Some(&env.upper[1]));
                    done.await.unwrap();
                }
                3 => {
                    let deleted =
                        env.gw
                            .delete(unidentified(test_tenant()), test_namespace(), env.file);
                    deleted.await.unwrap();
                    assert!(env.row().is_none());
                }
                _ => {
                    let node = kiseki_composition::node::NodeCreate::default();
                    let (tenant, ns) = (test_tenant(), test_namespace());
                    let made = env
                        .gw
                        .create_node(unidentified(tenant), ns, &env.upper[1], node);
                    made.await.unwrap();
                }
            }
            let mut sent_to = env.sent_to(before);
            let intents = env.log.intents.lock().unwrap().split_off(intents);
            sent_to.extend(intents.iter().map(|i| i.append.delta.shard_id));
            assert_eq!(sent_to.last(), Some(&N), "{what}");
            let refused = &sent_to[..sent_to.len() - 1];
            assert!(refused.len() > 1, "{what}: it asks more than once");
            assert!(refused.iter().all(|s| *s == test_shard()), "{what}");
            // The new shard may have settled the first sequence.
            let seqs = intents.iter().map(|i| i.perspective_seq);
            assert!(seqs.is_sorted_by(|a, b| a < b), "{what}");
        }
    }

    /// The map does not come. The client is told to try again, and nothing is
    /// left that a reader would wait for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_write_is_retriable_when_the_map_does_not_come() {
        let refused = |surface| async move {
            let env = env().await;
            map_one_shard(&env.gw);
            env.cut_and_refuse(false);
            let mut write = write_req(surface, vec![2; 64]);
            write.name = Some(env.upper[1].clone());
            let refused = env.gw.write(write).await;
            assert!(
                matches!(refused, Err(GatewayError::ServiceUnavailable(_))),
                "{refused:?}"
            );
            assert_eq!(env.gw.compositions_handle().pending_len(), 0);
        };
        tokio::join!(refused(WriteSurface::Nfs), refused(WriteSurface::S3));
    }

    /// The two names were in one shard when the client asked, and are not now.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_that_the_cut_splits_is_refused() {
        let env = env().await;
        env.cut_before_the_next_entry();
        let refused = env.change(&env.upper[0], Some(&env.lower[1])).await;
        assert!(
            matches!(refused, Err(GatewayError::CrossShardRename)),
            "{refused:?}"
        );
        assert!(env.row().is_some());
    }
    /// @lemma I-L17, I-V3, I-CS2. This node's map does not have the new shard
    /// yet, and a write in it can be acknowledged: a read waits for it too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_node_with_an_old_map_waits_for_the_new_shard() {
        let env = env().await;
        let size = || {
            env.gw
                .attributes(unidentified(test_tenant()), test_namespace(), env.file)
        };
        // This one meets the POSIX floor and no other.
        let posix = || {
            env.gw.read(ReadRequest {
                who: Requester::unidentified(test_tenant()),
                namespace_id: test_namespace(),
                composition_id: env.file,
                offset: 0,
                length: 64,
                surface: ReadSurface::Posix,
            })
        };
        // Nothing is read from the shard before it is one of the namespace's.
        env.log.index_of.lock().unwrap().insert(N, FAR);
        assert_eq!(size().await.unwrap().size, 64);
        assert_eq!(posix().await.unwrap().data.len(), 64);

        env.cut(false)();
        let refused = |e: &GatewayError| matches!(e, GatewayError::ServiceUnavailable(_));
        assert!(size().await.is_err_and(|e| refused(&e)));
        assert!(posix().await.is_err_and(|e| refused(&e)));
        env.log.index_of.lock().unwrap().clear();
        assert_eq!(size().await.unwrap().size, 64);
        assert_eq!(posix().await.unwrap().data.len(), 64);
    }
}
