//! A real hydrator for gateways whose log is a spy. The store has a write
//! only once its delta is applied (I-V2), so a test that reads one back
//! applies it first.

use std::sync::{Arc, OnceLock};

use kiseki_common::ids::{NodeId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::CompositionHydrator;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::tenant_key_cache::{InProcessTenantKeys, TenantKeyCache, MAX_TTL};
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, LogOps as _};
use kiseki_log::MemShardStore;

/// The keys that seal names, shared by the gateway and the hydrator.
pub fn tenant_keys() -> Arc<TenantKeyCache> {
    static KEYS: OnceLock<Arc<TenantKeyCache>> = OnceLock::new();
    Arc::clone(KEYS.get_or_init(|| {
        let ring = Arc::new(MasterKeyRing::single(SystemMasterKey::new(
            [0x42; 32],
            KeyEpoch(1),
        )));
        Arc::new(TenantKeyCache::new(
            Arc::new(InProcessTenantKeys::default()),
            Arc::new(move || Some(Arc::clone(&ring))),
            MAX_TTL,
        ))
    }))
}

/// Put `req` in a log of its own and apply it to `gw`'s store.
pub async fn apply(gw: &InMemoryGateway, mut req: AppendChunkAndDeltaRequest) {
    let shard = ShardId(uuid::Uuid::new_v4());
    let log = MemShardStore::new();
    log.create_shard(
        shard,
        req.delta.tenant_id,
        NodeId(1),
        ShardConfig::default(),
    );
    req.delta.shard_id = shard;
    log.append_chunk_and_delta(req).await.unwrap();
    let applied = CompositionHydrator::new(gw.compositions_handle(), shard)
        .with_name_keys(tenant_keys())
        .poll(&log)
        .await;
    assert_eq!(applied, 1, "the delta is applied");
}
