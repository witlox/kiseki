//! A gateway whose tenant key source a test can cut off or shred (I-L7).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::sealing::DeltaCodecError;
use kiseki_crypto::keys::SystemMasterKey;

use crate::mem_gateway::InMemoryGateway;
use crate::nfs::NfsGateway;
use crate::nfs_ops::NfsContext;
use crate::tenant_key_cache::{
    InProcessTenantKeys, MasterKeyFn, TenantKeyCache, TenantKeyFetcher, TenantKeyMaterial,
};

/// The switch: what the key source answers from now on.
#[derive(Default)]
pub struct KeySwitch {
    keys: InProcessTenantKeys,
    verdict: Mutex<Option<DeltaCodecError>>,
    clock_ahead_s: AtomicU64,
}

impl KeySwitch {
    /// Answer `verdict` (`None`: the keys), with every cached key expired.
    pub fn set(&self, verdict: Option<DeltaCodecError>) {
        *self.verdict.lock().unwrap() = verdict;
        self.clock_ahead_s.fetch_add(3600, Ordering::SeqCst);
    }
}

struct Source(Arc<KeySwitch>);

#[async_trait::async_trait]
impl TenantKeyFetcher for Source {
    async fn fetch(&self, tenant: OrgId) -> Result<TenantKeyMaterial, DeltaCodecError> {
        let verdict = *self.0.verdict.lock().unwrap();
        match verdict {
            Some(e) => Err(e),
            None => self.0.keys.fetch(tenant).await,
        }
    }
}

pub fn tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(7))
}

/// An NFS context over a gateway with one namespace, and its key switch.
pub fn nfs_ctx() -> (NfsContext<InMemoryGateway>, Arc<KeySwitch>) {
    let ns = NamespaceId(uuid::Uuid::from_u128(1));
    let (gw, switch) = gateway(ns);
    (
        NfsContext::new(
            NfsGateway::new(gw),
            kiseki_common::rights::Requester::unidentified(tenant()),
            ns,
        ),
        switch,
    )
}

/// A gateway with `ns`, owned by [`tenant`], and its key switch.
pub fn gateway(ns: NamespaceId) -> (InMemoryGateway, Arc<KeySwitch>) {
    let store = CompositionStore::new();
    store.add_namespace(kiseki_composition::namespace::Namespace {
        id: ns,
        tenant_id: tenant(),
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let gw = InMemoryGateway::new(
        store,
        kiseki_chunk::arc_async(ChunkStore::new()),
        SystemMasterKey::new([0u8; 32], KeyEpoch(1)),
    );
    let slot = gw.master_key_slot();
    let (cache, switch) = cache(Arc::new(move || slot.load_full()));
    let gw = gw.with_tenant_keys(cache);
    (gw, switch)
}

/// Keys of any tenant, and their switch.
pub fn cache(master: MasterKeyFn) -> (Arc<TenantKeyCache>, Arc<KeySwitch>) {
    let switch = Arc::new(KeySwitch::default());
    let clock = Arc::clone(&switch);
    let start = Instant::now();
    let source = Arc::new(Source(Arc::clone(&switch)));
    let cache = TenantKeyCache::new(source, master, Duration::from_secs(60)).with_clock(Arc::new(
        move || {
            let ahead = clock.clock_ahead_s.load(Ordering::SeqCst);
            start + start.elapsed() + Duration::from_secs(ahead)
        },
    ));
    (Arc::new(cache), switch)
}
