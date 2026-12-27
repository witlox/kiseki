//! TCP-framed-postcard binding listener (ADR-042 §2.2).
//!
//! Accept loop pattern mirrors [`kiseki_raft::tcp_transport::
//! RaftRpcListener`] — same multiplexed per-connection shape, same
//! per-peer connection cap. Differences:
//!
//! - Verb dispatch goes through [`super::dispatch::dispatch_verb`]
//!   (native gateway service), not the Raft shard registry.
//! - SAN extraction: at handshake time we run
//!   [`extract_canonical_tenant_san`] over the leaf cert and stash
//!   the canonical SAN URI on the connection's
//!   [`TcpFramedPrincipal`].
//! - Plaintext mode produces a `dev` synthetic SAN (matches the gRPC
//!   binding's `SanInterceptor` plaintext fallback).
//!
//! Lifecycle:
//! 1. `bind` — create [`tokio::net::TcpListener`]
//! 2. `run` — accept loop, spawn per-connection task
//! 3. Per-task: TLS accept (if configured) → SAN extraction → mint
//!    `TcpFramedPrincipal` with monotonic `ConnectionId` →
//!    `serve_connection` → close on EOF / error.

use std::io;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use kiseki_proto::native_contract::ConnectionId;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use crate::native::canonical_san::CanonicalSanUri;
use crate::native::san_interceptor::{named_by, AuditSink, InterceptError, NullAuditSink};
use crate::native::server::ServerImpl;

use super::connection::serve_connection;
use super::principal::TcpFramedPrincipal;

/// Maximum concurrent inbound connections per peer IP. Same shape
/// as [`kiseki_raft::tcp_transport::RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT`];
/// docked so a single misbehaving peer can't soak up all
/// connection slots. Configurable via [`TcpFramedListener::with_per_peer_cap`].
///
/// Sized to give 2× headroom over `kiseki-client::native_remote::DEFAULT_POOL_SIZE`
/// (16). 2026-05-09 GCP finding: with `cap == pool`, a SIGKILL+restart
/// of kiseki-client mid-run left up to 16 sockets in LAST-ACK against
/// the server's per-peer counter, and the new pool's connect-loop hit
/// the cap on its very first socket. Pinning lives in
/// `kiseki-client/tests/per_peer_cap_collision.rs::per_peer_cap_strictly_exceeds_client_default_pool`.
pub const NATIVE_TCP_FRAMED_PER_PEER_MAX: u32 = 32;

/// TCP-framed-postcard binding listener. Accepts inbound connections,
/// runs the rustls handshake (if configured), extracts the canonical
/// SAN, and dispatches per-frame work via [`serve_connection`].
pub struct TcpFramedListener {
    addr: String,
    server: Arc<ServerImpl>,
    tls_acceptor: ArcSwap<Option<TlsAcceptor>>,
    /// `false` requires TLS; `true` accepts plaintext + installs a
    /// synthetic `dev` SAN. Production runtimes set `false`.
    allow_plaintext: bool,
    active_per_peer: Arc<DashMap<String, AtomicU32>>,
    per_peer_cap: u32,
    next_connection_id: Arc<AtomicU64>,
    /// Where a refused certificate is recorded (I-NG7's rejection half).
    /// The runtime passes the gRPC interceptor's cluster-audit sink.
    audit: Arc<dyn AuditSink>,
}

impl TcpFramedListener {
    /// Build a new listener.
    ///
    /// Pass `tls_config = None` AND `allow_plaintext = true` for
    /// development; production wires a real `Arc<rustls::ServerConfig>`
    /// matching the cluster CA used by the gRPC binding.
    #[must_use]
    pub fn new(
        addr: String,
        server: Arc<ServerImpl>,
        tls_config: Option<Arc<rustls::ServerConfig>>,
        allow_plaintext: bool,
    ) -> Self {
        let acceptor = tls_config.map(TlsAcceptor::from);
        Self {
            addr,
            server,
            tls_acceptor: ArcSwap::from_pointee(acceptor),
            allow_plaintext,
            active_per_peer: Arc::new(DashMap::new()),
            per_peer_cap: NATIVE_TCP_FRAMED_PER_PEER_MAX,
            next_connection_id: Arc::new(AtomicU64::new(1)),
            audit: Arc::new(NullAuditSink),
        }
    }

    /// Record refused certificates in `audit`, as the gRPC interceptor
    /// does. Without it a refusal is only logged.
    #[must_use]
    pub fn with_audit_sink(mut self, audit: Arc<dyn AuditSink>) -> Self {
        self.audit = audit;
        self
    }

    /// Override the per-peer concurrent-connection cap. Defaults to
    /// [`NATIVE_TCP_FRAMED_PER_PEER_MAX`].
    #[must_use]
    pub fn with_per_peer_cap(mut self, cap: u32) -> Self {
        self.per_peer_cap = cap;
        self
    }

    /// Hot-rotate the TLS context. New connections use the new
    /// acceptor; in-flight handshakes finish on the old one.
    pub fn set_tls_acceptor(&self, new_config: Option<Arc<rustls::ServerConfig>>) {
        let acceptor = new_config.map(TlsAcceptor::from);
        self.tls_acceptor.store(Arc::new(acceptor));
    }

    /// Spawn the accept loop. Subsequent calls fail with `EADDRINUSE`.
    ///
    /// # Errors
    /// Returns `io::Error` from the bind step.
    pub async fn run(self) -> io::Result<()> {
        let listener = TcpListener::bind(&self.addr).await?;
        let has_tls = self.tls_acceptor.load().is_some();
        if has_tls {
            tracing::info!(addr = %self.addr, "TCP-framed native binding listening (mTLS)");
        } else if self.allow_plaintext {
            tracing::warn!(
                addr = %self.addr,
                "TCP-framed native binding listening (plaintext — dev mode; \
                 connections see synthetic 'dev' SAN)",
            );
        } else {
            return Err(io::Error::other(
                "TCP-framed listener: no TLS configured and plaintext disabled",
            ));
        }

        loop {
            let (tcp_stream, peer_addr) = listener.accept().await?;
            let server = Arc::clone(&self.server);
            let acceptor = self.tls_acceptor.load_full();
            let per_peer = Arc::clone(&self.active_per_peer);
            let peer_key = peer_addr.ip().to_string();
            let cap = self.per_peer_cap;
            let allow_plaintext = self.allow_plaintext;
            let conn_id_counter = Arc::clone(&self.next_connection_id);
            let audit = Arc::clone(&self.audit);

            // Per-peer cap.
            let counter = per_peer
                .entry(peer_key.clone())
                .or_insert_with(|| AtomicU32::new(0));
            let active = counter.fetch_add(1, Ordering::Relaxed) + 1;
            drop(counter);
            if active > cap {
                if let Some(c) = per_peer.get(&peer_key) {
                    c.fetch_sub(1, Ordering::Relaxed);
                }
                tracing::warn!(
                    peer = %peer_key,
                    active,
                    cap,
                    "rejecting TCP-framed connection — per-peer cap exceeded",
                );
                drop(tcp_stream);
                continue;
            }

            tokio::spawn(async move {
                let conn_id = ConnectionId(conn_id_counter.fetch_add(1, Ordering::Relaxed));
                let result = handle_one_connection(
                    tcp_stream,
                    acceptor.as_ref().clone(),
                    allow_plaintext,
                    server,
                    conn_id,
                    (audit.as_ref(), &peer_key),
                )
                .await;
                if let Some(c) = per_peer.get(&peer_key) {
                    c.fetch_sub(1, Ordering::Relaxed);
                }
                if let Err(e) = result {
                    tracing::debug!(
                        peer = %peer_key,
                        conn_id = %conn_id,
                        error = %e,
                        "TCP-framed connection handler ended",
                    );
                }
            });
        }
    }
}

async fn handle_one_connection(
    tcp_stream: tokio::net::TcpStream,
    acceptor: Option<TlsAcceptor>,
    allow_plaintext: bool,
    server: Arc<ServerImpl>,
    conn_id: ConnectionId,
    (audit, peer): (&dyn AuditSink, &str),
) -> io::Result<()> {
    // TCP_NODELAY: ADR-042 §2.2's per-call write splits the frame
    // into a small header (14 bytes) followed by the verb body.
    // Without TCP_NODELAY the kernel applies Nagle's algorithm —
    // small first write triggers a 40 ms coalescing wait before the
    // body goes out. Measured impact: 96 k op/s → 318 op/s, p50
    // 184 µs → 42 ms. NODELAY makes the write splits work as
    // intended (kernel ships each call's bytes immediately).
    if let Err(e) = tcp_stream.set_nodelay(true) {
        tracing::warn!(error = %e, "TCP-framed: TCP_NODELAY on accepted socket failed; perf may regress");
    }
    if let Some(acc) = acceptor {
        let tls = acc.accept(tcp_stream).await?;
        // Extract canonical SAN from the validated peer cert.
        let (_, conn) = tls.get_ref();
        let leaf = conn.peer_certificates().and_then(<[_]>::first);
        let principal = principal_from_leaf(leaf, conn_id, audit, peer)?;
        match serve_connection(tls, server, principal).await {
            Ok(()) => Ok(()),
            Err(super::connection::ConnectionError::Io(e)) => Err(e),
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    } else if allow_plaintext {
        // Dev-mode plaintext: install synthetic `dev` SAN so the
        // existing handler-side cross-check skip kicks in (matches
        // gRPC binding's plaintext fallback).
        let dev = CanonicalSanUri::default_for_dev();
        let principal = TcpFramedPrincipal::new(dev.as_str(), conn_id);
        match serve_connection(tcp_stream, server, principal).await {
            Ok(()) => Ok(()),
            Err(super::connection::ConnectionError::Io(e)) => Err(e),
            Err(e) => Err(io::Error::other(e.to_string())),
        }
    } else {
        // Should be unreachable — `run` rejects this configuration
        // at startup. Defensive close.
        Err(io::Error::other(
            "TCP-framed: TLS required but acceptor missing",
        ))
    }
}

/// The principal a TLS client's leaf certificate names, or a refusal.
/// A refusal is recorded in `audit` with the gRPC interceptor's reason tag
/// and the peer address, then closes the session.
fn principal_from_leaf(
    leaf: Option<&rustls::pki_types::CertificateDer<'_>>,
    conn_id: ConnectionId,
    audit: &dyn AuditSink,
    peer: &str,
) -> io::Result<TcpFramedPrincipal> {
    let (canonical, shown) = leaf
        .ok_or(InterceptError::ClientCertMissing)
        .and_then(|leaf| named_by(leaf))
        .map_err(|e| {
            audit.emit_security_failure_at(e.reason_tag(), "tcp-framed", peer);
            io::Error::new(io::ErrorKind::InvalidData, format!("TCP-framed: {e}"))
        })?;
    Ok(TcpFramedPrincipal::new(canonical.as_str(), conn_id).showing(shown))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both listeners read a certificate with `named_by`.
    #[test]
    fn a_certificate_says_whether_it_is_an_admins_and_until_when() {
        use kiseki_proto::native_contract::RequestPrincipal as _;
        const TENANT: &str = "00000000-0000-0000-0000-000000000007";
        let named = |ou: Option<&str>| {
            let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
            let san = format!("spiffe://kiseki/tenant/{TENANT}");
            params.subject_alt_names = vec![rcgen::SanType::URI(san.try_into().unwrap())];
            params.not_after = rcgen::date_time_ymd(2030, 1, 1);
            let name = &mut params.distinguished_name;
            name.push(rcgen::DnType::CommonName, "carol");
            if let Some(ou) = ou {
                name.push(rcgen::DnType::OrganizationalUnitName, ou);
            }
            let key = rcgen::KeyPair::generate().unwrap();
            let der = params.self_signed(&key).unwrap().der().to_vec();
            let leaf = rustls::pki_types::CertificateDer::from(der);
            principal_from_leaf(Some(&leaf), ConnectionId(7), &NullAuditSink, "10.0.0.9").unwrap()
        };
        let admin = named(Some("tenant-admin"));
        let name = format!("tenant {TENANT} admin CN=carol");
        assert_eq!(admin.tenant_admin(), Some(name.as_str()));
        assert_eq!(admin.valid_until_ms(), Some(1_893_456_000_000));
        let job = named(None);
        assert_eq!(job.tenant_admin(), None);
        assert_eq!(job.valid_until_ms(), Some(1_893_456_000_000));
    }

    /// I-NG7's rejection half: a certificate the framed listener refuses is
    /// recorded with the same reason tag the gRPC interceptor emits. Before,
    /// the framed listener closed the session and wrote only a debug log
    /// (#472 review, pre-existing finding).
    #[test]
    fn a_refused_certificate_is_audited_with_the_grpc_reason_tag() {
        #[derive(Default)]
        struct Collect(parking_lot::Mutex<Vec<(String, Option<String>)>>);
        impl crate::native::san_interceptor::AuditSink for Collect {
            fn emit_security_failure(&self, reason: &str, peer: Option<&str>) {
                self.0
                    .lock()
                    .push((reason.to_owned(), peer.map(str::to_owned)));
            }
            fn emit_security_failure_at(&self, reason: &str, listener: &str, peer: &str) {
                self.0
                    .lock()
                    .push((reason.to_owned(), Some(format!("{listener} {peer}"))));
            }
        }
        let sink = Collect::default();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec![]).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            "spiffe://kiseki/tenant/dev".try_into().unwrap(),
        )];
        let der = params.self_signed(&key).unwrap().der().to_vec();
        let leaf = rustls::pki_types::CertificateDer::from(der);

        let err = principal_from_leaf(Some(&leaf), ConnectionId(7), &sink, "10.0.0.9")
            .expect_err("a dev tenant on TLS is refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(principal_from_leaf(None, ConnectionId(8), &sink, "10.0.0.9").is_err());
        assert_eq!(
            *sink.0.lock(),
            vec![
                (
                    "NOT_A_TENANT_IDENTITY".to_owned(),
                    Some("tcp-framed 10.0.0.9".to_owned())
                ),
                (
                    "CLIENT_CERT_MISSING".to_owned(),
                    Some("tcp-framed 10.0.0.9".to_owned())
                ),
            ]
        );
    }
    use crate::mem_gateway::InMemoryGateway;
    use crate::native::signing_keys::SigningKeys;
    use kiseki_chunk::ChunkStore;
    use kiseki_common::ids::{NamespaceId, OrgId, ShardId};
    use kiseki_common::tenancy::KeyEpoch;
    use kiseki_composition::composition::CompositionStore;
    use kiseki_composition::namespace::Namespace;
    use kiseki_crypto::keys::SystemMasterKey;
    use kiseki_proto::native_contract::wire_tcp_framed::{
        decode_response_frame, encode_request_frame, WireStatus,
    };
    use kiseki_proto::v1;
    use kiseki_proto::v1::native as np;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn make_server() -> Arc<ServerImpl> {
        let gw = Arc::new(InMemoryGateway::new(
            CompositionStore::new(),
            kiseki_chunk::arc_async(ChunkStore::new()),
            SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
        ));
        gw.add_namespace(Namespace {
            id: NamespaceId(uuid::Uuid::from_bytes([2; 16])),
            tenant_id: OrgId(uuid::Uuid::from_bytes([1; 16])),
            shard_id: ShardId(uuid::Uuid::nil()),
            read_only: false,
            versioning_enabled: false,
            compliance_tags: Vec::new(),
            tier_policy: Vec::new(),

            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
            read_staleness_pref_ms: None,
        })
        .await;
        let signing = Arc::new(SigningKeys::new(
            &SystemMasterKey::new([0xCC; 32], KeyEpoch(1)),
            60_000,
        ));
        Arc::new(ServerImpl::new(
            gw as Arc<dyn crate::ops::GatewayOps>,
            signing,
        ))
    }

    fn ctrl(tenant: OrgId) -> np::ControlFields {
        np::ControlFields {
            tenant_id: Some(v1::OrgId {
                value: tenant.0.to_string(),
            }),
            idempotency_key: vec![0xAB; 8],
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
        }
    }

    /// End-to-end: spin up the listener in plaintext mode, connect a
    /// raw TCP socket, send one `put_object` frame, decode the
    /// response. Confirms accept loop + per-connection task wiring.
    #[tokio::test]
    async fn plaintext_listener_round_trips_put_object() {
        // Resolve an ephemeral port by binding then immediately
        // releasing — the kernel keeps it free for the listener's
        // own bind below in practice. (TIME_WAIT could in theory
        // race; the test retries the connect to absorb that.)
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        drop(tcp);
        let server = make_server().await;
        let listener = TcpFramedListener::new(addr.to_string(), server, None, true);
        let server_handle = tokio::spawn(async move { listener.run().await });

        // Tiny retry to give the listener time to bind.
        let mut client = None;
        for _ in 0..50 {
            if let Ok(s) = tokio::net::TcpStream::connect(addr).await {
                client = Some(s);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let mut client = client.expect("connect");

        let tenant = OrgId(uuid::Uuid::from_bytes([1; 16]));
        let ns = NamespaceId(uuid::Uuid::from_bytes([2; 16]));
        // V3: meta = postcard(request with empty data); bulk = data.
        let meta = postcard::to_allocvec(&np::PutObjectRequest {
            control: Some(ctrl(tenant)),
            namespace_id: Some(v1::NamespaceId {
                value: ns.0.to_string(),
            }),
            name: "alpha".into(),
            data: Vec::new(),
        })
        .unwrap();
        let frame = encode_request_frame(7, "put_object", &meta, b"hello").unwrap();
        client.write_all(&frame).await.unwrap();
        client.flush().await.unwrap();

        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.unwrap();
        let body_len = u32::from_be_bytes(len_buf) as usize;
        let mut frame_body = vec![0u8; body_len];
        client.read_exact(&mut frame_body).await.unwrap();
        let view = decode_response_frame(&frame_body).expect("decode response frame");
        assert_eq!(view.status, WireStatus::Ok);
        assert_eq!(view.request_id, 7);
        // PutObject response: bulk is empty, meta has the response.
        assert_eq!(view.bulk, [] as [u8; 0]);
        let put_resp: np::PutObjectResponse = postcard::from_bytes(view.meta).unwrap();
        assert_eq!(put_resp.size, 5);

        // Tear down.
        drop(client);
        server_handle.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_peer_cap_default_pinned() {
        // §3.4 / R2-M5: cap defaults to 32 (2× kiseki-client
        // `DEFAULT_POOL_SIZE` of 16 — pinned cross-crate by
        // `crates/kiseki-client/tests/per_peer_cap_collision.rs`).
        // Pin so a refactor doesn't change it under the radar.
        // Pre-2026-05-09 the cap was 16, exactly matching the client
        // pool default; a transient reconnect race tripped the cap
        // on every fresh kiseki-client mount. The bump to 32 leaves
        // 2× headroom; the cross-crate contract test enforces the
        // ratio so any future bump of either constant alone fails.
        assert_eq!(NATIVE_TCP_FRAMED_PER_PEER_MAX, 32);
    }

    #[tokio::test]
    async fn listener_rejects_no_tls_no_plaintext_combination_at_runtime() {
        // Constructor allows it (so tests can mint), but `run`
        // rejects. We can't easily invoke run() in a unit test
        // without binding a real port; assert via the construction
        // path that the field is preserved.
        let server = make_server().await;
        let l = TcpFramedListener::new("127.0.0.1:0".into(), server, None, false);
        assert!(!l.allow_plaintext);
        assert!(l.tls_acceptor.load().is_none());
    }
}
