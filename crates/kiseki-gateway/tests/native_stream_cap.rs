#![allow(clippy::unwrap_used, clippy::expect_used)]
//! I-NG11 at the wire (Phase 18g B6): the native gRPC server, not only
//! the cooperative client, caps a tenant's in-flight streaming writes,
//! and refuses before any staging buffer exists.
//!
//! A real `tonic` server wraps `GrpcAdapter`. With a cap of 0 both
//! streaming write handlers (`PutObjectStream`, `PutPart`) refuse with
//! `ResourceExhausted`, showing each calls `admit_stream_audited`, and
//! each refusal leaves a security-failure record (I-NG7). With a cap of
//! 1 a held-open stream refuses a second, and its slot returns once it
//! ends.

use std::net::SocketAddr;
use std::sync::Arc;

use kiseki_gateway::error::GatewayError;
use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
use kiseki_gateway::native::server::ServerImpl;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadResponse, WriteRequest, WriteResponse};
use kiseki_proto::v1::native as np;
use kiseki_proto::v1::native::gateway_data_service_client::GatewayDataServiceClient;
use tokio_stream::wrappers::ReceiverStream;

struct Unused;

#[async_trait::async_trait]
impl GatewayOps for Unused {
    async fn read(&self, _req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        Err(GatewayError::OperationNotSupported("unused".into()))
    }
    async fn write(&self, _req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        Err(GatewayError::OperationNotSupported("unused".into()))
    }
}

fn signing() -> Arc<SigningKeys> {
    Arc::new(SigningKeys::new(
        &kiseki_crypto::keys::SystemMasterKey::new([0xCC; 32], kiseki_common::tenancy::KeyEpoch(1)),
        60_000,
    ))
}

async fn serve(cap: u64) -> GatewayDataServiceClient<tonic::transport::Channel> {
    serve_audited(cap, Arc::new(kiseki_audit::store::AuditLog::new())).await
}

async fn serve_audited(
    cap: u64,
    audit: Arc<kiseki_audit::store::AuditLog>,
) -> GatewayDataServiceClient<tonic::transport::Channel> {
    let server = Arc::new(
        ServerImpl::new(Arc::new(Unused) as Arc<dyn GatewayOps>, signing())
            .with_max_streams_per_tenant(cap)
            .with_audit(audit as Arc<dyn kiseki_audit::store::AuditOps + Send + Sync>),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(
                np::gateway_data_service_server::GatewayDataServiceServer::new(GrpcAdapter::new(
                    server,
                )),
            )
            .serve_with_incoming(incoming)
            .await
            .unwrap();
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    GatewayDataServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
}

fn first() -> np::PutObjectChunk {
    np::PutObjectChunk {
        kind: Some(np::put_object_chunk::Kind::First(
            np::PutObjectRequest::default(),
        )),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_streaming_writes_are_refused_at_a_cap_of_zero() {
    use kiseki_audit::store::AuditOps;
    let audit = Arc::new(kiseki_audit::store::AuditLog::new());
    let mut client = serve_audited(0, Arc::clone(&audit)).await;
    let obj = client
        .put_object_stream(tokio_stream::iter(vec![first()]))
        .await
        .expect_err("PutObjectStream admitted past the cap");
    assert_eq!(obj.code(), tonic::Code::ResourceExhausted, "{obj:?}");
    let part = client
        .put_part(tokio_stream::iter(vec![np::PutPartChunk {
            kind: Some(np::put_part_chunk::Kind::Header(
                np::PutPartHeader::default(),
            )),
        }]))
        .await
        .expect_err("PutPart admitted past the cap");
    assert_eq!(part.code(), tonic::Code::ResourceExhausted, "{part:?}");
    // I-NG7: each refusal at the wire leaves a security-failure record.
    let recorded = audit.query(&kiseki_audit::store::AuditQuery {
        tenant_id: None,
        from: kiseki_common::ids::SequenceNumber(0),
        limit: 10,
        event_type: Some(kiseki_audit::event::AuditEventType::AuthFailure),
    });
    assert_eq!(
        recorded.len(),
        2,
        "one record per refused stream: {recorded:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_stream_takes_the_last_slot_until_it_ends() {
    let mut client = serve(1).await;
    // Stream A opens and stays open: its sender is held, and no Commit
    // is sent, so the server is still reading it.
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    tx.send(first()).await.unwrap();
    let mut held = client.clone();
    let a = tokio::spawn(async move { held.put_object_stream(ReceiverStream::new(rx)).await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let b = client
        .put_object_stream(tokio_stream::iter(vec![first()]))
        .await
        .expect_err("a second stream took the held slot");
    assert_eq!(b.code(), tonic::Code::ResourceExhausted, "{b:?}");

    // End A without a Commit: the server refuses it, and the slot returns.
    drop(tx);
    let _ = a.await.unwrap();
    let c = client
        .put_object_stream(tokio_stream::iter(vec![first()]))
        .await
        .expect_err("an uncommitted stream is refused, but not for the cap");
    assert_ne!(
        c.code(),
        tonic::Code::ResourceExhausted,
        "the slot was not returned: {c:?}"
    );
}

const MIB: usize = 1 << 20;

/// I-NG9: 64 MiB in one stream, and larger objects in parts. A server that waits for the
/// end of a stream before it counts keeps what the client sends, however much that is:
/// neither stream here ever ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_is_refused_at_the_frame_that_goes_past_its_cap() {
    let refused = |of: Result<(), tonic::Status>| {
        let status = of.expect_err("a stream without end was taken");
        assert_eq!(status.code(), tonic::Code::OutOfRange, "{status:?}");
        assert!(status.message().contains("stream_cap_exceeded"));
    };
    let within = std::time::Duration::from_secs(30);
    let value = uuid::Uuid::from_u128(7).to_string();
    let control = Some(np::ControlFields {
        tenant_id: Some(kiseki_proto::v1::OrgId { value }),
        idempotency_key: vec![1],
        ..Default::default()
    });

    let mut client = serve(8).await;
    let header = np::PutObjectRequest {
        control: control.clone(),
        ..Default::default()
    };
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let kind = Some(np::put_object_chunk::Kind::First(header));
        tx.send(np::PutObjectChunk { kind }).await.ok();
        for _ in 0..65 {
            let kind = Some(np::put_object_chunk::Kind::Data(vec![7; MIB]));
            tx.send(np::PutObjectChunk { kind }).await.ok();
        }
        std::future::pending::<()>().await;
    });
    let object = tokio::time::timeout(within, client.put_object_stream(ReceiverStream::new(rx)));
    refused(object.await.expect("it still waits for more").map(drop));

    let (tx, rx) = tokio::sync::mpsc::channel(1);
    tokio::spawn(async move {
        let header = np::PutPartHeader {
            control,
            ..Default::default()
        };
        let kind = np::put_part_chunk::Kind::Header(header);
        tx.send(np::PutPartChunk { kind: Some(kind) }).await.ok();
        for _ in 0..65 {
            let kind = Some(np::put_part_chunk::Kind::Data(vec![7; MIB]));
            tx.send(np::PutPartChunk { kind }).await.ok();
        }
        std::future::pending::<()>().await;
    });
    let part = tokio::time::timeout(within, client.put_part(ReceiverStream::new(rx)));
    refused(part.await.expect("it still waits for more").map(drop));
}
