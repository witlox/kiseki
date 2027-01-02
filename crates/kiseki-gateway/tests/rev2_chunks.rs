#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 5c/5d (I-K4, ADR-003 Rev 2): the gateway seals each
//! chunk under a DEK derived from the master key AND a per-chunk secret,
//! and stores that secret only on the chunk reference, wrapped under the
//! tenant KEK. The master key alone opens nothing; a crypto-shredded
//! tenant's chunks stop opening; a reference without a secret is refused.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::AsyncChunkOps;
use kiseki_common::ids::{ChunkRef, CompositionId, NamespaceId, OrgId, ShardId};
use kiseki_common::rights::Requester;
use kiseki_common::tenancy::{DedupPolicy, KeyEpoch};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_composition::CompositionOps;
use kiseki_crypto::aead::Aead;
use kiseki_crypto::envelope::open_envelope;
use kiseki_crypto::keys::{SystemMasterKey, TenantKek};
use kiseki_crypto::object_key::{
    open_object, packed_len, unwrap_object_secret, WRAPPED_SECRET_LEN,
};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::{ControlReadIndex, InMemoryGateway, StalenessTerms};
use kiseki_gateway::ops::GatewayOps;
use kiseki_gateway::tenant_key_cache::{TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial};

const A: OrgId = OrgId(uuid::Uuid::from_u128(1));
const B: OrgId = OrgId(uuid::Uuid::from_u128(2));
const MASTER: [u8; 32] = [0x42; 32];

fn ns(tenant: OrgId) -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(100 + tenant.0.as_u128()))
}

#[derive(Default)]
struct Keys {
    shredded: Mutex<Vec<OrgId>>,
}

fn kek_of(tenant: OrgId) -> [u8; 32] {
    [0x10 + u8::try_from(tenant.0.as_u128()).unwrap(); 32]
}

#[async_trait::async_trait]
impl TenantKeyFetcher for Keys {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        if self.shredded.lock().unwrap().contains(&tenant) {
            return Err(DeltaCodecError::TenantShredded);
        }
        let t = u8::try_from(tenant.0.as_u128()).unwrap();
        TenantKeyMaterial::new(BTreeMap::from([(1, kek_of(tenant))]), [0x20 + t; 32])
    }
}

struct Fixture {
    gw: InMemoryGateway,
    chunks: Arc<dyn AsyncChunkOps>,
    keys: Arc<Keys>,
}

fn fixture() -> Fixture {
    fixture_with(DedupPolicy::TenantIsolated)
}

fn fixture_with(policy: DedupPolicy) -> Fixture {
    let compositions = CompositionStore::new();
    for t in [A, B] {
        compositions.add_namespace(Namespace {
            id: ns(t),
            tenant_id: t,
            shard_id: ShardId(uuid::Uuid::from_u128(1)),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),
            size_band_pools: NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        });
    }
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    let keys = Arc::new(Keys::default());
    let gw = InMemoryGateway::new_keyless(compositions, Arc::clone(&chunks))
        .with_dedup_policy(policy)
        // No plaintext cache: every read below must open a chunk.
        .with_decrypt_cache_ttl(Duration::ZERO);
    gw.install_master_key(SystemMasterKey::new(MASTER, KeyEpoch(1)));
    let slot = gw.master_key_slot();
    // TTL 5 s, but a shred verdict is seen on the next fetch; the tests
    // that shred build a fresh cache below.
    let cache = TenantKeyCache::new(
        Arc::clone(&keys) as Arc<dyn TenantKeyFetcher>,
        Arc::new(move || slot.load_full()),
        Duration::from_secs(5),
    );
    let gw = gw.with_tenant_keys(Arc::new(cache));
    Fixture { gw, chunks, keys }
}

async fn put(gw: &InMemoryGateway, tenant: OrgId, data: &[u8]) -> CompositionId {
    gw.write(kiseki_gateway::WriteRequest {
        who: Requester::unidentified(tenant),
        namespace_id: ns(tenant),
        data: data.to_vec(),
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
    .unwrap()
    .composition_id
}

async fn get(
    gw: &InMemoryGateway,
    tenant: OrgId,
    comp: CompositionId,
) -> Result<Vec<u8>, GatewayError> {
    gw.read(kiseki_gateway::ReadRequest {
        who: Requester::unidentified(tenant),
        namespace_id: ns(tenant),
        composition_id: comp,
        offset: 0,
        length: u64::MAX,
        surface: kiseki_gateway::ops::ReadSurface::Object,
    })
    .await
    .map(|r| r.data)
}

fn refs(gw: &InMemoryGateway, comp: CompositionId) -> Vec<ChunkRef> {
    gw.compositions_handle().get(comp).unwrap().chunks
}

/// Large enough to go to the chunk store, not the inline tier.
fn body(seed: u8) -> Vec<u8> {
    (0..256 * 1024)
        .map(|i| seed ^ u8::try_from(i % 251).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn chunks_round_trip_and_carry_a_wrapped_secret() {
    let f = fixture();
    let data = body(1);
    let comp = put(&f.gw, A, &data).await;
    assert_eq!(get(&f.gw, A, comp).await.unwrap(), data);
    for r in refs(&f.gw, comp) {
        assert_eq!(r.wrapped_secret.len(), WRAPPED_SECRET_LEN);
    }
}

/// I-K4: the envelope at rest does not open under the master key alone
/// (the Rev 1 derivation); it opens with the secret the tenant KEK
/// unwraps from the reference.
#[tokio::test(flavor = "multi_thread")]
async fn the_master_key_alone_opens_no_chunk() {
    let f = fixture();
    let data = body(2);
    let comp = put(&f.gw, A, &data).await;
    let r = refs(&f.gw, comp).remove(0);
    let env = f.chunks.read_chunk(&r.chunk_id, None).await.unwrap();
    let aead = Aead::new();
    let master = SystemMasterKey::new(MASTER, KeyEpoch(1));
    assert!(open_envelope(&aead, &master, &env).is_err());

    let kek = TenantKek::new(kek_of(A), KeyEpoch(1));
    let secret = unwrap_object_secret(&aead, &kek, &r.chunk_id.0, &r.wrapped_secret).unwrap();
    let plain = open_object(&aead, &master, &secret, &env).unwrap();
    assert_eq!(plain, data[..plain.len()]);
}

/// #110: tenant-isolated dedup keys on the tenant root, so the same
/// content gets a different chunk id per tenant.
#[tokio::test(flavor = "multi_thread")]
async fn dedup_is_confined_to_a_tenant() {
    let f = fixture();
    let data = body(3);
    let a = put(&f.gw, A, &data).await;
    let b = put(&f.gw, B, &data).await;
    assert_ne!(refs(&f.gw, a)[0].chunk_id, refs(&f.gw, b)[0].chunk_id);
    let a2 = put(&f.gw, A, &data).await;
    assert_eq!(
        refs(&f.gw, a)[0].chunk_id,
        refs(&f.gw, a2)[0].chunk_id,
        "same tenant dedups"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shredded_tenants_chunks_stop_opening() {
    let f = fixture();
    let comp = put(&f.gw, A, &body(4)).await;
    f.keys.shredded.lock().unwrap().push(A);
    // A cache entry lives for the TTL; this gateway's cache has not
    // expired, so read through a gateway whose cache is cold.
    let cold = TenantKeyCache::new(
        Arc::clone(&f.keys) as Arc<dyn TenantKeyFetcher>,
        {
            let slot = f.gw.master_key_slot();
            Arc::new(move || slot.load_full())
        },
        Duration::from_secs(5),
    );
    let gw = f.gw.with_tenant_keys(Arc::new(cold));
    let err = get(&gw, A, comp).await.unwrap_err();
    assert!(matches!(err, GatewayError::TenantShredded(_)), "{err:?}");
}

/// `I-K5`, clause (A): what two tenants have in common is stored once, and each of them has
/// a way of its own to it. The one that is shredded takes away only its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_shred_leaves_a_shared_chunk_to_the_other_tenant() {
    let f = fixture_with(DedupPolicy::CrossTenant);
    let data = body(7);
    let (a, b) = (put(&f.gw, A, &data).await, put(&f.gw, B, &data).await);
    let shared = refs(&f.gw, a).remove(0).chunk_id;
    assert_eq!(refs(&f.gw, b)[0].chunk_id, shared);
    assert_eq!(f.chunks.refcount(&shared).await.unwrap(), 2);
    f.keys.shredded.lock().unwrap().push(A);
    let slot = f.gw.master_key_slot();
    let cold = TenantKeyCache::new(
        Arc::clone(&f.keys) as Arc<dyn TenantKeyFetcher>,
        Arc::new(move || slot.load_full()),
        Duration::from_secs(5),
    );
    let gw = f.gw.with_tenant_keys(Arc::new(cold));
    let err = get(&gw, A, a).await.unwrap_err();
    assert!(matches!(err, GatewayError::TenantShredded(_)), "{err:?}");
    assert_eq!(get(&gw, B, b).await.unwrap(), data);
}

/// 5d: a reference with no secret (the phase 3 interim form) is refused,
/// not opened some other way.
#[tokio::test(flavor = "multi_thread")]
async fn a_reference_without_a_secret_is_refused() {
    let f = fixture();
    let comp = put(&f.gw, A, &body(5)).await;
    let stripped: Vec<ChunkRef> = refs(&f.gw, comp)
        .into_iter()
        .map(|r| ChunkRef::without_secret(r.chunk_id))
        .collect();
    f.gw.compositions_handle()
        .update(comp, stripped, 256 * 1024)
        .unwrap();
    let err = get(&f.gw, A, comp).await.unwrap_err();
    assert!(err.to_string().contains("no wrapped secret"), "{err:?}");
}

/// I-K15 / I-CC12 / theorem (N) shred line: cached plaintext must not
/// outlive the tenant key cache entry that opened it. The keys here were
/// fetched 59 s ago under a 60 s TTL; one read caches the plaintext
/// (decrypt-cache TTL 30 s); the tenant is shredded; once the key entry
/// has expired, a read must not be served from the plaintext cache.
#[tokio::test(flavor = "multi_thread")]
async fn cached_plaintext_does_not_outlive_its_key_entry() {
    use std::time::Instant;
    let f = fixture();
    let comp = put(&f.gw, A, &body(6)).await;

    let origin = Instant::now()
        .checked_sub(Duration::from_secs(59))
        .expect("monotonic clock has run for a minute");
    let offset = Arc::new(Mutex::new(Duration::ZERO));
    let clock = {
        let offset = Arc::clone(&offset);
        Arc::new(move || origin + *offset.lock().unwrap())
    };
    let cache = TenantKeyCache::new(
        Arc::clone(&f.keys) as Arc<dyn TenantKeyFetcher>,
        {
            let slot = f.gw.master_key_slot();
            Arc::new(move || slot.load_full())
        },
        Duration::from_secs(60),
    )
    .with_clock(clock);
    let gw =
        f.gw.with_tenant_keys(Arc::new(cache))
            .with_decrypt_cache_ttl(Duration::from_secs(30));

    // Fetch (at "59 s ago") and cache the plaintext.
    get(&gw, A, comp).await.unwrap();
    f.keys.shredded.lock().unwrap().push(A);
    // The key entry expires one real second from now; let it.
    *offset.lock().unwrap() = Duration::from_secs(61);
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let res = get(&gw, A, comp).await;
    assert!(
        matches!(res, Err(GatewayError::TenantShredded(_))),
        "after the key entry expired: served from cache = {}, error = {:?}",
        res.is_ok(),
        res.err()
    );
}

// === GH #358, I-K6: a master-key rotation keeps access to older data ===

const MASTER_2: [u8; 32] = [0x43; 32];

async fn epoch_of_first_chunk(f: &Fixture, comp: CompositionId) -> KeyEpoch {
    let r = refs(&f.gw, comp).remove(0);
    let env = f.chunks.read_chunk(&r.chunk_id, None).await.unwrap();
    env.system_epoch
}

/// After a rotation to epoch 2 with epoch 1 retained, a chunk sealed
/// under epoch 1 still opens, and new chunks are sealed under epoch 2.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_sealed_under_a_retained_epoch_opens_after_rotation() {
    let f = fixture();
    let old = body(20);
    let old_comp = put(&f.gw, A, &old).await;
    assert_eq!(epoch_of_first_chunk(&f, old_comp).await, KeyEpoch(1));

    f.gw.install_master_keys(
        MasterKeyRing::single(SystemMasterKey::new(MASTER, KeyEpoch(1)))
            .with(SystemMasterKey::new(MASTER_2, KeyEpoch(2))),
    );

    assert_eq!(get(&f.gw, A, old_comp).await.unwrap(), old);
    let new = body(21);
    let new_comp = put(&f.gw, A, &new).await;
    assert_eq!(epoch_of_first_chunk(&f, new_comp).await, KeyEpoch(2));
    assert_eq!(get(&f.gw, A, new_comp).await.unwrap(), new);
}

/// A chunk sealed under an epoch the node does not hold is refused as
/// unavailable (retriable), never opened under the wrong key.
#[tokio::test(flavor = "multi_thread")]
async fn an_epoch_the_node_does_not_hold_is_unavailable() {
    let f = fixture();
    let comp = put(&f.gw, A, &body(22)).await;
    f.gw.install_master_keys(MasterKeyRing::single(SystemMasterKey::new(
        MASTER_2,
        KeyEpoch(2),
    )));
    let err = get(&f.gw, A, comp).await.unwrap_err();
    assert!(
        matches!(err, GatewayError::ServiceUnavailable(_)),
        "a chunk under an epoch the node does not hold must be ServiceUnavailable, got {err:?}"
    );
}

/// The delta codec's key source serves every epoch the ring holds, the
/// current one when none is named, and refuses the rest as unavailable.
#[tokio::test(flavor = "multi_thread")]
async fn the_codec_key_source_serves_every_retained_epoch() {
    use kiseki_gateway::delta_codec::DeltaKeySource;
    let ring = Arc::new(
        MasterKeyRing::single(SystemMasterKey::new(MASTER, KeyEpoch(1)))
            .with(SystemMasterKey::new(MASTER_2, KeyEpoch(2))),
    );
    let cache = TenantKeyCache::new(
        Arc::new(Keys::default()) as Arc<dyn TenantKeyFetcher>,
        Arc::new(move || Some(Arc::clone(&ring))),
        Duration::from_secs(5),
    );
    assert_eq!(cache.master_key(None).await.unwrap().epoch, KeyEpoch(2));
    let one = cache.master_key(Some(KeyEpoch(1))).await.unwrap();
    assert_eq!((one.epoch, *one.material()), (KeyEpoch(1), MASTER));
    assert_eq!(
        cache.master_key(Some(KeyEpoch(3))).await.unwrap_err(),
        DeltaCodecError::KeyUnavailable
    );
}

/// What replaces a chunk after a rotation (ADR-003 Rev 3): any node makes the same of it, and the
/// new key opens it. It is made under the key that was asked for or not at all, and for nobody who
/// has no tenant key.
#[tokio::test(flavor = "multi_thread")]
async fn a_chunk_is_sealed_again_under_the_new_key() {
    let f = fixture();
    let data = body(23);
    let comp = put(&f.gw, A, &data).await;
    let named = refs(&f.gw, comp).remove(0);
    let old = f.chunks.read_chunk(&named.chunk_id, None).await.unwrap();
    let both = || {
        MasterKeyRing::single(SystemMasterKey::new(MASTER, KeyEpoch(1)))
            .with(SystemMasterKey::new(MASTER_2, KeyEpoch(2)))
    };
    let refused = |new: Result<_, _>| matches!(new, Err(GatewayError::ServiceUnavailable(_)));
    assert!(
        refused(f.gw.seal_again(A, &named, &old, 2).await),
        "no such key"
    );
    f.gw.install_master_keys(both());
    assert_eq!(f.gw.seals_under(), Some(2));

    let new = f.gw.seal_again(A, &named, &old, 2).await.unwrap();
    assert_eq!(
        (new.system_epoch, new.chunk_id),
        (KeyEpoch(2), named.chunk_id)
    );
    assert_ne!(new.ciphertext, old.ciphertext);
    assert_eq!(f.gw.seal_again(A, &named, &old, 2).await.unwrap(), new);
    assert_eq!(f.gw.seal_again(A, &named, &new, 2).await.unwrap(), new);
    assert!(f.chunks.delete_chunk_force(&named.chunk_id).await.unwrap());
    f.chunks.write_chunk(new, "default").await.unwrap();
    f.gw.install_master_keys(MasterKeyRing::single(SystemMasterKey::new(
        MASTER_2,
        KeyEpoch(2),
    )));
    assert_eq!(
        get(&f.gw, A, comp).await.unwrap(),
        data,
        "without the old key"
    );

    f.gw.install_master_keys(both());
    assert!(
        refused(f.gw.seal_again(A, &named, &old, 1).await),
        "not the current one"
    );
    let other = put(&f.gw, A, &body(24)).await;
    let other = refs(&f.gw, other).remove(0);
    assert!(
        f.gw.seal_again(A, &other, &old, 2).await.is_err(),
        "another chunk"
    );
    assert!(
        f.gw.seal_again(B, &named, &old, 2).await.is_err(),
        "B's key"
    );
    let mut torn = old.clone();
    torn.ciphertext[0] ^= 1;
    assert!(
        f.gw.seal_again(A, &named, &torn, 2).await.is_err(),
        "damaged"
    );
}

/// The control plane of a tenant, A, that turns compression on and off.
#[derive(Default)]
struct Turns(AtomicBool);

#[async_trait::async_trait]
impl ControlReadIndex for Turns {
    async fn read_index(&self) -> Result<u64, String> {
        Ok(0)
    }
    fn applied_index(&self) -> u64 {
        0
    }
    async fn staleness_terms(&self, _: NamespaceId, _: OrgId) -> StalenessTerms {
        StalenessTerms::default()
    }
    async fn compresses(&self, namespace: NamespaceId, tenant: OrgId) -> bool {
        self.0.load(SeqCst) && tenant == A && namespace == ns(A)
    }
}

/// A fixture whose tenant A has its data compressed.
fn compressing() -> (Fixture, Arc<Turns>) {
    let f = fixture();
    let turns = Arc::new(Turns(AtomicBool::new(true)));
    f.gw.set_control_read_index(Arc::clone(&turns) as _);
    (f, turns)
}

fn noise(len: usize) -> Vec<u8> {
    let mut bytes = vec![0; len];
    aws_lc_rs::rand::fill(&mut bytes).unwrap();
    bytes
}

async fn range(gw: &InMemoryGateway, comp: CompositionId, offset: u64, length: u64) -> Vec<u8> {
    let read = gw.read(kiseki_gateway::ReadRequest {
        who: Requester::unidentified(A),
        namespace_id: ns(A),
        composition_id: comp,
        offset,
        length,
        surface: kiseki_gateway::ops::ReadSurface::Object,
    });
    read.await.unwrap().data
}

/// I-K14, ADR-044: a tenant that has its data compressed stores less of it, and reads all of it.
/// Turning it on or off changes what is written from then on, and what is there stays readable.
#[tokio::test(flavor = "multi_thread")]
async fn a_tenant_that_compresses_stores_less_and_reads_the_same() {
    let (f, turns) = compressing();
    let data = body(1);
    let packed = put(&f.gw, A, &data).await;
    let named = refs(&f.gw, packed).remove(0);
    let len = packed_len(&named.wrapped_secret).expect("the reference says it");
    let env = f.chunks.read_chunk(&named.chunk_id, None).await.unwrap();
    assert_eq!(env.ciphertext.len(), len as usize);
    assert!(env.ciphertext.len() < data.len() / 10 && len % 4096 == 0);
    assert_eq!(
        range(&f.gw, packed, 100_001, 70_000).await,
        data[100_001..170_001]
    );

    // The other tenant did not ask for it.
    let other = put(&f.gw, B, &data).await;
    assert_eq!(packed_len(&refs(&f.gw, other)[0].wrapped_secret), None);

    turns.0.store(false, SeqCst);
    let whole = put(&f.gw, A, &data).await;
    let plain = refs(&f.gw, whole).remove(0);
    assert_eq!(packed_len(&plain.wrapped_secret), None);
    assert_ne!(plain.chunk_id, named.chunk_id, "two contents, two ids");
    for comp in [packed, whole] {
        assert_eq!(get(&f.gw, A, comp).await.unwrap(), data);
    }

    turns.0.store(true, SeqCst);
    let again = put(&f.gw, A, &data).await;
    assert_eq!(
        refs(&f.gw, again)[0].chunk_id,
        named.chunk_id,
        "it is there"
    );
    assert_eq!(get(&f.gw, A, again).await.unwrap(), data);
}

/// ADR-044 C4: what would not get shorter is stored as it is, and so is nothing at all.
#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_compress_is_stored_as_it_is() {
    let (f, _) = compressing();
    for data in [noise(256 * 1024), vec![7; 4096], Vec::new()] {
        let comp = put(&f.gw, A, &data).await;
        for named in refs(&f.gw, comp) {
            assert_eq!(packed_len(&named.wrapped_secret), None);
        }
        assert_eq!(get(&f.gw, A, comp).await.unwrap(), data);
    }
}

/// ADR-044 C2: an object with the very bytes that are stored for another one is not that one,
/// neither in the store nor in the cache.
#[tokio::test(flavor = "multi_thread")]
async fn an_object_like_a_compressed_chunk_is_not_taken_for_it() {
    let (f, turns) = compressing();
    let data = body(1);
    let stored = kiseki_crypto::compress::pack(&data)
        .unwrap()
        .unwrap()
        .to_vec();
    let gw = f.gw.with_decrypt_cache_ttl(Duration::from_secs(5));
    let packed = put(&gw, A, &data).await;
    turns.0.store(false, SeqCst);
    let alike = put(&gw, A, &stored).await;
    for _ in 0..2 {
        assert_eq!(get(&gw, A, packed).await.unwrap(), data);
        assert_eq!(get(&gw, A, alike).await.unwrap(), stored);
    }
    let [packed, alike] = [packed, alike].map(|comp| refs(&gw, comp).remove(0));
    assert_ne!(packed.chunk_id, alike.chunk_id);
    let kek = TenantKek::new(kek_of(A), KeyEpoch(1));
    let [packed, alike] = [packed, alike].map(|r| {
        unwrap_object_secret(&Aead::new(), &kek, &r.chunk_id.0, &r.wrapped_secret).unwrap()
    });
    assert_ne!(packed.as_bytes(), alike.as_bytes());
}

/// The parts of an upload are compressed as well, each by itself.
#[tokio::test(flavor = "multi_thread")]
async fn the_parts_of_an_upload_are_compressed() {
    let (f, _) = compressing();
    let who = Requester::unidentified(A);
    let upload = f.gw.start_multipart(&who, ns(A), "parts").await.unwrap();
    let parts = [body(1), noise(100_000), body(3)];
    let mut listed = Vec::new();
    for (n, part) in (1..).zip(&parts) {
        listed.push(f.gw.upload_part(&upload, n, part).await.unwrap());
    }
    let comp =
        f.gw.complete_multipart(&upload, Some("parts"))
            .await
            .unwrap();
    let packed = refs(&f.gw, comp);
    let packed: Vec<_> = packed
        .iter()
        .map(|r| packed_len(&r.wrapped_secret).is_some())
        .collect();
    assert_eq!(packed, [true, false, true]);
    assert_eq!(get(&f.gw, A, comp).await.unwrap(), parts.concat());
    let at = parts[0].len() - 10;
    assert_eq!(
        range(&f.gw, comp, at as u64, 100_020).await,
        parts.concat()[at..][..100_020]
    );
}

/// After a rotation the stored bytes are sealed again as they are (ADR-003 Rev 3).
#[tokio::test(flavor = "multi_thread")]
async fn a_compressed_chunk_is_sealed_again_under_the_new_key() {
    let (f, _) = compressing();
    let data = body(1);
    let comp = put(&f.gw, A, &data).await;
    let named = refs(&f.gw, comp).remove(0);
    let old = f.chunks.read_chunk(&named.chunk_id, None).await.unwrap();
    f.gw.install_master_keys(
        MasterKeyRing::single(SystemMasterKey::new(MASTER, KeyEpoch(1)))
            .with(SystemMasterKey::new(MASTER_2, KeyEpoch(2))),
    );
    let new = f.gw.seal_again(A, &named, &old, 2).await.unwrap();
    assert_eq!(new.ciphertext.len(), old.ciphertext.len());
    assert!(f.chunks.delete_chunk_force(&named.chunk_id).await.unwrap());
    f.chunks.write_chunk(new, "default").await.unwrap();
    assert_eq!(get(&f.gw, A, comp).await.unwrap(), data);
}

/// ADR-044 C9: where ids are the same for all tenants, one tenant's choice would split them.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_compressed_with_cross_tenant_dedup() {
    let (f, _) = compressing();
    let gw = f.gw.with_dedup_policy(DedupPolicy::CrossTenant);
    let comp = put(&gw, A, &body(1)).await;
    assert_eq!(packed_len(&refs(&gw, comp)[0].wrapped_secret), None);
}
