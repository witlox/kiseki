#![allow(clippy::unwrap_used, clippy::expect_used)]
//! End-to-end smoke test: real `GrpcFabricPeer` ↔ real
//! `ClusterChunkServer` over a tonic Channel on an ephemeral local
//! socket. Confirms the proto-conversion glue (16a step 5) and the
//! peer client wrapper (step 6) compose correctly without TLS.
//!
//! TLS + the SAN interceptor are exercised separately in step 12 once
//! the cert-gen tooling lands.

use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::pool::{AffinityPool, DeviceClass, DurabilityStrategy};
use kiseki_chunk::store::ChunkStore;
use kiseki_chunk::WHOLE_COPY;
use kiseki_chunk::{AsyncChunkOps, SyncBridge};
use kiseki_chunk_cluster::metrics::{op as op_label, outcome};
use kiseki_chunk_cluster::peer::{FabricPeerError, TcpFramedFabricListener, TcpFramedFabricPeer};
use kiseki_chunk_cluster::{ClusterChunkServer, FabricMetrics, FabricPeer, GrpcFabricPeer};
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_crypto::envelope::Envelope;
use kiseki_proto::v1::cluster_chunk_service_server::ClusterChunkServiceServer;
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::{Channel, Server, Uri};

fn local_bridge(pool: &str) -> Arc<dyn AsyncChunkOps> {
    let store = ChunkStore::new();
    store.add_pool(AffinityPool {
        name: pool.to_owned(),
        device_class: DeviceClass::NvmeSsd,
        durability: DurabilityStrategy::Replication { copies: 1 },
        devices: vec![],
        capacity_bytes: 1 << 30,
        used_bytes: 0,
        requires_migration: false,
        ..Default::default()
    });
    Arc::new(SyncBridge::new(store))
}

fn make_envelope(seed: u8) -> Envelope {
    Envelope {
        chunk_id: ChunkId([seed; 32]),
        ciphertext: vec![seed; 64],
        auth_tag: [0u8; 16],
        nonce: [0u8; 12],
        system_epoch: KeyEpoch(1),
        tenant_epoch: None,
        tenant_wrapped_material: None,
    }
}

/// Spin up a `ClusterChunkServer` on an ephemeral port and return a
/// connected `GrpcFabricPeer`. Caller drops the join handle when the
/// test ends — the server tears down on tokio runtime shutdown.
async fn start_server_and_client(pool: &str) -> (Arc<dyn AsyncChunkOps>, Arc<GrpcFabricPeer>) {
    let local = local_bridge(pool);
    let server = ClusterChunkServer::new(Arc::clone(&local), pool);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stream = TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(ClusterChunkServiceServer::new(server))
            .serve_with_incoming(stream)
            .await
            .expect("server");
    });

    let uri: Uri = format!("http://{addr}").parse().expect("uri");
    // Eager connect — wait until the server is ready.
    let channel = loop {
        match Channel::builder(uri.clone()).connect().await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    (local, Arc::new(GrpcFabricPeer::new("test-peer", channel)))
}

#[tokio::test]
async fn round_trip_put_get_has_delete() {
    let (_local, peer) = start_server_and_client("p").await;
    let env = make_envelope(0xBE);
    let chunk_id = env.chunk_id;
    let tenant = OrgId(uuid::Uuid::nil());

    // Put.
    let stored = peer
        .put_fragment(chunk_id, WHOLE_COPY, tenant, "p".into(), env.clone())
        .await
        .expect("put");
    assert!(stored, "first put returns stored=true");

    // Has.
    let present = peer.fragment_sets(chunk_id, WHOLE_COPY).await;
    let present = !present.expect("has").is_empty();
    assert!(present, "fragment is present after put");

    // Get returns the same envelope bytes.
    let got = peer
        .get_fragment(chunk_id, WHOLE_COPY, None)
        .await
        .expect("get");
    assert_eq!(got.chunk_id, chunk_id);
    assert_eq!(got.ciphertext, env.ciphertext);
    assert_eq!(got.system_epoch, env.system_epoch);

    // Delete: refcount is 1 → first delete drives refcount=0,
    // server reports deleted=true.
    let deleted = peer
        .delete_fragment(chunk_id, WHOLE_COPY, tenant)
        .await
        .expect("delete");
    assert!(deleted, "first delete reports deleted=true");
}

/// Phase 16a step 11. After a successful put + get the
/// `FabricMetrics` counters for (op=put|get, peer, outcome=ok) must
/// each be 1.
#[tokio::test]
async fn fabric_metrics_record_per_op_outcomes() {
    let registry = prometheus::Registry::new();
    let metrics = Arc::new(FabricMetrics::register(&registry).expect("register"));

    let (_local, base_peer) = start_server_and_client("p").await;
    // Re-wrap with metrics. `start_server_and_client` returns
    // GrpcFabricPeer without metrics; reach into base_peer's channel
    // is cleaner if we expose it, but for now just rebuild a peer
    // pointing at the server. We need the addr, so do it directly:
    drop(base_peer);
    // Spin a fresh server bound to a known port and connect with
    // metrics attached.
    let local = local_bridge("p");
    let server = ClusterChunkServer::new(Arc::clone(&local), "p");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stream = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        Server::builder()
            .add_service(ClusterChunkServiceServer::new(server))
            .serve_with_incoming(stream)
            .await
            .expect("server");
    });
    let uri: Uri = format!("http://{addr}").parse().expect("uri");
    let channel = loop {
        match Channel::builder(uri.clone()).connect().await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    let peer = GrpcFabricPeer::new("metrics-test", channel).with_metrics(Arc::clone(&metrics));

    let env = make_envelope(0x99);
    let chunk_id = env.chunk_id;
    let tenant = OrgId(uuid::Uuid::nil());
    peer.put_fragment(chunk_id, WHOLE_COPY, tenant, "p".into(), env)
        .await
        .expect("put");
    peer.get_fragment(chunk_id, WHOLE_COPY, None)
        .await
        .expect("get");

    let put_ok = metrics
        .ops_total
        .with_label_values(&[op_label::PUT, "metrics-test", outcome::OK])
        .get();
    let get_ok = metrics
        .ops_total
        .with_label_values(&[op_label::GET, "metrics-test", outcome::OK])
        .get();
    assert_eq!(put_ok, 1, "PutFragment OK should increment exactly once");
    assert_eq!(get_ok, 1, "GetFragment OK should increment exactly once");
}

/// The 2026-05-04 baseline showed fabric PUT averaging 65–119 ms
/// per 16 MiB extent without telling us where the time went —
/// `kiseki_fabric_op_duration_seconds` is one number per RPC. The
/// new send/recv phase histograms decompose that into `proto_encode`
/// + `transport` on the sender and `decode` + `write_chunk` on the
/// receiver, so an operator can subtract to derive the network-only
/// component. This test pins that one fabric PUT lands at least one
/// observation on every phase label of both histograms.
#[tokio::test]
async fn put_phase_histograms_observe_on_real_round_trip() {
    let registry = prometheus::Registry::new();
    let metrics = Arc::new(FabricMetrics::register(&registry).expect("register"));

    let local = local_bridge("p");
    let server =
        ClusterChunkServer::new(Arc::clone(&local), "p").with_metrics(Arc::clone(&metrics));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let stream = TcpListenerStream::new(listener);
    tokio::spawn(async move {
        Server::builder()
            .add_service(ClusterChunkServiceServer::new(server))
            .serve_with_incoming(stream)
            .await
            .expect("server");
    });
    let uri: Uri = format!("http://{addr}").parse().expect("uri");
    let channel = loop {
        match Channel::builder(uri.clone()).connect().await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    let peer = GrpcFabricPeer::new("phase-test", channel).with_metrics(Arc::clone(&metrics));

    let env = make_envelope(0x77);
    let chunk_id = env.chunk_id;
    let tenant = OrgId(uuid::Uuid::nil());
    peer.put_fragment(chunk_id, WHOLE_COPY, tenant, "p".into(), env)
        .await
        .expect("put");

    for phase in ["proto_encode", "transport"] {
        let count = metrics
            .put_send_phase_duration
            .with_label_values(&[phase])
            .get_sample_count();
        assert!(
            count >= 1,
            "kiseki_fabric_put_send_phase_duration_seconds{{phase={phase}}} \
             must observe at least one sample after a fabric PUT (got {count})",
        );
    }
    for phase in ["decode", "write_chunk"] {
        let count = metrics
            .put_recv_phase_duration
            .with_label_values(&[phase])
            .get_sample_count();
        assert!(
            count >= 1,
            "kiseki_fabric_put_recv_phase_duration_seconds{{phase={phase}}} \
             must observe at least one sample after a fabric PUT (got {count})",
        );
    }
}

#[tokio::test]
async fn get_missing_chunk_maps_to_fabric_not_found() {
    let (_local, peer) = start_server_and_client("p").await;
    let err = peer
        .get_fragment(ChunkId([0u8; 32]), 0, None)
        .await
        .expect_err("must not find");
    assert!(
        matches!(err, FabricPeerError::NotFound),
        "Status::not_found must map to FabricPeerError::NotFound, got {err:?}"
    );
}

/// I-L5. A node can have two fragments of one chunk, with the keys of two
/// epochs. The question which ones, and which of them is wanted, crosses the
/// wire, and so does all that the reader needs to open what it gets.
async fn both_sets_cross_the_wire(local: Arc<dyn AsyncChunkOps>, peer: &dyn FabricPeer) {
    let sealed = |n: u8| Envelope {
        auth_tag: [n; 16],
        nonce: [n + 1; 12],
        system_epoch: KeyEpoch(u64::from(n)),
        tenant_epoch: Some(KeyEpoch(u64::from(n) + 2)),
        tenant_wrapped_material: Some(vec![n; 5]),
        chunk_id: ChunkId([7; 32]),
        ciphertext: vec![n; 64],
    };
    let (old, new) = (sealed(1), sealed(2));
    let (id, tenant) = (old.chunk_id, OrgId(uuid::Uuid::nil()));
    for part in [&old, &new] {
        let put = peer.put_fragment(id, 3, tenant, "p".into(), part.clone());
        assert!(put.await.unwrap());
    }
    assert_eq!(local.fragment_sets(&id, 3).await.len(), 2);
    let mut sets = peer.fragment_sets(id, 3).await.unwrap();
    sets.sort_unstable();
    assert_eq!(sets, [old.auth_tag, new.auth_tag]);
    let wanted = [
        (Some(old.auth_tag), &old),
        (Some(new.auth_tag), &new),
        (None, &new),
    ];
    for (set, part) in wanted {
        let got = peer.get_fragment(id, 3, set).await.unwrap();
        assert_eq!(got.ciphertext, part.ciphertext, "{set:?}");
        assert_eq!(got.auth_tag, part.auth_tag);
        assert_eq!(got.nonce, part.nonce);
        assert_eq!(got.system_epoch, part.system_epoch);
        assert_eq!(got.tenant_epoch, part.tenant_epoch);
        assert_eq!(got.tenant_wrapped_material, part.tenant_wrapped_material);
    }
    let none = peer.get_fragment(id, 3, Some([9; 16])).await;
    assert!(matches!(none, Err(FabricPeerError::NotFound)), "{none:?}");
}

#[tokio::test]
async fn grpc_carries_the_sets() {
    let (local, peer) = start_server_and_client("p").await;
    both_sets_cross_the_wire(local, &*peer).await;
}

/// The transport that a server uses for its peers.
#[tokio::test]
async fn tcp_framed_carries_the_sets() {
    let local = local_bridge("p");
    let handler = Arc::new(ClusterChunkServer::new(Arc::clone(&local), "p"));
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap();
    drop(free);
    tokio::spawn(TcpFramedFabricListener::new(addr, handler).run());
    let peer = loop {
        match TcpFramedFabricPeer::connect_plaintext("p".into(), addr.to_string()).await {
            Ok(peer) => break peer,
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    };
    both_sets_cross_the_wire(local, &*peer).await;
}

/// A tag of another length names no set. It is refused, not taken for "any".
#[tokio::test]
async fn a_tag_of_another_length_is_refused() {
    use kiseki_proto::v1 as pb;
    use pb::cluster_chunk_service_server::ClusterChunkService as _;
    let server = ClusterChunkServer::new(local_bridge("p"), "p");
    let asked = pb::GetFragmentRequest {
        chunk_id: Some(pb::ChunkId { value: vec![7; 32] }),
        fragment_index: 3,
        auth_tag: vec![1; 15],
    };
    let refused = server.get_fragment(tonic::Request::new(asked)).await;
    assert_eq!(refused.unwrap_err().code(), tonic::Code::InvalidArgument);
}
