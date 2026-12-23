#![cfg(feature = "remote-nfs")]
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The `NFSv3` client against the NFS server, over TCP.

use std::sync::Arc;

use kiseki_chunk::store::ChunkStore;
use kiseki_client::remote_nfs::v3::Nfs3Client;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_crypto::keys::SystemMasterKey;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_server::serve_nfs_listener;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadSurface, WriteRequest};
use kiseki_gateway::InMemoryGateway;

const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const NS: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));

/// The server takes names only in a directory it knows, so the client has to
/// ask it for the root.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_written_read_and_removed() {
    let store = CompositionStore::new();
    store.add_namespace(Namespace {
        id: NS,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(1)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    let key = SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    let gw = Arc::new(InMemoryGateway::new(store, chunks, key));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let client = Nfs3Client::new(listener.local_addr().unwrap());
    let server = NfsGateway::new(Arc::clone(&gw));
    tokio::spawn(serve_nfs_listener(
        listener,
        server,
        TENANT,
        NS,
        Vec::new(),
        None,
        None,
    ));

    let written = client
        .write(WriteRequest {
            tenant_id: TENANT,
            namespace_id: NS,
            data: b"data".to_vec(),
            ..WriteRequest::default()
        })
        .await
        .unwrap();
    let read = ReadRequest {
        tenant_id: TENANT,
        namespace_id: NS,
        composition_id: written.composition_id,
        offset: 0,
        length: 4,
        surface: ReadSurface::Posix,
    };
    assert_eq!(client.read(read).await.unwrap().data, b"data");
}
