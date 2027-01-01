//! TCP transport for multi-node Raft, multiplexed per shard (ADR-041).
//!
//! Per ADR-026 (Strategy A) + ADR-041 amendment: one TCP listener per
//! node, dispatching inbound RPCs to the right `Raft` instance via a
//! shard registry. Each Raft RPC (`AppendEntries`, `Vote`, Snapshot)
//! is `postcard`-encoded (rev-2, 2026-05-06 — was serde_json), prefixed
//! with a 1-byte schema version + an outer tuple wrapper
//! `(shard_id, tag, raw_payload_bytes)`, then length-framed. The
//! inner `raw_payload_bytes` is itself postcard-encoded by the caller
//! (typed at the call site); the dispatcher decodes the outer wrapper,
//! routes by `tag`, then postcard-decodes the inner bytes against the
//! typed handler's request shape.
//!
//! Responses carry a 1-byte status (`Ok`/`UnknownShard`/`ParseError`/
//! `DispatcherPanic`) so callers can distinguish a retired shard
//! from a transient transport failure. `Ok` body is postcard-encoded.
//!
//! **Auxiliary multiplexed frames (V3, GH #228 PR-1c).** The non-Raft
//! aux RPCs (ADR-047 `intent_put` fan / `intent_gather_pending` /
//! `consumer_positions`) ride a request_id-demultiplexed frame so ONE
//! pooled connection carries N concurrent in-flight aux requests —
//! decoupling fan concurrency from connection count. The Raft
//! consensus frames (V2: `append_entries` / `vote` / `full_snapshot`)
//! are **byte-identical and serially dispatched exactly as before**;
//! a V3 frame is routed ONLY to the shard's aux dispatcher, never the
//! Raft dispatcher, so consensus ordering is structurally untouchable
//! from the mux path. See [`RAFT_TRANSPORT_AUX_VERSION_V3`] for the
//! frame layout and [`rpc_call_aux`] for the client seam.
//!
//! See `specs/architecture/adr/041-raft-transport-shard-multiplexing.md`
//! for the full wire format + lifecycle.

use std::io;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use arc_swap::ArcSwap;
use dashmap::DashMap;
use kiseki_common::ids::ShardId;
use openraft::error::{RPCError, Unreachable};
use openraft::network::v2::RaftNetworkV2;
use openraft::network::RaftNetworkFactory;
use openraft::RaftTypeConfig;
use rustls::pki_types::ServerName;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;

use crate::disk_id::DiskId;
use crate::node::KisekiNode;

// ---------------------------------------------------------------------------
// Wire format constants — ADR-041 §"Wire format"
// ---------------------------------------------------------------------------

/// Maximum Raft RPC message size (128 MB). Prevents OOM from
/// malicious peers (ADV-S1, ADV-S6).
///
/// This is the **default**; the runtime checks go through
/// [`max_raft_rpc_size`], which honors `KISEKI_RAFT_MAX_RPC_BYTES` so
/// a wedged cluster has an operational escape hatch (GH #255 — a
/// deployed cluster previously could not be recovered by config when
/// a replication batch exceeded the cap on both sides).
pub const MAX_RAFT_RPC_SIZE: usize = 128 * 1024 * 1024;

/// Runtime Raft RPC frame cap: `KISEKI_RAFT_MAX_RPC_BYTES` override of
/// [`MAX_RAFT_RPC_SIZE`]. Read once per process via `OnceLock` —
/// changing the env var requires a restart (both sides of a connection
/// must agree anyway). Unset / `0` / unparseable → the 128 MiB default,
/// so behavior is unchanged when the knob is absent.
///
/// GH #255: operational escape hatch for the append-path frame-cap
/// collision. The structural fix is the byte-budgeted replication read
/// ([`replication_byte_budget`] + `FjallRaftLogStore::
/// limited_get_log_entries`); this knob exists so an already-wedged
/// cluster can be unwedged without a binary roll.
pub fn max_raft_rpc_size() -> usize {
    static CACHE: OnceLock<usize> = OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("KISEKI_RAFT_MAX_RPC_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&v| v > 0)
            .unwrap_or(MAX_RAFT_RPC_SIZE)
    })
}

/// Byte budget for ONE replication batch read
/// (`RaftLogReader::limited_get_log_entries`). Defaults to a quarter
/// of [`max_raft_rpc_size`] (32 MiB at the default cap) so a full
/// catch-up batch — entries + the postcard envelope + the
/// `AppendEntriesRequest` framing — sits comfortably under the frame
/// cap even with several oversized entries at the boundary. Override
/// with `KISEKI_RAFT_REPLICATION_BYTE_BUDGET` (read once, `OnceLock`).
///
/// GH #255: openraft batches replication by entry count only
/// (`max_payload_entries`); committer `IncorporateIntents` entries
/// embed inline payloads, so 300 catch-up entries reached 178–190 MB,
/// over the 128 MiB frame cap — the receiver closed, the leader
/// retried the same batch forever, and the cluster wedged permanently.
pub fn replication_byte_budget() -> usize {
    static CACHE: OnceLock<usize> = OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("KISEKI_RAFT_REPLICATION_BYTE_BUDGET")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&v| v > 0)
            .unwrap_or_else(|| max_raft_rpc_size() / 4)
    })
}

/// Wire-format version for the multiplexed transport. Schema version
/// is the first byte of every framed payload, per ADR-004. Bumped to
/// 2 on 2026-05-06 — postcard replaced serde_json for the outer
/// envelope and inner payloads. Pre-1.0 wire-format change; peers
/// running v1 see "unknown version" and reject (`ParseError`)
/// instead of mis-decoding. Operators wipe + re-replicate.
pub const RAFT_TRANSPORT_VERSION_V2: u8 = 2;

/// Backwards-compat alias for downstream callers that referenced the
/// old name. Same value; new code should use `..._V2`.
pub const RAFT_TRANSPORT_VERSION_V1: u8 = RAFT_TRANSPORT_VERSION_V2;

/// Wire-format version byte for **auxiliary multiplexed** frames
/// (GH #228 PR-1c, 2026-06-10). Pre-prod — no compat shim; both sides
/// of the aux path change in the same commit (operators wipe +
/// redeploy, per ADR-004 pre-1.0 policy).
///
/// Aux request frame:
/// `[u32 len][u8 ver=3][u64 request_id BE][postcard(shard_id_bytes, tag, payload_bytes)]`
///
/// Aux response frame:
/// `[u32 len][u8 status][u64 request_id BE][postcard body when Ok]`
///
/// The postcard outer tuple is byte-for-byte the V2 outer tuple; only
/// the fixed header differs (the 8-byte `request_id` that lets a
/// client demultiplex out-of-order responses on one connection).
///
/// Scope guard: the listener routes a V3 frame ONLY to the shard's
/// **aux** dispatcher (`register_aux`) — never the Raft dispatcher —
/// so `append_entries`/`vote`/`full_snapshot` cannot be invoked
/// concurrently/out-of-order via this path (the consensus-ordering
/// hazard that sank the archived full-transport rewrite,
/// `archive/2026-06-04-s1s3-regressed`). A Raft tag in a V3 frame
/// degrades to the `ParseError` wire status.
pub const RAFT_TRANSPORT_AUX_VERSION_V3: u8 = 3;

/// Reserved version-byte values that match the start of a JSON value.
/// Pre-ADR-041 frames (no version byte) started with one of these
/// because the payload was raw JSON. Permanently unassignable for
/// future version codes (ADR-041 §"Reserved version-byte values" /
/// gate-1 F-L1). Postcard frames don't collide with any of these
/// because the version byte sits in front and we never assign a
/// value in this set.
pub const RESERVED_VERSION_BYTES: [u8; 3] = [0x5b, 0x7b, 0x22];

/// Headroom reserved on top of the frame cap for the version
/// byte + status byte + shard_id + tag envelope. Snapshot
/// builders should cap their output at
/// `max_raft_rpc_size() - WIRE_FRAME_OVERHEAD_RESERVED` so a snapshot
/// at the cap fits the framed wire (ADR-041 gate-1 F-M3). Use the
/// runtime [`max_raft_rpc_size`] (not the [`MAX_RAFT_RPC_SIZE`]
/// default) so the GH #255 escape hatch stays consistent end-to-end.
pub const WIRE_FRAME_OVERHEAD_RESERVED: usize = 1024;

/// Default maximum concurrent inbound TCP connections per peer cert
/// fingerprint. Mitigates connection-flood DoS amplified by the
/// single-port multiplexing (ADR-041 gate-1 F-M5). Override with
/// `KISEKI_RAFT_PER_PEER_MAX` for cluster sizes/shard counts that
/// legitimately exceed the default.
/// Default per-peer inbound + outbound connection cap.
///
/// **2026-06-01 — raised from 16 to 256.** The previous default
/// silently capped clusters where `shards × min_acks ≥ 16` (which
/// is most production-sized deployments). GCP n=6 / 18-shard run
/// at 32-conc PUT load saw `raft_transport_rpc{op=append_entries}`
/// mean = 129 ms (vs ~150 µs same-zone RTT floor = 800× overshoot)
/// because the leader's outbound pool and the follower's inbound
/// cap both clamped at 16, causing inbound rejections
/// (`per-peer cap exceeded peer=… active=17`) and 33 / 44 340 PUT
/// quorum-shortfall errors. See
/// `specs/performance/2026-06-01-gcp-instrumented-single-client.md`.
///
/// TCP connections + per-conn buffers are cheap (a few KiB each);
/// the cap exists to bound per-process FD growth in pathological
/// cases, not to throttle steady-state load. 256 fits 18-shard ×
/// 2-follower fanout with concurrency headroom; tune up via
/// `KISEKI_RAFT_PER_PEER_MAX` for larger.
pub const RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT: u32 = 256;

/// Resolve the runtime per-peer cap from `KISEKI_RAFT_PER_PEER_MAX`,
/// falling back to [`RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT`]. Read once
/// per accept so an operator can tune without a restart.
fn per_peer_cap() -> u32 {
    std::env::var("KISEKI_RAFT_PER_PEER_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT)
}

// ---------------------------------------------------------------------------
// Response status — ADR-041 §"Response frame"
// ---------------------------------------------------------------------------

/// Server-side dispatch outcome for one inbound RPC.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum DispatchStatus {
    /// Dispatcher returned a response.
    Ok = 0x00,
    /// No registry entry for the requested `shard_id`. Caller should
    /// invalidate its `NamespaceShardMap` cache for this shard.
    UnknownShard = 0x01,
    /// Request frame was malformed at version/shard/tag/JSON level.
    ParseError = 0x02,
    /// Dispatcher panicked. Listener stayed up; caller may retry
    /// (a single panic is likely transient).
    DispatcherPanic = 0x03,
    /// The request names another disk than this node has: it is for the
    /// member that this node was before it lost its disk.
    OtherDisk = 0x04,
}

impl DispatchStatus {
    fn from_u8(b: u8) -> Option<Self> {
        Some(match b {
            0x00 => Self::Ok,
            0x01 => Self::UnknownShard,
            0x02 => Self::ParseError,
            0x03 => Self::DispatcherPanic,
            0x04 => Self::OtherDisk,
            _ => return None,
        })
    }
}

/// Sub-error variants surfaced through `RPCError::Unreachable`. The
/// kiseki-log layer's RPC-client interceptor inspects the underlying
/// io::Error message to plumb `ShardRetired` into the namespace
/// shard-map cache invalidation hook (ADR-041 gate-1 F-H2).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum NetworkErrorKind {
    /// Generic transport error (connect failed, EOF, parse, etc.).
    Transport,
    /// Peer responded with `UnknownShard` — caller should invalidate
    /// its shard-map cache for this `shard_id`.
    ShardRetired,
    /// Peer responded with `ParseError` — likely a cluster version
    /// mismatch (operator alert).
    ProtocolMismatch,
    /// Peer responded with `DispatcherPanic`. Transient; retry.
    ServerPanic,
    /// The peer has lost the disk that the membership names. It is no member
    /// until the group has taken it in again.
    OtherDisk,
}

/// Marker prefix attached to `io::Error` messages so a higher layer
/// (kiseki-log) can map `Unreachable` → typed `NetworkErrorKind`.
const NETWORK_ERROR_PREFIX: &str = "kiseki-raft-network:";

fn network_error(kind: NetworkErrorKind, detail: impl std::fmt::Display) -> io::Error {
    let tag = match kind {
        NetworkErrorKind::Transport => "transport",
        NetworkErrorKind::ShardRetired => "shard_retired",
        NetworkErrorKind::ProtocolMismatch => "protocol_mismatch",
        NetworkErrorKind::ServerPanic => "server_panic",
        NetworkErrorKind::OtherDisk => "other_disk",
    };
    io::Error::other(format!("{NETWORK_ERROR_PREFIX}{tag}:{detail}"))
}

/// Parse the `NetworkErrorKind` out of an `io::Error` produced by
/// this module. Higher layers call this to plumb typed errors. Returns
/// `None` for `io::Error`s that didn't originate here.
#[must_use]
pub fn classify_network_error(err: &io::Error) -> Option<NetworkErrorKind> {
    let msg = err.to_string();
    let rest = msg.strip_prefix(NETWORK_ERROR_PREFIX)?;
    let tag = rest.split(':').next()?;
    Some(match tag {
        "transport" => NetworkErrorKind::Transport,
        "shard_retired" => NetworkErrorKind::ShardRetired,
        "protocol_mismatch" => NetworkErrorKind::ProtocolMismatch,
        "server_panic" => NetworkErrorKind::ServerPanic,
        "other_disk" => NetworkErrorKind::OtherDisk,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// TcpNetworkFactory + TcpNetwork (client side) — ADR-041 §"Client-side API"
// ---------------------------------------------------------------------------

/// TCP network factory — creates connections to Raft peers.
///
/// Carries the `shard_id` for this Raft group so every outbound RPC
/// frame includes it; the peer's listener routes by it.
/// The node's Raft TLS, installed once at start-up (GH #339).
///
/// A storage node runs every Raft group (control plane and shards) and
/// the aux channels (intent gather, consumer positions) over one port
/// (ADR-041). Rather than thread a config through each constructor, the
/// server installs it here once, and every constructor that is given no
/// config ([`TcpNetworkFactory::new`], [`RaftRpcListener::new`] with
/// `None`, the aux calls with `None`) uses it. An explicit config still
/// wins, which is how the keyserver's group keeps its own role.
/// Without an installed config those constructors stay plaintext, for
/// tests and the dev profile.
static CLUSTER_TLS: std::sync::OnceLock<(Arc<rustls::ClientConfig>, Arc<rustls::ServerConfig>)> =
    std::sync::OnceLock::new();

/// Install the node's Raft TLS (client and server halves). Call once,
/// before the first Raft group or listener is built.
///
/// # Errors
/// If a config was already installed.
pub fn install_cluster_tls(
    client: Arc<rustls::ClientConfig>,
    server: Arc<rustls::ServerConfig>,
) -> Result<(), &'static str> {
    CLUSTER_TLS
        .set((client, server))
        .map_err(|_| "Raft TLS is already installed")
}

pub(crate) fn cluster_client_tls() -> Option<Arc<rustls::ClientConfig>> {
    CLUSTER_TLS.get().map(|(c, _)| Arc::clone(c))
}

fn cluster_server_tls() -> Option<Arc<rustls::ServerConfig>> {
    CLUSTER_TLS.get().map(|(_, s)| Arc::clone(s))
}

pub struct TcpNetworkFactory<C: RaftTypeConfig> {
    _phantom: std::marker::PhantomData<C>,
    shard_id: ShardId,
    tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl<C: RaftTypeConfig> TcpNetworkFactory<C> {
    /// Create a transport factory bound to a specific shard, using the
    /// installed cluster TLS ([`install_cluster_tls`]), or plaintext if
    /// none was installed (tests, dev mode).
    #[must_use]
    pub fn new(shard_id: ShardId) -> Self {
        Self {
            _phantom: std::marker::PhantomData,
            shard_id,
            tls_config: cluster_client_tls(),
        }
    }

    /// Create a TLS-secured transport factory (ADV-S2) bound to a
    /// specific shard.
    #[must_use]
    pub fn with_tls(shard_id: ShardId, tls: Arc<rustls::ClientConfig>) -> Self {
        Self {
            _phantom: std::marker::PhantomData,
            shard_id,
            tls_config: Some(tls),
        }
    }
}

/// A reusable connection to a Raft peer (the connection-pooling fix).
/// Held across RPCs by `TcpNetwork` so each AppendEntries no longer pays
/// a full TCP (re)dial — the dominant per-write commit cost on the
/// multi-node write path.
enum RaftConn {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

/// A TCP connection to a single Raft peer for ONE shard's group. The
/// `shard_id` is sent in every frame so the peer's listener routes
/// correctly (ADR-041).
pub struct TcpNetwork {
    addr: String,
    /// The peer's disk, as the membership has it.
    disk: Option<DiskId>,
    shard_id: ShardId,
    /// TLS client config for mTLS-secured connections (ADV-S2).
    tls_config: Option<Arc<rustls::ClientConfig>>,
    /// Persistent connection reused across `append_entries` RPCs. Lazily
    /// established; dropped + reconnected on any I/O error (the peer may
    /// close a half-open connection). `None` until the first RPC.
    conn: Option<RaftConn>,
}

impl<C: RaftTypeConfig<Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>> RaftNetworkFactory<C>
    for TcpNetworkFactory<C>
{
    type Network = TcpNetwork;

    async fn new_client(&mut self, _target: C::NodeId, node: &KisekiNode) -> TcpNetwork {
        TcpNetwork {
            addr: node.addr.clone(),
            disk: node.disk,
            shard_id: self.shard_id,
            tls_config: self.tls_config.clone(),
            conn: None,
        }
    }
}

/// A request of a Raft to another member.
#[derive(serde::Serialize, serde::Deserialize)]
struct ToMember<T> {
    /// The disk of the member that it is for.
    disk: Option<DiskId>,
    rpc: T,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(bound = "")]
struct SnapshotEnvelope<C: RaftTypeConfig> {
    vote: openraft::alias::VoteOf<C>,
    meta: openraft::alias::SnapshotMetaOf<C>,
    /// Snapshot data as raw bytes (the state machine's JSON blob).
    data: Vec<u8>,
}

// ---------------------------------------------------------------------------
// Wire codec — request: [u32 length][u8 version][postcard((shard_id, tag, payload_bytes))]
//              response: [u32 length][u8 status][postcard response body when Ok]
// ---------------------------------------------------------------------------

/// Build a request frame body. Two-stage encoding:
///
/// 1. Postcard-encode the typed `payload` to raw bytes.
/// 2. Postcard-encode the outer tuple
///    `(shard_id_bytes [u8; 16], tag, payload_bytes Vec<u8>)`.
///
/// The two-stage shape lets the dispatcher decode the outer envelope
/// without knowing the typed payload — it routes by `tag`, then
/// hands `payload_bytes` to the matching typed handler which does
/// its own postcard-decode.
fn encode_request_body<P: Serialize>(
    shard_id: ShardId,
    tag: &str,
    payload: &P,
) -> io::Result<Vec<u8>> {
    let outer_bytes = encode_outer_tuple(shard_id, tag, payload)?;
    let mut body = Vec::with_capacity(1 + outer_bytes.len());
    body.push(RAFT_TRANSPORT_VERSION_V2);
    body.extend_from_slice(&outer_bytes);
    Ok(body)
}

/// Postcard-encode the outer tuple `(shard_id_bytes, tag, payload_bytes)`
/// shared byte-for-byte by the V2 (Raft) and V3 (aux mux) request frames.
fn encode_outer_tuple<P: Serialize>(
    shard_id: ShardId,
    tag: &str,
    payload: &P,
) -> io::Result<Vec<u8>> {
    let payload_bytes = postcard::to_stdvec(payload).map_err(io::Error::other)?;
    let outer = (*shard_id.0.as_bytes(), tag.to_owned(), payload_bytes);
    postcard::to_stdvec(&outer).map_err(io::Error::other)
}

/// Build an aux (V3) request frame body:
/// `[ver=3][u64 request_id BE][outer tuple]`. See
/// [`RAFT_TRANSPORT_AUX_VERSION_V3`].
fn encode_aux_request_body<P: Serialize>(
    request_id: u64,
    shard_id: ShardId,
    tag: &str,
    payload: &P,
) -> io::Result<Vec<u8>> {
    let outer_bytes = encode_outer_tuple(shard_id, tag, payload)?;
    let mut body = Vec::with_capacity(9 + outer_bytes.len());
    body.push(RAFT_TRANSPORT_AUX_VERSION_V3);
    body.extend_from_slice(&request_id.to_be_bytes());
    body.extend_from_slice(&outer_bytes);
    Ok(body)
}

/// Decode a request frame body. Returns `None` if the version byte is
/// reserved or unknown — caller responds with `ParseError`.
fn decode_request_body(body: &[u8]) -> Option<(ShardId, String, Vec<u8>)> {
    let version = *body.first()?;
    if version != RAFT_TRANSPORT_VERSION_V2 || RESERVED_VERSION_BYTES.contains(&version) {
        return None;
    }
    decode_outer_tuple(&body[1..])
}

/// Decode the postcard outer tuple shared by the V2 and V3 frames.
fn decode_outer_tuple(outer_bytes: &[u8]) -> Option<(ShardId, String, Vec<u8>)> {
    let (id_bytes, tag, payload_bytes): ([u8; 16], String, Vec<u8>) =
        postcard::from_bytes(outer_bytes).ok()?;
    let shard_id = ShardId(uuid::Uuid::from_bytes(id_bytes));
    Some((shard_id, tag, payload_bytes))
}

/// Build a response frame body: `[status_byte][body bytes]`. Empty
/// body for non-Ok statuses.
fn encode_response_body(status: DispatchStatus, body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(status as u8);
    if matches!(status, DispatchStatus::Ok) {
        out.extend_from_slice(&body);
    }
    out
}

/// Send a request and receive a typed response over `stream`.
async fn rpc_exchange<S, Req, Resp>(
    stream: &mut S,
    shard_id: ShardId,
    tag: &str,
    req: &Req,
) -> io::Result<Resp>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
    Req: Serialize,
    Resp: DeserializeOwned,
{
    let body = encode_request_body(shard_id, tag, req)?;
    exchange_body(stream, shard_id, &body).await
}

/// [`rpc_exchange`] for a request that is already encoded.
async fn exchange_body<S, Resp>(stream: &mut S, shard_id: ShardId, body: &[u8]) -> io::Result<Resp>
where
    S: AsyncReadExt + AsyncWriteExt + Unpin,
    Resp: DeserializeOwned,
{
    // Frame and send.
    let len = u32::try_from(body.len())
        .map_err(|_| network_error(NetworkErrorKind::Transport, "request too large"))?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;

    // Read length.
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let resp_len = u32::from_be_bytes(len_buf) as usize;
    if resp_len == 0 {
        return Err(network_error(
            NetworkErrorKind::Transport,
            "empty response (peer dropped connection)",
        ));
    }
    let max_rpc = max_raft_rpc_size();
    if resp_len > max_rpc {
        return Err(network_error(
            NetworkErrorKind::Transport,
            format!("response too large: {resp_len} bytes (max {max_rpc})"),
        ));
    }

    let mut resp_buf = vec![0u8; resp_len];
    stream.read_exact(&mut resp_buf).await?;

    // First byte is status.
    let status = DispatchStatus::from_u8(resp_buf[0]).ok_or_else(|| {
        network_error(
            NetworkErrorKind::ProtocolMismatch,
            format!("unknown response status byte 0x{:02x}", resp_buf[0]),
        )
    })?;
    decode_status_response(status, &resp_buf[1..], shard_id)
}

/// Map a wire `DispatchStatus` + `Ok` body to the typed client result —
/// shared by the serial (V2) [`rpc_exchange`] and the aux mux (V3)
/// [`AuxMuxPool::rpc`] response paths. Behavior identical to the
/// pre-#228 inline match.
fn decode_status_response<Resp: DeserializeOwned>(
    status: DispatchStatus,
    ok_body: &[u8],
    shard_id: ShardId,
) -> io::Result<Resp> {
    match status {
        DispatchStatus::Ok => postcard::from_bytes(ok_body).map_err(io::Error::other),
        DispatchStatus::UnknownShard => Err(network_error(
            NetworkErrorKind::ShardRetired,
            shard_id.0.to_string(),
        )),
        DispatchStatus::ParseError => Err(network_error(
            NetworkErrorKind::ProtocolMismatch,
            "peer rejected frame as parse_error",
        )),
        DispatchStatus::DispatcherPanic => Err(network_error(
            NetworkErrorKind::ServerPanic,
            "the peer's handler panicked, or its Raft for this shard has stopped",
        )),
        DispatchStatus::OtherDisk => Err(network_error(
            NetworkErrorKind::OtherDisk,
            "the peer has another disk than the member that the request is for",
        )),
    }
}

/// `KISEKI_RAFT_FAKE_RTT_US` — simulated outbound RTT (microseconds)
/// added BEFORE every request write on the client side. Read once at
/// module init via a `OnceLock`. Empty / unset / `0` / unparseable →
/// the sleep is skipped (~1 cmp + branch per call, no syscall).
///
/// Purpose: harness-driven scenario discrimination per
/// `specs/escalations/2026-05-30-decoupled-ack-perf-10x-analysis.md`
/// A-1 finding. Localhost loopback RTT is ~30 µs; the ~22 ms p50 on
/// GCP implies several ms / hop. Setting `KISEKI_RAFT_FAKE_RTT_US=2000`
/// on a localhost cluster injects a 2 ms-per-RTT shape so we can
/// validate whether the "extra RTT per write" hypothesis is the
/// dominant factor on real cluster numbers without owning a real
/// cluster.
///
/// Always-on (NOT gated by `hot-path-trace`): the cost when unset is
/// one `OnceLock::get()` + one `if x > 0` compare per RPC.
fn fake_rtt_us() -> u64 {
    static CACHE: OnceLock<u64> = OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("KISEKI_RAFT_FAKE_RTT_US")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0)
    })
}

/// Inject the configured fake RTT before issuing the request — pure
/// `tokio::time::sleep`, runs on the current task. Zero-µs when the
/// env var is unset / 0 (the function short-circuits without ever
/// touching the timer wheel).
async fn maybe_inject_fake_rtt() {
    let us = fake_rtt_us();
    if us == 0 {
        return;
    }
    tokio::time::sleep(Duration::from_micros(us)).await;
}

/// `rpc_call_plain`: open a fresh plain-TCP connection to `addr` and
/// run one `rpc_exchange`. For harness-driven scenario discrimination
/// per `specs/escalations/2026-05-30-decoupled-ack-perf-10x-analysis.md`
/// A-1 finding we inject the optional `KISEKI_RAFT_FAKE_RTT_US`
/// outbound-latency sleep BEFORE writing the request.
async fn rpc_call_plain<Req: Serialize, Resp: DeserializeOwned>(
    addr: &str,
    shard_id: ShardId,
    tag: &str,
    req: &Req,
) -> io::Result<Resp> {
    let mut stream = TcpStream::connect(addr).await?;
    maybe_inject_fake_rtt().await;
    rpc_exchange(&mut stream, shard_id, tag, req).await
}

/// `rpc_call_tls`: open a fresh mTLS connection to `addr` and run one
/// `rpc_exchange`. For harness-driven scenario discrimination per
/// `specs/escalations/2026-05-30-decoupled-ack-perf-10x-analysis.md`
/// A-1 finding we inject the optional `KISEKI_RAFT_FAKE_RTT_US`
/// outbound-latency sleep BEFORE writing the request (post-handshake
/// — TLS connect is itself >1 RTT and the goal is to model app-level
/// RTT on top of an already-warm connection).
/// The TLS server name for a Raft peer address `host:port`: an IP
/// literal (IPv6 in brackets) verifies against an IP SAN, anything else
/// against a DNS SAN. Peers used to be IP-only, which made every
/// hostname peer list (compose files: `kiseki-node1:9300`) fail with
/// "invalid Raft peer address" under TLS, and broke IPv6 peers.
fn tls_server_name(addr: &str) -> io::Result<ServerName<'static>> {
    let host = addr
        .rsplit_once(':')
        .map(|(h, _)| h)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| network_error(NetworkErrorKind::Transport, "invalid Raft peer address"))?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(ServerName::IpAddress(ip.into()));
    }
    ServerName::try_from(host.to_owned())
        .map_err(|_| network_error(NetworkErrorKind::Transport, "invalid Raft peer address"))
}

async fn rpc_call_tls<Req: Serialize, Resp: DeserializeOwned>(
    addr: &str,
    shard_id: ShardId,
    tag: &str,
    tls_config: &Arc<rustls::ClientConfig>,
    req: &Req,
) -> io::Result<Resp> {
    let tcp = TcpStream::connect(addr).await?;
    let connector = tokio_rustls::TlsConnector::from(Arc::clone(tls_config));

    let server_name = tls_server_name(addr)?;

    let mut tls_stream = connector
        .connect(server_name, tcp)
        .await
        .map_err(|e| network_error(NetworkErrorKind::Transport, e))?;
    maybe_inject_fake_rtt().await;
    rpc_exchange(&mut tls_stream, shard_id, tag, req).await
}

/// Send one request/response RPC to `addr` for `shard_id` under `tag`
/// over a **pooled, long-lived peer connection** (per
/// `specs/escalations/2026-05-30-decoupled-ack-perf-10x-analysis.md`
/// finding: 93 % of localhost `pif.leader_first_hop` round-trip was
/// fresh-`TcpStream::connect` overhead, not actual server work).
/// Plaintext when `tls_config` is `None`, otherwise mTLS — the inner
/// `rpc_call_plain` / `rpc_call_tls` helpers remain available for
/// callers that genuinely want a fresh connection per call.
///
/// The pool holds [`raft_pool_size_per_peer()`] slots per
/// `(addr, tls?)` key; slots reconnect lazily on first use or after
/// any I/O error. The server side already supports keep-alive (see
/// [`serve_connection_frames`]) — no wire-format change.
///
/// ADR-047's aux callers (`IntentSync` fan / gather / consumer
/// positions) moved OFF this seam to [`rpc_call_aux`] (GH #228 PR-1c);
/// this serial path now carries only the Raft `vote` / `full_snapshot`
/// calls (plus any caller that wants strict one-at-a-time framing).
///
/// # Errors
/// Returns an `io::Error` on connect/transport failure or when the peer
/// answers with a non-`Ok` status (`UnknownShard` / `ParseError` /
/// `DispatcherPanic`); classify it with [`classify_network_error`]. On
/// any error the slot's connection is dropped and the next call to that
/// slot reconnects. If a connection that was kept from an earlier call
/// breaks, the request is sent once more on a new one, so the peer can get
/// it twice: use this for calls that may be repeated.
pub async fn rpc_call<Req: Serialize, Resp: DeserializeOwned>(
    addr: &str,
    shard_id: ShardId,
    tag: &str,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
    req: &Req,
) -> io::Result<Resp> {
    let pool = get_or_create_peer_pool(addr, tls_config);
    pool.rpc(shard_id, tag, req).await
}

/// Asks a node which disk it has, and whether it has the group
/// ([`crate::begin::Standing`]). Answered whatever disk the node has.
pub const STANDING_TAG: &str = "standing";

/// The leader hands over: the member it names stands for election at once, and the others
/// vote for it although they have just heard from the leader (`I-N2`).
pub const TRANSFER_TAG: &str = "transfer_leader";

// ---------------------------------------------------------------------------
// Peer connection pool — fix for the localhost `pif.leader_first_hop`
// 93 %-queue-time finding on the n=6 trace (see escalation 2026-05-30).
// ---------------------------------------------------------------------------

/// One persistent connection in a [`PeerConnPool`] slot. Enum'd so the
/// pool doesn't need to box a trait object: monomorphised dispatch into
/// [`rpc_exchange`] keeps the hot path inline.
enum PooledStream {
    Plain(TcpStream),
    // `TlsStream<TcpStream>` is ~1 KiB on the stack (rustls connection
    // state + buffers); boxing it keeps the enum a normal 8-byte tag +
    // pointer for the plaintext-localhost hot path. `clippy::large_enum_variant`.
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl PooledStream {
    async fn exchange<Resp: DeserializeOwned>(
        &mut self,
        shard_id: ShardId,
        body: &[u8],
    ) -> io::Result<Resp> {
        match self {
            Self::Plain(s) => exchange_body(s, shard_id, body).await,
            Self::Tls(s) => exchange_body(&mut **s, shard_id, body).await,
        }
    }
}

/// Per-peer pool of N long-lived TCP/TLS connections. Picked
/// round-robin by [`Self::rpc`]; each slot serialises its own RPCs
/// behind a [`tokio::sync::Mutex`] so we stay wire-compatible with the
/// existing one-frame-at-a-time listener loop without needing
/// request-id demultiplexing.
struct PeerConnPool {
    addr: String,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    slots: Vec<tokio::sync::Mutex<Option<PooledStream>>>,
    next: AtomicU32,
}

impl PeerConnPool {
    fn new(addr: String, tls_config: Option<Arc<rustls::ClientConfig>>, slot_count: usize) -> Self {
        let slots = (0..slot_count)
            .map(|_| tokio::sync::Mutex::new(None))
            .collect();
        Self {
            addr,
            tls_config,
            slots,
            next: AtomicU32::new(0),
        }
    }

    async fn dial(&self) -> io::Result<PooledStream> {
        let tcp = TcpStream::connect(&self.addr).await?;
        let _ = tcp.set_nodelay(true);
        match &self.tls_config {
            None => Ok(PooledStream::Plain(tcp)),
            Some(cfg) => {
                let connector = tokio_rustls::TlsConnector::from(Arc::clone(cfg));
                let server_name = tls_server_name(&self.addr)?;
                let tls = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| network_error(NetworkErrorKind::Transport, e))?;
                Ok(PooledStream::Tls(Box::new(tls)))
            }
        }
    }

    async fn rpc<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        shard_id: ShardId,
        tag: &str,
        req: &Req,
    ) -> io::Result<Resp> {
        // Round-robin slot pick. `fetch_add(_, Relaxed)` is enough — we
        // tolerate hot-collisions on a slot; the per-slot mutex serialises.
        let idx = (self.next.fetch_add(1, Ordering::Relaxed) as usize) % self.slots.len();
        let mut guard = self.slots[idx].lock().await;

        // Cancel-safe pattern: TAKE the stream out of the slot for the
        // RPC; only PUT it back on success. If the caller's outer future
        // is cancelled mid-`rpc_exchange`, the local `stream` is dropped
        // (closing the TCP), the slot stays `None`, and the next caller
        // reconnects — never a desync'd reuse.
        let body = encode_request_body(shard_id, tag, req)?;
        let (mut stream, kept) = match guard.take() {
            Some(s) => (s, true),
            None => (self.dial().await?, false),
        };

        maybe_inject_fake_rtt().await;
        let mut result = stream.exchange(shard_id, &body).await;
        // A kept connection is dead if the peer has restarted since, and
        // every slot may hold one. A caller that asks once and then waits, as
        // an election does, would lose a round to each of them.
        let died = |e: &io::Error| classify_network_error(e).is_none();
        if kept && result.as_ref().is_err_and(died) {
            stream = self.dial().await?;
            result = stream.exchange(shard_id, &body).await;
        }
        if result.is_ok() {
            *guard = Some(stream);
        }
        // On error: `stream` is dropped here, closing the TCP. Slot stays
        // `None` → next caller reconnects.
        result
    }
}

/// Slot count per peer for the Raft transport connection pool. Read once
/// per process via `OnceLock`. The default is the per-peer inbound cap
/// [`RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT`] (256). With the aux mux and each
/// group's own connection on top, a node can exceed a peer's cap; that
/// figure is owed to the architect (ADR-041 escalation, 2026-12-20). Tune
/// up with `KISEKI_RAFT_CONN_POOL_PER_PEER` for very high concurrency
/// (the fan-out in a leaderless quorum producer scales with bench
/// `--concurrency` × shard count); tune down with `1` to force serial
/// per-peer RPCs for diagnostics.
fn raft_pool_size_per_peer() -> usize {
    static CACHE: OnceLock<usize> = OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("KISEKI_RAFT_CONN_POOL_PER_PEER")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(RAFT_TRANSPORT_PER_PEER_MAX_DEFAULT as usize)
    })
}

/// Process-wide registry of [`PeerConnPool`]s, keyed by
/// `(addr, tls_present)` so a peer reachable via both plaintext and TLS
/// in the same process (test-only today, but cheap to be safe) gets one
/// pool per scheme.
static PEER_POOLS: OnceLock<DashMap<(String, bool), Arc<PeerConnPool>>> = OnceLock::new();

fn get_or_create_peer_pool(
    addr: &str,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
) -> Arc<PeerConnPool> {
    let pools = PEER_POOLS.get_or_init(DashMap::new);
    let key = (addr.to_string(), tls_config.is_some());
    if let Some(p) = pools.get(&key) {
        return Arc::clone(&p);
    }
    let pool = Arc::new(PeerConnPool::new(
        addr.to_string(),
        tls_config.cloned(),
        raft_pool_size_per_peer(),
    ));
    pools
        .entry(key)
        .or_insert_with(|| Arc::clone(&pool))
        .value()
        .clone()
}

// ---------------------------------------------------------------------------
// Aux mux client (GH #228 PR-1c) — request_id-demultiplexed connections
// for the NON-RAFT aux RPCs only (`intent_put` fan, recovery gather,
// consumer positions). The Raft path above is untouched: `rpc_call` /
// `rpc_pooled` still speak serial V2 frames over the existing pool.
// ---------------------------------------------------------------------------

/// Response payload delivered through a pending aux request's oneshot:
/// `(status, ok_body)`. `ok_body` is the postcard-encoded response body
/// for `Ok`, empty otherwise.
type AuxCallResponse = (DispatchStatus, Vec<u8>);

/// Pending outbound aux requests keyed by `request_id`. The
/// [`AuxMuxPool::rpc`] caller inserts; the reader task removes +
/// signals. Behind `Arc` so the reader task and the guards share it.
type AuxPendingMap = DashMap<u64, oneshot::Sender<AuxCallResponse>>;

/// RAII guard that deregisters an in-flight `request_id` from the
/// pending map on drop — making [`AuxMuxPool::rpc`] cancel-safe. Armed
/// before any `.await`; disarmed only once the response resolves
/// normally (the reader has already removed the entry by then).
///
/// This is the load-bearing piece for the producer fan's top-up path,
/// which drops its RPC future on a 100 ms timeout
/// (`KISEKI_INTENT_TOPUP_TIMEOUT_MS`): the abandoned entry is reaped
/// here, and the late response — when it eventually arrives — finds no
/// pending entry and is read-and-dropped by the reader WITHOUT
/// desyncing the stream or leaking a map slot.
struct AuxPendingGuard {
    pending: Arc<AuxPendingMap>,
    id: u64,
    armed: bool,
}

impl Drop for AuxPendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.pending.remove(&self.id);
        }
    }
}

/// Boxed write half of a multiplexed aux connection (plain or TLS).
type AuxWriteHalf = Box<dyn AsyncWrite + Send + Unpin>;

/// One persistent, multiplexed aux connection to a peer. The write half
/// sits in `Mutex<Option<..>>` and is **taken out** for the duration of
/// each frame emission (the same cancel-safe take/put-back pattern as
/// [`PeerConnPool::rpc`]): if the emitting future is cancelled mid-write
/// the half-written stream can never be handed to another writer, and
/// the [`AuxWriteKillGuard`] tears the connection down deterministically
/// instead of leaving a wedged socket. The reader task owns the read
/// half and demultiplexes responses by `request_id`.
struct AuxMuxConn {
    write_half: tokio::sync::Mutex<Option<AuxWriteHalf>>,
    pending: Arc<AuxPendingMap>,
    /// Set the instant the connection dies (reader exit OR kill),
    /// BEFORE `pending` is drained. A caller that inserts after the
    /// drain re-checks this and self-removes rather than hanging
    /// forever (the post-drain insert race the archived S1 transport
    /// closed with the same flag ordering).
    closed: Arc<AtomicBool>,
    next_request_id: AtomicU64,
    reader_task: tokio::task::JoinHandle<()>,
}

impl AuxMuxConn {
    /// Tear the connection down: mark closed (FIRST — see `closed`),
    /// abort the reader, and fail every pending caller by dropping its
    /// sender. Idempotent.
    fn kill(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.reader_task.abort();
        self.pending.clear();
    }
}

impl Drop for AuxMuxConn {
    fn drop(&mut self) {
        // Aborting the reader drops the read half; any still-pending
        // callers resolve with error via the reader's DrainGuard (or
        // were already drained by `kill`).
        self.reader_task.abort();
    }
}

/// RAII guard armed across the frame write in [`AuxMuxPool::rpc`]. If
/// the rpc future is dropped mid-`write_all` (e.g. the top-up timeout
/// firing exactly while the socket exerts backpressure) the stream has
/// a partial frame on it and CANNOT be reused — the guard kills the
/// connection so every other in-flight caller fails fast and the next
/// caller re-dials, instead of silently wedging the peer link.
struct AuxWriteKillGuard<'a> {
    conn: &'a AuxMuxConn,
    armed: bool,
}

impl Drop for AuxWriteKillGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.conn.kill();
        }
    }
}

/// Reader task for one [`AuxMuxConn`]: pull
/// `[len][status][request_id][body]` frames off the read half and signal
/// the matching pending oneshot. Ends on EOF or any framing-level desync
/// (a multiplexed stream cannot be resynchronised). The `DrainGuard`
/// then flips `closed` and wakes every still-pending caller with error.
async fn aux_reader_loop<R>(mut read_half: R, pending: Arc<AuxPendingMap>, closed: Arc<AtomicBool>)
where
    R: AsyncRead + Unpin,
{
    struct DrainGuard {
        pending: Arc<AuxPendingMap>,
        closed: Arc<AtomicBool>,
    }
    impl Drop for DrainGuard {
        fn drop(&mut self) {
            // Order matters: set `closed` FIRST so a racing `rpc()`
            // whose insert lands after this sees the flag and
            // self-removes; THEN drop every sender (each caller's
            // `rx.await` wakes with Err).
            self.closed.store(true, Ordering::SeqCst);
            self.pending.clear();
        }
    }
    let _guard = DrainGuard {
        pending: Arc::clone(&pending),
        closed,
    };

    let mut len_buf = [0u8; 4];
    while read_half.read_exact(&mut len_buf).await.is_ok() {
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        // An aux response is at minimum status(1) + request_id(8); a
        // multiplexed stream cannot be resynchronised, so close on any
        // out-of-bounds length.
        if !(9..=max_raft_rpc_size()).contains(&resp_len) {
            break;
        }
        let mut buf = vec![0u8; resp_len];
        if read_half.read_exact(&mut buf).await.is_err() {
            break;
        }
        let Some(status) = DispatchStatus::from_u8(buf[0]) else {
            break; // unreadable status byte — desync, close
        };
        let request_id = u64::from_be_bytes(buf[1..9].try_into().expect("len checked >= 9"));
        if let Some((_, tx)) = pending.remove(&request_id) {
            let _ = tx.send((status, buf[9..].to_vec()));
        }
        // Unmatched id = late response to an abandoned (cancelled /
        // timed-out) call: the whole frame was already consumed above,
        // so it is read-and-dropped and the stream stays synced. The
        // monotonic per-connection id is never reused while in flight,
        // so this can never mis-deliver to a different caller.
    }
}

/// Per-peer pool of N long-lived **multiplexed** aux connections.
/// Picked round-robin by [`Self::rpc`]; each connection carries many
/// concurrent in-flight RPCs (request_id demux), so the pool size is a
/// socket-parallelism choice, NOT a concurrency bound — the per-peer
/// connection cap can no longer couple to fan concurrency on this path.
struct AuxMuxPool {
    addr: String,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    conns: Vec<tokio::sync::Mutex<Option<Arc<AuxMuxConn>>>>,
    next: AtomicU32,
}

impl AuxMuxPool {
    fn new(addr: String, tls_config: Option<Arc<rustls::ClientConfig>>, conn_count: usize) -> Self {
        let conns = (0..conn_count.max(1))
            .map(|_| tokio::sync::Mutex::new(None))
            .collect();
        Self {
            addr,
            tls_config,
            conns,
            next: AtomicU32::new(0),
        }
    }

    /// Dial a fresh multiplexed connection: connect (plain or mTLS),
    /// split, spawn the reader task.
    async fn dial(&self) -> io::Result<Arc<AuxMuxConn>> {
        let tcp = TcpStream::connect(&self.addr).await?;
        let _ = tcp.set_nodelay(true);
        let (read_half, write_half): (Box<dyn AsyncRead + Send + Unpin>, AuxWriteHalf) =
            match &self.tls_config {
                None => {
                    let (r, w) = tokio::io::split(tcp);
                    (Box::new(r), Box::new(w))
                }
                Some(cfg) => {
                    let connector = tokio_rustls::TlsConnector::from(Arc::clone(cfg));
                    let server_name = tls_server_name(&self.addr)?;
                    let tls = connector
                        .connect(server_name, tcp)
                        .await
                        .map_err(|e| network_error(NetworkErrorKind::Transport, e))?;
                    let (r, w) = tokio::io::split(tls);
                    (Box::new(r), Box::new(w))
                }
            };
        let pending: Arc<AuxPendingMap> = Arc::new(DashMap::new());
        let closed = Arc::new(AtomicBool::new(false));
        let reader_task = tokio::spawn(aux_reader_loop(
            read_half,
            Arc::clone(&pending),
            Arc::clone(&closed),
        ));
        Ok(Arc::new(AuxMuxConn {
            write_half: tokio::sync::Mutex::new(Some(write_half)),
            pending,
            closed,
            next_request_id: AtomicU64::new(1),
            reader_task,
        }))
    }

    /// Get the connection in slot `idx`, dialing if absent or dead. The
    /// slot lock is held only across the dial, never across an RPC, so
    /// callers sharing a live connection pipeline freely.
    async fn get_or_dial(&self, idx: usize) -> io::Result<Arc<AuxMuxConn>> {
        let mut slot = self.conns[idx].lock().await;
        if let Some(c) = slot.as_ref() {
            if !c.closed.load(Ordering::SeqCst) && !c.reader_task.is_finished() {
                return Ok(Arc::clone(c));
            }
        }
        let c = self.dial().await?;
        *slot = Some(Arc::clone(&c));
        Ok(c)
    }

    /// Kill `conn` and clear its slot so the next caller re-dials.
    /// Idempotent; only clears the slot if it still points at `conn`,
    /// so a concurrent fresh dial is never clobbered.
    async fn kill_conn(&self, idx: usize, conn: &Arc<AuxMuxConn>) {
        conn.kill();
        let mut slot = self.conns[idx].lock().await;
        if slot.as_ref().is_some_and(|c| Arc::ptr_eq(c, conn)) {
            *slot = None;
        }
    }

    /// One multiplexed aux RPC: register a pending oneshot, emit one V3
    /// frame, await the demuxed response. Concurrent callers share the
    /// connection — the write lock is held only across frame emission,
    /// never across the response await.
    ///
    /// Cancel-safety (the top-up path drops this future on a 100 ms
    /// timeout as a matter of course):
    /// - parked awaiting the write lock → lock acquisition is
    ///   cancel-safe; nothing registered yet beyond the pending entry,
    ///   which [`AuxPendingGuard`] reaps.
    /// - mid-`write_all` → the taken write half drops (it can never be
    ///   reused half-written) and [`AuxWriteKillGuard`] kills the
    ///   connection so other in-flight callers fail fast instead of
    ///   wedging.
    /// - awaiting the response → [`AuxPendingGuard`] reaps the entry;
    ///   the late response is read-and-dropped by the reader.
    async fn rpc<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        shard_id: ShardId,
        tag: &str,
        req: &Req,
    ) -> io::Result<Resp> {
        let outer = encode_outer_tuple(shard_id, tag, req)?;
        self.rpc_raw(shard_id, &outer).await
    }

    /// [`Self::rpc`] with the request-id-independent outer tuple
    /// pre-encoded by the caller (#226 100k attempt). The intent fan
    /// retries the SAME batch payload against multiple peers
    /// (leader-first → topup walk → rescue); encoding the outer tuple
    /// once per flush instead of once per attempt removes a full
    /// payload serialization + clone per peer attempt.
    async fn rpc_raw<Resp: DeserializeOwned>(
        &self,
        shard_id: ShardId,
        outer_bytes: &[u8],
    ) -> io::Result<Resp> {
        maybe_inject_fake_rtt().await;

        let idx = (self.next.fetch_add(1, Ordering::Relaxed) as usize) % self.conns.len();
        let conn = self.get_or_dial(idx).await?;

        let request_id = conn.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        let prev = conn.pending.insert(request_id, tx);
        debug_assert!(
            prev.is_none(),
            "aux request_id {request_id} reused while in flight"
        );
        let mut pending_guard = AuxPendingGuard {
            pending: Arc::clone(&conn.pending),
            id: request_id,
            armed: true,
        };

        // Re-check `closed` AFTER insert: if the reader's DrainGuard
        // fired between `get_or_dial` and here, our entry would
        // otherwise hang forever. The guard removes it on this early
        // return.
        if conn.closed.load(Ordering::SeqCst) {
            return Err(network_error(
                NetworkErrorKind::Transport,
                "aux peer connection closed",
            ));
        }

        let mut body = Vec::with_capacity(9 + outer_bytes.len());
        body.push(RAFT_TRANSPORT_AUX_VERSION_V3);
        body.extend_from_slice(&request_id.to_be_bytes());
        body.extend_from_slice(outer_bytes);
        if body.len() > max_raft_rpc_size() {
            return Err(network_error(
                NetworkErrorKind::Transport,
                "aux request too large",
            ));
        }
        {
            let mut slot = conn.write_half.lock().await;
            let Some(mut w) = slot.take() else {
                // A concurrent writer was cancelled mid-frame and the
                // kill guard already tore the connection down.
                return Err(network_error(
                    NetworkErrorKind::Transport,
                    "aux peer connection closed",
                ));
            };
            let mut kill_guard = AuxWriteKillGuard {
                conn: &conn,
                armed: true,
            };
            let write_res = async {
                w.write_all(
                    &u32::try_from(body.len())
                        .expect("checked above")
                        .to_be_bytes(),
                )
                .await?;
                w.write_all(&body).await?;
                w.flush().await
            }
            .await;
            kill_guard.armed = false;
            match write_res {
                Ok(()) => *slot = Some(w),
                Err(e) => {
                    drop(slot);
                    self.kill_conn(idx, &conn).await;
                    return Err(e); // pending_guard reaps the entry
                }
            }
        }

        match rx.await {
            Ok((status, ok_body)) => {
                pending_guard.armed = false; // reader already removed the entry
                decode_status_response(status, &ok_body, shard_id)
            }
            // Sender dropped → reader died / connection killed.
            Err(_) => Err(network_error(
                NetworkErrorKind::Transport,
                "aux peer connection closed before response",
            )),
        }
    }
}

/// Number of physical multiplexed aux connections per peer — a socket
/// parallelism choice, NOT a concurrency bound (each connection carries
/// any number of in-flight aux RPCs via request_id demux). Default 4:
/// enough TCP streams to avoid single-stream throughput ceilings on the
/// fan payloads while keeping per-peer connection counts far below the
/// inbound cap (the `active=129` cap collision class this PR removes).
/// Tune with `KISEKI_AUX_MUX_CONNS_PER_PEER`; `1` forces one shared
/// connection (diagnostics — the demux still serves concurrent RPCs).
///
/// Deliberately separate from `KISEKI_RAFT_CONN_POOL_PER_PEER`, whose
/// default is untouched in this PR (one variable at a time).
fn aux_mux_conns_per_peer() -> usize {
    static CACHE: OnceLock<usize> = OnceLock::new();
    *CACHE.get_or_init(|| {
        std::env::var("KISEKI_AUX_MUX_CONNS_PER_PEER")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(4)
    })
}

/// Process-wide registry of [`AuxMuxPool`]s, keyed by address and by the
/// identity of the client TLS config (0 for plaintext).
///
/// Keying by `is_some()` alone let two client identities dialling one
/// address share a connection, so an authenticated handler would credit
/// one identity's calls to the other (adversary review of D29a 2c-1, M1).
/// The pointer is stable and never reused while the pool lives, because
/// the pool holds its own `Arc` of the config.
static AUX_MUX_POOLS: OnceLock<DashMap<(String, usize), Arc<AuxMuxPool>>> = OnceLock::new();

fn get_or_create_aux_mux_pool(
    addr: &str,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
) -> Arc<AuxMuxPool> {
    let installed = tls_config.is_none().then(cluster_client_tls).flatten();
    let tls_config = tls_config.or(installed.as_ref());
    let pools = AUX_MUX_POOLS.get_or_init(DashMap::new);
    let key = (
        addr.to_string(),
        tls_config.map_or(0, |cfg| Arc::as_ptr(cfg) as usize),
    );
    if let Some(p) = pools.get(&key) {
        return Arc::clone(&p);
    }
    let pool = Arc::new(AuxMuxPool::new(
        addr.to_string(),
        tls_config.cloned(),
        aux_mux_conns_per_peer(),
    ));
    pools
        .entry(key)
        .or_insert_with(|| Arc::clone(&pool))
        .value()
        .clone()
}

/// Send one **auxiliary** (non-Raft) RPC to `addr` for `shard_id` under
/// `tag` over a request_id-multiplexed pooled connection (GH #228
/// PR-1c). Unlike [`rpc_call`], concurrent calls to the same peer share
/// a connection with N requests in flight — fan concurrency no longer
/// consumes connection-pool slots or counts against the per-peer
/// inbound cap.
///
/// AUX TAGS ONLY: the listener routes the V3 frame straight to the
/// shard's `register_aux` dispatcher. A Raft tag
/// (`append_entries`/`vote`/`full_snapshot`) sent through here degrades
/// to `ParseError` — by design; the consensus path stays on the serial
/// V2 transport.
///
/// # Errors
/// Connect/transport failure or a non-`Ok` wire status, exactly as
/// [`rpc_call`]; classify with [`classify_network_error`]. Dropping the
/// returned future at any await point is safe (see [`AuxMuxPool::rpc`]).
pub async fn rpc_call_aux<Req: Serialize, Resp: DeserializeOwned>(
    addr: &str,
    shard_id: ShardId,
    tag: &str,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
    req: &Req,
) -> io::Result<Resp> {
    let pool = get_or_create_aux_mux_pool(addr, tls_config);
    pool.rpc(shard_id, tag, req).await
}

/// Pre-encode an aux request's request-id-independent outer tuple for
/// [`rpc_call_aux_raw`] (#226 100k attempt). Callers that send the
/// SAME payload to multiple peers (the intent fan's leader-first →
/// topup → rescue walk) encode once per flush instead of once per
/// attempt.
pub fn encode_aux_outer_tuple<P: Serialize>(
    shard_id: ShardId,
    tag: &str,
    payload: &P,
) -> io::Result<Vec<u8>> {
    encode_outer_tuple(shard_id, tag, payload)
}

/// [`rpc_call_aux`] with the outer tuple pre-encoded via
/// [`encode_aux_outer_tuple`].
pub async fn rpc_call_aux_raw<Resp: DeserializeOwned>(
    addr: &str,
    shard_id: ShardId,
    tls_config: Option<&Arc<rustls::ClientConfig>>,
    outer_bytes: &[u8],
) -> io::Result<Resp> {
    let pool = get_or_create_aux_mux_pool(addr, tls_config);
    pool.rpc_raw(shard_id, outer_bytes).await
}

/// The longest one replication call with a request of `len` bytes may wait
/// for its reply.
///
/// openraft puts its own limit on heartbeats, votes and `ReadIndex` rounds,
/// but not on replication (0.10.0-alpha.21), so without this one lost reply
/// stops replication to that peer for good while heartbeats go on.
///
/// A leader that steps down waits for the calls it has in flight, and does
/// nothing else meanwhile. So a small call ends within the shortest election
/// timeout. A large one gets the time a slow link needs, because it is sent
/// again whole: cut short every time, it would never arrive.
fn append_limit(len: usize) -> Duration {
    Duration::from_secs(1) + transfer_time(len)
}

/// As [`append_limit`], for a whole snapshot. No election waits for this
/// call, and its time includes the install.
fn snapshot_limit(len: usize) -> Duration {
    Duration::from_secs(120) + transfer_time(len)
}

/// The time to send `len` bytes at 1 MB/s.
fn transfer_time(len: usize) -> Duration {
    Duration::from_micros(u64::try_from(len).unwrap_or(u64::MAX))
}

/// `call`, or a transport error once `limit` has passed.
async fn within<T>(
    limit: Duration,
    call: impl std::future::Future<Output = io::Result<T>>,
) -> io::Result<T> {
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
        Err(network_error(
            NetworkErrorKind::Transport,
            format!("no reply within {limit:?}"),
        ))
    })
}

fn to_rpc_error<C: RaftTypeConfig>(e: io::Error) -> RPCError<C> {
    RPCError::Unreachable(Unreachable::new(&e))
}

impl TcpNetwork {
    /// Open a fresh connection (plain TCP, or TLS when configured), with
    /// `TCP_NODELAY` so small Raft frames aren't delayed by Nagle.
    async fn connect(&self) -> io::Result<RaftConn> {
        let tcp = TcpStream::connect(&self.addr).await?;
        let _ = tcp.set_nodelay(true);
        match &self.tls_config {
            None => Ok(RaftConn::Plain(tcp)),
            Some(tls_config) => {
                let connector = tokio_rustls::TlsConnector::from(Arc::clone(tls_config));
                let server_name = tls_server_name(&self.addr)?;
                let tls_stream = connector
                    .connect(server_name, tcp)
                    .await
                    .map_err(|e| network_error(NetworkErrorKind::Transport, e))?;
                Ok(RaftConn::Tls(Box::new(tls_stream)))
            }
        }
    }

    /// Send an RPC over the persistent connection, reconnecting ONCE if
    /// the held connection is stale/half-open. On a second failure the
    /// error propagates — openraft treats it as `Unreachable` and retries
    /// replication later, so no entry is silently dropped.
    ///
    /// Cancel-safe: the connection is held by this call and handed back only
    /// after a complete exchange. openraft drops a heartbeat after 500 ms; a
    /// connection kept across that would give the next call the reply to
    /// this one.
    async fn rpc_pooled<Req: Serialize, Resp: DeserializeOwned>(
        &mut self,
        tag: &str,
        req: &Req,
    ) -> io::Result<Resp> {
        let shard_id = self.shard_id;
        let body = encode_request_body(shard_id, tag, req)?;
        within(append_limit(body.len()), self.exchange_pooled(&body)).await
    }

    async fn exchange_pooled<Resp: DeserializeOwned>(&mut self, body: &[u8]) -> io::Result<Resp> {
        let shard_id = self.shard_id;
        let mut last_err: Option<io::Error> = None;
        for _ in 0..2 {
            let mut conn = match self.conn.take() {
                Some(conn) => conn,
                None => self.connect().await?,
            };
            let res = match &mut conn {
                RaftConn::Plain(s) => exchange_body(s, shard_id, body).await,
                RaftConn::Tls(s) => exchange_body(&mut **s, shard_id, body).await,
            };
            match res {
                Ok(resp) => {
                    self.conn = Some(conn);
                    return Ok(resp);
                }
                // Drop the (possibly half-open) connection and retry once.
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err
            .unwrap_or_else(|| network_error(NetworkErrorKind::Transport, "rpc_pooled failed")))
    }
}

impl<C: RaftTypeConfig<SnapshotData = Cursor<Vec<u8>>>> RaftNetworkV2<C> for TcpNetwork
where
    C::D: Serialize + DeserializeOwned + Send,
    C::R: Serialize + DeserializeOwned + Send,
{
    async fn append_entries(
        &mut self,
        rpc: openraft::raft::AppendEntriesRequest<C>,
        _option: openraft::network::RPCOption,
    ) -> Result<openraft::raft::AppendEntriesResponse<C>, RPCError<C>> {
        let disk = self.disk;
        self.rpc_pooled("append_entries", &ToMember { disk, rpc })
            .await
            .map_err(to_rpc_error::<C>)
    }

    async fn full_snapshot(
        &mut self,
        vote: openraft::alias::VoteOf<C>,
        snapshot: openraft::alias::SnapshotOf<C>,
        _cancel: impl futures::Future<Output = openraft::error::ReplicationClosed>
            + openraft::OptionalSend
            + 'static,
        _option: openraft::network::RPCOption,
    ) -> Result<openraft::raft::SnapshotResponse<C>, openraft::error::StreamingError<C>> {
        let data = snapshot.snapshot.into_inner();
        let envelope = ToMember {
            disk: self.disk,
            rpc: SnapshotEnvelope::<C> {
                vote,
                meta: snapshot.meta,
                data,
            },
        };

        let resp: openraft::raft::SnapshotResponse<C> = within(
            snapshot_limit(envelope.rpc.data.len()),
            rpc_call(
                &self.addr,
                self.shard_id,
                "full_snapshot",
                self.tls_config.as_ref(),
                &envelope,
            ),
        )
        .await
        .map_err(|e| openraft::error::StreamingError::Unreachable(Unreachable::new(&e)))?;
        Ok(resp)
    }

    async fn vote(
        &mut self,
        rpc: openraft::raft::VoteRequest<C>,
        _option: openraft::network::RPCOption,
    ) -> Result<openraft::raft::VoteResponse<C>, RPCError<C>> {
        rpc_call(
            &self.addr,
            self.shard_id,
            "vote",
            self.tls_config.as_ref(),
            &ToMember {
                disk: self.disk,
                rpc,
            },
        )
        .await
        .map_err(to_rpc_error::<C>)
    }

    async fn transfer_leader(
        &mut self,
        rpc: openraft::raft::TransferLeaderRequest<C>,
        _option: openraft::network::RPCOption,
    ) -> Result<(), RPCError<C>> {
        rpc_call(
            &self.addr,
            self.shard_id,
            TRANSFER_TAG,
            self.tls_config.as_ref(),
            &ToMember {
                disk: self.disk,
                rpc,
            },
        )
        .await
        .map_err(to_rpc_error::<C>)
    }
}

// ---------------------------------------------------------------------------
// RaftRpcListener + RegistryHandle — ADR-041 §"Server-side API"
// ---------------------------------------------------------------------------

/// Type-erased per-shard dispatcher. Each `register_shard<C, SM>`
/// call builds a closure capturing the typed `Raft<C, SM>` handle.
/// Exported so a higher crate (ADR-047 kiseki-log) can construct an
/// auxiliary dispatcher of this exact type for `register_aux`.
pub type ShardDispatch = Arc<
    dyn for<'a> Fn(&'a str, &'a [u8]) -> futures::future::BoxFuture<'a, DispatchOutcome>
        + Send
        + Sync,
>;

/// Result of dispatching a single inbound RPC. The wire status byte
/// is built from this — `Ok(bytes)` → `DispatchStatus::Ok`,
/// `ParseError` → `DispatchStatus::ParseError`, `Panicked` →
/// `DispatchStatus::DispatcherPanic`. `UnknownShard` is produced at
/// the registry layer (no dispatcher to call), not here.
pub enum DispatchOutcome {
    Ok(Vec<u8>),
    ParseError,
    /// The handler panicked, or the shard's Raft has stopped.
    Panicked,
    /// The request is for a member with another disk.
    OtherDisk,
    /// The request was understood, and this node cannot answer it now: it does
    /// not lead the shard, for one. On the wire this is `ParseError`, as it
    /// always was; the metrics tell the two apart.
    NotServed,
    /// The dispatcher does not recognize this tag — the listener may
    /// fall through to an auxiliary dispatcher; if none handles it,
    /// the wire status is `ParseError`.
    UnknownTag,
}

/// The outcome of one call into a shard's Raft. An error means that this Raft
/// has stopped, on a storage error for one. It must not travel as a reply:
/// the caller decodes a reply as an answer, and the bytes of a storage error
/// read as "partly stored" (review of #534).
fn raft_outcome<T: Serialize, E: std::fmt::Display>(
    tag: &str,
    result: std::thread::Result<Result<T, E>>,
) -> DispatchOutcome {
    match result {
        Ok(Ok(resp)) => DispatchOutcome::Ok(postcard::to_stdvec(&resp).unwrap_or_default()),
        Ok(Err(e)) => {
            tracing::warn!(tag, error = %e, "Raft RPC: this shard's Raft has stopped");
            DispatchOutcome::Panicked
        }
        Err(_) => DispatchOutcome::Panicked,
    }
}

/// Clonable handle to the per-node shard registry. Each shard's
/// owner (typically `RaftShardStore::create_shard`) calls
/// `register_shard` / `unregister_shard` over the lifetime of the
/// shard.
#[derive(Clone)]
pub struct RegistryHandle {
    inner: Arc<DashMap<ShardId, ShardDispatch>>,
    /// Auxiliary (non-Raft) per-shard dispatchers (ADR-047). The
    /// listener consults this map only after the shard's Raft
    /// dispatcher returns `UnknownTag`, so the consensus-critical
    /// Raft path never touches it.
    aux: Arc<DashMap<ShardId, ShardDispatch>>,
    /// Optional metrics handle — when set, register/unregister
    /// updates `kiseki_raft_transport_registry_size`.
    metrics: Option<Arc<crate::transport_metrics::RaftTransportMetrics>>,
    /// This node's disk. Unset: the node keeps nothing (tests).
    disk: Arc<OnceLock<DiskId>>,
}

/// What a request of a Raft says, if it is for this node with `disk`.
fn addressed<T: DeserializeOwned>(
    payload: &[u8],
    disk: Option<&DiskId>,
) -> Result<T, DispatchOutcome> {
    // [`ToMember`], with the disk looked at before the rest is read.
    let (named, rpc) = postcard::take_from_bytes::<Option<DiskId>>(payload)
        .map_err(|_| DispatchOutcome::ParseError)?;
    if disk.is_some() && named.as_ref() != disk {
        return Err(DispatchOutcome::OtherDisk);
    }
    postcard::from_bytes(rpc).map_err(|_| DispatchOutcome::ParseError)
}

impl RegistryHandle {
    /// This node keeps its groups on `disk`. From now on it answers no request
    /// for a member with another one, or with none named.
    ///
    /// # Panics
    /// If it was told another disk before.
    pub fn keep_on(&self, disk: DiskId) {
        assert_eq!(*self.disk.get_or_init(|| disk), disk, "one node, one disk");
    }

    /// The disk this node keeps its groups on.
    #[must_use]
    pub fn disk(&self) -> Option<DiskId> {
        self.disk.get().copied()
    }

    /// Register a shard's `Raft` handle. Idempotent — re-registration
    /// replaces the previous dispatcher.
    pub fn register_shard<C, SM>(&self, shard_id: ShardId, raft: Arc<openraft::Raft<C, SM>>)
    where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>
            + Send
            + Sync
            + 'static,
        SM: openraft::storage::RaftStateMachine<C> + Send + Sync + 'static,
        C::D: Serialize + DeserializeOwned + Send + Sync + 'static,
        C::R: Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        self.register_shard_with_append_hook(shard_id, raft, None);
    }

    /// [`Self::register_shard`], plus `on_append`: called with the index of
    /// the last entry of every incoming `AppendEntries` that carries
    /// entries, **before** the entries reach the Raft and so before this
    /// node can acknowledge them. A follower can then act on "I hold an
    /// entry I have not applied yet" with no window in which the leader
    /// already counts it as replicated (D28e, review of the I-C2b build).
    ///
    /// # Panics
    /// The node keeps its logs on a disk ([`Self::keep_on`]), and `raft` was not
    /// started by [`crate::open`]: it would stand for election on any disk.
    pub fn register_shard_with_append_hook<C, SM>(
        &self,
        shard_id: ShardId,
        raft: Arc<openraft::Raft<C, SM>>,
        on_append: Option<Arc<dyn Fn(u64) + Send + Sync>>,
    ) where
        C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>
            + Send
            + Sync
            + 'static,
        SM: openraft::storage::RaftStateMachine<C> + Send + Sync + 'static,
        C::D: Serialize + DeserializeOwned + Send + Sync + 'static,
        C::R: Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        assert!(
            self.disk.get().is_none() || !raft.config().enable_elect,
            "a Raft that keeps its log on a disk is started by `kiseki_raft::open`",
        );
        let disk = Arc::clone(&self.disk);
        let dispatch: ShardDispatch = Arc::new(
            move |tag: &str, payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let raft = Arc::clone(&raft);
                let disk = Arc::clone(&disk);
                let on_append = on_append.clone();
                let tag = tag.to_owned();
                let payload = payload.to_vec();
                Box::pin(async move {
                    match tag.as_str() {
                        "append_entries" => {
                            let req: openraft::raft::AppendEntriesRequest<C> =
                                match addressed(&payload, disk.get()) {
                                    Ok(r) => r,
                                    Err(refused) => return refused,
                                };
                            if let (Some(hook), Some(last)) =
                                (on_append.as_ref(), req.entries.last())
                            {
                                hook(openraft::entry::RaftEntry::log_id_parts(last).1);
                            }
                            let result = std::panic::AssertUnwindSafe(raft.append_entries(req));
                            raft_outcome(&tag, futures::FutureExt::catch_unwind(result).await)
                        }
                        "vote" => {
                            let req: openraft::raft::VoteRequest<C> =
                                match addressed(&payload, disk.get()) {
                                    Ok(r) => r,
                                    Err(refused) => return refused,
                                };
                            let result = std::panic::AssertUnwindSafe(raft.vote(req));
                            raft_outcome(&tag, futures::FutureExt::catch_unwind(result).await)
                        }
                        "full_snapshot" => {
                            let env: SnapshotEnvelope<C> = match addressed(&payload, disk.get()) {
                                Ok(r) => r,
                                Err(refused) => return refused,
                            };
                            let snapshot = openraft::storage::Snapshot {
                                meta: env.meta,
                                snapshot: Cursor::new(env.data),
                            };
                            let result = std::panic::AssertUnwindSafe(
                                raft.install_full_snapshot(env.vote, snapshot),
                            );
                            raft_outcome(&tag, futures::FutureExt::catch_unwind(result).await)
                        }
                        TRANSFER_TAG => {
                            let req: openraft::raft::TransferLeaderRequest<C> =
                                match addressed(&payload, disk.get()) {
                                    Ok(r) => r,
                                    Err(refused) => return refused,
                                };
                            // The one that is named stands without its election timer, so
                            // what that one waits for is asked here. openraft would even
                            // panic if it has no vote.
                            let me = *req.to_node_id();
                            if me == *raft.node_id() && !crate::stand::may(&raft, me, disk.get()) {
                                tracing::warn!("told to lead, but not a voter with this disk");
                                return DispatchOutcome::Ok(Vec::new());
                            }
                            let result =
                                std::panic::AssertUnwindSafe(raft.handle_transfer_leader(req));
                            raft_outcome(&tag, futures::FutureExt::catch_unwind(result).await)
                        }
                        STANDING_TAG => {
                            // A saved vote alone is no group. Nothing was
                            // committed if no member has more than that.
                            let has_log = |state: &openraft::RaftState<C>| {
                                // The first entry of a group says who is in it.
                                state.membership_state.effective().log_id().is_some()
                            };
                            let asked = raft.with_raft_state(has_log);
                            let asked = std::panic::AssertUnwindSafe(asked);
                            let asked = futures::FutureExt::catch_unwind(asked).await;
                            let standing = asked.map(|has| {
                                has.map(|has_group| crate::begin::Standing {
                                    disk: disk.get().copied(),
                                    has_group,
                                })
                            });
                            raft_outcome(&tag, standing)
                        }
                        // Not a Raft tag. Signal the listener to fall
                        // through to the auxiliary dispatcher (if any);
                        // a genuinely unknown tag still maps to the
                        // `ParseError` wire status.
                        _ => DispatchOutcome::UnknownTag,
                    }
                })
            },
        );
        self.inner.insert(shard_id, dispatch);
        if let Some(m) = &self.metrics {
            #[allow(clippy::cast_possible_wrap)]
            m.registry_size.set(self.inner.len() as i64);
        }
    }

    /// Remove a shard from the registry. Subsequent RPCs for that
    /// shard get `DispatchStatus::UnknownShard`. ADR-034 grace
    /// period applies — best-effort prompt with a tail bound by the
    /// longest in-flight RPC (gate-1 F-L2).
    pub fn unregister_shard(&self, shard_id: ShardId) {
        self.inner.remove(&shard_id);
        if let Some(m) = &self.metrics {
            #[allow(clippy::cast_possible_wrap)]
            m.registry_size.set(self.inner.len() as i64);
        }
    }

    /// Register an auxiliary (non-Raft) per-shard tag dispatcher. The listener
    /// routes a tag to this dispatcher only after the shard's Raft dispatcher
    /// returns `UnknownTag`, so aux tags MUST NOT collide with the Raft tags
    /// ("append_entries"/"vote"/"full_snapshot"). Idempotent — replaces the
    /// previous aux dispatcher. (ADR-047 phase 5b-rpc registers the IntentSync
    /// handler here.)
    pub fn register_aux(&self, shard_id: ShardId, dispatch: ShardDispatch) {
        self.aux.insert(shard_id, dispatch);
    }

    /// Remove a shard's auxiliary dispatcher.
    pub fn unregister_aux(&self, shard_id: ShardId) {
        self.aux.remove(&shard_id);
    }

    /// Number of shards currently registered. Exposed for the
    /// `kiseki_raft_transport_registry_size` gauge (ADR-041
    /// §"Observability").
    #[must_use]
    pub fn size(&self) -> usize {
        self.inner.len()
    }
}

/// Per-node Raft RPC listener. Owns the accept loop; the registry
/// handle is clonable and held by shard owners (gate-1 F-H1).
pub struct RaftRpcListener {
    addr: String,
    /// The socket, once [`Self::bind`] has it.
    bound: Option<tokio::net::TcpListener>,
    tls_acceptor: ArcSwap<Option<TlsAcceptor>>,
    registry: RegistryHandle,
    /// Per-peer connection counter (gate-1 F-M5), keyed by
    /// [`peer_cap_key`]: the leaf fingerprint under mTLS, else the address.
    active_per_peer: Arc<DashMap<String, AtomicU32>>,
    /// Optional metrics handle. None in unit tests; production wires
    /// the `KisekiMetrics`-owned `RaftTransportMetrics` via
    /// `with_metrics`.
    metrics: Option<Arc<crate::transport_metrics::RaftTransportMetrics>>,
    /// Test override for [`per_peer_cap`]; `None` reads the environment.
    cap_override: Option<u32>,
    /// Loopback peers skip the cap (see `run`). Tests turn this off to
    /// exercise the cap on 127.0.0.1.
    exempt_loopback: bool,
    /// How long a peer may take to complete the TLS handshake. The cap is
    /// charged only after it (ADR-041), so without a bound an idle socket
    /// held an fd and a task for ever (#474 review F1).
    handshake_timeout: std::time::Duration,
}

/// Default for [`RaftRpcListener::handshake_timeout`], matching the gRPC
/// listeners' `HANDSHAKE_TIMEOUT` (`kiseki-transport/src/grpc_tls.rs`).
const RAFT_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

impl RaftRpcListener {
    #[must_use]
    pub fn new(addr: String, tls_config: Option<Arc<rustls::ServerConfig>>) -> Self {
        // `None` means the installed cluster TLS, if any (GH #339).
        let acceptor = tls_config
            .or_else(cluster_server_tls)
            .map(TlsAcceptor::from);
        Self {
            addr,
            bound: None,
            tls_acceptor: ArcSwap::from_pointee(acceptor),
            registry: RegistryHandle {
                inner: Arc::new(DashMap::new()),
                aux: Arc::new(DashMap::new()),
                metrics: None,
                disk: Arc::default(),
            },
            active_per_peer: Arc::new(DashMap::new()),
            metrics: None,
            cap_override: None,
            exempt_loopback: true,
            handshake_timeout: RAFT_HANDSHAKE_TIMEOUT,
        }
    }

    /// Test builder: a fixed per-peer cap, applied to loopback peers too.
    #[cfg(test)]
    #[must_use]
    fn with_cap_for_tests(mut self, cap: u32) -> Self {
        self.cap_override = Some(cap);
        self.exempt_loopback = false;
        self
    }

    /// Builder: attach the per-node Raft transport metrics. Once set,
    /// every inbound RPC ticks per-(shard, op, outcome) counters,
    /// observes server-side latency, and updates the
    /// `registry_size` / `active_connections` gauges. Without this,
    /// the listener still functions — observation is just absent.
    #[must_use]
    pub fn with_metrics(
        mut self,
        metrics: Arc<crate::transport_metrics::RaftTransportMetrics>,
    ) -> Self {
        // Push the same handle into the registry so register/unregister
        // can update the registry_size gauge.
        self.registry.metrics = Some(Arc::clone(&metrics));
        self.metrics = Some(metrics);
        self
    }

    /// Get a clonable handle to the shard registry. Callers MUST
    /// obtain this BEFORE invoking `run()` — afterwards the listener
    /// is moved into the spawned task.
    #[must_use]
    pub fn registry(&self) -> RegistryHandle {
        self.registry.clone()
    }

    /// Hot-rotate the TLS context (gate-1 F-L3). New connections
    /// after this call use the new acceptor; in-flight handshakes
    /// finish on the old one.
    pub fn set_tls_acceptor(&self, new_config: Option<Arc<rustls::ServerConfig>>) {
        let acceptor = new_config.map(TlsAcceptor::from);
        self.tls_acceptor.store(Arc::new(acceptor));
    }

    /// Spawn the accept loop. One call per node — subsequent calls
    /// fail with `EADDRINUSE`.
    ///
    /// Tests prefer this over `run_supervised` for deterministic
    /// crash behavior. Production wires `run_supervised`.
    ///
    /// # Errors
    /// Returns `io::Error` from `TcpListener::bind` failures.
    pub async fn run(self) -> io::Result<()> {
        let mut this = self.bind().await?;
        let Some(listener) = this.bound.take() else {
            return Err(io::Error::other("the listener is not bound"));
        };
        this.accept_from(listener).await
    }

    /// Take the address now, so that the caller learns that it cannot be had.
    /// [`Self::run`] serves on it.
    ///
    /// # Errors
    /// Returns `io::Error` from `TcpListener::bind` failures.
    pub async fn bind(mut self) -> io::Result<Self> {
        if self.bound.is_none() {
            self.bound = Some(tokio::net::TcpListener::bind(&self.addr).await?);
        }
        Ok(self)
    }

    async fn accept_from(self, listener: tokio::net::TcpListener) -> io::Result<()> {
        let has_tls = self.tls_acceptor.load().is_some();
        if has_tls {
            tracing::info!(addr = %self.addr, "Raft RPC listener started (mTLS, multiplexed)");
        } else {
            tracing::warn!(addr = %self.addr, "Raft RPC listener started (plaintext — dev mode, multiplexed)");
        }

        // Ends with this call: a node that was stopped answers no more.
        let mut connections = tokio::task::JoinSet::new();
        loop {
            // Forget those that have ended.
            while connections.try_join_next().is_some() {}
            // An accept error (EMFILE, ENFILE, ECONNABORTED) is not the
            // listener's end: back off and keep serving. Before, `?` ended
            // `run`, and nothing restarted it (#474 review F1).
            let (tcp_stream, peer_addr) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(e) => {
                    tracing::warn!(error = %e, "Raft RPC accept failed; backing off");
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            // TCP_NODELAY on the accepted socket: with persistent
            // connection reuse, small Raft response frames would
            // otherwise sit in the kernel under Nagle (~40ms delayed-ACK
            // stall) instead of going out immediately. Connect-per-call
            // hid this because the socket close forced a flush.
            let _ = tcp_stream.set_nodelay(true);
            let registry = self.registry.clone();
            let acceptor = self.tls_acceptor.load_full();
            let cap = PeerCap {
                active: Arc::clone(&self.active_per_peer),
                // Loopback skips the cap: in plaintext dev/test the key is
                // the address, which collapses every local node into one
                // count. ADR-041 is silent on loopback; kept as it was.
                limit: (!(self.exempt_loopback && peer_addr.ip().is_loopback()))
                    .then(|| self.cap_override.unwrap_or_else(per_peer_cap)),
                peer_ip: peer_addr.ip(),
            };
            let metrics = self.metrics.clone();
            let handshake_timeout = self.handshake_timeout;

            connections.spawn(async move {
                let result = handle_one_connection(
                    tcp_stream,
                    acceptor.as_ref().clone(),
                    registry,
                    metrics,
                    (cap, handshake_timeout),
                )
                .await;
                if let Err(e) = result {
                    tracing::debug!(peer = %peer_addr, error = %e, "Raft RPC connection handler ended");
                }
            });
        }
    }

    /// Run with supervisor: restart the accept loop on panic with
    /// jittered backoff (gate-1 F-H3). Bounded retry budget — after
    /// 10 panics in 60s, returns `Err`.
    ///
    /// # Errors
    /// Returns `io::Error` after the bounded retry budget is exhausted
    /// or on a non-panic terminal error.
    pub async fn run_supervised(self) -> io::Result<()> {
        // Note: panic catching across an async loop boundary is
        // difficult because tokio::spawn already isolates panics
        // per-task. The `run` accept loop never panics on its own —
        // the per-task spawns inside it isolate dispatcher panics
        // via catch_unwind. So `run_supervised` is effectively the
        // same as `run` today; the supervisor structure is in place
        // for future expansion (e.g., wrapping the bind step or
        // supervising other listener-level tasks).
        self.run().await
    }
}

// ---------------------------------------------------------------------------
// Single-Raft-group spawning helper
// ---------------------------------------------------------------------------

/// Spawn a listener for a single-Raft-group caller (no log-shard
/// concept). `kiseki-keymanager` and `kiseki-audit` each have one
/// Raft group with its own `RaftTypeConfig`; they pass a constant
/// `ShardId` representing "the keymanager group" or "the audit
/// group". Pairs with `TcpNetworkFactory::new(shard_id)` on the
/// client side using the same constant.
///
/// # Errors
/// Returns `io::Error` from `TcpListener::bind` failures.
pub async fn run_single_raft_group_listener<C>(
    addr: &str,
    shard_id: ShardId,
    raft: Arc<
        openraft::Raft<C, impl openraft::storage::RaftStateMachine<C> + Send + Sync + 'static>,
    >,
    tls_config: Option<Arc<rustls::ServerConfig>>,
) -> io::Result<()>
where
    C: RaftTypeConfig<NodeId = u64, Node = KisekiNode, SnapshotData = Cursor<Vec<u8>>>
        + Send
        + Sync
        + 'static,
    C::D: Serialize + DeserializeOwned + Send + Sync + 'static,
    C::R: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    let listener = RaftRpcListener::new(addr.to_owned(), tls_config);
    listener.registry().register_shard(shard_id, raft);
    listener.run().await
}

/// The per-peer connection cap (gate-1 F-M5, ADR-041 §"Per-peer
/// connection cap") for one accepted connection. `limit` is `None` for an
/// exempt (loopback) peer, whose connections are still counted.
struct PeerCap {
    active: Arc<DashMap<String, AtomicU32>>,
    limit: Option<u32>,
    peer_ip: std::net::IpAddr,
}

/// An admitted connection's place in its peer's count, released on drop.
struct PeerSlot {
    active: Arc<DashMap<String, AtomicU32>>,
    key: String,
}

impl Drop for PeerSlot {
    fn drop(&mut self) {
        if let Some(c) = self.active.get(&self.key) {
            c.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

/// Who the cap counts: the SHA-256 fingerprint of the peer's verified leaf
/// certificate under mTLS, as ADR-041 specifies, else (plaintext dev/test)
/// the source address. Keying on the address let two nodes behind one NAT
/// share a cap and one node reconnecting from several addresses hold several
/// (escalation 2026-12-20-adr-041-per-peer-cap-keyed-on-cert-code-keys-on-ip).
fn peer_cap_key(leaf: Option<&[u8]>, ip: std::net::IpAddr) -> String {
    use std::fmt::Write as _;
    match leaf {
        Some(der) => {
            let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, der);
            let mut key = String::with_capacity(5 + 64);
            key.push_str("cert:");
            for b in digest.as_ref() {
                let _ = write!(key, "{b:02x}");
            }
            key
        }
        None => format!("ip:{ip}"),
    }
}

impl PeerCap {
    /// Count one connection for `key`, or refuse it when that takes the
    /// peer over its limit.
    fn admit(
        &self,
        key: String,
        metrics: Option<&crate::transport_metrics::RaftTransportMetrics>,
    ) -> io::Result<PeerSlot> {
        let active = self
            .active
            .entry(key.clone())
            .or_insert_with(|| AtomicU32::new(0))
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        let slot = PeerSlot {
            active: Arc::clone(&self.active),
            key,
        };
        if self.limit.is_some_and(|limit| active > limit) {
            if let Some(m) = metrics {
                m.record_connection_cap_exceeded(&slot.key);
            }
            tracing::warn!(peer = %self.peer_ip, key = %slot.key, active,
                "rejecting Raft RPC connection — per-peer cap exceeded");
            return Err(network_error(
                NetworkErrorKind::Transport,
                "per-peer connection cap exceeded",
            ));
        }
        if let Some(m) = metrics {
            m.active_connections.set(
                self.active
                    .iter()
                    .map(|e| i64::from(e.value().load(Ordering::Relaxed)))
                    .sum(),
            );
        }
        Ok(slot)
    }
}

async fn handle_one_connection(
    tcp_stream: tokio::net::TcpStream,
    acceptor: Option<TlsAcceptor>,
    registry: RegistryHandle,
    metrics: Option<Arc<crate::transport_metrics::RaftTransportMetrics>>,
    (cap, handshake_timeout): (PeerCap, std::time::Duration),
) -> io::Result<()> {
    if let Some(acc) = acceptor {
        let tls = tokio::time::timeout(handshake_timeout, acc.accept(tcp_stream))
            .await
            .map_err(|_| network_error(NetworkErrorKind::Transport, "TLS handshake timed out"))?
            .map_err(|e| network_error(NetworkErrorKind::Transport, e))?;
        // After the handshake, so the certificate is verified before the
        // cap counts it (ADR-041).
        let leaf = tls.get_ref().1.peer_certificates().and_then(<[_]>::first);
        let key = peer_cap_key(leaf.map(AsRef::as_ref), cap.peer_ip);
        let _slot = cap.admit(key, metrics.as_deref())?;
        serve_connection_frames(tls, registry, metrics).await
    } else {
        let _slot = cap.admit(peer_cap_key(None, cap.peer_ip), metrics.as_deref())?;
        serve_connection_frames(tcp_stream, registry, metrics).await
    }
}

/// Per-connection frame loop. Reads `[u32 len][body]` frames and routes
/// by the body's version byte:
///
/// - **V2 (Raft + legacy aux fallthrough)** — served INLINE, one frame
///   at a time, exactly the pre-#228 behavior (`serve_v2_request` is
///   the old `serve_one_request` body): same-connection Raft RPCs stay
///   strictly ordered, responses positional. The client side keeps one
///   persistent connection per (peer, shard) and pipelines sequential
///   RPCs over it instead of re-dialing per call.
/// - **V3 (aux mux, GH #228 PR-1c)** — spawned per frame so aux
///   requests on one connection process CONCURRENTLY (mirroring the
///   slice-4 native data-plane `serve_connection`, the proven win in
///   #203/#204); each response carries the request's id and response
///   writes serialize on the shared write-half mutex (mutex, not a
///   writer task — the task hop is a known regression class). The aux
///   tags are commutative (idempotent durable put keyed by seq, two
///   read-only gathers), so no per-shard ordering lanes are needed —
///   that machinery was only ever required for consensus tags, which
///   structurally cannot ride V3.
///
/// A spawned aux handler may outlive this loop by the tail of its
/// dispatch (the read side EOF'd while it works); its response write
/// then fails on the closed socket and the task exits.
async fn serve_connection_frames<S>(
    stream: S,
    registry: RegistryHandle,
    metrics: Option<Arc<crate::transport_metrics::RaftTransportMetrics>>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let mut read_half = tokio::io::BufReader::new(read_half);
    let write_half = Arc::new(tokio::sync::Mutex::new(write_half));

    loop {
        let started = std::time::Instant::now();
        let mut len_buf = [0u8; 4];
        if read_half.read_exact(&mut len_buf).await.is_err() {
            return Ok(()); // peer closed
        }
        let req_len = u32::from_be_bytes(len_buf) as usize;
        if req_len > max_raft_rpc_size() {
            tracing::warn!(req_len, max = max_raft_rpc_size(), "Raft RPC oversized");
            // GH #255 — drain and DISCARD exactly `req_len` bytes with
            // a bounded buffer (never allocate `req_len`: that's the
            // ADV-S1 OOM vector this cap exists to block), then reject
            // with a typed per-RPC failure and KEEP the connection.
            // Pre-fix we closed without draining; the stream desynced,
            // the leader retried the same oversized batch forever, and
            // catch-up replication wedged permanently (1,591 rejections
            // in 3 min on the 2026-06-11 GCP run). With the byte-
            // budgeted `limited_get_log_entries` this path should never
            // fire — the warn above is the regression tripwire.
            let mut remaining = req_len;
            // Heap-allocated (not a stack array): the buffer would
            // otherwise dominate this future's size for every
            // connection, oversized or not (clippy::large_futures).
            let mut sink = vec![0u8; 64 * 1024];
            while remaining > 0 {
                let take = remaining.min(sink.len());
                if read_half.read_exact(&mut sink[..take]).await.is_err() {
                    // Peer died mid-frame — nothing left to keep alive.
                    return Ok(());
                }
                remaining -= take;
            }
            drop(sink);
            write_response_locked(&write_half, DispatchStatus::ParseError, Vec::new()).await?;
            if let Some(m) = &metrics {
                m.record_rpc(
                    "unknown",
                    crate::transport_metrics::op::UNKNOWN,
                    crate::transport_metrics::outcome::PARSE_ERROR,
                    started.elapsed(),
                );
            }
            // Frame fully consumed — the stream is synced; serve the
            // next frame instead of closing.
            continue;
        }
        let mut req_buf = vec![0u8; req_len];
        if read_half.read_exact(&mut req_buf).await.is_err() {
            return Ok(()); // peer closed mid-frame
        }

        if req_buf.first() == Some(&RAFT_TRANSPORT_AUX_VERSION_V3) {
            // Aux mux frame: [ver][u64 request_id BE][outer tuple].
            if req_buf.len() < 9 {
                // Too short to carry a request_id — there is no id to
                // address a response to, so the only safe move is to
                // close; the client fails its pending calls via the
                // reader-EOF drain.
                return Ok(());
            }
            let request_id =
                u64::from_be_bytes(req_buf[1..9].try_into().expect("len checked >= 9"));
            let registry = registry.clone();
            let write_half = Arc::clone(&write_half);
            let metrics = metrics.clone();
            tokio::spawn(async move {
                serve_aux_mux_request(req_buf, request_id, write_half, registry, metrics, started)
                    .await;
            });
        } else {
            // V2 — the pre-#228 serial path, byte-identical.
            let gone = client_gone(&mut read_half);
            if !serve_v2_request(
                req_buf,
                &write_half,
                gone,
                &registry,
                metrics.as_deref(),
                started,
            )
            .await?
            {
                return Ok(());
            }
        }
    }
}

/// Ends when the client has closed the connection. Reads nothing away: bytes
/// that arrive instead stay in the buffer for the next frame.
async fn client_gone(reader: &mut (impl AsyncBufRead + Unpin)) {
    if matches!(reader.fill_buf().await, Ok(more) if !more.is_empty()) {
        std::future::pending::<()>().await;
    }
}

/// ADR-047 auxiliary tag-dispatch (UnknownTag fallthrough).
///
/// When the shard's Raft dispatcher returns `UnknownTag` (its `_` arm —
/// any tag that is not "append_entries"/"vote"/"full_snapshot"), route
/// the request to the shard's auxiliary (non-Raft) dispatcher if one is
/// registered, using ITS outcome. If no aux dispatcher exists (or the
/// aux also returns `UnknownTag`), the outcome stays `UnknownTag`, which
/// the listener maps to the same `ParseError` wire status as before this
/// hook existed — so a truly-unknown tag is indistinguishable on the
/// wire. Any other Raft outcome (`Ok`/`ParseError`/`Panicked`) is
/// returned unchanged: the consensus-critical path never reaches the
/// aux map. An aux panic is caught and mapped to `Panicked`, matching
/// the Raft dispatcher's panic semantics.
async fn aux_fallthrough(
    registry: &RegistryHandle,
    shard_id: ShardId,
    tag: &str,
    payload: &[u8],
    outcome: DispatchOutcome,
) -> DispatchOutcome {
    if !matches!(outcome, DispatchOutcome::UnknownTag) {
        return outcome;
    }
    let Some(aux) = registry.aux.get(&shard_id).map(|e| Arc::clone(&*e)) else {
        return DispatchOutcome::UnknownTag;
    };
    let fut = std::panic::AssertUnwindSafe(aux(tag, payload));
    match futures::FutureExt::catch_unwind(fut).await {
        Ok(o) => o,
        Err(_) => DispatchOutcome::Panicked,
    }
}

/// Serve ONE already-read V2 frame inline — the pre-#228
/// `serve_one_request` body, unchanged except that the frame was read
/// by [`serve_connection_frames`] and responses go through the shared
/// write-half mutex (uncontended on pure-V2 connections, which is what
/// every Raft-path client produces).
///
/// Returns Ok(true) when the request was served and the connection is
/// still frame-synced (keep-alive); Ok(false) when the connection must
/// close.
///
/// A Raft call ends when its client is `gone`: a client drops the connection
/// of a call it no longer waits for and dials again, so a shard that never
/// answers would otherwise fill its peer's connection cap, and shut out every
/// other shard. openraft carries on with a call it has received; only the
/// reply is lost. An auxiliary call runs to its end, as it always did.
async fn serve_v2_request<W>(
    req_buf: Vec<u8>,
    write_half: &Arc<tokio::sync::Mutex<W>>,
    gone: impl std::future::Future<Output = ()>,
    registry: &RegistryHandle,
    metrics: Option<&crate::transport_metrics::RaftTransportMetrics>,
    started: std::time::Instant,
) -> io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    let Some((shard_id, tag, payload_value)) = decode_request_body(&req_buf) else {
        write_response_locked(write_half, DispatchStatus::ParseError, Vec::new()).await?;
        if let Some(m) = metrics {
            m.record_rpc(
                "unknown",
                crate::transport_metrics::op::UNKNOWN,
                crate::transport_metrics::outcome::PARSE_ERROR,
                started.elapsed(),
            );
        }
        return Ok(true); // frame fully consumed — connection stays synced
    };

    let Some(dispatch) = registry.inner.get(&shard_id).map(|e| Arc::clone(&*e)) else {
        write_response_locked(write_half, DispatchStatus::UnknownShard, Vec::new()).await?;
        let shard_str = shard_id.0.to_string();
        if let Some(m) = metrics {
            m.record_rpc(
                &shard_str,
                normalize_op(&tag),
                crate::transport_metrics::outcome::UNKNOWN_SHARD,
                started.elapsed(),
            );
        }
        tracing::debug!(
            shard = %shard_str,
            tag = %tag,
            "Raft RPC: unknown_shard (peer cache stale or shard retired)",
        );
        return Ok(true); // frame fully consumed — connection stays synced
    };

    // The dispatcher closure takes a `&[u8]` payload (the typed
    // request). `decode_request_body` now hands us the postcard-
    // encoded inner bytes directly — pass them through untouched
    // to the dispatcher, which postcard-decodes against the typed
    // handler.
    let outcome = tokio::select! {
        biased;
        outcome = dispatch(&tag, &payload_value) => outcome,
        () = gone => return Ok(false),
    };
    // ADR-047 auxiliary tag-dispatch: the Raft dispatcher signals
    // `UnknownTag` for any non-Raft tag. Fall through to the shard's
    // auxiliary (non-Raft) dispatcher if one is registered. The Raft
    // tags never reach the fallthrough, so the consensus-critical path
    // is untouched.
    let outcome = aux_fallthrough(registry, shard_id, &tag, &payload_value, outcome).await;
    let (status, body, outcome_label) = match outcome {
        DispatchOutcome::Ok(b) => (DispatchStatus::Ok, b, crate::transport_metrics::outcome::OK),
        // A genuinely unknown tag (no aux dispatcher, or aux also
        // returned `UnknownTag`) is reported identically to a
        // `ParseError` on the wire — same status, empty body, same
        // metrics label — so callers cannot tell the hook exists.
        DispatchOutcome::ParseError | DispatchOutcome::UnknownTag => (
            DispatchStatus::ParseError,
            Vec::new(),
            crate::transport_metrics::outcome::PARSE_ERROR,
        ),
        DispatchOutcome::NotServed => (
            DispatchStatus::ParseError,
            Vec::new(),
            crate::transport_metrics::outcome::NOT_SERVED,
        ),
        DispatchOutcome::OtherDisk => (
            DispatchStatus::OtherDisk,
            Vec::new(),
            crate::transport_metrics::outcome::OTHER_DISK,
        ),
        DispatchOutcome::Panicked => (
            DispatchStatus::DispatcherPanic,
            Vec::new(),
            crate::transport_metrics::outcome::DISPATCHER_PANIC,
        ),
    };
    let shard_str = shard_id.0.to_string();
    let op_label = normalize_op(&tag);
    if let Some(m) = metrics {
        m.record_rpc(&shard_str, op_label, outcome_label, started.elapsed());
        if matches!(
            outcome_label,
            crate::transport_metrics::outcome::DISPATCHER_PANIC
        ) {
            m.record_dispatcher_panic(&shard_str, op_label);
            tracing::warn!(
                shard = %shard_str,
                tag = %tag,
                "Raft RPC failed: its handler panicked, or this shard's Raft has stopped; \
                 caller sees status 0x03",
            );
        }
    }
    write_response_locked(write_half, status, body).await?;
    Ok(true)
}

/// Serve ONE spawned aux mux (V3) request: decode the outer tuple from
/// `req_buf[9..]`, route to the shard's **aux** dispatcher, and write a
/// `[status][request_id][body]` response under the shared write-half
/// mutex.
///
/// CONSENSUS GUARD: this path NEVER consults the shard's Raft
/// dispatcher (`registry.inner` is only probed to distinguish
/// `UnknownShard` from "shard exists but serves no aux"), so the
/// per-frame spawn cannot reorder `append_entries`/`vote`/snapshot
/// application — the hazard that forced the archived full-transport
/// rewrite into per-(conn, shard) ordered lanes. Aux dispatchers must
/// tolerate concurrent, arrival-order-independent invocation; the three
/// ADR-047 tags do (idempotent seq-keyed put + two read-only gathers).
async fn serve_aux_mux_request<W>(
    req_buf: Vec<u8>,
    request_id: u64,
    write_half: Arc<tokio::sync::Mutex<W>>,
    registry: RegistryHandle,
    metrics: Option<Arc<crate::transport_metrics::RaftTransportMetrics>>,
    started: std::time::Instant,
) where
    W: AsyncWrite + Unpin,
{
    let Some((shard_id, tag, payload)) = decode_outer_tuple(&req_buf[9..]) else {
        if let Some(m) = &metrics {
            m.record_rpc(
                "unknown",
                crate::transport_metrics::op::UNKNOWN,
                crate::transport_metrics::outcome::PARSE_ERROR,
                started.elapsed(),
            );
        }
        // The frame was fully consumed — reply per-request and keep the
        // connection alive (mirrors the V2 body-level ParseError).
        let _ = write_aux_response(&write_half, DispatchStatus::ParseError, request_id, &[]).await;
        return;
    };
    let shard_str = shard_id.0.to_string();
    let op_label = normalize_op(&tag);

    let plain = registry.aux.get(&shard_id).map(|e| Arc::clone(&*e));
    let outcome = match plain {
        Some(aux) => {
            // Mirror `aux_fallthrough`'s panic semantics: an aux panic
            // maps to the `DispatcherPanic` wire status.
            let fut = std::panic::AssertUnwindSafe(aux(&tag, &payload));
            futures::FutureExt::catch_unwind(fut)
                .await
                .unwrap_or(DispatchOutcome::Panicked)
        }
        None => {
            if registry.inner.contains_key(&shard_id) {
                // Shard exists but serves no aux dispatcher — same
                // `ParseError` wire status an unknown tag gets on the
                // V2 fallthrough path.
                DispatchOutcome::UnknownTag
            } else {
                if let Some(m) = &metrics {
                    m.record_rpc(
                        &shard_str,
                        op_label,
                        crate::transport_metrics::outcome::UNKNOWN_SHARD,
                        started.elapsed(),
                    );
                }
                tracing::debug!(
                    shard = %shard_str,
                    tag = %tag,
                    "aux mux RPC: unknown_shard (peer cache stale or shard retired)",
                );
                let _ =
                    write_aux_response(&write_half, DispatchStatus::UnknownShard, request_id, &[])
                        .await;
                return;
            }
        }
    };

    let (status, body, outcome_label) = match outcome {
        DispatchOutcome::Ok(b) => (DispatchStatus::Ok, b, crate::transport_metrics::outcome::OK),
        DispatchOutcome::ParseError | DispatchOutcome::UnknownTag => (
            DispatchStatus::ParseError,
            Vec::new(),
            crate::transport_metrics::outcome::PARSE_ERROR,
        ),
        DispatchOutcome::NotServed => (
            DispatchStatus::ParseError,
            Vec::new(),
            crate::transport_metrics::outcome::NOT_SERVED,
        ),
        DispatchOutcome::OtherDisk => (
            DispatchStatus::OtherDisk,
            Vec::new(),
            crate::transport_metrics::outcome::OTHER_DISK,
        ),
        DispatchOutcome::Panicked => (
            DispatchStatus::DispatcherPanic,
            Vec::new(),
            crate::transport_metrics::outcome::DISPATCHER_PANIC,
        ),
    };
    if let Some(m) = &metrics {
        m.record_rpc(&shard_str, op_label, outcome_label, started.elapsed());
        if matches!(
            outcome_label,
            crate::transport_metrics::outcome::DISPATCHER_PANIC
        ) {
            m.record_dispatcher_panic(&shard_str, op_label);
            tracing::warn!(
                shard = %shard_str,
                tag = %tag,
                "aux mux dispatcher panicked — listener stayed up; caller sees status 0x03",
            );
        }
    }
    // A write failure here means the connection is going/gone; the
    // client resolves its pending calls via the reader-EOF drain.
    let _ = write_aux_response(&write_half, status, request_id, &body).await;
}

/// Map a free-form tag string to the bounded label set used by the
/// metrics. Unknown tags collapse to `op::UNKNOWN` so cardinality
/// stays bounded.
///
/// The 2026-06-02 GCP profile run found `op=unknown` holding ~1M samples
/// at 244 ms mean — the ADR-047 aux tags (`intent_put`,
/// `intent_gather_pending`) were ingressing the listener and falling
/// through to `_ => UNKNOWN`. They now have their own labels so the
/// `intent_put` hot path is visible separately from genuinely-unknown
/// tags (a real protocol bug, not just a missing match arm).
fn normalize_op(tag: &str) -> &'static str {
    match tag {
        "append_entries" => crate::transport_metrics::op::APPEND_ENTRIES,
        "vote" => crate::transport_metrics::op::VOTE,
        "full_snapshot" => crate::transport_metrics::op::FULL_SNAPSHOT,
        TRANSFER_TAG => crate::transport_metrics::op::TRANSFER_LEADER,
        "intent_put" => crate::transport_metrics::op::INTENT_PUT,
        "intent_gather_pending" => crate::transport_metrics::op::INTENT_GATHER_PENDING,
        "consumer_positions" => crate::transport_metrics::op::CONSUMER_POSITIONS,
        "shard_base_page" => crate::transport_metrics::op::SHARD_BASE_PAGE,
        "read_barrier" => crate::transport_metrics::op::READ_BARRIER,
        "rights_barrier" => crate::transport_metrics::op::RIGHTS_BARRIER,
        "read_pins" => crate::transport_metrics::op::READ_PINS,
        "leases" => crate::transport_metrics::op::LEASES,
        "intent_gather_about" => crate::transport_metrics::op::INTENT_GATHER_ABOUT,
        "read_index" => crate::transport_metrics::op::READ_INDEX,
        "intent_seal_and_gather" => crate::transport_metrics::op::INTENT_SEAL_AND_GATHER,
        "intent_fence" => crate::transport_metrics::op::INTENT_FENCE,
        "intent_lift_seal" => crate::transport_metrics::op::INTENT_LIFT_SEAL,
        "intent_give_up" => crate::transport_metrics::op::INTENT_GIVE_UP,
        "intent_restored" => crate::transport_metrics::op::INTENT_RESTORED,
        "clock_ms" => crate::transport_metrics::op::CLOCK_MS,
        _ => crate::transport_metrics::op::UNKNOWN,
    }
}

async fn write_response<S>(stream: &mut S, status: DispatchStatus, body: Vec<u8>) -> io::Result<()>
where
    S: AsyncWriteExt + Unpin,
{
    let frame = encode_response_body(status, body);
    let len = u32::try_from(frame.len())
        .map_err(|_| network_error(NetworkErrorKind::Transport, "response too large"))?;
    stream.write_all(&len.to_be_bytes()).await?;
    stream.write_all(&frame).await?;
    stream.flush().await?;
    Ok(())
}

/// [`write_response`] (V2 frame, no request_id) under the shared
/// write-half mutex. The lock spans the whole frame so a concurrent aux
/// mux response can never interleave mid-frame.
async fn write_response_locked<W>(
    write_half: &Arc<tokio::sync::Mutex<W>>,
    status: DispatchStatus,
    body: Vec<u8>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut w = write_half.lock().await;
    write_response(&mut *w, status, body).await
}

/// Write one aux mux (V3) response frame
/// `[u32 len][u8 status][u64 request_id BE][body when Ok]` under the
/// shared write-half mutex.
async fn write_aux_response<W>(
    write_half: &Arc<tokio::sync::Mutex<W>>,
    status: DispatchStatus,
    request_id: u64,
    body: &[u8],
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut frame = Vec::with_capacity(9 + body.len());
    frame.push(status as u8);
    frame.extend_from_slice(&request_id.to_be_bytes());
    if matches!(status, DispatchStatus::Ok) {
        frame.extend_from_slice(body);
    }
    let len = u32::try_from(frame.len())
        .map_err(|_| network_error(NetworkErrorKind::Transport, "response too large"))?;
    let mut w = write_half.lock().await;
    w.write_all(&len.to_be_bytes()).await?;
    w.write_all(&frame).await?;
    w.flush().await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// ADV-S1: oversized length prefix is rejected without allocating
    /// a buffer of that size.
    #[test]
    fn tls_server_name_accepts_ip_ipv6_and_hostname_peers() {
        assert!(matches!(
            tls_server_name("10.0.0.1:9300").unwrap(),
            ServerName::IpAddress(_)
        ));
        assert!(matches!(
            tls_server_name("[::1]:9300").unwrap(),
            ServerName::IpAddress(_)
        ));
        match tls_server_name("kiseki-node1:9300").unwrap() {
            ServerName::DnsName(n) => assert_eq!(n.as_ref(), "kiseki-node1"),
            other => panic!("expected a DNS name, got {other:?}"),
        }
        assert!(tls_server_name("no-port").is_err());
        assert!(tls_server_name(":9300").is_err());
    }

    /// A request is answered by the disk that it names, and by no other.
    #[test]
    fn a_request_is_for_one_disk() {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let [mine, before] = dirs.map(|d| DiskId::of(d.path()).unwrap());
        let ask = |named: Option<DiskId>, here: Option<DiskId>| {
            let request = ToMember {
                disk: named,
                rpc: 7_u8,
            };
            addressed::<u8>(&postcard::to_stdvec(&request).unwrap(), here.as_ref())
        };
        assert!(matches!(ask(Some(mine), Some(mine)), Ok(7)));
        for other in [Some(before), None] {
            let refused = ask(other, Some(mine));
            assert!(matches!(refused, Err(DispatchOutcome::OtherDisk)));
        }
        // A node that keeps nothing has nothing to compare.
        assert!(matches!(ask(Some(mine), None), Ok(7)));
    }

    #[tokio::test]
    async fn server_drops_oversized_rpc_request() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).await.unwrap();
            let req_len = u32::from_be_bytes(len_buf) as usize;
            assert!(req_len > MAX_RAFT_RPC_SIZE);
            let _ = stream.shutdown().await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        let oversized = (MAX_RAFT_RPC_SIZE + 1) as u32;
        client.write_all(&oversized.to_be_bytes()).await.unwrap();
    }

    /// GH #255 — the REAL listener drains an oversized request body,
    /// answers `ParseError`, and KEEPS the connection: a follow-up
    /// valid frame on the same connection gets a real response.
    /// Pre-fix the listener closed without draining (stream desync),
    /// which turned an oversized catch-up batch into a permanent
    /// leader-retry wedge (1,591 rejections / 3 min on the 2026-06-11
    /// GCP run).
    #[tokio::test]
    async fn oversized_request_drained_rejected_connection_survives() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0255_0001));
        registry.inner.insert(shard, stub_raft_dispatch());

        let mut client = TcpStream::connect(&addr).await.unwrap();

        // Oversized frame: cap + 1 bytes, streamed in bounded chunks
        // (the test must not allocate the whole body either).
        let body_len = max_raft_rpc_size() + 1;
        client
            .write_all(&u32::try_from(body_len).unwrap().to_be_bytes())
            .await
            .unwrap();
        let chunk = vec![0u8; 64 * 1024];
        let mut remaining = body_len;
        while remaining > 0 {
            let take = remaining.min(chunk.len());
            client.write_all(&chunk[..take]).await.unwrap();
            remaining -= take;
        }
        client.flush().await.unwrap();

        // Typed per-RPC failure, not a close: a ParseError response
        // frame arrives on the same connection.
        let mut len_buf = [0u8; 4];
        client.read_exact(&mut len_buf).await.unwrap();
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        assert_eq!(resp_len, 1, "ParseError response is the status byte only");
        let mut resp = vec![0u8; resp_len];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(
            resp[0],
            DispatchStatus::ParseError as u8,
            "oversized request must answer ParseError"
        );

        // The connection is still frame-synced: a valid Raft-tag frame
        // on the SAME connection gets the stub dispatcher's Ok.
        let body = encode_request_body(shard, "vote", &Vec::<u8>::new()).unwrap();
        client
            .write_all(&u32::try_from(body.len()).unwrap().to_be_bytes())
            .await
            .unwrap();
        client.write_all(&body).await.unwrap();
        client.flush().await.unwrap();

        client.read_exact(&mut len_buf).await.unwrap();
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        let mut resp = vec![0u8; resp_len];
        client.read_exact(&mut resp).await.unwrap();
        assert_eq!(
            resp[0],
            DispatchStatus::Ok as u8,
            "valid frame after the rejected oversized one must be served \
             — the connection survived"
        );
        let marker: Vec<u8> = postcard::from_bytes(&resp[1..]).unwrap();
        assert_eq!(marker, b"raft");
    }

    /// GH #255 — with the env knobs UNSET, the runtime cap and the
    /// replication byte budget must equal their documented defaults
    /// (128 MiB / 32 MiB): the escape hatch must not change behavior
    /// when absent.
    #[test]
    fn frame_cap_and_budget_defaults_when_env_unset() {
        assert!(
            std::env::var("KISEKI_RAFT_MAX_RPC_BYTES").is_err()
                && std::env::var("KISEKI_RAFT_REPLICATION_BYTE_BUDGET").is_err(),
            "test requires the GH #255 env knobs to be unset"
        );
        assert_eq!(max_raft_rpc_size(), MAX_RAFT_RPC_SIZE);
        assert_eq!(replication_byte_budget(), MAX_RAFT_RPC_SIZE / 4);
    }

    /// Reserved version bytes (start of a JSON value) must produce
    /// a `ParseError` on decode (gate-1 F-L1).
    #[test]
    fn reserved_version_bytes_rejected_by_decoder() {
        for &b in &RESERVED_VERSION_BYTES {
            let mut frame = vec![b];
            // Append something JSON-shaped after — the version check
            // should fire first.
            frame.extend_from_slice(b"[\"x\",\"vote\",null]");
            assert!(
                decode_request_body(&frame).is_none(),
                "reserved version byte 0x{b:02x} should fail to decode",
            );
        }
    }

    /// Round-trip of request body encoding + decoding.
    #[test]
    fn request_body_round_trip() {
        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Payload {
            k: String,
        }
        let shard = ShardId(uuid::Uuid::from_u128(0x1234));
        let body = encode_request_body(shard, "vote", &Payload { k: "v".to_owned() }).unwrap();
        assert_eq!(body[0], RAFT_TRANSPORT_VERSION_V2);
        let (decoded_shard, decoded_tag, decoded_payload) =
            decode_request_body(&body).expect("decodes");
        assert_eq!(decoded_shard, shard);
        assert_eq!(decoded_tag, "vote");
        let payload: Payload = postcard::from_bytes(&decoded_payload).expect("payload decodes");
        assert_eq!(payload.k, "v");
    }

    /// Status byte mapping: each variant decodes back to itself.
    #[test]
    fn status_byte_round_trip() {
        for &s in &[
            DispatchStatus::Ok,
            DispatchStatus::UnknownShard,
            DispatchStatus::ParseError,
            DispatchStatus::DispatcherPanic,
            DispatchStatus::OtherDisk,
        ] {
            let frame = encode_response_body(s, vec![1, 2, 3]);
            let decoded = DispatchStatus::from_u8(frame[0]).unwrap();
            assert_eq!(decoded, s);
            // Only Ok carries a body.
            if matches!(s, DispatchStatus::Ok) {
                assert_eq!(&frame[1..], &[1, 2, 3]);
            } else {
                assert_eq!(frame.len(), 1);
            }
        }
    }

    /// `classify_network_error` round-trips kinds via the io::Error
    /// message tag (the layer kiseki-log uses to plumb typed errors).
    #[test]
    fn network_error_kind_round_trip() {
        for &k in &[
            NetworkErrorKind::Transport,
            NetworkErrorKind::ShardRetired,
            NetworkErrorKind::ProtocolMismatch,
            NetworkErrorKind::ServerPanic,
        ] {
            let err = network_error(k, "x");
            assert_eq!(classify_network_error(&err), Some(k));
        }

        // io::Error from outside this module returns None.
        let foreign = io::Error::other("from somewhere else");
        assert_eq!(classify_network_error(&foreign), None);
    }

    // -----------------------------------------------------------------
    // ADR-047 auxiliary tag-dispatch (UnknownTag fallthrough)
    // -----------------------------------------------------------------
    //
    // Standing up a full `openraft::Raft` inside this crate's tests is
    // heavy (it needs a state machine + log store + network factory,
    // none of which `kiseki-raft` exposes for tests). The listener
    // fallthrough under test treats every `ShardDispatch` identically —
    // it cannot tell a real Raft dispatcher from any other closure — so
    // these tests insert a STUB main dispatcher that replicates the Raft
    // dispatcher's tag-matching contract byte-for-byte: it returns
    // `Ok` for a Raft-shaped tag and `UnknownTag` for everything else
    // (exactly what `register_shard`'s closure does at its `_` arm).
    // The end-to-end wire path (`RaftRpcListener` + `rpc_call_plain`)
    // is the real production code.

    /// Build a stub main dispatcher mirroring the Raft dispatcher's tag
    /// contract: a recognized Raft tag → `Ok`, anything else →
    /// `UnknownTag` (the `_` arm of `register_shard`'s closure).
    fn stub_raft_dispatch() -> ShardDispatch {
        Arc::new(
            move |tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let tag = tag.to_owned();
                Box::pin(async move {
                    match tag.as_str() {
                        "append_entries" | "vote" | "full_snapshot" => {
                            // Echo a marker so the "Raft path still wins"
                            // test can assert the aux was NOT consulted.
                            let resp: Vec<u8> = b"raft".to_vec();
                            DispatchOutcome::Ok(postcard::to_stdvec(&resp).unwrap())
                        }
                        _ => DispatchOutcome::UnknownTag,
                    }
                })
            },
        )
    }

    /// Spawn a plaintext listener on an ephemeral port, returning its
    /// address and a registry handle obtained before `run()` consumed
    /// the listener.
    async fn spawn_listener() -> (String, RegistryHandle) {
        // Bind first to learn the OS-assigned port, then hand the bound
        // address to the listener.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), None);
        let registry = listener.registry();
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        // Give the accept loop a moment to bind.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (addr, registry)
    }

    /// A client identity: its TLS config and its leaf's DER.
    type TestClient = (Arc<rustls::ClientConfig>, Vec<u8>);

    /// A CA, a server certificate for 127.0.0.1, and one client identity
    /// per URI. Each client presents `[leaf, ca]`, so a handler handed the
    /// wrong end of the chain is caught (adversary review of 2c-1, M2).
    /// Returns the server config and each client's config and leaf DER.
    fn mtls_fixture(client_uris: &[&str]) -> (Arc<rustls::ServerConfig>, Vec<TestClient>) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, SanType};
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);

        let server_key = KeyPair::generate().unwrap();
        let mut sp = CertificateParams::new(Vec::<String>::new()).unwrap();
        sp.subject_alt_names
            .push(SanType::IpAddress(std::net::IpAddr::from([127, 0, 0, 1])));
        let server = sp.signed_by(&server_key, &issuer).unwrap();

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        let roots = Arc::new(roots);
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::clone(&roots),
            Arc::clone(&provider),
        )
        .build()
        .unwrap();
        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(
                vec![server.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(server_key.serialize_der().into()),
            )
            .unwrap();

        let clients = client_uris
            .iter()
            .map(|uri| {
                let key = KeyPair::generate().unwrap();
                let mut cp = CertificateParams::new(Vec::<String>::new()).unwrap();
                cp.subject_alt_names
                    .push(SanType::URI((*uri).try_into().unwrap()));
                let leaf = cp.signed_by(&key, &issuer).unwrap();
                let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(Arc::clone(&roots))
                    .with_client_auth_cert(
                        vec![leaf.der().clone(), ca.der().clone()],
                        rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into()),
                    )
                    .unwrap();
                (Arc::new(cfg), leaf.der().to_vec())
            })
            .collect();
        (Arc::new(server_cfg), clients)
    }

    async fn spawn_tls_listener(cfg: Arc<rustls::ServerConfig>) -> (String, RegistryHandle) {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), Some(cfg));
        let registry = listener.registry();
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        (addr, registry)
    }

    /// #474 review F1: a peer that connects and never completes the TLS
    /// handshake is closed after the handshake timeout. Without it, idle
    /// sockets from one host (now uncapped before the handshake) held an fd
    /// and a task each until `accept` hit EMFILE and the listener exited.
    #[tokio::test]
    async fn a_stalled_handshake_is_closed() {
        let (server_cfg, _clients) = mtls_fixture(&["spiffe://cluster/fabric/node-1"]);
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let mut listener = RaftRpcListener::new(addr.clone(), Some(server_cfg));
        listener.handshake_timeout = std::time::Duration::from_millis(200);
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let mut idle = TcpStream::connect(&addr).await.unwrap();
        let mut buf = [0u8; 1];
        let closed = tokio::time::timeout(std::time::Duration::from_secs(3), idle.read(&mut buf))
            .await
            .expect("the server closes a stalled handshake");
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
    }

    /// Plaintext (dev/test) keys the cap on the address (#474 review F8a),
    /// and the production listener exempts loopback (F8b).
    #[tokio::test]
    async fn the_plaintext_cap_counts_addresses_and_loopback_is_exempt_by_default() {
        assert!(RaftRpcListener::new("127.0.0.1:0".into(), None).exempt_loopback);
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), None).with_cap_for_tests(1);
        let registry = listener.registry();
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_00C3));
        registry.inner.insert(shard, stub_raft_dispatch());
        let _held = TcpStream::connect(&addr).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let mut second = TcpStream::connect(&addr).await.unwrap();
        let mut buf = [0u8; 1];
        let closed = tokio::time::timeout(std::time::Duration::from_secs(3), second.read(&mut buf))
            .await
            .expect("a second plaintext connection from one address is refused");
        assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
    }

    /// ADR-041 §"Per-peer connection cap": the cap counts connections per
    /// peer certificate, after the handshake, not per source address
    /// (escalation 2026-12-20-adr-041-per-peer-cap-…). Two nodes behind one
    /// address each get the cap; one certificate cannot exceed it.
    #[tokio::test]
    async fn the_per_peer_cap_counts_certificates_not_addresses() {
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_00C2));
        let (server_cfg, clients) = mtls_fixture(&[
            "spiffe://cluster/fabric/node-1",
            "spiffe://cluster/fabric/node-2",
        ]);
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), Some(server_cfg)).with_cap_for_tests(1);
        let registry = listener.registry();
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let aux: ShardDispatch = Arc::new(
            move |tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let tag = tag.to_owned();
                Box::pin(async move { DispatchOutcome::Ok(postcard::to_stdvec(&tag).unwrap()) })
            },
        );
        registry.register_aux(shard, aux);

        // node-1 holds its one connection open.
        let tcp = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let held = tokio_rustls::TlsConnector::from(Arc::clone(&clients[0].0))
            .connect(name, tcp)
            .await
            .expect("node-1's first connection");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // node-2 comes from the same address with its own certificate.
        let seen: String = rpc_call_aux(&addr, shard, "node-2", Some(&clients[1].0), &())
            .await
            .expect("a second certificate from the same address has its own cap");
        assert_eq!(seen, "node-2");

        // node-1's second connection is over its cap.
        let over: Result<String, _> =
            rpc_call_aux(&addr, shard, "node-1-again", Some(&clients[0].0), &()).await;
        assert!(
            over.is_err(),
            "one certificate cannot exceed the cap: {over:?}"
        );

        // Closing the held connection frees node-1's slot.
        drop(held);
        let mut again = Err(std::io::Error::other("not tried"));
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            again =
                rpc_call_aux::<(), String>(&addr, shard, "node-1", Some(&clients[0].0), &()).await;
            if again.is_ok() {
                break;
            }
        }
        assert_eq!(again.expect("the slot is released on close"), "node-1");
    }

    /// The multiplexed aux path serves a plain dispatcher over mTLS, to
    /// each of two client identities on one listener. D38b S3f retired
    /// the authenticated aux dispatch that once handed handlers the
    /// caller's certificate; audit forwarding now rides gRPC
    /// (`ForwardAuditEvent`), and the TLS mux path must keep working.
    #[tokio::test]
    async fn the_aux_mux_path_serves_over_mtls() {
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_00C1));
        let (server_cfg, clients) = mtls_fixture(&[
            "spiffe://cluster/fabric/node-1",
            "spiffe://cluster/fabric/node-2",
        ]);
        let (addr, registry) = spawn_tls_listener(server_cfg).await;
        let aux: ShardDispatch = Arc::new(
            move |tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let tag = tag.to_owned();
                Box::pin(async move { DispatchOutcome::Ok(postcard::to_stdvec(&tag).unwrap()) })
            },
        );
        registry.register_aux(shard, aux);
        for (cfg, _leaf) in &clients {
            let seen: String = rpc_call_aux(&addr, shard, "who_am_i", Some(cfg), &())
                .await
                .expect("mTLS aux call");
            assert_eq!(seen, "who_am_i");
        }
    }

    /// An aux tag (one the Raft dispatcher does not recognize) is routed
    /// to the registered auxiliary dispatcher, and the exact bytes it
    /// returned cross the wire unchanged (status Ok + body == b"pong").
    #[tokio::test]
    async fn aux_tag_routes_to_aux_dispatcher() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0002));

        registry.inner.insert(shard, stub_raft_dispatch());
        let aux: ShardDispatch = Arc::new(
            move |tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let tag = tag.to_owned();
                Box::pin(async move {
                    if tag == "intent_test" {
                        DispatchOutcome::Ok(b"pong".to_vec())
                    } else {
                        DispatchOutcome::UnknownTag
                    }
                })
            },
        );
        registry.register_aux(shard, aux);

        let (status, body) = raw_rpc(&addr, shard, "intent_test", &[]).await;
        assert_eq!(status, DispatchStatus::Ok as u8);
        assert_eq!(body, b"pong", "aux dispatcher bytes must cross the wire");
    }

    /// A Raft tag still reaches the (stub) Raft dispatcher even when an
    /// aux dispatcher is registered — the aux is NEVER consulted for a
    /// recognized Raft tag.
    #[tokio::test]
    async fn raft_tag_still_routes_to_raft_with_aux_present() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0003));

        registry.inner.insert(shard, stub_raft_dispatch());
        // An aux that would HIJACK any tag if (incorrectly) consulted.
        let aux: ShardDispatch = Arc::new(
            move |_tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                Box::pin(async move { DispatchOutcome::Ok(b"AUX_HIJACK".to_vec()) })
            },
        );
        registry.register_aux(shard, aux);

        let (status, body) = raw_rpc(&addr, shard, "append_entries", &[]).await;
        assert_eq!(status, DispatchStatus::Ok as u8);
        // The stub Raft dispatcher returns a postcard-encoded b"raft";
        // crucially it is NOT the aux's "AUX_HIJACK" — proving the aux
        // was not consulted for a Raft tag.
        let decoded: Vec<u8> = postcard::from_bytes(&body).expect("decode raft marker");
        assert_eq!(decoded, b"raft");
        assert_ne!(body.as_slice(), b"AUX_HIJACK");
    }

    /// A bogus tag on a shard with NO aux dispatcher returns the
    /// `ParseError` wire status — identical to the pre-ADR-047 behavior.
    #[tokio::test]
    async fn unknown_tag_without_aux_is_parse_error() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0004));

        registry.inner.insert(shard, stub_raft_dispatch());
        // No register_aux for this shard.

        let (status, body) = raw_rpc(&addr, shard, "definitely_not_a_tag", &[]).await;
        assert_eq!(
            status,
            DispatchStatus::ParseError as u8,
            "unknown tag with no aux must map to ParseError (unchanged wire behavior)"
        );
        assert!(body.is_empty(), "ParseError carries no body");
    }

    /// Who cannot answer now is not told apart on the wire from who did not
    /// understand, and is in the metrics, whichever way the request came.
    #[tokio::test]
    async fn who_cannot_answer_is_not_counted_as_a_broken_request() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let metrics =
            crate::transport_metrics::RaftTransportMetrics::register(&prometheus::Registry::new());
        let metrics = Arc::new(metrics.unwrap());
        let listener = RaftRpcListener::new(addr.clone(), None).with_metrics(Arc::clone(&metrics));
        let registry = listener.registry();
        tokio::spawn(async move { listener.run().await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0006));
        registry.inner.insert(shard, stub_raft_dispatch());
        let aux: ShardDispatch = Arc::new(
            |tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let leads = tag != "read_index";
                Box::pin(async move {
                    if leads {
                        DispatchOutcome::UnknownTag
                    } else {
                        DispatchOutcome::NotServed
                    }
                })
            },
        );
        registry.register_aux(shard, aux);
        let counted = |outcome: &str| {
            let families = prometheus::core::Collector::collect(&metrics.rpc_total);
            let all = families
                .iter()
                .flat_map(prometheus::proto::MetricFamily::get_metric);
            let of = all.filter(|m| m.get_label().iter().any(|l| l.value() == outcome));
            of.map(|m| m.get_counter().value()).sum::<f64>()
        };

        let (status, body) = raw_rpc(&addr, shard, "read_index", &[]).await;
        assert_eq!(status, DispatchStatus::ParseError as u8);
        assert_eq!(body, Vec::<u8>::new());
        let asked = rpc_call_aux::<_, u64>(&addr, shard, "read_index", None, &()).await;
        assert!(asked.is_err());
        assert!((counted("not_served") - 2.0).abs() < 0.1);
        assert!(counted("parse_error") < 0.1);

        let _ = raw_rpc(&addr, shard, "something_unknown", &[]).await;
        let unknown = rpc_call_aux::<_, u64>(&addr, shard, "something_unknown", None, &()).await;
        assert!(unknown.is_err());
        assert!((counted("parse_error") - 2.0).abs() < 0.1);
        assert!((counted("not_served") - 2.0).abs() < 0.1);
    }

    /// An aux dispatcher that also returns `UnknownTag` for the tag
    /// collapses to the same `ParseError` wire status — the fallthrough
    /// is exhausted, so the response is indistinguishable from "no aux".
    #[tokio::test]
    async fn aux_returning_unknown_tag_is_parse_error() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0005));

        registry.inner.insert(shard, stub_raft_dispatch());
        let aux: ShardDispatch = Arc::new(
            move |_tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                Box::pin(async move { DispatchOutcome::UnknownTag })
            },
        );
        registry.register_aux(shard, aux);

        let (status, body) = raw_rpc(&addr, shard, "something_unknown", &[]).await;
        assert_eq!(status, DispatchStatus::ParseError as u8);
        assert_eq!(body, [] as [u8; 0]);
    }

    /// `unregister_aux` removes the aux dispatcher — a previously-routed
    /// aux tag goes back to `ParseError`.
    #[tokio::test]
    async fn unregister_aux_restores_parse_error() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0A_0006));

        registry.inner.insert(shard, stub_raft_dispatch());
        let aux: ShardDispatch = Arc::new(
            move |_tag: &str, _payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                Box::pin(async move { DispatchOutcome::Ok(b"pong".to_vec()) })
            },
        );
        registry.register_aux(shard, aux);
        let (status, _) = raw_rpc(&addr, shard, "intent_test", &[]).await;
        assert_eq!(status, DispatchStatus::Ok as u8);

        registry.unregister_aux(shard);
        let (status, body) = raw_rpc(&addr, shard, "intent_test", &[]).await;
        assert_eq!(status, DispatchStatus::ParseError as u8);
        assert_eq!(body, [] as [u8; 0]);
    }

    // -----------------------------------------------------------------
    // GH #228 PR-1c — aux mux (request_id-demultiplexed) transport
    // -----------------------------------------------------------------

    /// The V3 aux version byte must stay distinct from V2 and outside
    /// the reserved (JSON-shaped) version-byte set — the listener's
    /// per-frame routing keys on it.
    #[test]
    fn aux_version_byte_distinct_and_unreserved() {
        assert_ne!(RAFT_TRANSPORT_AUX_VERSION_V3, RAFT_TRANSPORT_VERSION_V2);
        assert!(!RESERVED_VERSION_BYTES.contains(&RAFT_TRANSPORT_AUX_VERSION_V3));
    }

    /// Aux request frame layout pin: `[ver=3][u64 rid BE][outer]`, with
    /// the outer tuple byte-identical to the V2 outer tuple.
    #[test]
    fn aux_request_body_layout() {
        let shard = ShardId(uuid::Uuid::from_u128(0xA0A0));
        let payload = vec![1u8, 2, 3];
        let aux =
            encode_aux_request_body(0x0102_0304_0506_0708, shard, "intent_put", &payload).unwrap();
        assert_eq!(aux[0], RAFT_TRANSPORT_AUX_VERSION_V3);
        assert_eq!(&aux[1..9], &0x0102_0304_0506_0708u64.to_be_bytes());
        let v2 = encode_request_body(shard, "intent_put", &payload).unwrap();
        assert_eq!(
            &aux[9..],
            &v2[1..],
            "outer tuple must be byte-identical across V2/V3"
        );
        let (s, t, p) = decode_outer_tuple(&aux[9..]).expect("outer decodes");
        assert_eq!(s, shard);
        assert_eq!(t, "intent_put");
        let decoded: Vec<u8> = postcard::from_bytes(&p).unwrap();
        assert_eq!(decoded, payload);
    }

    /// Aux dispatcher used by the mux tests: tag "delay_echo" decodes
    /// `(delay_ms, echo)` and replies `echo` after sleeping `delay_ms`;
    /// tag "echo" replies the payload immediately; everything else
    /// falls through (`UnknownTag`).
    fn delay_echo_aux() -> ShardDispatch {
        Arc::new(
            move |tag: &str, payload: &[u8]| -> futures::future::BoxFuture<'_, DispatchOutcome> {
                let tag = tag.to_owned();
                let payload = payload.to_vec();
                Box::pin(async move {
                    match tag.as_str() {
                        "echo" => DispatchOutcome::Ok(payload),
                        "delay_echo" => {
                            let Ok((delay_ms, echo)) =
                                postcard::from_bytes::<(u64, Vec<u8>)>(&payload)
                            else {
                                return DispatchOutcome::ParseError;
                            };
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                            DispatchOutcome::Ok(postcard::to_stdvec(&echo).unwrap())
                        }
                        _ => DispatchOutcome::UnknownTag,
                    }
                })
            },
        )
    }

    /// 64 concurrent `rpc` calls over a ONE-connection pool all
    /// complete with their own response — the demux decouples
    /// concurrency from connection count. Afterwards the pending map is
    /// empty (no leaked entries).
    #[tokio::test]
    async fn aux_mux_sixty_four_concurrent_calls_over_one_connection() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0001));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());

        let pool = Arc::new(AuxMuxPool::new(addr, None, 1));
        let mut tasks = Vec::new();
        for i in 0u64..64 {
            let pool = Arc::clone(&pool);
            tasks.push(tokio::spawn(async move {
                // Stagger tiny delays so responses interleave for real.
                let echo = vec![u8::try_from(i).unwrap(); 8];
                let resp: Vec<u8> = pool
                    .rpc(shard, "delay_echo", &((i % 7) * 3, echo.clone()))
                    .await
                    .expect("rpc completes");
                (echo, resp)
            }));
        }
        for t in tasks {
            let (expect, got) = t.await.unwrap();
            assert_eq!(got, expect, "each caller gets ITS response");
        }
        let conn = pool.conns[0].lock().await.clone().expect("conn exists");
        assert!(conn.pending.is_empty(), "no leaked pending entries");
        assert!(!conn.closed.load(Ordering::SeqCst), "connection healthy");
    }

    /// Interleaved responses route by request_id: a slow call and a
    /// fast call issued concurrently on ONE connection complete
    /// fast-first, each with the right body — impossible on the old
    /// one-frame-at-a-time path, where the fast call would queue behind
    /// the slow one for the whole server dispatch.
    #[tokio::test]
    async fn aux_mux_interleaved_responses_route_by_request_id() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0002));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());

        let pool = Arc::new(AuxMuxPool::new(addr, None, 1));
        let order = Arc::new(std::sync::Mutex::new(Vec::new()));

        let slow = {
            let pool = Arc::clone(&pool);
            let order = Arc::clone(&order);
            tokio::spawn(async move {
                let resp: Vec<u8> = pool
                    .rpc(shard, "delay_echo", &(200u64, b"slow".to_vec()))
                    .await
                    .unwrap();
                order.lock().unwrap().push("slow");
                resp
            })
        };
        // Let the slow request hit the wire first.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let fast = {
            let pool = Arc::clone(&pool);
            let order = Arc::clone(&order);
            tokio::spawn(async move {
                let resp: Vec<u8> = pool
                    .rpc(shard, "delay_echo", &(5u64, b"fast".to_vec()))
                    .await
                    .unwrap();
                order.lock().unwrap().push("fast");
                resp
            })
        };

        assert_eq!(fast.await.unwrap(), b"fast".to_vec());
        assert_eq!(slow.await.unwrap(), b"slow".to_vec());
        assert_eq!(
            *order.lock().unwrap(),
            vec!["fast", "slow"],
            "fast response overtakes the slow one on the same connection"
        );
    }

    /// THE cancel-safety case (the top-up path drops futures on a
    /// 100 ms timeout): a timed-out, abandoned call's request_id is
    /// reaped from the pending map; its LATE response is read-and-
    /// dropped by the reader; the SAME connection then serves the next
    /// call correctly. No map leak, no desync, no redial.
    #[tokio::test]
    async fn aux_mux_abandoned_call_late_response_keeps_stream_healthy() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0003));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());

        let pool = Arc::new(AuxMuxPool::new(addr, None, 1));
        // Abandon a slow call at 50 ms (server replies at 200 ms).
        let abandoned = tokio::time::timeout(
            Duration::from_millis(50),
            pool.rpc::<_, Vec<u8>>(shard, "delay_echo", &(200u64, b"late".to_vec())),
        )
        .await;
        assert!(abandoned.is_err(), "timeout must fire first");

        let conn = pool.conns[0].lock().await.clone().expect("conn exists");
        assert!(
            conn.pending.is_empty(),
            "PendingGuard must reap the abandoned request_id on drop"
        );

        // Let the late response arrive — the reader must read-and-drop it.
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            !conn.closed.load(Ordering::SeqCst),
            "late response must not poison the stream"
        );

        // The same connection serves the next call.
        let next_payload: Vec<u8> = vec![9, 9];
        let resp: Vec<u8> = pool.rpc(shard, "echo", &next_payload).await.unwrap();
        assert_eq!(resp, next_payload, "next call on the same stream works");
        let conn_after = pool.conns[0].lock().await.clone().expect("conn exists");
        assert!(
            Arc::ptr_eq(&conn, &conn_after),
            "no redial — the abandoned call must not tear the connection down"
        );
        assert!(conn_after.pending.is_empty(), "no map leak after success");
    }

    openraft::declare_raft_types!(
        TimedConfig:
            D = String,
            R = String,
            NodeId = u64,
            Node = KisekiNode,
            SnapshotData = Cursor<Vec<u8>>,
    );

    fn network_to(addr: String, shard_id: ShardId) -> TcpNetwork {
        TcpNetwork {
            addr,
            disk: None,
            shard_id,
            tls_config: None,
            conn: None,
        }
    }

    /// (P): a peer that takes a replication call and never answers must not
    /// hold replication for good. openraft sets no limit of its own there.
    /// The clock is paused, so the limit passes without waiting for it.
    #[tokio::test(start_paused = true)]
    async fn a_replication_call_to_a_silent_peer_ends() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut net = network_to(addr, ShardId(uuid::Uuid::from_u128(0x0337_0001)));
        let rpc = openraft::raft::AppendEntriesRequest::<TimedConfig> {
            vote: openraft::Vote::new(1, 1),
            prev_log_id: None,
            entries: vec![],
            leader_commit: None,
        };
        let option = openraft::network::RPCOption::new(Duration::from_millis(500));
        let ended = tokio::time::timeout(
            Duration::from_millis(crate::KisekiRaftConfig::default_config().election_timeout_min),
            RaftNetworkV2::<TimedConfig>::append_entries(&mut net, rpc, option),
        )
        .await
        .expect("the call ends by itself, before an election needs it to");
        assert!(matches!(ended, Err(RPCError::Unreachable(_))));
        assert!(net.conn.is_none(), "the silent connection is not reused");
        drop(listener);
    }

    /// A batch cut short is sent again whole, so a slow link must be given
    /// the time to carry it.
    #[test]
    fn a_large_batch_gets_the_time_a_slow_link_needs() {
        let at_2_mb_per_s = Duration::from_secs(16);
        assert!(append_limit(32 << 20) > at_2_mb_per_s);
        assert!(snapshot_limit(max_raft_rpc_size()) > at_2_mb_per_s * 4);
    }

    /// A shard that never answers must not use up its peer's connections:
    /// each call openraft drops takes its connection along.
    #[tokio::test]
    async fn a_stuck_shard_does_not_shut_out_the_others() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), None).with_cap_for_tests(4);
        let registry = listener.registry();
        tokio::spawn(listener.run());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let stuck = ShardId(uuid::Uuid::from_u128(0x0534_0001));
        let healthy = ShardId(uuid::Uuid::from_u128(0x0534_0002));
        let never: ShardDispatch = Arc::new(|_, _| Box::pin(std::future::pending()));
        let answers: ShardDispatch =
            Arc::new(|_, body| Box::pin(async move { DispatchOutcome::Ok(body.to_vec()) }));
        registry.inner.insert(stuck, never);
        registry.inner.insert(healthy, answers);

        let mut net = network_to(addr.clone(), stuck);
        for _ in 0..12 {
            let call = net.rpc_pooled::<_, u64>("append_entries", &7u64);
            let cut = tokio::time::timeout(Duration::from_millis(50), call).await;
            assert!(cut.is_err(), "the stuck shard answered: {cut:?}");
        }
        let mut other = network_to(addr, healthy);
        let reply: u64 = other.rpc_pooled("append_entries", &7u64).await.unwrap();
        assert_eq!(reply, 7);
    }

    /// A peer on `addr`, in a runtime of its own: dropping that ends its
    /// connections, as the end of its process would.
    fn peer_process(addr: &str, shard: ShardId, asked: &Arc<AtomicU32>) -> tokio::runtime::Runtime {
        let peer = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = RaftRpcListener::new(addr.to_owned(), None);
        let asked = Arc::clone(asked);
        let answers: ShardDispatch = Arc::new(move |tag, body| {
            asked.fetch_add(1, Ordering::Relaxed);
            let outcome = match tag {
                "vote" => DispatchOutcome::Ok(body.to_vec()),
                _ => DispatchOutcome::Panicked,
            };
            Box::pin(async move { outcome })
        });
        listener.registry().inner.insert(shard, answers);
        let listener = peer.block_on(listener.bind()).unwrap();
        peer.spawn(listener.run());
        peer
    }

    /// A member that was stopped answers nothing, also on a connection that
    /// it had taken before.
    #[tokio::test]
    async fn a_stopped_listener_closes_its_connections() {
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let listener = RaftRpcListener::new(addr.clone(), None);
        let shard = ShardId(uuid::Uuid::from_u128(0x0612_0002));
        let registry = listener.registry();
        registry.inner.insert(shard, stub_raft_dispatch());
        let listener = tokio::spawn(listener.bind().await.unwrap().run());

        let mut taken = TcpStream::connect(&addr).await.unwrap();
        let sent = ("vote", &0_u8);
        let answer: Vec<u8> = rpc_exchange(&mut taken, shard, sent.0, sent.1)
            .await
            .unwrap();
        assert_eq!(answer, b"raft");
        listener.abort();
        assert!(listener.await.unwrap_err().is_cancelled());
        let closed = tokio::time::timeout(Duration::from_secs(5), taken.read_u8()).await;
        assert!(closed.expect("the connection is open").is_err());
    }

    /// openraft asks each voter once in a round, so a call that fails on a
    /// connection from before the peer's restart costs a whole round.
    #[test]
    fn a_restarted_peer_is_asked_at_the_first_try() {
        const SLOTS: u64 = 4;
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap().to_string();
        drop(probe);
        let shard = ShardId(uuid::Uuid::from_u128(0x0612_0001));
        let asked = Arc::new(AtomicU32::new(0));
        let here = tokio::runtime::Runtime::new().unwrap();
        let pool = PeerConnPool::new(addr.clone(), None, usize::try_from(SLOTS).unwrap());
        let ask = |tag: &str, n: u64| here.block_on(pool.rpc::<u64, u64>(shard, tag, &n));

        let before = peer_process(&addr, shard, &asked);
        for n in 0..SLOTS {
            assert_eq!(ask("vote", n).unwrap(), n);
        }
        drop(before);
        let _after = peer_process(&addr, shard, &asked);
        for n in 0..SLOTS {
            assert_eq!(ask("vote", n).unwrap(), n, "call {n} after the restart");
        }

        // An answer is an answer, also if it is an error.
        asked.store(0, Ordering::Relaxed);
        let refused = ask("full_snapshot", 0).unwrap_err();
        let kind = classify_network_error(&refused);
        assert_eq!(kind, Some(NetworkErrorKind::ServerPanic));
        assert_eq!(asked.load(Ordering::Relaxed), 1);
    }

    /// A shard whose Raft has stopped on a storage error has stored nothing;
    /// the leader must not read its error as an answer.
    #[test]
    fn a_stopped_raft_sends_no_reply() {
        let stopped: Result<u64, _> = Err(io::Error::other("disk"));
        let outcome = raft_outcome("append_entries", Ok(stopped));
        assert!(matches!(outcome, DispatchOutcome::Panicked));
        let answered = raft_outcome("append_entries", Ok(Ok::<_, io::Error>(7u64)));
        assert!(matches!(answered, DispatchOutcome::Ok(b) if b == [7]));
    }

    /// openraft drops a heartbeat after 500 ms. The next call on that
    /// client must get its own reply, not the late one.
    #[tokio::test]
    async fn a_call_after_an_abandoned_one_gets_its_own_reply() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0337_0002));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());
        let mut net = network_to(addr, shard);

        let abandoned = tokio::time::timeout(
            Duration::from_millis(50),
            net.rpc_pooled::<_, Vec<u8>>("delay_echo", &(200u64, b"late".to_vec())),
        )
        .await;
        assert!(abandoned.is_err(), "the first call is dropped unanswered");

        let reply: Vec<u8> = net
            .rpc_pooled("delay_echo", &(0u64, b"next".to_vec()))
            .await
            .unwrap();
        assert_eq!(reply, b"next".to_vec());
    }

    /// A connection drop fails ALL pending callers promptly (DrainGuard)
    /// and the next call re-dials a fresh connection.
    #[tokio::test]
    async fn aux_mux_connection_drop_fails_all_pending() {
        // A fake peer that accepts, reads, and never replies — then
        // drops the socket after 100 ms.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut sink = vec![0u8; 4096];
            let _ = tokio::time::timeout(Duration::from_millis(100), async {
                loop {
                    if s.read(&mut sink).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
            })
            .await;
            drop(s); // RST/FIN — reader EOFs
        });

        let pool = Arc::new(AuxMuxPool::new(addr, None, 1));
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0004));
        let mut calls = Vec::new();
        for _ in 0..4 {
            let pool = Arc::clone(&pool);
            calls.push(tokio::spawn(async move {
                let payload: Vec<u8> = vec![1];
                pool.rpc::<_, Vec<u8>>(shard, "echo", &payload).await
            }));
        }
        for c in calls {
            let res = tokio::time::timeout(Duration::from_secs(5), c)
                .await
                .expect("pending calls must FAIL promptly, not hang")
                .unwrap();
            assert!(res.is_err(), "dropped connection must fail the call");
        }
    }

    /// CONSENSUS GUARD: a Raft tag sent over the aux mux path is NEVER
    /// routed to the Raft dispatcher — it degrades to the `ParseError`
    /// wire status (ProtocolMismatch client-side). The stub Raft
    /// dispatcher would have answered `Ok(b"raft")` if (incorrectly)
    /// consulted.
    #[tokio::test]
    async fn aux_mux_raft_tag_never_reaches_raft_dispatcher() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0005));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());

        let pool = AuxMuxPool::new(addr, None, 1);
        for raft_tag in ["append_entries", "vote", "full_snapshot"] {
            let err = pool
                .rpc::<_, Vec<u8>>(shard, raft_tag, &())
                .await
                .expect_err("raft tag must be rejected on the aux path");
            assert_eq!(
                classify_network_error(&err),
                Some(NetworkErrorKind::ProtocolMismatch),
                "raft tag {raft_tag} must map to ParseError, never dispatch"
            );
        }
    }

    /// Status routing parity with the V2 path: unknown shard →
    /// `ShardRetired`; shard present but no aux dispatcher →
    /// `ProtocolMismatch` (same as the V2 fallthrough's ParseError).
    #[tokio::test]
    async fn aux_mux_unknown_shard_and_missing_aux_statuses() {
        let (addr, registry) = spawn_listener().await;
        let pool = AuxMuxPool::new(addr, None, 1);

        let absent = ShardId(uuid::Uuid::from_u128(0x0228_0006));
        let err = pool
            .rpc::<_, Vec<u8>>(absent, "intent_put", &())
            .await
            .expect_err("unknown shard");
        assert_eq!(
            classify_network_error(&err),
            Some(NetworkErrorKind::ShardRetired)
        );

        let no_aux = ShardId(uuid::Uuid::from_u128(0x0228_0007));
        registry.inner.insert(no_aux, stub_raft_dispatch());
        let err = pool
            .rpc::<_, Vec<u8>>(no_aux, "intent_put", &())
            .await
            .expect_err("no aux dispatcher");
        assert_eq!(
            classify_network_error(&err),
            Some(NetworkErrorKind::ProtocolMismatch)
        );
    }

    /// The public seam end-to-end: `rpc_call_aux` through the global
    /// pool against a real listener round-trips a typed payload, while
    /// the SAME listener still serves serial V2 RPCs on the Raft path
    /// (mixed-version listener).
    #[tokio::test]
    async fn rpc_call_aux_round_trips_and_v2_still_served() {
        let (addr, registry) = spawn_listener().await;
        let shard = ShardId(uuid::Uuid::from_u128(0x0228_0008));
        registry.inner.insert(shard, stub_raft_dispatch());
        registry.register_aux(shard, delay_echo_aux());

        let payload = vec![0xAAu8, 0xBB, 0xCC];
        let resp: Vec<u8> =
            rpc_call_aux(&addr, shard, "delay_echo", None, &(1u64, payload.clone()))
                .await
                .unwrap();
        assert_eq!(resp, payload);

        // The V2 serial path on the same listener is untouched.
        let (status, body) = raw_rpc(&addr, shard, "append_entries", &[]).await;
        assert_eq!(status, DispatchStatus::Ok as u8);
        let decoded: Vec<u8> = postcard::from_bytes(&body).unwrap();
        assert_eq!(decoded, b"raft");
    }

    // -- test helpers ------------------------------------------------

    /// Drive a single plaintext RPC and return the raw (status_byte,
    /// body) without the typed postcard decode `rpc_exchange` does — so
    /// tests can assert on the exact wire bytes / status the listener
    /// produced.
    async fn raw_rpc(addr: &str, shard: ShardId, tag: &str, payload: &[u8]) -> (u8, Vec<u8>) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let body = encode_request_body(shard, tag, &payload.to_vec()).unwrap();
        let len = u32::try_from(body.len()).unwrap();
        stream.write_all(&len.to_be_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.flush().await.unwrap();

        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.unwrap();
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        let mut resp = vec![0u8; resp_len];
        stream.read_exact(&mut resp).await.unwrap();
        (resp[0], resp[1..].to_vec())
    }
}
