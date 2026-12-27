#![allow(clippy::unwrap_used, clippy::expect_used)]
//! What a node forwards to the leader of a shard, over the wire (ADR-042 §4).

use std::sync::Arc;
use std::time::Duration;

use kiseki_common::ids::{NodeId, OrgId, SequenceNumber, ShardId};
use kiseki_gateway::native::append_forwarder::ProxyAppendForwarder;
use kiseki_gateway::native::proxy_client::ProxyClient;
use kiseki_log::error::LogError;
use kiseki_log::traits::{AppendChunkAndDeltaRequest, AppendForwarder};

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
    let client = ProxyClient::new()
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
