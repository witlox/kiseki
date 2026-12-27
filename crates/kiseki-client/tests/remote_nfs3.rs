#![cfg_attr(not(feature = "remote-nfs"), allow(missing_docs))]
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
use kiseki_gateway::error::GatewayError;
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
        .write(WriteRequest::new(
            kiseki_common::rights::Requester::unidentified(TENANT),
            NS,
            b"data".to_vec(),
        ))
        .await
        .unwrap();
    let read = |composition_id| ReadRequest {
        who: kiseki_common::rights::Requester::unidentified(TENANT),
        namespace_id: NS,
        composition_id,
        offset: 0,
        length: 9,
        surface: ReadSurface::Posix,
    };
    let data = async |id| client.read(read(id)).await.unwrap().data;
    assert_eq!(data(written.composition_id).await, b"data");

    // A file keeps its id when it is overwritten, over whatever protocol. S3
    // answers with the object's id, which is no way in (ADR-059 D1).
    let named = |data: &[u8]| WriteRequest {
        name: Some("name".into()),
        ..WriteRequest::new(
            kiseki_common::rights::Requester::unidentified(TENANT),
            NS,
            data.to_vec(),
        )
    };
    let file = client.write(named(b"longer")).await.unwrap().composition_id;
    let again = client.write(named(b"nfs")).await.unwrap().composition_id;
    assert_eq!(again, file);
    assert_eq!(data(file).await, b"nfs");
    let object = gw.write(named(b"other")).await.unwrap().composition_id;
    assert_ne!(object, file);
    let by_object = client.read(read(object)).await;
    assert!(
        matches!(by_object, Err(GatewayError::NotFound(_))),
        "{by_object:?}"
    );
    assert_eq!(data(file).await, b"other");
}
