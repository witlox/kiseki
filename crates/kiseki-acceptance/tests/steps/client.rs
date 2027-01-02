#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Step definitions for native-client.feature.
//! Native client scenarios exercise transport/FUSE/discovery behavior.
//! Steps exercise real domain code from kiseki-client: TransportSelector,
//! WriteBatcher, PrefetchAdvisor, ClientCache, KisekiFuse, and discovery types.

use crate::KisekiWorld;
use cucumber::{given, then, when};
use kiseki_client::fuse_fs::KisekiFuse;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::Namespace;
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::ops::GatewayOps;

#[allow(unused_imports)]
use kiseki_common::advisory::WorkflowRef;

#[given("a compute node on the Slingshot fabric")]
async fn given_compute_node(_w: &mut KisekiWorld) {
    // Precondition: compute node on Slingshot fabric. Documented no-op —
    // the fabric type is a test context descriptor; all transport tests
    // exercise TransportSelector directly.
}

#[given(regex = r#"^tenant "(\S+)" with an active workload "(\S+)"$"#)]
async fn given_tenant_workload(w: &mut KisekiWorld, tenant: String, _workload: String) {
    w.ensure_tenant(&tenant);
}

#[given(regex = r#"^tenant KEK "(\S+)" available via tenant KMS$"#)]
async fn given_tenant_kek(_w: &mut KisekiWorld, _kek: String) {
    // Precondition: tenant KEK available via KMS. The legacy key_store
    // is initialised with a master key in LegacyState::new(); this step
    // documents the scenario context.
    let health = _w.legacy.key_store.health();
    assert!(
        health.current_epoch.is_some(),
        "key store must have a current epoch (KEK available)"
    );
}

#[given("native client library linked into the workload process")]
async fn given_native_client(_w: &mut KisekiWorld) {
    // Precondition: native client library linked into the workload.
    // Documented no-op — the library is always available in @library tests.
    // Verify the gateway is ready as a proxy for client readiness.
    _w.ensure_gateway_ns().await;
}

// === FUSE ===

#[given(regex = r#"^the native client mounts namespace "(\S+)" at (\S+)$"#)]
async fn given_fuse_mount(_w: &mut KisekiWorld, _ns: String, _path: String) {
    // Precondition: native client mounts a namespace at a path.
    // Ensure the gateway namespace is registered so subsequent
    // FUSE-like operations can succeed.
    _w.ensure_gateway_ns().await;
}

// "decrypts...in-process" matched by specific steps below

// === Pattern detector ===

// "the workflow is in phase ... with profile" step is in advisory.rs

// === Crash ===

// === KMS unreachable ===

// === Helper functions ===

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn test_namespace() -> NamespaceId {
    NamespaceId(uuid::Uuid::from_u128(200))
}

// =====================================================================
// Client-side cache (ADR-031)
// =====================================================================

fn make_test_gateway() -> InMemoryGateway {
    let comp_store = CompositionStore::new();
    let chunk_store = kiseki_chunk::store::ChunkStore::new();
    let master_key =
        kiseki_crypto::keys::SystemMasterKey::new([0x42; 32], kiseki_common::tenancy::KeyEpoch(1));
    InMemoryGateway::new(comp_store, kiseki_chunk::arc_async(chunk_store), master_key)
}

// =====================================================================
// Bug 5 regression — FUSE create on empty file
// =====================================================================
//
// Tracks the empty-data write path through KisekiFuse → gateway →
// ChunkOps. The in-memory ChunkStore used here doesn't reproduce the
// PersistentChunkStore index-out-of-bounds bug directly (the unit
// test in kiseki-chunk/src/persistent_store.rs covers that), but
// this scenario documents the contract: empty files round-trip
// without panic. Combined with the persistent_store unit test, the
// regression is covered at both layers.

#[when(regex = r#"^the workload creates an empty file "(\S+)" via FUSE$"#)]
async fn when_create_empty_file_via_fuse(w: &mut KisekiWorld, name: String) {
    let tenant = test_tenant();
    let ns = test_namespace();
    let gw = make_test_gateway();
    gw.add_namespace(Namespace {
        id: ns,
        tenant_id: tenant,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    })
    .await;
    let fuse = KisekiFuse::new(gw, tenant, ns);
    let ino = fuse
        .create(&name, Vec::new())
        .expect("FUSE create on empty file must succeed");
    let bytes = fuse
        .read(ino, 0, 1024)
        .expect("FUSE read on empty file must succeed");
    w.last_read_data = Some(bytes);
}

#[then("the create returns success and reading the file returns zero bytes")]
async fn then_create_and_read_zero(w: &mut KisekiWorld) {
    let bytes = w
        .last_read_data
        .as_ref()
        .expect("create+read step did not run");
    assert!(
        bytes.is_empty(),
        "expected zero bytes, got {} bytes",
        bytes.len(),
    );
}
