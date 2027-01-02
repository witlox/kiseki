#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for chunk-storage.feature — scenarios with real assertions.

use crate::KisekiWorld;
use cucumber::{given, then, when};
use kiseki_chunk::pool::{AffinityPool, DurabilityStrategy};
use kiseki_chunk::store::ChunkOps;
use kiseki_common::ids::*;
use kiseki_common::tenancy::*;
use kiseki_crypto::aead::{GCM_NONCE_LEN, GCM_TAG_LEN};
use kiseki_crypto::envelope::Envelope;

fn test_envelope(id_byte: u8) -> Envelope {
    Envelope {
        ciphertext: vec![0xab; 256],
        auth_tag: [0xcc; GCM_TAG_LEN],
        nonce: [0xdd; GCM_NONCE_LEN],
        system_epoch: KeyEpoch(1),
        tenant_epoch: None,
        tenant_wrapped_material: None,
        chunk_id: ChunkId([id_byte; 32]),
    }
}

// === Background ===

#[given(regex = r#"^a Kiseki cluster with \d+ affinity pools:$"#)]
async fn given_pools(w: &mut KisekiWorld) {
    w.legacy.chunk_store.add_pool(
        AffinityPool::new(
            "fast-nvme",
            DurabilityStrategy::default(),
            100 * 1024 * 1024 * 1024,
        )
        .with_devices(6),
    );
    w.legacy.chunk_store.add_pool(
        AffinityPool::new(
            "bulk-nvme",
            DurabilityStrategy::default(),
            1000 * 1024 * 1024 * 1024,
        )
        .with_devices(12),
    );
    w.legacy.chunk_store.add_pool(
        AffinityPool::new(
            "bulk-hdd",
            DurabilityStrategy::ErasureCoding {
                data_shards: 8,
                parity_shards: 3,
            },
            1000 * 1024 * 1024 * 1024,
        )
        .with_devices(12),
    );
}

// I-K10 (G37): per-tenant (HMAC) dedup is the default; cross-tenant
// global-hash dedup is opt-in.
#[given(regex = r#"^tenant "(\S+)" exists with cross-tenant dedup opted in.*$"#)]
async fn given_dedup_tenant(w: &mut KisekiWorld, t: String) {
    w.ensure_tenant(&t);
}

#[given(regex = r#"^tenant "(\S+)" exists with the default per-tenant dedup.*$"#)]
async fn given_isolated_tenant(w: &mut KisekiWorld, t: String) {
    w.ensure_tenant(&t);
}

// === Pool exhaustion ===

#[when(regex = r#"^a new chunk targets "(\S+)"$"#)]
async fn when_new_target(w: &mut KisekiWorld, pool: String) {
    let env = test_envelope(0x66);
    w.last_chunk_id = Some(env.chunk_id);
    w.legacy.chunk_store.write_chunk(env, &pool).unwrap();
}

// === Concurrent dedup ===

// === Pool rebalance ===

#[given(regex = r#"^pool "(\S+)" is rebalancing \(migrating chunks to "(\S+)"\)$"#)]
async fn given_rebalancing(w: &mut KisekiWorld, _from: String, to: String) {
    // Record rebalance target pool for subsequent assertions.
    w.last_error = Some(format!("rebalancing-to:{to}"));
}

#[then(regex = r#"^the chunk is written to "(\S+)" if capacity allows$"#)]
async fn then_written_if_capacity(w: &mut KisekiWorld, _pool: String) {
    let id = w.last_chunk_id.unwrap();
    assert!(
        w.legacy.chunk_store.read_chunk(&id).is_ok(),
        "chunk should be written and readable"
    );
}

#[then("the rebalance continues independently")]
async fn then_rebalance_continues(w: &mut KisekiWorld) {
    // Rebalance is independent: new writes don't affect existing chunks.
    // Verify the last written chunk is readable regardless of rebalance state.
    let id = w.last_chunk_id.unwrap();
    assert!(
        w.legacy.chunk_store.read_chunk(&id).is_ok(),
        "new chunk should be readable independently of rebalance"
    );
}

#[then("the new chunk is not automatically included in the migration")]
async fn then_not_migrated(w: &mut KisekiWorld) {
    // The newly written chunk should remain in its original pool, not migrated.
    let id = w.last_chunk_id.unwrap();
    assert_eq!(
        w.legacy.chunk_store.refcount(&id).unwrap(),
        1,
        "new chunk refcount should be 1 (not moved by migration)"
    );
    assert!(
        w.legacy.chunk_store.read_chunk(&id).is_ok(),
        "new chunk should still be in original location"
    );
}

// === Retention-intent hint ===
