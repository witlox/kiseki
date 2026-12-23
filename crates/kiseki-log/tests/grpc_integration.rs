#![allow(clippy::unwrap_used, clippy::expect_used)]
//! gRPC integration test: write a delta via `LogService`, read it back.

#[path = "common/sealed.rs"]
mod common;

use std::sync::Arc;

use common::sealed;

use kiseki_common::ids::{NodeId, OrgId, ShardId};
use kiseki_log::grpc::LogGrpc;
use kiseki_log::shard::ShardConfig;
use kiseki_log::store::MemShardStore;
use kiseki_proto::v1::log_service_server::{LogService, LogServiceServer};
use kiseki_proto::v1::{self as proto};
use tonic::transport::Server;

fn test_shard() -> ShardId {
    ShardId(uuid::Uuid::from_u128(1))
}

fn test_tenant() -> OrgId {
    OrgId(uuid::Uuid::from_u128(100))
}

fn make_timestamp() -> proto::DeltaTimestamp {
    proto::DeltaTimestamp {
        hlc: Some(proto::HybridLogicalClock {
            physical_ms: 1000,
            logical: 0,
            node_id: 1,
        }),
        wall: Some(proto::WallTime {
            millis_since_epoch: 1000,
            timezone: "UTC".into(),
        }),
        quality: 1, // NTP
    }
}

#[tokio::test]
async fn grpc_append_and_read_roundtrip() {
    // Set up in-memory store with one shard.
    let store = Arc::new(MemShardStore::new());
    store.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );

    let log_grpc = LogGrpc::new(Arc::clone(&store) as Arc<dyn kiseki_log::LogOps + Send + Sync>);

    // Start gRPC server on ephemeral port.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(LogServiceServer::new(log_grpc))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    // Give server a moment to start.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Connect client.
    let mut client = proto::log_service_client::LogServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // Append a delta.
    let first_payload = sealed(b"encrypted-payload");
    let append_resp = client
        .append_delta(proto::AppendDeltaRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            tenant_id: Some(proto::OrgId {
                value: test_tenant().0.to_string(),
            }),
            operation: 1, // Create
            timestamp: Some(make_timestamp()),
            hashed_key: vec![0x42; 32],
            chunk_refs: vec![],
            payload: first_payload.clone(),
            has_inline_data: true,
        })
        .await
        .unwrap();

    assert_eq!(append_resp.into_inner().sequence, 1);

    // Append a second delta.
    let append_resp2 = client
        .append_delta(proto::AppendDeltaRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            tenant_id: Some(proto::OrgId {
                value: test_tenant().0.to_string(),
            }),
            operation: 2, // Update
            timestamp: Some(make_timestamp()),
            hashed_key: vec![0x43; 32],
            chunk_refs: vec![],
            payload: sealed(b"second-payload"),
            has_inline_data: false,
        })
        .await
        .unwrap();

    assert_eq!(append_resp2.into_inner().sequence, 2);

    // Read back both deltas.
    let read_resp = client
        .read_deltas(proto::ReadDeltasRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            from: 1,
            to: 2,
        })
        .await
        .unwrap();

    let deltas = read_resp.into_inner().deltas;
    assert_eq!(deltas.len(), 2);

    // Verify first delta.
    let d1 = &deltas[0];
    let h1 = d1.header.as_ref().unwrap();
    assert_eq!(h1.sequence, 1);
    assert_eq!(h1.operation, 1); // Create
    assert!(h1.has_inline_data);
    assert_eq!(d1.payload.as_ref().unwrap().ciphertext, first_payload);

    // Verify second delta.
    let d2 = &deltas[1];
    let h2 = d2.header.as_ref().unwrap();
    assert_eq!(h2.sequence, 2);
    assert_eq!(h2.operation, 2); // Update
    assert!(!h2.has_inline_data);
}

#[tokio::test]
async fn grpc_shard_health() {
    let store = Arc::new(MemShardStore::new());
    store.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );

    let log_grpc = LogGrpc::new(Arc::clone(&store) as Arc<dyn kiseki_log::LogOps + Send + Sync>);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(LogServiceServer::new(log_grpc))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut client = proto::log_service_client::LogServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let resp = client
        .shard_health(proto::ShardHealthRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
        })
        .await
        .unwrap();

    let info = resp.into_inner().info.unwrap();
    assert_eq!(info.state, 1); // Healthy
    assert_eq!(info.tip, 0);
}

#[tokio::test]
async fn grpc_maintenance_mode() {
    let store = Arc::new(MemShardStore::new());
    store.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );

    let recorder = Arc::new(Recorder::default());
    let log_grpc = LogGrpc::new(Arc::clone(&store) as Arc<dyn kiseki_log::LogOps + Send + Sync>)
        .with_maintenance_recorder(recorder.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(LogServiceServer::new(log_grpc))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut client = proto::log_service_client::LogServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    // Enable maintenance. I-A7: refused while it cannot be recorded.
    let request = || proto::SetMaintenanceRequest {
        shard_id: Some(proto::ShardId {
            value: test_shard().0.to_string(),
        }),
        enabled: true,
    };
    let err = client.set_maintenance(request()).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unavailable);
    let state = kiseki_log::LogOps::shard_health(&*store, test_shard())
        .await
        .unwrap()
        .state;
    assert_eq!(state, kiseki_log::ShardState::Healthy, "changed unrecorded");
    recorder.up.store(true, std::sync::atomic::Ordering::SeqCst);
    client.set_maintenance(request()).await.unwrap();

    // Health should show maintenance.
    let resp = client
        .shard_health(proto::ShardHealthRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
        })
        .await
        .unwrap();
    assert_eq!(resp.into_inner().info.unwrap().state, 5); // Maintenance

    // Writes should fail.
    let err = client
        .append_delta(proto::AppendDeltaRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            tenant_id: Some(proto::OrgId {
                value: test_tenant().0.to_string(),
            }),
            operation: 1,
            timestamp: Some(make_timestamp()),
            hashed_key: vec![0x42; 32],
            chunk_refs: vec![],
            payload: sealed(b""),
            has_inline_data: false,
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
}

/// I-C2 (#111, delete half): the `DecrementChunkRefcount` RPC — the
/// leader-side commit of a forwarded cluster refcount decrement —
/// round-trips over a real tonic server. The in-memory store's default
/// returns `tombstoned=false`; the wire shape (ids parse, response
/// field) is what this pins. The Raft-backed semantics are pinned by
/// the `state_machine` unit tests + the gateway forward test.
#[tokio::test]
async fn grpc_decrement_chunk_refcount_roundtrip() {
    let store = Arc::new(MemShardStore::new());
    store.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );

    let log_grpc = LogGrpc::new(Arc::clone(&store) as Arc<dyn kiseki_log::LogOps + Send + Sync>);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(LogServiceServer::new(log_grpc))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut client = proto::log_service_client::LogServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let resp = client
        .decrement_chunk_refcount(proto::DecrementChunkRefcountRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            tenant_id: Some(proto::OrgId {
                value: test_tenant().0.to_string(),
            }),
            chunk_id: Some(proto::ChunkId {
                value: vec![0x42; 32],
            }),
        })
        .await
        .unwrap();
    assert!(
        !resp.into_inner().tombstoned,
        "in-memory default reports tombstoned=false"
    );

    // Malformed chunk id refuses loudly, not silently.
    let err = client
        .decrement_chunk_refcount(proto::DecrementChunkRefcountRequest {
            shard_id: Some(proto::ShardId {
                value: test_shard().0.to_string(),
            }),
            tenant_id: Some(proto::OrgId {
                value: test_tenant().0.to_string(),
            }),
            chunk_id: Some(proto::ChunkId {
                value: vec![0x42; 16], // not 32 bytes
            }),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn grpc_shard_not_found() {
    let store = Arc::new(MemShardStore::new());
    // No shards created.

    let log_grpc = LogGrpc::new(store);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);

    tokio::spawn(async move {
        Server::builder()
            .add_service(LogServiceServer::new(log_grpc))
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });

    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let mut client = proto::log_service_client::LogServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();

    let err = client
        .shard_health(proto::ShardHealthRequest {
            shard_id: Some(proto::ShardId {
                value: uuid::Uuid::from_u128(999).to_string(),
            }),
        })
        .await
        .unwrap_err();

    assert_eq!(err.code(), tonic::Code::NotFound);
}

/// Refuses, without running the change, until `up`.
#[derive(Default)]
struct Recorder {
    up: std::sync::atomic::AtomicBool,
}

#[tonic::async_trait]
impl kiseki_log::grpc::MaintenanceRecorder for Recorder {
    async fn recorded(
        &self,
        _: Option<Vec<u8>>,
        _: ShardId,
        _: OrgId,
        _: bool,
        change: kiseki_log::grpc::MaintenanceChange,
    ) -> Result<(), tonic::Status> {
        if !self.up.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(tonic::Status::unavailable("audit log down"));
        }
        change.await
    }
}

/// I-L7: the log stores what another node sends it, so it refuses a payload
/// that is not sealed, on both append calls, and stores nothing.
#[tokio::test]
async fn an_unsealed_payload_is_refused() {
    let store = Arc::new(MemShardStore::new());
    store.create_shard(
        test_shard(),
        test_tenant(),
        NodeId(1),
        ShardConfig::default(),
    );
    let log = LogGrpc::new(Arc::clone(&store) as Arc<dyn kiseki_log::LogOps + Send + Sync>);
    let shard_id = Some(proto::ShardId {
        value: test_shard().0.to_string(),
    });
    let tenant_id = Some(proto::OrgId {
        value: test_tenant().0.to_string(),
    });
    let name = b"an object name in clear".to_vec();

    let plain = log
        .append_delta(tonic::Request::new(proto::AppendDeltaRequest {
            shard_id: shard_id.clone(),
            tenant_id: tenant_id.clone(),
            operation: 1,
            timestamp: Some(make_timestamp()),
            hashed_key: vec![0x42; 32],
            payload: name.clone(),
            ..Default::default()
        }))
        .await
        .unwrap_err();
    let chunked = log
        .append_chunk_and_delta(tonic::Request::new(proto::AppendChunkAndDeltaRequest {
            shard_id,
            tenant_id,
            operation: 1,
            timestamp: Some(make_timestamp()),
            hashed_key: vec![0x42; 32],
            payload: name,
            ..Default::default()
        }))
        .await
        .unwrap_err();
    for refused in [plain, chunked] {
        assert_eq!(refused.code(), tonic::Code::InvalidArgument);
        assert!(refused.message().contains("not sealed"), "{refused:?}");
    }
    let health = kiseki_log::LogOps::shard_health(store.as_ref(), test_shard())
        .await
        .unwrap();
    assert_eq!(health.delta_count, 0, "nothing was stored");
}
