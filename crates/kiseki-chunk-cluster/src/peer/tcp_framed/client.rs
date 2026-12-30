//! Client-side TCP-framed [`FabricPeer`] implementation.
//!
//! `TcpFramedFabricPeer` holds one multiplexed TCP connection per
//! peer. Per-call `request_id` correlation lets many in-flight
//! fragments share the same connection — the same shape as the
//! gateway-side `TcpFramedClient` in `kiseki-client`, simplified
//! for the fabric (plaintext-only for now; TLS will mirror the
//! gateway pattern in a follow-up). Re-implemented locally instead
//! of pulled from `kiseki-client` because `kiseki-client` depends
//! on `kiseki-chunk-cluster`, not the other way around.
//!
//! Why this exists: the 2026-06-01 3-node loopback profile measured
//! `put_send.transport = 1 598 µs` per fragment under gRPC vs ~115 µs
//! of receiver-side work — the gRPC/h2 stack dominated. ADR-042 §2.2
//! moved the gateway↔client edge off gRPC for exactly this reason;
//! this client moves the fabric↔fabric edge too.

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use kiseki_chunk::{FragmentSet, StoredSet};
use kiseki_common::ids::{ChunkId, OrgId};
use kiseki_crypto::envelope::Envelope;
use kiseki_proto::native_contract::wire_tcp_framed::{
    build_request_header, decode_response_frame, WireDecodeError, WireStatus,
    NATIVE_TCP_FRAMED_MAX_BODY,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;

use crate::peer::tcp_framed::wire::{
    DeleteFragmentMeta, DeleteFragmentResponse, EnvelopeMeta, GetFragmentMeta,
    GetFragmentResponseMeta, HasFragmentMeta, HasFragmentResponse, PutFragmentMeta,
    PutFragmentResponse, ResealMeta, FABRIC_VERB_DELETE_FRAGMENT, FABRIC_VERB_GET_FRAGMENT,
    FABRIC_VERB_HAS_FRAGMENT, FABRIC_VERB_PUT_FRAGMENT, FABRIC_VERB_RESEAL,
};
use crate::peer::{FabricPeer, FabricPeerError, ResealStep, Resealed};

/// Connect-deadline. Mirrors `kiseki-client::native::tcp_framed::client`
/// — peer unreachable inside this window fails the connect rather
/// than blocking forever (which silently consumed the pool's
/// connection budget pre-2026-04 GH #124).
/// It bounds the TCP connect **and** the TLS handshake: a peer that
/// accepts TCP and never completes the handshake would otherwise hold
/// the connection mutex, and every call behind it, forever.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Per-call deadline over the request writes and the response wait, the
/// gRPC fabric peer's `Endpoint::timeout` (`runtime.rs`). A peer that
/// stops reading or never answers fails the call instead of hanging it,
/// and the call's pending entry is removed (fabric escalation, owed
/// item: "a call timeout in the TCP-framed client").
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Pending-request map — writer inserts, reader resolves.
type PendingMap = DashMap<u64, oneshot::Sender<(WireStatus, Vec<u8>, Vec<u8>)>>;

/// Inner connection state — split out so the peer can lazy-connect
/// (matches the tonic `Channel` lazy-on-build pattern) and
/// reconnect on transport failures.
struct Inner {
    write_half: Box<dyn AsyncWrite + Send + Unpin>,
    pending: Arc<PendingMap>,
    next_request_id: AtomicU64,
    /// The reader loop, which has the other half of the connection.
    reader: tokio::task::AbortHandle,
    /// So long somebody may wait for an answer.
    call_timeout: Duration,
}

/// Others may still wait for answers on it. After that nobody does, and both
/// halves go: only then is the connection closed. The peer would wait for the
/// rest of a half-written frame as long as it is open.
impl Drop for Inner {
    fn drop(&mut self) {
        let write_half = std::mem::replace(&mut self.write_half, Box::new(tokio::io::sink()));
        let (reader, wait) = (self.reader.clone(), self.call_timeout);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            reader.abort();
            return;
        };
        runtime.spawn(async move {
            tokio::time::sleep(wait).await;
            reader.abort();
            drop(write_half);
        });
    }
}

/// Client-side connection. Cheap to clone via `Arc<TcpFramedFabricPeer>`.
///
/// Construction (`new_lazy`) does NOT connect — the connect happens on
/// first call (or after a transport error invalidated the prior
/// connection). This matches tonic's `Channel`, which is built lazy
/// and reconnects under the hood. It avoids the chicken-and-egg trap
/// the runtime hit on 2026-06-01 where node 1 waited 30s for nodes
/// 2/3 to be reachable while nodes 2/3 waited for node 1's listener
/// that hadn't started yet because node 1 was blocked in connect.
pub struct TcpFramedFabricPeer {
    name: String,
    addr: String,
    /// Optional TLS posture: `Some((connector, server_name))` →
    /// rustls handshake at connect; `None` → plaintext (dev mode).
    tls: Option<(TlsConnector, rustls::pki_types::ServerName<'static>)>,
    inner: AsyncMutex<Option<Inner>>,
    connect_timeout: Duration,
    call_timeout: Duration,
}

impl TcpFramedFabricPeer {
    /// Build a plaintext peer without connecting. The first `call()`
    /// connects; subsequent calls reuse the connection until a
    /// transport error invalidates it, at which point the next call
    /// reconnects. Matches the tonic `Channel` lazy-on-build pattern
    /// so a peer not yet listening at startup doesn't block the
    /// cluster from coming up.
    #[must_use]
    pub fn new_lazy(name: String, addr: String) -> Arc<Self> {
        Arc::new(Self {
            name,
            addr,
            tls: None,
            inner: AsyncMutex::new(None),
            connect_timeout: CONNECT_TIMEOUT,
            call_timeout: CALL_TIMEOUT,
        })
    }

    /// Build an mTLS-enforcing peer without connecting. Same lazy
    /// semantics as [`Self::new_lazy`]; the rustls handshake runs
    /// on first call (and on each reconnect after a transport
    /// error). Production deployments use this form.
    #[must_use]
    pub fn new_lazy_tls(
        name: String,
        addr: String,
        client_config: Arc<rustls::ClientConfig>,
        server_name: rustls::pki_types::ServerName<'static>,
    ) -> Arc<Self> {
        Arc::new(Self {
            name,
            addr,
            tls: Some((TlsConnector::from(client_config), server_name)),
            inner: AsyncMutex::new(None),
            connect_timeout: CONNECT_TIMEOUT,
            call_timeout: CALL_TIMEOUT,
        })
    }

    /// Eager-connect form — preserved for tests and operators who
    /// want startup-time visibility into peer reachability.
    ///
    /// # Errors
    /// `io::Error` on TCP connect or the connect timeout.
    pub async fn connect_plaintext(name: String, addr: String) -> io::Result<Arc<Self>> {
        let peer = Self::new_lazy(name, addr);
        peer.ensure_connected().await?;
        Ok(peer)
    }

    /// Peer address (host:port). Used by the runtime to reconnect
    /// after a peer restart; also helps log/metric correlation.
    #[must_use]
    pub fn addr(&self) -> &str {
        &self.addr
    }

    /// Open a fresh TCP connection (and run the TLS handshake if
    /// configured) and spawn the reader loop. Caller holds the
    /// `inner` mutex while calling this and stores the result.
    async fn establish_connection(&self) -> io::Result<Inner> {
        tokio::time::timeout(self.connect_timeout, self.establish_connection_unbounded())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "fabric TCP-framed connect or handshake timed out after {:?}",
                        self.connect_timeout
                    ),
                )
            })?
    }

    async fn establish_connection_unbounded(&self) -> io::Result<Inner> {
        let tcp = tokio::net::TcpStream::connect(&self.addr).await?;
        // TCP_NODELAY — vectored writes (header + meta + bulk) hit a
        // Nagle 40 ms timer without it. Same gotcha as the gateway
        // client (`project_tcp_nodelay_pattern` memory).
        if let Err(e) = tcp.set_nodelay(true) {
            tracing::warn!(error = %e, "fabric TCP-framed client: TCP_NODELAY failed; perf may regress");
        }
        let pending: Arc<PendingMap> = Arc::new(DashMap::new());
        let pending_for_reader = Arc::clone(&pending);

        // Branch on TLS posture. Same multiplex shape afterwards.
        match &self.tls {
            Some((connector, server_name)) => {
                let tls = connector.connect(server_name.clone(), tcp).await?;
                let (read_half, write_half) = tokio::io::split(tls);
                let reader_task = tokio::spawn(reader_loop(read_half, pending_for_reader));
                Ok(Inner {
                    write_half: Box::new(write_half),
                    pending,
                    next_request_id: AtomicU64::new(1),
                    reader: reader_task.abort_handle(),
                    call_timeout: self.call_timeout,
                })
            }
            None => {
                let (read_half, write_half) = tokio::io::split(tcp);
                let reader_task = tokio::spawn(reader_loop(read_half, pending_for_reader));
                Ok(Inner {
                    write_half: Box::new(write_half),
                    pending,
                    next_request_id: AtomicU64::new(1),
                    reader: reader_task.abort_handle(),
                    call_timeout: self.call_timeout,
                })
            }
        }
    }

    /// Make sure the inner connection exists. Connects if absent,
    /// no-ops if present.
    async fn ensure_connected(&self) -> io::Result<()> {
        let mut guard = self.inner.lock().await;
        if guard.is_some() {
            return Ok(());
        }
        *guard = Some(self.establish_connection().await?);
        Ok(())
    }

    /// Issue one fabric verb. Wraps the V3 wire encode, request_id
    /// correlation, and oneshot wait. Connects on first use and
    /// reconnects on transport error.
    async fn call(
        &self,
        verb_tag: &str,
        req_meta: Vec<u8>,
        req_bulk: Vec<u8>,
    ) -> Result<(WireStatus, Vec<u8>, Vec<u8>), FabricPeerError> {
        // Connect-if-needed under the inner mutex. The connection is back in
        // its place only once the frame is whole: a caller may give up
        // meanwhile, and the next frame must not begin inside of this one.
        let mut guard = self.inner.lock().await;
        let mut inner = match guard.take() {
            Some(inner) => inner,
            None => self
                .establish_connection()
                .await
                .map_err(|e| FabricPeerError::Unavailable(format!("fabric tcp connect: {e}")))?,
        };
        let deadline = tokio::time::Instant::now() + self.call_timeout;
        let pending = Arc::clone(&inner.pending);
        let request_id = inner.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        inner.pending.insert(request_id, tx);
        let _forget = Forget(pending, request_id);

        let header =
            match build_request_header(request_id, verb_tag, req_meta.len(), req_bulk.len()) {
                Ok(header) => header,
                Err(e) => {
                    *guard = Some(inner);
                    return Err(FabricPeerError::Transport(format!("encode header: {e}")));
                }
            };

        // Vectored write: [header, meta, bulk] in one syscall. A peer
        // that stops reading would block these writes, with the
        // connection mutex held, so they run under the call deadline.
        let written = tokio::time::timeout_at(deadline, async {
            inner
                .write_half
                .write_all(&header)
                .await
                .map_err(|e| format!("write header: {e}"))?;
            if !req_meta.is_empty() {
                inner
                    .write_half
                    .write_all(&req_meta)
                    .await
                    .map_err(|e| format!("write meta: {e}"))?;
            }
            if !req_bulk.is_empty() {
                inner
                    .write_half
                    .write_all(&req_bulk)
                    .await
                    .map_err(|e| format!("write bulk: {e}"))?;
            }
            Ok::<(), String>(())
        })
        .await
        .unwrap_or_else(|_| Err(format!("write timed out after {:?}", self.call_timeout)));
        // Transport error or a half-written frame: the connection is gone,
        // and the next call reconnects.
        written.map_err(FabricPeerError::Transport)?;
        *guard = Some(inner);
        // Release the inner lock before awaiting the response so
        // other concurrent calls can write their requests in
        // parallel (true multiplex on the same connection).
        drop(guard);

        match tokio::time::timeout_at(deadline, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(FabricPeerError::Transport(
                "connection closed before response".into(),
            )),
            Err(_) => Err(FabricPeerError::Unavailable(format!(
                "fabric call timed out after {:?}",
                self.call_timeout
            ))),
        }
    }
}

/// A request that nobody waits for any more is forgotten, so a peer that
/// never answers does not grow the pending map.
struct Forget(Arc<PendingMap>, u64);

impl Drop for Forget {
    fn drop(&mut self) {
        self.0.remove(&self.1);
    }
}

/// Background reader: decodes one response frame at a time and
/// resolves the matching `request_id`'s oneshot. Exits on EOF /
/// IO error — outstanding pending entries are dropped (their
/// senders close, surfaced to the awaiter as "connection closed").
async fn reader_loop<R>(mut read_half: R, pending: Arc<PendingMap>)
where
    R: AsyncRead + Unpin + Send + 'static,
{
    loop {
        let mut len_buf = [0u8; 4];
        if read_half.read_exact(&mut len_buf).await.is_err() {
            // EOF or IO error — end the loop, drop pending.
            return;
        }
        let len_be = u32::from_be_bytes(len_buf);
        let body_len = match validate_body_len(len_be) {
            Ok(n) => n,
            Err(_) => return,
        };
        let mut body = vec![0u8; body_len];
        if read_half.read_exact(&mut body).await.is_err() {
            return;
        }
        let (status, request_id, meta, bulk) = match decode_response_frame(&body) {
            Ok(view) => (
                view.status,
                view.request_id,
                view.meta.to_vec(),
                view.bulk.to_vec(),
            ),
            Err(_) => continue, // malformed — drop, but stay connected
        };
        if let Some((_, sender)) = pending.remove(&request_id) {
            let _ = sender.send((status, meta, bulk));
        }
    }
}

fn validate_body_len(len_be: u32) -> Result<usize, WireDecodeError> {
    let n = usize::try_from(len_be).map_err(|_| WireDecodeError::Oversize {
        len: len_be as usize,
        cap: NATIVE_TCP_FRAMED_MAX_BODY,
    })?;
    if n > NATIVE_TCP_FRAMED_MAX_BODY {
        return Err(WireDecodeError::Oversize {
            len: n,
            cap: NATIVE_TCP_FRAMED_MAX_BODY,
        });
    }
    Ok(n)
}

// -- FabricPeer impl -------------------------------------------------

#[async_trait]
impl FabricPeer for TcpFramedFabricPeer {
    fn name(&self) -> &str {
        &self.name
    }

    async fn put_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        tenant_id: OrgId,
        pool_id: String,
        envelope: Envelope,
    ) -> Result<bool, FabricPeerError> {
        let (env_meta, ciphertext) = EnvelopeMeta::split_from(envelope);
        let meta = PutFragmentMeta {
            chunk_id,
            fragment_index,
            tenant_id,
            pool_id,
            envelope: env_meta,
        };
        let meta_bytes = postcard::to_allocvec(&meta)
            .map_err(|e| FabricPeerError::Transport(format!("encode meta: {e}")))?;
        let (status, resp_meta, _bulk) = self
            .call(FABRIC_VERB_PUT_FRAGMENT, meta_bytes, ciphertext)
            .await?;
        wire_status_to_result(status, &resp_meta)?;
        let resp: PutFragmentResponse = postcard::from_bytes(&resp_meta).map_err(|e| {
            FabricPeerError::Transport(format!("decode put_fragment response: {e}"))
        })?;
        Ok(resp.stored)
    }

    async fn get_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        set: Option<FragmentSet>,
    ) -> Result<Envelope, FabricPeerError> {
        let meta = GetFragmentMeta {
            chunk_id,
            fragment_index,
            set,
        };
        let meta_bytes = postcard::to_allocvec(&meta)
            .map_err(|e| FabricPeerError::Transport(format!("encode meta: {e}")))?;
        let (status, resp_meta, resp_bulk) = self
            .call(FABRIC_VERB_GET_FRAGMENT, meta_bytes, Vec::new())
            .await?;
        wire_status_to_result(status, &resp_meta)?;
        let resp: GetFragmentResponseMeta = postcard::from_bytes(&resp_meta).map_err(|e| {
            FabricPeerError::Transport(format!("decode get_fragment response: {e}"))
        })?;
        Ok(resp.envelope.with_ciphertext(resp_bulk))
    }

    async fn delete_fragment(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
        tenant_id: OrgId,
    ) -> Result<bool, FabricPeerError> {
        let meta = DeleteFragmentMeta {
            chunk_id,
            fragment_index,
            tenant_id,
        };
        let meta_bytes = postcard::to_allocvec(&meta)
            .map_err(|e| FabricPeerError::Transport(format!("encode meta: {e}")))?;
        let (status, resp_meta, _bulk) = self
            .call(FABRIC_VERB_DELETE_FRAGMENT, meta_bytes, Vec::new())
            .await?;
        wire_status_to_result(status, &resp_meta)?;
        let resp: DeleteFragmentResponse = postcard::from_bytes(&resp_meta).map_err(|e| {
            FabricPeerError::Transport(format!("decode delete_fragment response: {e}"))
        })?;
        Ok(resp.deleted)
    }

    async fn fragment_sets(
        &self,
        chunk_id: ChunkId,
        fragment_index: u32,
    ) -> Result<Vec<StoredSet>, FabricPeerError> {
        let meta = HasFragmentMeta {
            chunk_id,
            fragment_index,
        };
        let meta_bytes = postcard::to_allocvec(&meta)
            .map_err(|e| FabricPeerError::Transport(format!("encode meta: {e}")))?;
        let (status, resp_meta, _bulk) = self
            .call(FABRIC_VERB_HAS_FRAGMENT, meta_bytes, Vec::new())
            .await?;
        wire_status_to_result(status, &resp_meta)?;
        HasFragmentResponse::read(&resp_meta)
            .map_err(|e| FabricPeerError::Transport(format!("decode has_fragment response: {e}")))
    }

    async fn reseal(&self, step: ResealStep) -> Result<Resealed, FabricPeerError> {
        let (meta, bulk) = ResealMeta::split_from(step);
        let meta = postcard::to_allocvec(&meta)
            .map_err(|e| FabricPeerError::Transport(format!("encode meta: {e}")))?;
        let (status, resp_meta, _) = self.call(FABRIC_VERB_RESEAL, meta, bulk).await?;
        wire_status_to_result(status, &resp_meta)?;
        postcard::from_bytes(&resp_meta)
            .map_err(|e| FabricPeerError::Transport(format!("decode reseal response: {e}")))
    }
}

/// Translate the wire status byte into a [`FabricPeerError`]. The
/// status mapping mirrors the gRPC variant so callers don't have to
/// know which transport is underneath. On non-Ok statuses, the
/// response `meta` carries a UTF-8 reason string.
fn wire_status_to_result(status: WireStatus, reason_bytes: &[u8]) -> Result<(), FabricPeerError> {
    if status == WireStatus::Ok {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(reason_bytes).into_owned();
    Err(match status {
        WireStatus::NotFound => FabricPeerError::NotFound,
        WireStatus::Unavailable => FabricPeerError::Unavailable(reason),
        WireStatus::PermissionDenied | WireStatus::Unauthenticated => {
            FabricPeerError::Rejected(reason)
        }
        _ => FabricPeerError::Transport(format!("{status:?}: {reason}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::task::JoinHandle;

    /// A listener that accepts connections and holds them open without
    /// reading or writing a byte. Returns its address; the sockets live
    /// as long as the returned task.
    async fn silent_peer() -> (String, JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });
        (addr, task)
    }

    fn short(peer: Arc<TcpFramedFabricPeer>) -> TcpFramedFabricPeer {
        let peer = Arc::into_inner(peer).expect("sole owner");
        TcpFramedFabricPeer {
            connect_timeout: Duration::from_millis(300),
            call_timeout: Duration::from_millis(300),
            ..peer
        }
    }

    /// A peer that accepts the request and never answers fails the call
    /// within the call deadline, and leaves no pending entry behind.
    #[tokio::test]
    async fn a_peer_that_never_answers_fails_the_call() {
        let (addr, _held) = silent_peer().await;
        let peer = short(TcpFramedFabricPeer::new_lazy("p".into(), addr));
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            peer.fragment_sets(kiseki_common::ids::ChunkId([7; 32]), 0),
        )
        .await
        .expect("the call itself must give up, not the test");
        assert!(res.is_err(), "{res:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        let guard = peer.inner.lock().await;
        let pending = guard.as_ref().map_or(0, |i| i.pending.len());
        assert_eq!(pending, 0, "a timed-out call left its pending entry");
    }

    /// A caller that gives up in the middle of a frame takes the connection
    /// with it. The next frame would begin inside of this one.
    #[tokio::test]
    async fn a_call_that_is_given_up_leaves_no_half_frame() {
        let (addr, _held) = silent_peer().await;
        let peer = TcpFramedFabricPeer::new_lazy("p".into(), addr);
        let soon = Duration::from_millis(300);
        // More than the sockets take.
        let call = peer.call("fb.reseal", Vec::new(), vec![7; 32 << 20]);
        assert!(tokio::time::timeout(soon, call).await.is_err());
        assert!(peer.inner.lock().await.is_none());

        // One whose frame is whole leaves the connection, and no entry.
        let soon = Duration::from_millis(100);
        let call = peer.call("fb.reseal", Vec::new(), vec![7]);
        assert!(tokio::time::timeout(soon, call).await.is_err());
        let guard = peer.inner.lock().await;
        assert_eq!(guard.as_ref().map(|i| i.pending.len()), Some(0));
    }

    /// The peer is told that the rest of the frame does not come. Until then
    /// the answers that others wait for come through.
    #[tokio::test]
    async fn a_connection_with_half_a_frame_is_closed() {
        use tokio::io::AsyncReadExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let peer = short(TcpFramedFabricPeer::new_lazy("p".into(), addr));
        let call = peer.call("fb.reseal", Vec::new(), vec![7; 32 << 20]);
        let soon = Duration::from_millis(100);
        assert!(tokio::time::timeout(soon, call).await.is_err());
        let (mut there, _) = listener.accept().await.unwrap();
        let mut got = Vec::new();
        let end = there.read_to_end(&mut got);
        let end = tokio::time::timeout(Duration::from_secs(5), end).await;
        end.expect("it is closed").unwrap();
        assert!(got.len() < 32 << 20);
    }

    /// A TLS peer that accepts TCP and never completes the handshake
    /// fails the connect within the connect deadline.
    #[tokio::test]
    async fn a_peer_that_never_completes_the_handshake_fails_the_connect() {
        let (addr, _held) = silent_peer().await;
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let peer = short(TcpFramedFabricPeer::new_lazy_tls(
            "p".into(),
            addr,
            Arc::new(cfg),
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
        ));
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            peer.fragment_sets(kiseki_common::ids::ChunkId([7; 32]), 0),
        )
        .await
        .expect("the connect itself must give up, not the test");
        assert!(res.is_err(), "{res:?}");
    }
}
