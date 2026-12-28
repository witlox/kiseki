#![allow(clippy::unwrap_used, clippy::expect_used)]
//! RFC 9289 and ADR-059 D3: how a connection begins on an NFS listener with TLS, with the
//! bytes that Linux sends (`net/sunrpc/auth_tls.c`, `mount.nfs`).

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kiseki_chunk::store::ChunkStore;
use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
use kiseki_common::tenancy::KeyEpoch;
use kiseki_composition::composition::CompositionStore;
use kiseki_composition::namespace::{Namespace, NamespaceSizeBandPools};
use kiseki_gateway::mem_gateway::InMemoryGateway;
use kiseki_gateway::nfs::NfsGateway;
use kiseki_gateway::nfs_server::serve_nfs_listener;
use kiseki_gateway::nfs_xdr::{XdrReader, XdrWriter};
use kiseki_gateway::pnfs_ds_server::{default_now_ms, serve_ds_listener, DsContext};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ServerConfig};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;

const NFS: u32 = 100_003;
const MOUNT: u32 = 100_005;
const AUTH_SYS: u32 = 1;
const AUTH_TLS: u32 = 7;
const TENANT: OrgId = OrgId(uuid::Uuid::from_u128(1));
const NAMESPACE: NamespaceId = NamespaceId(uuid::Uuid::from_u128(2));

/// The configurations of a server and of a client that has the tenant's certificate.
fn tls() -> (Arc<ServerConfig>, ClientConfig) {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let key = rcgen::KeyPair::generate().unwrap();
    let ca = params.clone().self_signed(&key).unwrap().pem();
    let issuer = rcgen::Issuer::new(params, key);
    let signed = |uri: String| {
        let mut params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let uri = rcgen::SanType::URI(uri.try_into().unwrap());
        params.subject_alt_names.push(uri);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    };
    let (cert, key) = signed("spiffe://cluster/fabric/1".into());
    let server = kiseki_transport::TlsConfig::server_config_for_single_tenant_surface(
        ca.as_bytes(),
        cert.as_bytes(),
        key.as_bytes(),
        None,
        TENANT,
    );
    let (cert, key) = signed(format!("spiffe://kiseki/tenant/{}", TENANT.0));
    let client = kiseki_transport::TlsConfig::client_config_requiring_server_role(
        ca.as_bytes(),
        cert.as_bytes(),
        key.as_bytes(),
        kiseki_transport::roles::ROLE_FABRIC,
    );
    (Arc::new(server.unwrap()), client.unwrap())
}

fn gateway() -> InMemoryGateway {
    let store = CompositionStore::new();
    store.add_namespace(Namespace {
        id: NAMESPACE,
        tenant_id: TENANT,
        shard_id: ShardId(uuid::Uuid::from_u128(3)),
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),
        size_band_pools: NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    let chunks = kiseki_chunk::arc_async(ChunkStore::new());
    let key = kiseki_crypto::keys::SystemMasterKey::new([0x42; 32], KeyEpoch(1));
    InMemoryGateway::new(store, chunks, key)
}

/// A server with TLS, or without.
fn serve(tls: Option<Arc<ServerConfig>>) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let files = NfsGateway::new(Arc::new(gateway()));
    let served = serve_nfs_listener(listener, files, TENANT, NAMESPACE, vec![], None, tls);
    tokio::spawn(served);
    address
}

/// A data server with TLS.
fn serve_ds(tls: Arc<ServerConfig>) -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let ds = DsContext {
        gateway: Arc::new(gateway()),
        mac_key: kiseki_gateway::pnfs::PnfsFhMacKey::from_bytes([7; 32]),
        stripe_size_bytes: 1 << 20,
        rt: tokio::runtime::Handle::current(),
        now_ms: Arc::new(default_now_ms),
        mds_layout_manager: None,
    };
    tokio::spawn(serve_ds_listener(listener, Arc::new(ds), None, Some(tls)));
    address
}

/// A call with `flavor` and no arguments but `more`.
fn call(flavor: u32, program: u32, version: u32, procedure: u32, more: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    for word in [9, 0, 2, program, version, procedure, flavor, 0, 0, 0] {
        w.write_u32(word);
    }
    let mut call = w.into_bytes();
    call.extend(more);
    call
}

async fn send(stream: &mut (impl AsyncWrite + Unpin), message: &[u8]) {
    let head = 0x8000_0000 | u32::try_from(message.len()).unwrap();
    stream.write_all(&head.to_be_bytes()).await.unwrap();
    stream.write_all(message).await.unwrap();
}

/// The next answer, without its xid. `None` if the server ended the connection.
async fn answer(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
    let head = stream.read_u32().await.ok()?;
    let mut answer = vec![0; (head & 0x7FFF_FFFF) as usize];
    stream.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer[..4], [0, 0, 0, 9]);
    Some(answer.split_off(4))
}

/// The server ends the connection at once, and not when its time is over.
async fn assert_ends_now(stream: &mut TcpStream) {
    let next = tokio::time::timeout(Duration::from_secs(5), answer(stream)).await;
    assert_eq!(next, Ok(None));
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_be_bytes()).collect()
}

/// `REPLY`, `MSG_ACCEPTED`, a verifier that says nothing, `SUCCESS`.
fn done() -> Vec<u8> {
    words(&[1, 0, 0, 0, 0])
}

/// `REPLY`, `MSG_DENIED`, `AUTH_ERROR` and why.
fn denied(why: u32) -> Vec<u8> {
    words(&[1, 1, 1, why])
}

fn starttls() -> Vec<u8> {
    let mut answer = words(&[1, 0, 0, 8]);
    answer.extend(b"STARTTLS");
    answer.extend(words(&[0]));
    answer
}

const BADCRED: u32 = 1;
const TOOWEAK: u32 = 5;

/// What Linux does: ask, be told, shake hands, and go on over TLS.
async fn like_linux(address: SocketAddr, client: ClientConfig) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    send(&mut stream, &call(AUTH_TLS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(starttls()));
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    let name = ServerName::try_from("localhost").unwrap();
    let mut stream = tls.connect(name, stream).await.unwrap();
    // Once there is TLS it cannot be asked for, and the connection goes on.
    send(&mut stream, &call(AUTH_TLS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(denied(BADCRED)));
    send(&mut stream, &call(AUTH_SYS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(done()));
}

#[tokio::test]
async fn a_client_asks_for_tls_and_gets_it() {
    let (server, client) = tls();
    like_linux(serve(Some(Arc::clone(&server))), client.clone()).await;
    like_linux(serve_ds(server), client).await;
}

/// A client that begins with the handshake is served as before, and one that names the
/// protocol of RFC 9289 is told that it is spoken here.
#[tokio::test]
async fn a_client_may_begin_with_the_handshake() {
    let (server, client) = tls();
    let address = serve(Some(server));
    for names in [vec![], vec![b"sunrpc".to_vec()]] {
        let mut client = client.clone();
        client.alpn_protocols.clone_from(&names);
        let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut stream = tls.connect(name, stream).await.unwrap();
        let spoken = stream.get_ref().1.alpn_protocol().map(<[u8]>::to_vec);
        assert_eq!(spoken, names.first().cloned());
        send(&mut stream, &call(AUTH_SYS, NFS, 3, 0, &[])).await;
        assert_eq!(answer(&mut stream).await, Some(done()));
    }
}

/// `mount` asks in the clear which versions there are, and for the root's handle.
#[tokio::test]
async fn mount_finds_its_way_in_the_clear() {
    let (server, _) = tls();
    let mut stream = TcpStream::connect(serve(Some(server))).await.unwrap();
    for (program, version) in [(NFS, 3), (NFS, 4), (MOUNT, 3)] {
        send(&mut stream, &call(0, program, version, 0, &[])).await;
        assert_eq!(answer(&mut stream).await, Some(done()));
    }
    send(&mut stream, &call(0, NFS, 2, 0, &[])).await;
    let versions = words(&[1, 0, 0, 0, 2, 3, 4]);
    assert_eq!(answer(&mut stream).await, Some(versions));
    let mut path = XdrWriter::new();
    path.write_string("/default");
    let mount = call(AUTH_SYS, MOUNT, 3, 1, &path.into_bytes());
    send(&mut stream, &mount).await;
    let root = answer(&mut stream).await.unwrap();
    let mut r = XdrReader::new(&root[20..]);
    assert_eq!(r.read_u32().unwrap(), 0);
    assert_eq!(r.read_opaque().unwrap().len(), 32);
}

/// Everything else needs TLS, and the connection is over.
#[tokio::test]
async fn nothing_else_is_answered_in_the_clear() {
    let (server, _) = tls();
    let (mds, ds) = (serve(Some(Arc::clone(&server))), serve_ds(server));
    let compound = words(&[0, 1, 0]);
    let refused = [
        (mds, call(AUTH_SYS, NFS, 3, 1, &[0; 36]), TOOWEAK),
        (mds, call(AUTH_SYS, NFS, 4, 1, &compound), TOOWEAK),
        (mds, call(AUTH_SYS, MOUNT, 3, 5, &[]), TOOWEAK),
        (mds, call(AUTH_SYS, 100_000, 2, 0, &[]), TOOWEAK),
        (mds, call(AUTH_TLS, NFS, 4, 1, &compound), BADCRED),
        (mds, call(AUTH_TLS, 100_000, 2, 0, &[]), BADCRED),
        (ds, call(AUTH_SYS, NFS, 4, 1, &compound), TOOWEAK),
        (ds, call(AUTH_SYS, MOUNT, 3, 1, &[0; 4]), TOOWEAK),
    ];
    for (address, message, why) in refused {
        let mut stream = TcpStream::connect(address).await.unwrap();
        send(&mut stream, &message).await;
        assert_eq!(answer(&mut stream).await, Some(denied(why)));
        assert_ends_now(&mut stream).await;
    }
}

/// A stranger cannot make the server keep much, or wait for the rest of a call in pieces.
#[tokio::test]
async fn a_long_call_in_the_clear_ends_the_connection() {
    let (server, _) = tls();
    let address = serve(Some(server));
    for head in [0x8000_0401_u32, 0x80FF_FFFF, 0x0000_0028] {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(&head.to_be_bytes()).await.unwrap();
        assert_ends_now(&mut stream).await;
    }
}

/// What is sent before the handshake does not count after it: it breaks the handshake.
#[tokio::test]
async fn a_call_before_the_handshake_is_not_carried_over() {
    let (server, client) = tls();
    let mut stream = TcpStream::connect(serve(Some(server))).await.unwrap();
    send(&mut stream, &call(AUTH_TLS, NFS, 4, 0, &[])).await;
    send(&mut stream, &call(AUTH_SYS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(starttls()));
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    let name = ServerName::try_from("localhost").unwrap();
    assert!(tls.connect(name, stream).await.is_err());
}

/// A server without TLS says so, and goes on in the clear.
#[tokio::test]
async fn a_server_without_tls_does_not_offer_it() {
    let mut stream = TcpStream::connect(serve(None)).await.unwrap();
    send(&mut stream, &call(AUTH_TLS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(denied(BADCRED)));
    send(&mut stream, &call(AUTH_SYS, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut stream).await, Some(done()));
}

/// Every connection shows its certificate: a client that would go on from an earlier
/// handshake cannot.
#[tokio::test]
async fn no_connection_goes_on_from_an_earlier_one() {
    let (server, client) = tls();
    let address = serve(Some(server));
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    for _ in 0..2 {
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let mut stream = tls.connect(name, stream).await.unwrap();
        send(&mut stream, &call(AUTH_SYS, NFS, 4, 0, &[])).await;
        assert_eq!(answer(&mut stream).await, Some(done()));
        let kind = stream.get_ref().1.handshake_kind();
        assert_eq!(kind, Some(rustls::HandshakeKind::Full));
    }
}

/// An address that opens connections and says nothing has 64 of them. Those of a client
/// that has shaken hands do not count.
#[tokio::test]
async fn an_address_opens_so_many_connections_at_once() {
    let (server, client) = tls();
    let address = serve(Some(server));
    let tls = tokio_rustls::TlsConnector::from(Arc::new(client));
    let mut open = Vec::new();
    for _ in 0..3 {
        let stream = TcpStream::connect(address).await.unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        open.push(tls.connect(name, stream).await.unwrap());
    }
    let mut silent = Vec::new();
    for _ in 0..64 {
        let mut stream = TcpStream::connect(address).await.unwrap();
        send(&mut stream, &call(0, NFS, 4, 0, &[])).await;
        assert_eq!(answer(&mut stream).await, Some(done()));
        silent.push(stream);
    }
    let mut one_more = TcpStream::connect(address).await.unwrap();
    send(&mut one_more, &call(0, NFS, 4, 0, &[])).await;
    assert_eq!(answer(&mut one_more).await, None);
}
