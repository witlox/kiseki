#![allow(clippy::unwrap_used, clippy::expect_used)]
//! GH #332 phase 3 (ADR-003 Rev 2): the hydrator copies each chunk
//! reference's wrapped secret into the composition, and ADR-040's fjall
//! store keeps it across a restart. Neither holds a tenant KEK; both copy
//! the blob opaque. After log GC the composition is the only record of
//! the reference, so losing the blob here loses the object.

use std::sync::Arc;

use kiseki_common::ids::{ChunkId, ChunkRef, CompositionId, NamespaceId, NodeId, OrgId, ShardId};
use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::NamespaceSizeBandPools;
use kiseki_composition::persistent::FjallStorage;
use kiseki_composition::{
    encode_composition_create_payload, encode_composition_update_payload, CompositionHydrator,
    CompositionOps, Namespace,
};
use kiseki_log::delta::OperationType;
use kiseki_log::shard::ShardConfig;
use kiseki_log::traits::{AppendDeltaRequest, LogOps};
use kiseki_log::MemShardStore;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));
const SHARD: ShardId = ShardId(uuid::Uuid::from_u128(1));

fn store_at(dir: &std::path::Path) -> Arc<CompositionStore> {
    let store = CompositionStore::with_storage(Box::new(FjallStorage::open(dir).unwrap()));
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
    Arc::new(store)
}

async fn append(log: &MemShardStore, op: OperationType, payload: Vec<u8>, refs: Vec<ChunkRef>) {
    log.append_delta(AppendDeltaRequest {
        shard_id: SHARD,
        tenant_id: TENANT,
        operation: op,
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
        hashed_key: [0; 32],
        chunk_refs: refs,
        payload,
        has_inline_data: false,
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn hydrated_composition_keeps_wrapped_secrets_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let log = MemShardStore::new();
    log.create_shard(SHARD, TENANT, NodeId(1), ShardConfig::default());
    let comp = CompositionId(uuid::Uuid::new_v4());

    let created = vec![ChunkRef::new(ChunkId([1; 32]), vec![0x11; 68])];
    append(
        &log,
        OperationType::Create,
        encode_composition_create_payload(comp, NS, 100, None, &[], None),
        created,
    )
    .await;
    // An update replaces the references, blobs included.
    let updated = vec![
        ChunkRef::new(ChunkId([2; 32]), vec![0x22; 68]),
        ChunkRef::new(ChunkId([3; 32]), (0u8..68).collect()),
    ];
    append(
        &log,
        OperationType::Update,
        encode_composition_update_payload(comp, 250),
        updated.clone(),
    )
    .await;

    {
        let store = store_at(dir.path());
        let mut hydrator = CompositionHydrator::new(Arc::clone(&store), SHARD);
        assert_eq!(hydrator.poll(&log).await, 2);
        assert_eq!(store.get(comp).unwrap().chunks, updated);
    }

    let reopened = store_at(dir.path());
    assert_eq!(
        reopened.get(comp).unwrap().chunks,
        updated,
        "the composition store lost or changed a wrapped secret on restart"
    );
}
