#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Wire-level proxy fallback (ADR-042 §4 native row) — RED-first test
//! for the `put_object` re-issue path the audit + integrator finding
//! docs flagged DEFERRED:
//!
//! - `specs/findings/2026-05-15-gate2-audit.md` (I-NG5 + I-NG1)
//! - `specs/findings/2026-05-15-integration-followup.md` follow-up backlog item 3
//! - `specs/findings/2026-05-15-leader-forwarding-posture.md` §M2 (H2 + M2)
//!
//! Scenario:
//! 1. Spin up a "leader" `ServerImpl` behind a real `tonic::transport::Server`
//!    listening on 127.0.0.1:<ephemeral>. Its `GatewayOps` stub records
//!    the inbound `ControlFields` (including `forwarded_from_node` +
//!    `idempotency_key`) and returns Ok.
//! 2. Spin up a "follower" `ServerImpl` whose `GatewayOps` returns
//!    `GatewayError::ForwardToLeader { leader_node_id: 2 }`. The
//!    follower's `proxy_client` is wired with `(NodeId(2),
//!    leader_addr)`.
//! 3. Drive `follower.put_object(&principal, req)` with
//!    `KISEKI_NATIVE_PROXY_FALLBACK=on`.
//! 4. Assert: the leader received the request with
//!    `forwarded_from_node = Some(1)` and the original
//!    `idempotency_key` byte-for-byte; the follower's response is the
//!    leader's response unchanged.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{CompositionId, NamespaceId, NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::native::append_forwarder::ProxyAppendForwarder;
use kiseki_gateway::native::grpc::adapter::GrpcAdapter;
use kiseki_gateway::native::proxy_client::ProxyClient;
use kiseki_gateway::native::server::ServerImpl;
use kiseki_gateway::native::signing_keys::SigningKeys;
use kiseki_gateway::ops::{GatewayOps, ReadRequest, ReadResponse, WriteRequest, WriteResponse};
use kiseki_log::error::LogError;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendForwarder};
use kiseki_proto::native_contract::ConnectionId;
use kiseki_proto::v1::native as np;

#[derive(Default)]
struct LeaderRecorder {
    captured: parking_lot::Mutex<Vec<WriteRequest>>,
}

#[async_trait::async_trait]
impl GatewayOps for LeaderRecorder {
    async fn read(&self, _req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        Err(GatewayError::OperationNotSupported(
            "leader recorder read unused".into(),
        ))
    }
    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        let resp = WriteResponse {
            composition_id: CompositionId(uuid::Uuid::from_bytes([7; 16])),
            bytes_written: u64::try_from(req.data.len()).unwrap(),
        };
        self.captured.lock().push(req);
        Ok(resp)
    }
}

struct ForwardingStub {
    leader: NodeId,
}

#[async_trait::async_trait]
impl GatewayOps for ForwardingStub {
    async fn read(&self, _req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        Err(GatewayError::OperationNotSupported(
            "follower stub read unused".into(),
        ))
    }
    async fn write(&self, _req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        Err(GatewayError::Upstream("follower stub legacy write".into()))
    }
    async fn write_with_forwarding(
        &self,
        _req: WriteRequest,
    ) -> Result<WriteResponse, GatewayError> {
        Err(GatewayError::ForwardToLeader {
            shard_id: ShardId(uuid::Uuid::from_bytes([3; 16])),
            leader_node_id: self.leader,
        })
    }
}

fn signing() -> Arc<SigningKeys> {
    Arc::new(SigningKeys::new(
        &kiseki_crypto::keys::SystemMasterKey::new([0xCC; 32], kiseki_common::tenancy::KeyEpoch(1)),
        60_000,
    ))
}

fn anon_principal() -> kiseki_gateway::native::grpc::TonicPrincipal {
    kiseki_gateway::native::grpc::TonicPrincipal::new(String::new(), ConnectionId(0))
}

#[tokio::test(flavor = "multi_thread")]
async fn proxy_put_object_wire_level_reissues_with_forwarded_from_node_and_idempotency_key() {
    // ---- leader side -----------------------------------------------
    let recorder = Arc::new(LeaderRecorder::default());
    let leader_ops: Arc<dyn GatewayOps> = recorder.clone();
    let leader_server = Arc::new(ServerImpl::new(leader_ops, signing()));
    let leader_adapter = GrpcAdapter::new(leader_server);

    let leader_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let leader_addr: SocketAddr = leader_listener.local_addr().unwrap();
    let leader_incoming = tokio_stream::wrappers::TcpListenerStream::new(leader_listener);

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let leader_task = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(
                kiseki_proto::v1::native::gateway_data_service_server::GatewayDataServiceServer::new(
                    leader_adapter,
                ),
            )
            .serve_with_incoming_shutdown(leader_incoming, async {
                let _ = shutdown_rx.await;
            })
            .await
            .unwrap();
    });

    // give the listener a moment to be ready
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // ---- follower side --------------------------------------------
    let follower_node_id = NodeId(1);
    let leader_node_id = NodeId(2);

    let follower_ops: Arc<dyn GatewayOps> = Arc::new(ForwardingStub {
        leader: leader_node_id,
    });
    let pc = Arc::new(ProxyClient::new(follower_node_id));
    pc.register_node(leader_node_id, leader_addr.to_string());

    let follower_server =
        Arc::new(ServerImpl::new(follower_ops, signing()).with_proxy_client(Arc::clone(&pc)));
    follower_server.set_proxy_fallback_enabled(true);

    // ---- drive a put_object through the follower ------------------
    let tenant = OrgId(uuid::Uuid::from_bytes([1; 16]));
    let ns = NamespaceId(uuid::Uuid::from_bytes([2; 16]));
    let idem = b"client-idemp-key-001".to_vec();

    let req = np::PutObjectRequest {
        control: Some(np::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant.0.to_string(),
            }),
            idempotency_key: idem.clone(),
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
            // Wire-level proxy: follower MUST populate this before
            // re-issuing. Original request from the client has it None.
            forwarded_from_node: None,
        }),
        namespace_id: Some(kiseki_proto::v1::NamespaceId {
            value: ns.0.to_string(),
        }),
        name: "obj/0".into(),
        data: b"payload".to_vec(),
    };

    let resp = follower_server
        .put_object(&anon_principal(), req)
        .await
        .expect("wire-level proxy succeeds and returns the leader's response");
    assert_eq!(resp.size, 7);

    // ---- assert leader observed the forwarded request -------------
    // Clippy: don't hold the parking_lot MutexGuard across the
    // `.await` on `leader_task` below. Extract the fields we need,
    // drop the lock immediately.
    let (observed_count, observed_idem, observed_forwarded_from) = {
        let captured = recorder.captured.lock();
        let count = captured.len();
        assert_eq!(
            count, 1,
            "leader MUST have observed exactly one proxied write"
        );
        (
            count,
            captured[0].idempotency_key.clone(),
            captured[0].forwarded_from_node,
        )
    };
    assert_eq!(observed_count, 1);
    assert_eq!(
        observed_idem.as_deref(),
        Some(idem.as_slice()),
        "I-NG5: idempotency_key MUST cross the proxy boundary byte-for-byte"
    );
    assert_eq!(
        observed_forwarded_from,
        Some(follower_node_id.0),
        "I-NG1 / finding §M2: leader MUST see `forwarded_from_node` stamped \
         with the proxying node's id so audit attribution is preserved"
    );

    // shut the leader down cleanly
    let _ = shutdown_tx.send(());
    let _ = leader_task.await;
}

struct Pki(rcgen::Issuer<'static, rcgen::KeyPair>, String);

impl Pki {
    fn new() -> Self {
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let pem = ca.self_signed(&key).unwrap().pem();
        Self(rcgen::Issuer::new(ca, key), pem)
    }

    /// The certificate and the key of whoever `uri` names, on this host.
    fn mint(&self, uri: &str) -> (String, String) {
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let name = rcgen::SanType::URI(uri.try_into().unwrap());
        params.subject_alt_names.push(name);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.0).unwrap().pem();
        (cert, key.serialize_pem())
    }
}

const SHARD: ShardId = ShardId(uuid::Uuid::from_bytes([3; 16]));
const TENANT: OrgId = OrgId(uuid::Uuid::from_bytes([1; 16]));

/// A listener for TLS as `uri`, and its port.
async fn tls_listener(
    pki: &Pki,
    uri: &str,
) -> (tokio::net::TcpListener, u16, rustls::ServerConfig) {
    let (cert, key) = pki.mint(uri);
    let tls = kiseki_transport::TlsConfig::server_config(
        pki.1.as_bytes(),
        cert.as_bytes(),
        key.as_bytes(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port, tls.unwrap())
}

/// The leader of [`SHARD`], which serves its log as `uri`: its port, and who
/// has called it.
async fn tls_leader(pki: &Pki, uri: &str) -> (u16, Arc<parking_lot::Mutex<Vec<String>>>) {
    use kiseki_proto::v1::log_service_server::LogServiceServer;
    use kiseki_transport::roles::{cluster_role_id, ROLE_FABRIC};
    let (listener, port, tls) = tls_listener(pki, uri).await;
    let incoming = kiseki_transport::grpc_tls::incoming(listener, &Arc::new(tls), "leader");
    let log = kiseki_log::store::MemShardStore::new();
    log.create_shard(SHARD, TENANT, NodeId(2), kiseki_log::ShardConfig::default());
    let callers = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let seen = Arc::clone(&callers);
    let log = kiseki_log::grpc::LogGrpc::new(Arc::new(log));
    let served = LogServiceServer::with_interceptor(log, move |req: tonic::Request<()>| {
        let certs = req.peer_certs().expect("a client certificate");
        seen.lock()
            .push(cluster_role_id(&certs[0], ROLE_FABRIC).expect("a node's certificate"));
        Ok(req)
    });
    let router = tonic::transport::Server::builder().add_service(served);
    tokio::spawn(router.serve_with_incoming(incoming));
    (port, callers)
}

/// What node 1 sends on to the leader, node 2, at `port`.
async fn forwarded(pki: &Pki, port: u16, limit: Duration) -> Result<SequenceNumber, LogError> {
    use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
    let (cert, key) = pki.mint("spiffe://cluster/fabric/node-1");
    let client = ProxyClient::new(NodeId(1))
        .with_tls(pki.1.as_bytes(), cert.as_bytes(), key.as_bytes())
        .unwrap()
        .with_answer_timeout(limit);
    client.register_node(NodeId(2), format!("localhost:{port}"));
    let payload = kiseki_crypto::delta_payload::seal_delta_payload(
        &kiseki_crypto::aead::Aead::new(),
        &kiseki_crypto::keys::SystemMasterKey::new([1; 32], kiseki_common::tenancy::KeyEpoch(1)),
        &kiseki_crypto::keys::TenantKek::new([2; 32], kiseki_common::tenancy::KeyEpoch(1)),
        b"a row",
    );
    let delta = kiseki_log::traits::AppendDeltaRequest {
        shard_id: SHARD,
        tenant_id: TENANT,
        operation: kiseki_log::delta::OperationType::Create,
        timestamp: DeltaTimestamp {
            hlc: HybridLogicalClock {
                physical_ms: 1,
                logical: 0,
                node_id: NodeId(1),
            },
            wall: WallTime {
                millis_since_epoch: 1,
                timezone: "UTC".into(),
            },
            quality: ClockQuality::Ntp,
        },
        hashed_key: [5; 32],
        chunk_refs: Vec::new(),
        payload: payload.unwrap(),
        has_inline_data: false,
    };
    let append = AppendChunkAndDeltaRequest {
        delta,
        new_chunks: Vec::new(),
        inline_payloads: Vec::new(),
    };
    ProxyAppendForwarder::new(Arc::new(client))
        .forward_append(NodeId(2), append)
        .await
}

/// The workspace's test build has two providers, so one has to be chosen.
fn choose_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// What a node forwards goes over TLS on a cluster that has it, as that node,
/// and to nobody but a storage node.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_forwarded_goes_over_tls_and_to_a_storage_node_only() {
    choose_provider();
    let pki = Pki::new();
    let limit = Duration::from_secs(10);

    let (port, callers) = tls_leader(&pki, "spiffe://cluster/fabric/node-2").await;
    let logged = forwarded(&pki, port, limit).await;
    assert_eq!(logged.expect("the leader's answer"), SequenceNumber(1));
    assert_eq!(*callers.lock(), ["node-1"]);

    let tenant = "spiffe://kiseki/tenant/00000000-0000-0000-0000-00000000000a";
    for uri in [tenant, "spiffe://cluster/keyserver/ks-1"] {
        let (port, callers) = tls_leader(&pki, uri).await;
        let told = forwarded(&pki, port, limit).await;
        assert!(
            matches!(told, Err(LogError::Unavailable)),
            "{uri}: {told:?}"
        );
        assert!(callers.lock().is_empty(), "{uri}");
    }
}

/// A leader that has gone without a word does not hold a client's write.
#[tokio::test(flavor = "multi_thread")]
async fn a_leader_that_never_answers_is_not_waited_for() {
    choose_provider();
    let pki = Pki::new();
    let (listener, port, tls) = tls_listener(&pki, "spiffe://cluster/fabric/node-2").await;
    let (tell, connected) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let held = acceptor.accept(tcp).await.unwrap();
        tell.send(held).ok();
    });
    let told = forwarded(&pki, port, Duration::from_millis(300));
    let told = tokio::time::timeout(Duration::from_secs(5), told).await;
    assert!(matches!(told, Ok(Err(LogError::Unavailable))), "{told:?}");
    connected.await.expect("it was connected, over TLS");
}
