#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 5c/5d (I-K4, ADR-003 Rev 2): the gateway seals each
//! chunk under a DEK derived from the master key AND a per-chunk secret,
//! and stores that secret only on the chunk reference, wrapped under the
//! tenant KEK. The master key alone opens nothing; a crypto-shredded
//! tenant's chunks stop opening; a reference without a secret is refused.

use std::collections::BTreeMap;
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
use kiseki_crypto::object_key::{open_object, unwrap_object_secret, WRAPPED_SECRET_LEN};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::InMemoryGateway;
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
    shredded: Mutex<bool>,
}

fn kek_of(tenant: OrgId) -> [u8; 32] {
    [0x10 + u8::try_from(tenant.0.as_u128()).unwrap(); 32]
}

#[async_trait::async_trait]
impl TenantKeyFetcher for Keys {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        if *self.shredded.lock().unwrap() {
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
        .with_dedup_policy(DedupPolicy::TenantIsolated)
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
    *f.keys.shredded.lock().unwrap() = true;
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
    *f.keys.shredded.lock().unwrap() = true;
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
