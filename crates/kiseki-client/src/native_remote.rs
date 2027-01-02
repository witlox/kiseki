//! Native-binding `GatewayOps` adapter — bridges `KisekiFuse` (and any
//! other `GatewayOps` consumer) to a running kiseki-server cluster
//! over the ADR-042 TCP-framed-postcard binding.
//!
//! Why a second `GatewayOps` impl alongside `RemoteHttpGateway`?
//!
//!   * `RemoteHttpGateway` rides the S3 listener (HTTP + reqwest +
//!     header-parsing tax). Single-node 64 KiB GET landed at ~7.6 k
//!     op/s on the perf harness.
//!   * The TCP-framed binding skips h2 / S3 framing entirely — the
//!     V3 wire format ships meta + bulk in one writev syscall and
//!     the server attaches bulk straight onto the typed request.
//!     Single-node 64 KiB GET measures ~70 k op/s on the same box.
//!   * FUSE is the canonical `GatewayOps` consumer; wiring it
//!     through this adapter pulls FUSE up to the native floor
//!     instead of paying the S3 transport tax twice (FUSE → HTTP
//!     → server-side S3 dispatch → in-process gateway).
//!
//! Limitations (deliberate, not future TODOs):
//!
//!   * Multipart methods all return `OperationNotSupported`. The
//!     native binding has no `upload_part` verb; only the S3
//!     listener accepts streaming uploads. FUSE does single-PUT
//!     writes so this isn't on the hot path.
//!   * Namespaces are made over S3 or by an operator, not here.

#![cfg(feature = "native")]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
use kiseki_common::rights::Requester;
use kiseki_gateway::error::GatewayError;
use kiseki_gateway::ops::{
    ByPin, GatewayOps, ListedObject, MadePin, ObjectAttributes, ObjectRef, ReadRequest,
    ReadResponse, TenantKeyState, WriteRequest, WriteResponse,
};

use kiseki_proto::native_contract::posix_errno::PosixErrno;
use kiseki_proto::native_contract::wire_tcp_framed::WireStatus;
use kiseki_proto::v1::native::{GetNfsPassRequest, GetNfsPassResponse};

use crate::native::{TcpFramedClient, TcpFramedClientError};
use crate::posix::{CallError, PosixServer, Trouble};
use crate::token_file::TokenFile;

mod pins;

/// Network-attached `GatewayOps` impl driving the ADR-042 TCP-framed
/// native binding. Holds a pool of independent connections so
/// concurrent FUSE / NFS / S3 callers fan out across server-side
/// reader tasks (one per connection on the server).
///
/// Cheap to clone: the `clients` Vec is `Arc<TcpFramedClient>` so
/// clones share the same connection pool. The round-robin counter
/// is also `Arc`-shared so all clones balance across the same set
/// of slots (no double-loading slot 0 by two clones starting fresh).
/// Lets callers (e.g. the FUSE perf driver) hold one instance for
/// direct `.await` calls AND hand a peer instance to a `KisekiFuse`
/// inode-table holder without duplicating the underlying TCP
/// connections.
pub struct NativeRemoteGateway {
    /// Round-robin pool. Each connection has its own server-side
    /// reader task; with N connections the server processes up to N
    /// in-flight requests in parallel. Pool size is taken from
    /// `KISEKI_NATIVE_GATEWAY_POOL` (default 16) at construction.
    slots: Arc<[Slot]>,
    /// Opens another connection to the same server.
    connect: Connect,
    /// Per-call selector — atomic so concurrent callers don't all
    /// hash to slot 0. `Arc`-wrapped so cheap clones share the
    /// counter.
    next: Arc<AtomicUsize>,
    /// Who this client says it is. Without it, nobody (ADR-059 D3).
    tokens: Option<Arc<TokenFile>>,
    /// The turn of the last token that was refused, so that each is told of
    /// once.
    refused: Arc<AtomicU64>,
    /// See [`PosixServer::trouble`].
    trouble: Arc<parking_lot::RwLock<Trouble>>,
}

type Connecting = std::pin::Pin<
    Box<dyn std::future::Future<Output = std::io::Result<Arc<TcpFramedClient>>> + Send>,
>;
type Connect = Arc<dyn Fn() -> Connecting + Send + Sync>;

/// One place in the pool. A connection that died is replaced by the next
/// call that draws it; `reconnect` lets one call do so at a time.
struct Slot {
    client: parking_lot::RwLock<Arc<TcpFramedClient>>,
    /// The one before it. Calls can still be under way there.
    before: parking_lot::Mutex<Weak<TcpFramedClient>>,
    reconnect: tokio::sync::Mutex<()>,
}

impl Clone for NativeRemoteGateway {
    fn clone(&self) -> Self {
        Self {
            slots: Arc::clone(&self.slots),
            connect: Arc::clone(&self.connect),
            next: Arc::clone(&self.next),
            tokens: self.tokens.clone(),
            refused: Arc::clone(&self.refused),
            trouble: Arc::clone(&self.trouble),
        }
    }
}

/// See [`NativeRemoteGateway::accepted`].
const ACCEPT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long to wait for a pass. The cluster records it before it gives it.
const PASS_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Default pool size when `KISEKI_NATIVE_GATEWAY_POOL` isn't set.
/// Matches the typical FUSE worker concurrency.
pub const DEFAULT_POOL_SIZE: usize = 16;

impl NativeRemoteGateway {
    /// Connect to a kiseki-server's TCP-framed listener at `addr`
    /// (e.g. `127.0.0.1:9300`). Establishes `pool` plaintext
    /// connections up-front; `pool` is clamped to a minimum of 1.
    ///
    /// For the perf harness and single-node smoke tests. A cluster that has
    /// TLS refuses it: [`Self::connect_tls`].
    ///
    /// # Errors
    ///
    /// Returns the underlying I/O error if any of the `pool` TCP
    /// connections fails — refusing to half-construct keeps the
    /// failure mode obvious (one connection error vs N "what is
    /// going on" connection errors at first call).
    pub async fn connect_plaintext(
        addr: impl tokio::net::ToSocketAddrs + Clone + Send + Sync + 'static,
        pool: usize,
    ) -> std::io::Result<Self> {
        let connect: Connect =
            Arc::new(move || Box::pin(TcpFramedClient::connect_plaintext(addr.clone())));
        Self::connect(connect, pool, None).await
    }

    /// As [`Self::connect_plaintext`], over TLS. The certificate has to be
    /// `tenant`'s, now and at each later connection. `addr` is `host:port`;
    /// the server's certificate has to name that host and be a storage node's.
    ///
    /// With `tokens` the requests are those of the identity they name, which
    /// is a secret as long as the token holds, so there is no such thing
    /// without TLS.
    ///
    /// # Errors
    /// As [`Self::connect_plaintext`]; also if a file cannot be used, or the
    /// server's certificate is not what it has to be.
    pub async fn connect_tls(
        addr: String,
        files: crate::tls_files::TlsFiles,
        tenant: OrgId,
        pool: usize,
        tokens: Option<Arc<TokenFile>>,
    ) -> std::io::Result<Self> {
        let files = crate::tls_files::Reader::new(files, tenant);
        let connect: Connect = Arc::new(move || {
            let (addr, files) = (addr.clone(), files.clone());
            Box::pin(async move {
                let name = crate::tls_files::server_name(&addr)?;
                let with = files.config().await?;
                let client = TcpFramedClient::connect_tls(addr, name, with.config).await?;
                client.renew_at(with.renew_at);
                Ok(client)
            })
        });
        Self::connect(connect, pool, tokens).await
    }

    /// Whether the server takes requests on these connections. With TLS the
    /// client is connected before the server has judged its certificate.
    ///
    /// What the answer says does not matter, except that whoever says who it is
    /// has to be believed; and none within ten seconds is no refusal: the
    /// server may be waiting for a key server that is down.
    ///
    /// # Errors
    /// The server closed the connection, or does not take the token.
    pub async fn accepted(&self, tenant: OrgId) -> std::io::Result<()> {
        let meta = Self::key_state_request(tenant);
        let client = self.pick().await.map_err(std::io::Error::other)?;
        let answer = client.call_ok("get_tenant_key_state", meta, Vec::new());
        match tokio::time::timeout(ACCEPT_WAIT, answer).await {
            Ok(Err(TcpFramedClientError::ServerError { status, reason }))
                if status == WireStatus::Unauthenticated && self.tokens.is_some() =>
            {
                let why = format!("the token is refused: {reason}");
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    why,
                ))
            }
            Ok(Ok(_) | Err(TcpFramedClientError::ServerError { .. })) | Err(_) => Ok(()),
            Ok(Err(e)) => Err(std::io::Error::other(format!("no answer: {e}"))),
        }
    }

    /// A pass for NFS, for the key `public` (a DER `SubjectPublicKeyInfo`) and for whom the
    /// token names (ADR-059 D3).
    ///
    /// # Errors
    /// Why there is none, for a person to read.
    pub async fn nfs_pass(
        &self,
        tenant: OrgId,
        public: Vec<u8>,
        seconds: Option<u64>,
    ) -> Result<GetNfsPassResponse, String> {
        let asked = GetNfsPassRequest {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant.0.to_string(),
            }),
            public_key: public,
            seconds,
        };
        let asked = postcard::to_allocvec(&asked).map_err(|e| e.to_string())?;
        let ask = async {
            let client = self.pick().await.map_err(|e| e.to_string())?;
            let answer = client.call_ok("get_nfs_pass", asked, Vec::new()).await;
            answer.map_err(|e| match e {
                TcpFramedClientError::ServerError { reason, .. } => reason,
                other => other.to_string(),
            })
        };
        let answer = tokio::time::timeout(PASS_WAIT, ask).await;
        let (given, _) = answer.map_err(|_| "the cluster does not answer")??;
        postcard::from_bytes(&given).map_err(|_| "the cluster's answer cannot be read".into())
    }

    fn key_state_request(tenant: OrgId) -> Vec<u8> {
        let req = kiseki_proto::v1::native::GetTenantKeyStateRequest {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant.0.to_string(),
            }),
        };
        postcard::to_allocvec(&req).expect("a text can be encoded")
    }

    async fn connect(
        connect: Connect,
        pool: usize,
        tokens: Option<Arc<TokenFile>>,
    ) -> std::io::Result<Self> {
        let pool = pool.max(1);
        let mut slots = Vec::with_capacity(pool);
        for _ in 0..pool {
            slots.push(Slot {
                client: parking_lot::RwLock::new(connect().await?),
                before: parking_lot::Mutex::default(),
                reconnect: tokio::sync::Mutex::new(()),
            });
        }
        Ok(Self {
            slots: slots.into(),
            connect,
            next: Arc::new(AtomicUsize::new(0)),
            tokens,
            refused: Arc::default(),
            trouble: Arc::default(),
        })
    }

    /// The next connection of the pool, on which the server knows who asks.
    async fn pick(&self) -> Result<Arc<TcpFramedClient>, GatewayError> {
        let client = self.connection().await?;
        if let Some(tokens) = &self.tokens {
            // The server only takes note of it, so one that is slow with this is gone.
            let shown = tokio::time::timeout(ACCEPT_WAIT, client.show(tokens)).await;
            let shown = shown.unwrap_or_else(|_| {
                client.give_up();
                Err(TcpFramedClientError::ConnectionClosed)
            });
            shown.map_err(|e| {
                GatewayError::ServiceUnavailable(format!("the token could not be shown: {e}"))
            })?;
        }
        Ok(client)
    }

    /// Says once for each token that the cluster refuses it. Until the file has
    /// another one, everything is refused.
    fn note_refusal(&self, status: WireStatus, reason: &str) {
        let Some(tokens) = &self.tokens else { return };
        let turn = tokens.turn();
        let refused = status == WireStatus::Unauthenticated;
        self.note(|now| &mut now.token, refused.then_some(reason));
        if status == WireStatus::Unauthenticated
            && self.refused.swap(turn, Ordering::Relaxed) != turn
        {
            tracing::error!(reason, ?tokens, "the cluster refuses this client's token");
        }
    }

    /// Keeps in mind what is wrong, or that it is not any more.
    fn note(&self, which: impl Fn(&mut Trouble) -> &mut Option<String>, wrong: Option<&str>) {
        if wrong.is_none() && *self.trouble.read() == Trouble::default() {
            return;
        }
        *which(&mut self.trouble.write()) = wrong.map(str::to_owned);
    }

    /// The next connection of the pool, opened anew if it has died or its
    /// certificate is about to expire.
    async fn connection(&self) -> Result<Arc<TcpFramedClient>, GatewayError> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.slots.len();
        let slot = &self.slots[idx];
        let usable = || {
            Some(Arc::clone(&slot.client.read())).filter(|c| c.is_usable() && !c.is_to_be_renewed())
        };
        if let Some(c) = usable() {
            return Ok(c);
        }
        let _one = slot.reconnect.lock().await;
        if let Some(c) = usable() {
            return Ok(c);
        }
        let old = Arc::clone(&slot.client.read());
        let made = (self.connect)().await;
        let wrong = made.as_ref().err().map(ToString::to_string);
        self.note(|now| &mut now.connection, wrong.as_deref());
        let c = match made {
            Ok(c) => c,
            // The files may be half replaced. Until its certificate expires it will do.
            Err(_) if old.is_usable() => return Ok(old),
            Err(e) => {
                let why = format!("native reconnect: {e}");
                return Err(GatewayError::ServiceUnavailable(why));
            }
        };
        // First, so that a wipe finds it in one place or in the other.
        *slot.before.lock() = Arc::downgrade(&old);
        *slot.client.write() = Arc::clone(&c);
        Ok(c)
    }

    /// The tcp-framed verb for a write on `surface`. A POSIX write (FUSE)
    /// uses `put_object_posix`, which the server never fast-acks; the
    /// surface rides on the verb name because the postcard wire has no room
    /// for a new field (I-V3, the FUSE escalation). An older server answers
    /// "unknown verb", surfaced as an error, never a silent object write.
    fn put_verb(surface: kiseki_gateway::ops::WriteSurface) -> &'static str {
        if surface.is_async_ack_eligible() {
            "put_object"
        } else {
            "put_object_posix"
        }
    }

    /// The tcp-framed verb for a read on `surface`: a POSIX read uses
    /// `get_object_posix`, which meets the POSIX read floor first.
    fn get_verb(surface: kiseki_gateway::ops::ReadSurface) -> &'static str {
        match surface {
            kiseki_gateway::ops::ReadSurface::Posix => "get_object_posix",
            _ => "get_object",
        }
    }

    fn ctrl(tenant: OrgId) -> kiseki_proto::v1::native::ControlFields {
        kiseki_proto::v1::native::ControlFields {
            tenant_id: Some(kiseki_proto::v1::OrgId {
                value: tenant.0.to_string(),
            }),
            // Per-call idempotency key so retries don't double-PUT.
            // FUSE today doesn't retry at this layer, but the server
            // still records the key for replay protection.
            idempotency_key: uuid::Uuid::new_v4().as_bytes().to_vec(),
            workflow_ref: String::new(),
            cache_hint: None,
            conditional: None,
        }
    }
}

fn map_native_err(verb: &'static str, e: &TcpFramedClientError) -> GatewayError {
    let text = format!("native {verb}: {e}");
    match e {
        // I-T2: nothing was done, and it can be asked again.
        TcpFramedClientError::ServerError { reason, .. }
            if reason == PosixErrno::TooMany.as_str() =>
        {
            GatewayError::ServiceUnavailable(text)
        }
        _ => GatewayError::ProtocolError(text),
    }
}

#[async_trait::async_trait]
impl crate::object_reader::Answers for NativeRemoteGateway {
    async fn answer(
        &self,
        verb: &'static str,
        asked: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), TcpFramedClientError> {
        let client = self.pick().await;
        let client = client.map_err(|why| std::io::Error::other(why.to_string()))?;
        client.call_ok(verb, asked, Vec::new()).await
    }
}

/// A change that its caller stopped waiting for must not reach the server any
/// more, if it has not yet: the program was told that it failed, and what it
/// does next goes out on another connection.
const CHANGES: [&str; 9] = [
    "create",
    "mkdir",
    "rename_within_shard",
    "rmdir",
    "set_file_rights",
    "setattr",
    "symlink",
    "unlink",
    "write",
];

/// See [`CHANGES`].
struct GiveUp<'a>(&'a TcpFramedClient, bool);

impl Drop for GiveUp<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.give_up();
        }
    }
}

/// A mount's requests go out as they are.
#[async_trait::async_trait]
impl PosixServer for NativeRemoteGateway {
    async fn call(
        &self,
        verb: &'static str,
        meta: Vec<u8>,
        bulk: Vec<u8>,
    ) -> Result<(Vec<u8>, Vec<u8>), CallError> {
        let client = self.pick().await.map_err(|_| CallError::NotSent)?;
        let given_up = GiveUp(&client, CHANGES.contains(&verb));
        let answer = client.call_ok(verb, meta, bulk).await;
        std::mem::forget(given_up);
        if answer.is_ok() {
            self.note(|now| &mut now.token, None);
        }
        answer.map_err(|e| match e {
            TcpFramedClientError::ServerError { status, reason } => {
                self.note_refusal(status, &reason);
                CallError::refused(status, &reason)
            }
            TcpFramedClientError::NotSent => CallError::NotSent,
            _ => CallError::NoAnswer,
        })
    }

    async fn tenant_key_state(&self, tenant: OrgId) -> Result<TenantKeyState, GatewayError> {
        GatewayOps::tenant_key_state(self, &Requester::unidentified(tenant)).await
    }

    fn trouble(&self) -> Trouble {
        let mut trouble = self.trouble.read().clone();
        let newer = self.tokens.as_ref().and_then(|tokens| tokens.wrong());
        if let (Some(why), Some(newer)) = (&mut trouble.token, newer) {
            why.push_str("; and no other could be read: ");
            why.push_str(&newer);
        }
        trouble
    }

    fn let_go(&self) {
        for slot in self.slots.iter() {
            slot.client.read().give_up();
            if let Some(before) = slot.before.lock().upgrade() {
                before.give_up();
            }
        }
    }
}

#[async_trait::async_trait]
impl GatewayOps for NativeRemoteGateway {
    async fn read(&self, req: ReadRequest) -> Result<ReadResponse, GatewayError> {
        // V3 GET: meta carries the typed request; bulk rides back as
        // the object data with no postcard pass.
        let proto_req = kiseki_proto::v1::native::GetObjectRequest {
            control: Some(Self::ctrl(req.who.tenant())),
            namespace_id: Some(kiseki_proto::v1::NamespaceId {
                value: req.namespace_id.0.to_string(),
            }),
            range_start: req.offset,
            // range_end == 0 means "to EOF" per the server contract.
            // Translate `length == u64::MAX` (FUSE's "whole object"
            // sentinel) the same way.
            range_end: if req.length == u64::MAX {
                0
            } else {
                req.offset.saturating_add(req.length)
            },
            key: Some(
                kiseki_proto::v1::native::get_object_request::Key::CompositionId(
                    kiseki_proto::v1::CompositionId {
                        value: req.composition_id.0.to_string(),
                    },
                ),
            ),
        };
        let req_meta = postcard::to_allocvec(&proto_req)
            .map_err(|e| GatewayError::ProtocolError(format!("native read encode: {e}")))?;
        let (resp_meta, resp_bulk) = self
            .pick()
            .await?
            .call_ok(Self::get_verb(req.surface), req_meta, Vec::new())
            .await
            .map_err(|e| map_native_err("get_object", &e))?;
        let resp: kiseki_proto::v1::native::GetObjectResponse = postcard::from_bytes(&resp_meta)
            .map_err(|e| GatewayError::ProtocolError(format!("native read decode: {e}")))?;
        // EOF inference matches RemoteHttpGateway: if the server
        // returned fewer bytes than requested, EOF.
        let eof = req.length == u64::MAX
            || u64::try_from(resp_bulk.len()).unwrap_or(u64::MAX) < req.length;
        let content_type = if resp.content_type.is_empty() {
            None
        } else {
            Some(resp.content_type)
        };
        Ok(ReadResponse {
            data: resp_bulk,
            eof,
            content_type,
            written_ms: None,
        })
    }

    async fn write(&self, req: WriteRequest) -> Result<WriteResponse, GatewayError> {
        // V3 PUT: meta carries the typed request with `data` empty;
        // the actual payload rides as bulk.
        let bytes_written = req.data.len() as u64;
        let verb = Self::put_verb(req.surface);
        // The server stores nothing without a name.
        let name = req.name.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let proto_req = kiseki_proto::v1::native::PutObjectRequest {
            control: Some(Self::ctrl(req.who.tenant())),
            namespace_id: Some(kiseki_proto::v1::NamespaceId {
                value: req.namespace_id.0.to_string(),
            }),
            name,
            data: Vec::new(),
        };
        let req_meta = postcard::to_allocvec(&proto_req)
            .map_err(|e| GatewayError::ProtocolError(format!("native write encode: {e}")))?;
        let (resp_meta, _resp_bulk) = self
            .pick()
            .await?
            .call_ok(verb, req_meta, req.data)
            .await
            .map_err(|e| map_native_err(verb, &e))?;
        let resp: kiseki_proto::v1::native::PutObjectResponse = postcard::from_bytes(&resp_meta)
            .map_err(|e| GatewayError::ProtocolError(format!("native write decode: {e}")))?;
        let comp = resp.composition_id.ok_or_else(|| {
            GatewayError::ProtocolError("native write: missing composition_id".into())
        })?;
        let composition_id = uuid::Uuid::parse_str(&comp.value)
            .map(CompositionId)
            .map_err(|_| {
                GatewayError::ProtocolError(format!(
                    "native write: composition_id is not a UUID: {}",
                    comp.value
                ))
            })?;
        Ok(WriteResponse {
            composition_id,
            bytes_written,
        })
    }

    async fn delete(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        composition_id: CompositionId,
    ) -> Result<(), GatewayError> {
        let tenant_id = who.tenant();
        let proto_req = kiseki_proto::v1::native::DeleteObjectRequest {
            control: Some(Self::ctrl(tenant_id)),
            namespace_id: Some(kiseki_proto::v1::NamespaceId {
                value: namespace_id.0.to_string(),
            }),
            composition_id: Some(kiseki_proto::v1::CompositionId {
                value: composition_id.0.to_string(),
            }),
        };
        let req_meta = postcard::to_allocvec(&proto_req)
            .map_err(|e| GatewayError::ProtocolError(format!("native delete encode: {e}")))?;
        let _ = self
            .pick()
            .await?
            .call_ok("delete_object", req_meta, Vec::new())
            .await
            .map_err(|e| map_native_err("delete_object", &e))?;
        Ok(())
    }

    async fn tenant_key_state(&self, who: &Requester) -> Result<TenantKeyState, GatewayError> {
        use kiseki_proto::v1::native as np;
        const VERB: &str = "get_tenant_key_state";
        let bad = |e: String| GatewayError::ProtocolError(format!("native {VERB}: {e}"));
        let meta = Self::key_state_request(who.tenant());
        let (meta, _) = self
            .pick()
            .await?
            .call_ok(VERB, meta, Vec::new())
            .await
            .map_err(|e| map_native_err(VERB, &e))?;
        let resp: np::GetTenantKeyStateResponse =
            postcard::from_bytes(&meta).map_err(|e| bad(e.to_string()))?;
        match resp.state() {
            np::TenantKeyState::Healthy => Ok(TenantKeyState::Healthy {
                age: std::time::Duration::from_millis(resp.age_ms),
            }),
            np::TenantKeyState::Destroyed => Ok(TenantKeyState::Destroyed),
            np::TenantKeyState::Unspecified => Err(bad("no state in the answer".into())),
        }
    }

    async fn make_pin(
        &self,
        who: &Requester,
        namespace_id: NamespaceId,
        ttl_ms: Option<u64>,
    ) -> Result<MadePin, GatewayError> {
        self.pin_made(who.tenant(), namespace_id, ttl_ms).await
    }

    async fn release_pin(&self, who: &Requester, by: ByPin) -> Result<(), GatewayError> {
        self.pin_released(who.tenant(), by).await
    }

    async fn read_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
        part: (u64, u64),
    ) -> Result<(CompositionId, ReadResponse), GatewayError> {
        self.got_by_pin(who.tenant(), by, which, part).await
    }

    async fn attributes_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        which: ObjectRef<'_>,
    ) -> Result<(CompositionId, ObjectAttributes), GatewayError> {
        self.told_by_pin(who.tenant(), by, which).await
    }

    async fn list_pinned(
        &self,
        who: &Requester,
        by: ByPin,
        prefix: &str,
    ) -> Result<Vec<ListedObject>, GatewayError> {
        self.listed_by_pin(who.tenant(), by, prefix).await
    }
}

#[cfg(test)]
mod surface_verb_tests {
    use super::NativeRemoteGateway;
    use kiseki_gateway::ops::{ReadSurface, WriteSurface};

    /// I-V3 (FUSE escalation): the POSIX surfaces travel as the `_posix`
    /// verbs, which the server never fast-acks and floors; the object
    /// surfaces keep the object verbs.
    #[test]
    fn posix_surfaces_use_the_posix_verbs() {
        assert_eq!(
            NativeRemoteGateway::put_verb(WriteSurface::Fuse),
            "put_object_posix"
        );
        assert_eq!(
            NativeRemoteGateway::put_verb(WriteSurface::Native),
            "put_object"
        );
        assert_eq!(
            NativeRemoteGateway::put_verb(WriteSurface::S3),
            "put_object"
        );
        assert_eq!(
            NativeRemoteGateway::get_verb(ReadSurface::Posix),
            "get_object_posix"
        );
        assert_eq!(
            NativeRemoteGateway::get_verb(ReadSurface::Object),
            "get_object"
        );
    }
}

#[cfg(test)]
mod pool_tests {
    use super::*;

    /// The server restarts: the pool opens a new connection to it.
    #[tokio::test]
    async fn a_dead_connection_is_replaced() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let gw = NativeRemoteGateway::connect_plaintext(addr, 1)
            .await
            .unwrap();
        let (first, _) = server.accept().await.unwrap();
        let before = gw.pick().await.unwrap();
        assert!(Arc::ptr_eq(&before, &gw.pick().await.unwrap()));
        drop(first);
        while before.is_usable() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let after = gw.pick().await.unwrap();
        assert!(after.is_usable());
        assert!(!Arc::ptr_eq(&before, &after));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    /// `I-T2`: a program can tell that it may ask again.
    #[test]
    fn too_many_in_a_second_is_no_error_of_the_protocol() {
        for (why, again) in [("ETOOMANY", true), ("EIO", false)] {
            let e = TcpFramedClientError::ServerError {
                status: WireStatus::Unavailable,
                reason: why.to_owned(),
            };
            let e = map_native_err("put_object", &e);
            assert_eq!(matches!(e, GatewayError::ServiceUnavailable(_)), again);
        }
    }

    /// The program was told that its write failed. The bytes must not come
    /// later, over what it has written since: what the kernel still has to
    /// send goes with the connection. A question may stay on its way.
    #[tokio::test]
    async fn a_change_that_is_given_up_is_not_sent_any_more() {
        for (verb, closes) in [("write", true), ("unlink", true), ("getattr", false)] {
            let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = server.local_addr().unwrap();
            let accepted = tokio::spawn(async move { server.accept().await.unwrap().0 });
            let client = NativeRemoteGateway::connect_plaintext(addr, 1)
                .await
                .unwrap();
            let mut there = accepted.await.unwrap();
            let call = PosixServer::call(&client, verb, vec![1; 10], Vec::new());
            let given_up = tokio::time::timeout(std::time::Duration::from_millis(100), call).await;
            assert!(given_up.is_err());
            let mut got = Vec::new();
            let end = there.read_to_end(&mut got);
            let end = tokio::time::timeout(std::time::Duration::from_millis(500), end).await;
            assert_eq!(end.is_ok(), closes, "{verb}");
        }
    }

    /// The server took the connection and says nothing any more. Whoever waits for its
    /// token to be shown there is told, and the next one has another connection.
    #[tokio::test]
    async fn a_server_that_does_not_take_the_token_is_given_up() {
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let connect: Connect = Arc::new(move || Box::pin(TcpFramedClient::connect_plaintext(addr)));
        let tokens = crate::token_file::tests::held(&crate::token_file::tests::of("alice", "one"));
        let client = NativeRemoteGateway::connect(connect, 1, Some(Arc::new(tokens)));
        let client = client.await.unwrap();
        let _there = server.accept().await.unwrap();
        let was = client.connection().await.unwrap();
        tokio::time::pause();
        let told = tokio::time::timeout(2 * ACCEPT_WAIT, client.pick()).await;
        assert!(matches!(told, Ok(Err(GatewayError::ServiceUnavailable(_)))));
        assert!(!was.is_usable());
        assert!(!Arc::ptr_eq(&was, &client.connection().await.unwrap()));
    }

    /// Whoever runs the mount learns why it refuses everything, once for each token.
    #[tokio::test]
    async fn a_refused_token_is_said_once() {
        #[derive(Clone, Default)]
        struct Said(Arc<parking_lot::Mutex<Vec<u8>>>);
        impl std::io::Write for Said {
            fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
                self.0.lock().extend_from_slice(line);
                Ok(line.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let connect: Connect = Arc::new(move || Box::pin(TcpFramedClient::connect_plaintext(addr)));
        let text = crate::token_file::tests::of("alice", "one");
        let tokens = Arc::new(crate::token_file::tests::held(&text));
        let client = NativeRemoteGateway::connect(connect, 1, Some(Arc::clone(&tokens)));
        let client = client.await.unwrap();

        let said = Said::default();
        let into = said.clone();
        let log = tracing_subscriber::fmt().with_writer(move || into.clone());
        let _log = tracing::subscriber::set_default(log.finish());
        let lines = || {
            let said = String::from_utf8(said.0.lock().clone()).unwrap();
            assert!(!said.contains(&text) && !said.contains("alice"), "{said}");
            said.matches("it has expired").count()
        };
        client.note_refusal(WireStatus::PermissionDenied, "it has expired");
        assert_eq!(lines(), 0, "that is not about the token");
        client.note_refusal(WireStatus::Unauthenticated, "it has expired");
        client.note_refusal(WireStatus::Unauthenticated, "it has expired");
        assert_eq!(lines(), 1);
        // A library has no log, and says it with the error.
        assert_eq!(client.trouble().token.as_deref(), Some("it has expired"));
        client.note_refusal(WireStatus::PermissionDenied, "not theirs");
        assert_eq!(client.trouble(), Trouble::default());
        tokens.becomes(&crate::token_file::tests::of("alice", "two"), 2);
        client.note_refusal(WireStatus::Unauthenticated, "it has expired");
        assert_eq!(lines(), 2);
    }
}
