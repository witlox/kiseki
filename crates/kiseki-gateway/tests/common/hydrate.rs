//! A real hydrator for gateways whose log is a spy. The store has a write
//! only once its delta is applied (I-V2), so a test that reads one back
//! applies it first.

use std::sync::{Arc, OnceLock};

use kiseki_common::ids::NodeId;
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::CompositionHydrator;
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::master_keys::MasterKeyRing;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::tenant_key_cache::{InProcessTenantKeys, TenantKeyCache, MAX_TTL};
use kiseki_log::delta::OperationType;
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

/// Apply `req` to `gw`'s store as the next entry of its shard's log.
pub async fn apply(gw: &InMemoryGateway, req: AppendChunkAndDeltaRequest) {
    apply_at(gw, req, 0).await;
}

/// Apply `req` as entry `seq` of its shard's log. What comes between the
/// store's position and that says nothing. A store that is past it takes the
/// entry as the next one.
pub async fn apply_at(gw: &InMemoryGateway, req: AppendChunkAndDeltaRequest, seq: u64) {
    let (shard, tenant) = (req.delta.shard_id, req.delta.tenant_id);
    let store = gw.compositions_handle();
    let at = store.applied(shard).unwrap().0;
    let seq = seq.max(at + 1);
    let log = MemShardStore::new();
    log.create_shard(shard, tenant, NodeId(1), ShardConfig::default());
    for _ in 1..seq {
        let mut nothing = req.delta.clone();
        nothing.operation = OperationType::Finalize;
        nothing.chunk_refs.clear();
        nothing.payload.clear();
        log.append_delta(nothing).await.unwrap();
    }
    log.append_chunk_and_delta(req).await.unwrap();
    let mut hydrator = CompositionHydrator::new(store, shard).with_name_keys(tenant_keys());
    while hydrator.poll(&log).await > 0 {}
    assert_eq!(hydrator.last_applied().0, seq, "the delta is applied");
}
