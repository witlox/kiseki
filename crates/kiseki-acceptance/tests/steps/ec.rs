#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for erasure-coding.feature — EC BDD scenarios.

use cucumber::given;
use kiseki_chunk::pool::{AffinityPool, DurabilityStrategy};

use crate::KisekiWorld;

// === Background ===

#[given(regex = r#"^a pool "([^"]*)" with EC (\d+)\+(\d+) on (\d+) (\S+) devices$"#)]
async fn given_ec_pool(
    w: &mut KisekiWorld,
    pool_name: String,
    data: u8,
    parity: u8,
    n_devices: usize,
    _device_type: String,
) {
    let pool = AffinityPool::new(
        &pool_name,
        DurabilityStrategy::ErasureCoding {
            data_shards: data,
            parity_shards: parity,
        },
        100 * 1024 * 1024 * 1024, // 100GB
    )
    .with_devices(n_devices);
    w.legacy.chunk_store.add_pool(pool);
}

// === Placement determinism ===
