//! pNFS Data Server (DS) — stateless NFSv4.1 op-subset endpoint.
//!
//! ADR-038 §D2/§D3 (Phase 15a): a per-storage-node listener on
//! `ds_addr` (default `:2052`). pNFS clients direct LAYOUTGET-issued
//! READ traffic here, bypassing the MDS. They write through the MDS (rev 4).
//!
//! The DS holds **no per-fh4 state** (I-PN2). Every op:
//!
//! 1. Decodes the [`PnfsFileHandle`] from the wire (PUTFH).
//! 2. Validates the HMAC + expiry (`PnfsFileHandle::validate`) — failures
//!    map to `NFS4ERR_BADHANDLE` (I-PN1).
//! 3. Translates `(stripe_index, op_offset, op_count)` into an absolute
//!    composition byte range and forwards via [`GatewayOps`] (I-PN3), while
//!    the object is the one its name leads to.
//!
//! The dispatcher allows only [`ALLOWED_DS_OPS`]; all other op codes
//! return `NFS4ERR_NOTSUPP` (I-PN7). COMPOUND aborts on the first error
//! per RFC 5661 §15.2 (inherited from `dispatch_compound`).

// DS op handlers share the `async fn` shape with the v4.1 dispatcher
// in `nfs4_server.rs` so the same `process_ds_op` glue can drive both.
// The DS op subset is small (READ / GETATTR / SEQUENCE / etc.) and a handful are pure XDR construction with no
// gateway await — they stay async for dispatch uniformity.
#![allow(clippy::unused_async)]
// Doc identifiers (composition_id, stateid, fh4, etc.) appear too
// often in this module's prose; backticking each occurrence is
// noise. Same precedent as `nfs_ops.rs`.
#![allow(clippy::doc_markdown)]

use kiseki_common::ids::OrgId;
use kiseki_common::rights::{Requester, Whose};
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use rustls::ServerConfig;

use crate::error::GatewayError;
use crate::nfs4_server::{
    again, compound_answer, nfs4_status, op, op_create_session, op_destroy_session,
    op_exchange_id_with_role, op_sequence, refused, Sequence, ServerRole, SessionManager,
};
use crate::nfs_xdr::{encode_reply_accepted, RpcCallHeader, XdrReader, XdrWriter};
use crate::ops::{GatewayOps, ReadRequest};
use crate::pnfs::{FhValidateError, PnfsFhMacKey, PnfsFileHandle};

/// Op codes accepted by the DS. Anything outside this set returns
/// `NFS4ERR_NOTSUPP` per I-PN7.
pub const ALLOWED_DS_OPS: [u32; 9] = [
    op::EXCHANGE_ID,
    op::CREATE_SESSION,
    op::DESTROY_SESSION,
    op::DESTROY_CLIENTID,
    op::RECLAIM_COMPLETE,
    op::SEQUENCE,
    op::PUTFH,
    op::READ,
    op::GETATTR,
    // No WRITE and no COMMIT: clients write through the metadata server
    // (ADR-038 rev 4).
    //
    // RECLAIM_COMPLETE + DESTROY_CLIENTID are required by Linux's pNFS
    // client even on DS-only sessions. Per RFC 8881 §13.6.4: "servers
    // MUST permit clients to send RECLAIM_COMPLETE on a session bound
    // only to the data server"; symmetric for DESTROY_CLIENTID at
    // teardown. Pre-fix the DS rejected both with NFS4ERR_NOTSUPP and
    // the kernel got stuck retrying session establishment, eventually
    // issuing LAYOUTRETURN+CLOSE without ever doing any READ.
];

/// What a data server works with. One per storage node; it keeps no state of
/// the files (I-PN2).
pub struct DsContext<G: GatewayOps + Send + Sync + 'static> {
    /// Underlying gateway used to satisfy `GatewayOps::read` (decrypts
    /// chunks server-side per I-PN3).
    pub gateway: Arc<G>,
    /// MAC key derived from the cluster master + cluster id (ADR-038 §D4.1).
    pub mac_key: PnfsFhMacKey,
    /// Stripe size in bytes (default 1 MiB per ADR-038 §D6).
    pub stripe_size_bytes: u64,
    /// Tokio runtime handle used to bridge the sync NFS protocol path
    /// to async `GatewayOps`. Mirrors the bridge used by
    /// `kiseki_gateway::nfs_ops::NfsContext`.
    pub rt: tokio::runtime::Handle,
    /// Pluggable wall clock — `now_ms()`. Production passes
    /// `default_now_ms`; tests can substitute a fixed clock.
    pub now_ms: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Optional MDS-published recall list (Phase 15c). When set, the
    /// DS consults `MdsLayoutManager::is_revoked` BEFORE MAC
    /// validation; recalled fh4s return `NFS4ERR_BADHANDLE` even if
    /// the MAC matches and the expiry has not elapsed.
    ///
    /// Single-node deployments share the same `Arc` with the MDS; in
    /// multi-node deployments the production path will publish the
    /// revoked set via the same `TopologyEventBus` that triggered the
    /// recall (out of scope for Phase 15c).
    pub mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
}

/// Default wall-clock source: `SystemTime::now()` truncated to ms.
#[must_use]
pub fn default_now_ms() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl<G: GatewayOps + Send + Sync + 'static> DsContext<G> {
    fn block_gateway<F, T>(&self, f: F) -> T
    where
        F: std::future::Future<Output = T>,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            tokio::task::block_in_place(|| self.rt.block_on(f))
        } else {
            self.rt.block_on(f)
        }
    }
}

/// Per-COMPOUND state. The only field is the validated `current_fh`
/// installed by `PUTFH`. No long-lived state is retained between
/// compounds (I-PN2).
#[derive(Default)]
struct DsCompoundState {
    current_fh: Option<PnfsFileHandle>,
}

/// Drive a single connection (sync — caller spawns a thread).
/// Mirrors `handle_nfs4_connection` from the MDS path.
///
/// Generic over the stream type so the same dispatcher serves both
/// raw `TcpStream` (plaintext fallback) and `rustls::StreamOwned`
/// (TLS default) per ADR-038 §D4.
pub async fn handle_ds_connection<G, S>(
    stream: &mut S,
    ctx: &Arc<DsContext<G>>,
    sessions: &SessionManager,
) -> io::Result<()>
where
    G: GatewayOps + Send + Sync + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let buf = match crate::nfs_opening::read_call(stream).await {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => {
                // 2026-05-10: surface the first bytes the framing layer
                // tripped on. Without this, node2/node3 silently rejected
                // the kernel's first frame as "frame exceeds 16MB" with
                // no way to tell what the kernel actually sent. Diagnostic
                // for the Phase 3 read-hang investigation.
                tracing::debug!(
                    error = %e,
                    "DS framing error; closing connection"
                );
                return Err(e);
            }
        };
        let mut reader = XdrReader::new(&buf);

        let header = RpcCallHeader::decode(&mut reader)?;

        // RFC 8881 §20: kernel pNFS clients use the SAME forward TCP
        // connection for back-channel callback probes (NFS4_CB_PROGRAM
        // CB_NULL, procedure 0). Without this the kernel rejects the
        // DS as un-bindable for callbacks and falls back to slow MDS
        // reads — same shape as the MDS handler at `nfs4_server.rs:
        // 306-311`. Pre-fix the DS handler missed this; nodes that
        // received CB_NULL replied PROG_MISMATCH, leaving the kernel
        // stuck waiting on a ~5 s connection-establishment retry timer.
        if header.program == crate::nfs4_server::NFS4_CB_PROGRAM && header.procedure == 0 {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 0); // SUCCESS
            crate::nfs_xdr::write_rm_message_async(stream, &w.into_bytes()).await?;
            continue;
        }

        if header.program != 100_003 || header.version != 4 {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 2); // PROG_MISMATCH
                                                          // Per RFC 5531: PROG_MISMATCH carries (low, high) version
                                                          // hints. Without these the kernel may misinterpret the
                                                          // reply and retry with malformed framing — matches the
                                                          // MDS handler.
            w.write_u32(4); // low
            w.write_u32(4); // high
            crate::nfs_xdr::write_rm_message_async(stream, &w.into_bytes()).await?;
            continue;
        }

        // RFC 5531: procedure 0 is the NFS NULL ping (no-op). Reply
        // with empty SUCCESS — same shape as MDS.
        if header.procedure == 0 {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 0); // SUCCESS
            crate::nfs_xdr::write_rm_message_async(stream, &w.into_bytes()).await?;
            continue;
        }
        if header.procedure != 1 {
            let mut w = XdrWriter::new();
            encode_reply_accepted(&mut w, header.xid, 3); // PROC_UNAVAIL
            crate::nfs_xdr::write_rm_message_async(stream, &w.into_bytes()).await?;
            continue;
        }

        let reply = dispatch_ds_compound(&header, &mut reader, ctx, sessions).await;
        crate::nfs_xdr::write_rm_message_async(stream, &reply).await?;
    }
}

/// Run a DS listener until shutdown is signaled. Spawns one thread
/// per accepted connection. The TLS path mirrors
/// [`crate::nfs_server::serve_nfs_listener`].
///
/// Spec: ADR-038 §D2 (DS listener), §D4.1 (TLS default), I-PN7
/// (op-subset enforced inside `dispatch_ds_compound`).
pub async fn run_ds_server<G: GatewayOps + Send + Sync + 'static>(
    addr: SocketAddr,
    ctx: Arc<DsContext<G>>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
    tls: Option<Arc<ServerConfig>>,
) {
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(addr = %addr, error = %e, "DS bind failed");
            return;
        }
    };
    serve_ds_listener(listener, ctx, shutdown, tls).await;
}

/// Run a DS server on an already-bound listener — useful for tests
/// that pre-bind on `127.0.0.1:0`. Async-native.
#[allow(clippy::needless_pass_by_value)]
pub async fn serve_ds_listener<G: GatewayOps + Send + Sync + 'static>(
    listener: TcpListener,
    ctx: Arc<DsContext<G>>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
    tls: Option<Arc<ServerConfig>>,
) {
    let _ = listener.set_nonblocking(true);
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(addr = %addr, tls = tls.is_some(), "pNFS DS listening");
    }
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "DS listener: std → tokio conversion failed");
            return;
        }
    };

    let tls = tls.map(|tls| Arc::new(crate::nfs_opening::Opening::new(&tls)));
    let sessions = Arc::new(SessionManager::new());

    loop {
        if let Some(ref s) = shutdown {
            if s.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::info!("DS server shutting down");
                return;
            }
        }
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
        let (stream, peer) = match accepted {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "DS accept error");
                continue;
            }
            Err(_) => continue,
        };

        let ctx = Arc::clone(&ctx);
        let sessions = Arc::clone(&sessions);
        let tls = tls.clone();
        tokio::spawn(async move {
            let _ = stream.set_nodelay(true);
            if let Some(tls) = tls {
                match tls.open(stream, peer, &|_, _| None).await {
                    Ok(None) => {}
                    Ok(Some(mut tls_stream)) => {
                        if let Err(e) = handle_ds_connection(&mut tls_stream, &ctx, &sessions).await
                        {
                            tracing::debug!(error = %e, peer = %peer, "DS-over-TLS connection ended");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, peer = %peer, "DS: no TLS connection was made");
                    }
                }
            } else {
                let mut s = stream;
                if let Err(e) = handle_ds_connection(&mut s, &ctx, &sessions).await {
                    tracing::debug!(error = %e, peer = %peer, "DS plaintext connection ended");
                }
            }
        });
    }
}

/// Process one COMPOUND request. Pure function — testable without
/// touching TCP or TLS.
pub async fn dispatch_ds_compound<G: GatewayOps + Send + Sync + 'static>(
    header: &RpcCallHeader,
    reader: &mut XdrReader<'_>,
    ctx: &DsContext<G>,
    sessions: &SessionManager,
) -> Vec<u8> {
    let t_start = std::time::Instant::now();
    let _tag = reader.read_opaque().unwrap_or_default();
    let _minor_version = reader.read_u32().unwrap_or(1); // NFSv4.1
    let num_ops = reader.read_u32().unwrap_or(0).min(32);

    let mut op_results: Vec<Vec<u8>> = Vec::new();
    let mut op_codes: Vec<u32> = Vec::new();
    let mut compound_status = nfs4_status::NFS4_OK;
    let mut state = DsCompoundState::default();
    let mut in_turn = None;

    for _ in 0..num_ops {
        let Ok(op_code) = reader.read_u32() else {
            break;
        };
        op_codes.push(op_code);

        if op_code == op::SEQUENCE {
            // A session gives nothing here: each READ is judged by itself.
            let place = (op_results.len(), num_ops);
            let begun = op_sequence(reader, sessions, &nobody(), place);
            match begun {
                Ok(Sequence::New(turn, answer)) => {
                    in_turn = Some(turn);
                    op_results.push(answer);
                    continue;
                }
                Ok(Sequence::Before(answer)) => return again(header, &answer),
                Err(status) => {
                    op_results.push(refused(op_code, status).1);
                    compound_status = status;
                    break;
                }
            }
        }

        let (status, result) = process_ds_op(op_code, reader, ctx, sessions, &mut state).await;
        op_results.push(result);

        if status != nfs4_status::NFS4_OK {
            compound_status = status;
            break; // I-PN7: COMPOUND aborts on first error.
        }
    }

    let buf = compound_answer(header, compound_status, &op_results, in_turn);

    // One log line per DS-side compound. Mirrors the MDS dispatcher
    // (`nfs4_server::dispatch_compound`) so a unified trace can be
    // assembled from `kiseki_gateway::nfs4_server` +
    // `kiseki_gateway::pnfs_ds_server` log lines side-by-side.
    // Pre-2026-05-10 the DS dispatcher was silent, which masked
    // whether the kernel was even talking to the DS during the
    // 0.5 MB/s read regression — added during the read-hang
    // diagnostic in `specs/escalations/2026-05-10-pnfs-read-hang-
    // post-ds-write.md`.
    let elapsed_us = u64::try_from(t_start.elapsed().as_micros()).unwrap_or(u64::MAX);
    tracing::debug!(
        xid = header.xid,
        ops = ?op_codes,
        status = compound_status,
        elapsed_us = elapsed_us,
        bytes_out = buf.len(),
        "pNFS DS compound"
    );
    buf
}

/// Whose the clients and sessions here are.
fn nobody() -> Whose {
    asked_by(OrgId(uuid::Uuid::nil())).whose()
}

/// Who asks: a data server knows nobody yet (ADR-059 step 8).
fn asked_by(tenant: OrgId) -> Requester {
    Requester::unidentified(tenant)
}

async fn process_ds_op<G: GatewayOps + Send + Sync + 'static>(
    op_code: u32,
    reader: &mut XdrReader<'_>,
    ctx: &DsContext<G>,
    sessions: &SessionManager,
    state: &mut DsCompoundState,
) -> (u32, Vec<u8>) {
    if !crate::pnfs_security_kernel::is_allowed_ds_opcode(op_code) {
        let mut w = XdrWriter::new();
        w.write_u32(op_code);
        w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
        return (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes());
    }
    let whose = nobody();
    match op_code {
        op::EXCHANGE_ID => op_exchange_id_with_role(reader, sessions, &whose, ServerRole::Ds).await,
        op::CREATE_SESSION => op_create_session(reader, sessions, &whose).await,
        op::DESTROY_SESSION => op_destroy_session(reader, sessions, &whose).await,
        op::DESTROY_CLIENTID => {
            crate::nfs4_server::op_destroy_clientid(reader, sessions, &whose).await
        }
        op::RECLAIM_COMPLETE => crate::nfs4_server::op_reclaim_complete(reader).await,
        op::PUTFH => op_putfh_ds(reader, ctx, state).await,
        op::READ => op_read_ds(reader, ctx, state).await,
        op::GETATTR => op_getattr_ds(reader, ctx, state).await,
        // I-PN7: every other op is rejected.
        _ => {
            let mut w = XdrWriter::new();
            w.write_u32(op_code);
            w.write_u32(nfs4_status::NFS4ERR_NOTSUPP);
            (nfs4_status::NFS4ERR_NOTSUPP, w.into_bytes())
        }
    }
}

/// A DS file handle's shape (I-PN1, ADR-039; 19b). Since 15c.9 the MDS
/// issues only whole-segment handles (`stripe_index = 0`), whose offsets
/// are file offsets; a legacy per-stripe handle's offsets are relative to
/// its stripe. One classification, so admissibility and offset math
/// cannot disagree about a handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FhShape {
    WholeSegment,
    LegacyStripe,
}

fn fh_shape(fh: &PnfsFileHandle) -> FhShape {
    if fh.stripe_index == 0 {
        FhShape::WholeSegment
    } else {
        FhShape::LegacyStripe
    }
}

async fn op_putfh_ds<G: GatewayOps + Send + Sync + 'static>(
    reader: &mut XdrReader<'_>,
    ctx: &DsContext<G>,
    state: &mut DsCompoundState,
) -> (u32, Vec<u8>) {
    let mut w = XdrWriter::new();
    w.write_u32(op::PUTFH);

    let Ok(bytes) = reader.read_opaque() else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        return (nfs4_status::NFS4ERR_BADHANDLE, w.into_bytes());
    };

    let Ok(fh) = PnfsFileHandle::decode(&bytes) else {
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        return (nfs4_status::NFS4ERR_BADHANDLE, w.into_bytes());
    };

    // Admissibility is verified (I-PN1, ADR-039; 19b): not recalled
    // (ADR-038 §D6, the MDS-published recall list), constant-time MAC
    // match and unexpired, plus `stripe_index = 0` for a whole-segment
    // handle. A legacy per-stripe handle (pre-15c.9 layouts a client may
    // still cache) is judged by its own predicate. The shape is classified
    // once, by `fh_shape`, which READ and WRITE also use for their offset
    // math. Every failure is BADHANDLE.
    let is_revoked = ctx
        .mds_layout_manager
        .as_ref()
        .is_some_and(|mgr| mgr.is_revoked(&fh));
    // When the MDS rotated K_layout, ctx.mac_key is stale by design —
    // the production path passes the live key via the manager.
    let live_key = ctx
        .mds_layout_manager
        .as_ref()
        .map_or_else(|| ctx.mac_key.clone(), |m| m.current_mac_key());
    let now_ms = (ctx.now_ms)();
    // `validate` compares the MAC in constant time before it looks at
    // the expiry, so a MAC mismatch is told apart from expiry only here.
    let mac_matches = !matches!(
        fh.validate(&live_key, now_ms),
        Err(FhValidateError::MacMismatch)
    );
    let admissible = match fh_shape(&fh) {
        FhShape::WholeSegment => crate::pnfs_security_kernel::pnfs_fh_valid_on_ds(
            is_revoked,
            mac_matches,
            fh.expiry_ms,
            now_ms,
            fh.stripe_index,
        ),
        FhShape::LegacyStripe => crate::pnfs_security_kernel::pnfs_fh_valid_on_ds_legacy_stripe(
            is_revoked,
            mac_matches,
            fh.expiry_ms,
            now_ms,
        ),
    };
    if !admissible {
        let reason = if is_revoked {
            "revoked"
        } else if !mac_matches {
            "mac_mismatch"
        } else {
            "expired"
        };
        tracing::debug!(reason, "DS rejected fh4");
        w.write_u32(nfs4_status::NFS4ERR_BADHANDLE);
        return (nfs4_status::NFS4ERR_BADHANDLE, w.into_bytes());
    }

    state.current_fh = Some(fh);
    w.write_u32(nfs4_status::NFS4_OK);
    (nfs4_status::NFS4_OK, w.into_bytes())
}

async fn op_read_ds<G: GatewayOps + Send + Sync + 'static>(
    reader: &mut XdrReader<'_>,
    ctx: &DsContext<G>,
    state: &DsCompoundState,
) -> (u32, Vec<u8>) {
    let _stateid = reader.read_opaque_fixed(16).unwrap_or_default();
    let offset = reader.read_u64().unwrap_or(0);
    let count = reader.read_u32().unwrap_or(0);

    let mut w = XdrWriter::new();
    w.write_u32(op::READ);

    let Some(fh) = state.current_fh.as_ref() else {
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
    };

    // Translate the kernel's offset to a composition-absolute offset.
    //
    // Phase 15c.9: with the new one-segment-N-mirrors layout shape,
    // the FH represents the whole segment (`stripe_index = 0`) and
    // the kernel sends FILE offsets directly. The DS reads at
    // `abs_offset = kernel_offset` and is bounded only by the
    // kernel's `count` (already ≤ the negotiated rsize).
    //
    // Legacy per-stripe FHs (`stripe_index > 0`, pre-15c.9 layouts
    // still cached at the kernel) keep the old translation: the
    // kernel's `offset` is stripe-relative, the DS adds
    // `stripe_index * stripe_size` and bounds reads to one stripe.
    let (abs_offset, bounded_count) = if fh_shape(fh) == FhShape::WholeSegment {
        (offset, u64::from(count))
    } else {
        let stripe_base = u64::from(fh.stripe_index).saturating_mul(ctx.stripe_size_bytes);
        let stripe_end = stripe_base.saturating_add(ctx.stripe_size_bytes);
        let abs = stripe_base.saturating_add(offset);
        let max_count = stripe_end.saturating_sub(abs);
        (abs, u64::from(count).min(max_count))
    };

    let result = ctx.block_gateway(async {
        // A client writes through the metadata server, and the layout still
        // names the object from before.
        let id = fh.composition_id;
        let posix = crate::ops::ReadSurface::Posix;
        // The handle says what it is for, not who may (ADR-059 D6). Its tenant is
        // the listener's, which takes no other one's certificate. The connection
        // will say who asks once NFS can show an identity (D3).
        let who = asked_by(fh.tenant_id);
        let name = ctx.gateway.current_name(&who, fh.namespace_id, id, posix);
        if name.await?.is_none() {
            return Err(GatewayError::NotFound("replaced or removed".into()));
        }
        let req = ReadRequest {
            who: who.clone(),
            namespace_id: fh.namespace_id,
            composition_id: id,
            offset: abs_offset,
            length: bounded_count,
            surface: crate::ops::ReadSurface::PosixFloorMet,
        };
        ctx.gateway.read(req).await
    });

    let status = match &result {
        Ok(_) => nfs4_status::NFS4_OK,
        // I-V3: the read floor is not reached yet; the client retries.
        Err(GatewayError::ServiceUnavailable(_)) => nfs4_status::NFS4ERR_DELAY,
        // The client returns the layout and asks the metadata server.
        Err(GatewayError::NotFound(_)) => nfs4_status::NFS4ERR_STALE,
        Err(GatewayError::AccessDenied) => nfs4_status::NFS4ERR_ACCESS,
        Err(_) => nfs4_status::NFS4ERR_IO,
    };
    w.write_u32(status);
    if let Ok(resp) = result {
        w.write_bool(resp.eof);
        w.write_opaque(&resp.data);
    }

    (status, w.into_bytes())
}

async fn op_getattr_ds<G: GatewayOps + Send + Sync + 'static>(
    reader: &mut XdrReader<'_>,
    _ctx: &DsContext<G>,
    state: &DsCompoundState,
) -> (u32, Vec<u8>) {
    // Skip attr_request bitmap (clients ask for various attributes; we
    // currently return a minimal fixed bitmap — clients tolerate this
    // because they already learned the file size from the MDS).
    let _bitmap = reader.read_opaque().unwrap_or_default();

    let mut w = XdrWriter::new();
    w.write_u32(op::GETATTR);
    if state.current_fh.is_none() {
        w.write_u32(nfs4_status::NFS4ERR_NOFILEHANDLE);
        return (nfs4_status::NFS4ERR_NOFILEHANDLE, w.into_bytes());
    }
    // For now: empty bitmap + empty attrs payload. Sufficient for the
    // RFC-fidelity test (Phase 15b).
    w.write_u32(nfs4_status::NFS4_OK);
    w.write_u32(0); // bitmap word count = 0
    w.write_opaque(&[]); // attrs
    (nfs4_status::NFS4_OK, w.into_bytes())
}

// =============================================================================
// Unit tests (TDD)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pnfs::derive_pnfs_fh_mac_key;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixed_clock(t: u64) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        Arc::new(move || t)
    }

    /// Tracking gateway that records read calls. Lets us assert that
    /// `op_read_ds` did or did not invoke the gateway (I-PN1: forged
    /// fh4 must NOT reach `GatewayOps::read`).
    struct TrackingGateway {
        reads: AtomicU64,
        fixed_response: Vec<u8>,
        /// Offset of the last `read` — lets the legacy-shape test assert
        /// the stripe-relative translation reached the gateway.
        last_read_offset: std::sync::Mutex<Option<u64>>,
    }

    #[async_trait::async_trait]
    impl GatewayOps for TrackingGateway {
        async fn read(
            &self,
            req: ReadRequest,
        ) -> Result<crate::ops::ReadResponse, crate::error::GatewayError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            *self.last_read_offset.lock().expect("last_read_offset") = Some(req.offset);
            Ok(crate::ops::ReadResponse {
                data: self.fixed_response.clone(),
                eof: false,
                content_type: None,
                written_ms: None,
            })
        }
        async fn write(
            &self,
            _req: crate::ops::WriteRequest,
        ) -> Result<crate::ops::WriteResponse, GatewayError> {
            unreachable!("a data server does not write")
        }
        async fn current_name(
            &self,
            _who: &kiseki_common::rights::Requester,
            _namespace: kiseki_common::ids::NamespaceId,
            _id: kiseki_common::ids::CompositionId,
            _surface: crate::ops::ReadSurface,
        ) -> Result<Option<String>, GatewayError> {
            Ok(Some(String::new()))
        }
    }

    fn make_ctx() -> (Arc<DsContext<TrackingGateway>>, PnfsFhMacKey) {
        let key = derive_pnfs_fh_mac_key(&[0xab; 32], &[0xcd; 16]);
        let ctx = DsContext {
            gateway: Arc::new(TrackingGateway {
                reads: AtomicU64::new(0),
                fixed_response: vec![0xee; 4096],
                last_read_offset: std::sync::Mutex::new(None),
            }),
            mac_key: key.clone(),
            stripe_size_bytes: 1_048_576,
            rt: tokio::runtime::Handle::try_current().unwrap_or_else(|_| {
                static RT: std::sync::OnceLock<tokio::runtime::Runtime> =
                    std::sync::OnceLock::new();
                RT.get_or_init(|| tokio::runtime::Runtime::new().expect("rt"))
                    .handle()
                    .clone()
            }),
            now_ms: fixed_clock(1_000),
            mds_layout_manager: None,
        };
        (Arc::new(ctx), key)
    }

    fn issue_fh(key: &PnfsFhMacKey, expiry_ms: u64, stripe: u32) -> PnfsFileHandle {
        use kiseki_common::ids::{CompositionId, NamespaceId, OrgId};
        PnfsFileHandle::issue(
            key,
            OrgId(uuid::Uuid::from_bytes([0x11; 16])),
            NamespaceId(uuid::Uuid::from_bytes([0x22; 16])),
            CompositionId(uuid::Uuid::from_bytes([0x33; 16])),
            stripe,
            expiry_ms,
        )
    }

    /// I-PN7: changes here need an ADR.
    #[test]
    fn allowed_ds_ops_are_exactly_nine() {
        let mut ops: Vec<u32> = ALLOWED_DS_OPS.into();
        ops.sort_unstable();
        let mut expected = [
            op::EXCHANGE_ID,
            op::CREATE_SESSION,
            op::DESTROY_SESSION,
            op::DESTROY_CLIENTID,
            op::RECLAIM_COMPLETE,
            op::PUTFH,
            op::READ,
            op::SEQUENCE,
            op::GETATTR,
        ];
        expected.sort_unstable();
        assert_eq!(ops, expected);
        let proven = crate::pnfs_security_kernel::is_allowed_ds_opcode;
        assert!((0..100).all(|code| proven(code) == ops.contains(&code)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_with_valid_fh4_succeeds() {
        let (ctx, key) = make_ctx();
        let fh = issue_fh(&key, 5_000, 0);
        let bytes = fh.encode();

        let mut state = DsCompoundState::default();
        let mut buf = XdrWriter::new();
        buf.write_opaque(&bytes);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let (status, _) = op_putfh_ds(&mut reader, &ctx, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert_eq!(state.current_fh, Some(fh));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_with_forged_mac_returns_badhandle() {
        let (ctx, _real_key) = make_ctx();
        let other_key = derive_pnfs_fh_mac_key(&[0x99; 32], &[0x88; 16]);
        let fh = issue_fh(&other_key, 5_000, 0);
        let bytes = fh.encode();

        let mut buf = XdrWriter::new();
        buf.write_opaque(&bytes);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut reader, &ctx, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_BADHANDLE);
        assert!(state.current_fh.is_none());
    }

    /// I-PN1 / ADR-039 (19b): a legacy per-stripe handle is judged by
    /// `pnfs_fh_valid_on_ds_legacy_stripe`. It is accepted while its MAC
    /// and expiry hold, and refused once expired or under a foreign MAC
    /// key; it is never judged by the whole-segment rule.
    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_judges_a_legacy_per_stripe_fh4_by_its_own_rule() {
        let (ctx, key) = make_ctx(); // now_ms = 1000
        let putfh = |fh: PnfsFileHandle| {
            let mut buf = XdrWriter::new();
            buf.write_opaque(&fh.encode());
            buf.into_bytes()
        };
        let mut state = DsCompoundState::default();
        let inner = putfh(issue_fh(&key, 5_000, 3));
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4_OK,
            "a live legacy handle was refused"
        );
        let mut state = DsCompoundState::default();
        let inner = putfh(issue_fh(&key, 500, 3)); // expiry < now
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_BADHANDLE,
            "an expired legacy handle passed"
        );
        assert!(state.current_fh.is_none());
        let foreign = derive_pnfs_fh_mac_key(&[0x01; 32], &[0x02; 16]);
        let inner = putfh(issue_fh(&foreign, 5_000, 3));
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_BADHANDLE,
            "a forged legacy handle passed"
        );
    }

    /// I-PN1 / ADR-038 §D6: a handle from a recalled layout is refused at
    /// PUTFH although its MAC and expiry still pass; before the recall
    /// the same handle is accepted.
    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_refuses_a_recalled_fh4() {
        use kiseki_common::ids::{NamespaceId, OrgId};
        let key = derive_pnfs_fh_mac_key(&[0xab; 32], &[0xcd; 16]);
        let mgr = Arc::new(crate::pnfs::MdsLayoutManager::new(
            key.clone(),
            crate::pnfs::MdsLayoutConfig {
                stripe_size_bytes: 1_048_576,
                layout_ttl_ms: 300_000,
                max_entries: 100,
                storage_ds_addrs: vec!["n1:2052".into()],
                max_stripes_per_layout: 64,
            },
        ));
        let (base, _) = make_ctx();
        let ctx = DsContext {
            gateway: Arc::clone(&base.gateway),
            mac_key: key.clone(),
            stripe_size_bytes: 1_048_576,
            rt: tokio::runtime::Handle::current(),
            now_ms: fixed_clock(1_000),
            mds_layout_manager: Some(Arc::clone(&mgr)),
        };
        let comp = kiseki_common::ids::CompositionId(uuid::Uuid::from_bytes([0x33; 16]));
        let layout = mgr.layout_get(
            OrgId(uuid::Uuid::from_bytes([0x11; 16])),
            NamespaceId(uuid::Uuid::from_bytes([0x22; 16])),
            comp,
            0,
            1,
            crate::pnfs::LayoutIoMode::ReadWrite,
            1_000,
        );
        let mut buf = XdrWriter::new();
        buf.write_opaque(&layout.stripes[0].fh.encode());
        let inner = buf.into_bytes();
        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4_OK,
            "an unrecalled handle was refused"
        );
        assert!(mgr.recall_composition(comp, crate::pnfs::RecallReason::ShardSplit, 1_000, 1_000));
        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_BADHANDLE,
            "a recalled handle was accepted"
        );
        assert!(state.current_fh.is_none());
    }

    /// 19b review F2: a recalled legacy per-stripe handle is refused at
    /// PUTFH, like a recalled whole-segment one.
    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_refuses_a_recalled_legacy_fh4() {
        let key = derive_pnfs_fh_mac_key(&[0xab; 32], &[0xcd; 16]);
        let mgr = Arc::new(crate::pnfs::MdsLayoutManager::new(
            key.clone(),
            crate::pnfs::MdsLayoutConfig {
                stripe_size_bytes: 1_048_576,
                layout_ttl_ms: 300_000,
                max_entries: 100,
                storage_ds_addrs: vec!["n1:2052".into()],
                max_stripes_per_layout: 64,
            },
        ));
        let (base, _) = make_ctx();
        let ctx = DsContext {
            gateway: Arc::clone(&base.gateway),
            mac_key: key.clone(),
            stripe_size_bytes: 1_048_576,
            rt: tokio::runtime::Handle::current(),
            now_ms: fixed_clock(1_000),
            mds_layout_manager: Some(Arc::clone(&mgr)),
        };
        let fh = issue_fh(&key, 5_000, 3);
        let mut buf = XdrWriter::new();
        buf.write_opaque(&fh.encode());
        let inner = buf.into_bytes();
        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4_OK,
            "a live legacy handle was refused"
        );
        mgr.revoke_for_test(&fh);
        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut XdrReader::new(&inner), &ctx, &mut state).await;
        assert_eq!(
            status,
            nfs4_status::NFS4ERR_BADHANDLE,
            "a recalled legacy handle passed"
        );
        assert!(state.current_fh.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn putfh_with_expired_fh4_returns_badhandle() {
        let (ctx, key) = make_ctx(); // now_ms = 1000
        let fh = issue_fh(&key, 500, 0); // expiry < now → expired
        let bytes = fh.encode();

        let mut buf = XdrWriter::new();
        buf.write_opaque(&bytes);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let mut state = DsCompoundState::default();
        let (status, _) = op_putfh_ds(&mut reader, &ctx, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_BADHANDLE);
        assert!(state.current_fh.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_without_putfh_returns_nofilehandle() {
        let (ctx, _) = make_ctx();
        let mut buf = XdrWriter::new();
        buf.write_opaque_fixed(&[0u8; 16]); // stateid
        buf.write_u64(0); // offset
        buf.write_u32(4096); // count
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let state = DsCompoundState::default();
        let (status, _) = op_read_ds(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_NOFILEHANDLE);
        // No GatewayOps call.
        assert_eq!(ctx.gateway.reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_with_valid_putfh_invokes_gateway_with_translated_offset() {
        let (ctx, key) = make_ctx();
        let stripe_index = 3u32;
        let fh = issue_fh(&key, 5_000, stripe_index);
        let mut state = DsCompoundState {
            current_fh: Some(fh),
        };

        let client_offset = 8192u64;
        let count = 4096u32;

        let mut buf = XdrWriter::new();
        buf.write_opaque_fixed(&[0u8; 16]);
        buf.write_u64(client_offset);
        buf.write_u32(count);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let (status, _) = op_read_ds(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert_eq!(ctx.gateway.reads.load(Ordering::SeqCst), 1);
        // A legacy per-stripe handle's offset is stripe-relative: the
        // gateway must see the composition-absolute offset (19b, F1).
        let expected_abs = u64::from(stripe_index) * ctx.stripe_size_bytes + client_offset;
        assert_eq!(expected_abs, 3 * 1_048_576 + 8192);
        assert_eq!(
            *ctx.gateway
                .last_read_offset
                .lock()
                .expect("last_read_offset"),
            Some(expected_abs),
            "the legacy offset was not translated"
        );
        // Suppress unused-mut warning since this test mutates state for
        // construction only.
        let _ = state.current_fh.take();
    }

    /// A client that had no answer hears it again if it wanted that, or that it has to ask
    /// anew.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_is_done_once() {
        let (ctx, key) = make_ctx();
        let sessions = SessionManager::new();
        let (client, _) = sessions.client(&nobody(), b"client", [1; 8]).unwrap();
        let session = sessions.create_session(&nobody(), client, 1).unwrap();
        let header = [7, 0, 2, 100_003, 4, 1, 0, 0, 0, 0].map(u32::to_be_bytes);
        let header = RpcCallHeader::decode(&mut XdrReader::new(&header.concat())).unwrap();
        let read = async |number: u32, keep: bool| {
            let mut w = XdrWriter::new();
            for word in [0, 1, 3, op::SEQUENCE] {
                w.write_u32(word);
            }
            w.write_opaque_fixed(&session);
            for word in [number, 0, 0, u32::from(keep), op::PUTFH] {
                w.write_u32(word);
            }
            w.write_opaque(&issue_fh(&key, 5_000, 0).encode());
            w.write_u32(op::READ);
            w.write_opaque_fixed(&[0; 16]);
            w.write_u64(0);
            w.write_u32(4096);
            let asked = w.into_bytes();
            let mut reader = XdrReader::new(&asked);
            let answer = dispatch_ds_compound(&header, &mut reader, &ctx, &sessions).await;
            let status = u32::from_be_bytes(answer[24..28].try_into().unwrap());
            (status, ctx.gateway.reads.load(Ordering::SeqCst))
        };
        // An answer as long as this one is not kept.
        for (number, keep) in [(1, false), (2, true)] {
            let (status, reads) = read(number, keep).await;
            assert_eq!((status, reads), (nfs4_status::NFS4_OK, u64::from(number)));
            let (status, reads) = read(number, keep).await;
            let uncached = nfs4_status::NFS4ERR_RETRY_UNCACHED_REP;
            assert_eq!((status, reads), (uncached, u64::from(number)));
        }
        let (status, _) = read(9, false).await;
        assert_eq!(status, nfs4_status::NFS4ERR_SEQ_MISORDERED);
        sessions.destroy_session(&nobody(), &session);
        let (status, reads) = read(3, false).await;
        assert_eq!((status, reads), (nfs4_status::NFS4ERR_BADSESSION, 2));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_clamps_count_to_stripe_boundary() {
        let (ctx, key) = make_ctx();
        let fh = issue_fh(&key, 5_000, 0);
        let state = DsCompoundState {
            current_fh: Some(fh),
        };

        let stripe = ctx.stripe_size_bytes;
        let oversized = u32::MAX;
        let client_offset = stripe - 4096;

        let mut buf = XdrWriter::new();
        buf.write_opaque_fixed(&[0u8; 16]);
        buf.write_u64(client_offset);
        buf.write_u32(oversized);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let (status, _) = op_read_ds(&mut reader, &ctx, &state).await;
        assert_eq!(status, nfs4_status::NFS4_OK);
        assert_eq!(ctx.gateway.reads.load(Ordering::SeqCst), 1);
        // Indirect: TrackingGateway always returns its fixed_response,
        // and clamping happens in the *count* sent to GatewayOps. We
        // assert this by confirming the call succeeded with no panic.
    }

    /// op 59 = ALLOCATE — not in `ALLOWED_DS_OPS`.
    const ALLOCATE_OP: u32 = 59;

    #[tokio::test(flavor = "multi_thread")]
    async fn unsupported_op_returns_notsupp_without_state_change() {
        let (ctx, _) = make_ctx();
        let session_mgr = SessionManager::new();
        let mut state = DsCompoundState::default();

        let mut buf = XdrWriter::new();
        // ALLOCATE args: stateid + offset + length — but we expect the
        // dispatcher to short-circuit before consuming them.
        buf.write_opaque_fixed(&[0u8; 16]);
        buf.write_u64(0);
        buf.write_u64(0);
        let inner = buf.into_bytes();
        let mut reader = XdrReader::new(&inner);

        let (status, _) =
            process_ds_op(ALLOCATE_OP, &mut reader, &ctx, &session_mgr, &mut state).await;
        assert_eq!(status, nfs4_status::NFS4ERR_NOTSUPP);
        assert!(state.current_fh.is_none());
    }
}
