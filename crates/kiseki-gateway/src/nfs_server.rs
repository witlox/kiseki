//! NFS TCP server — listens on port 2049, routes to NFSv3 or NFSv4.2.
//!
//! Both versions share the same port. The ONC RPC version field in
//! the first call determines which dispatcher handles the connection.
//! NFSv3 = version 3, NFSv4.x = version 4.

use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;

use kiseki_common::ids::{NamespaceId, OrgId};
use kiseki_common::rights::Requester;

use crate::nfs::NfsGateway;
use crate::nfs3_server::handle_nfs3_first_message;
use crate::nfs4_server::handle_nfs4_first_compound;
use crate::nfs_connection::{Caller, Door, Service};
use crate::nfs_ops::{NfsContext, NfsShared};
use crate::nfs_pass::NfsTls;
use crate::nfs_xdr::RpcCallHeader;
use crate::ops::GatewayOps;

/// RFC 9289 §4.2 — recommended keep-alive cadence on a long-lived
/// NFS-over-TLS session. The 60-second interval is the upper bound
/// before NAT/firewall idle-timeouts can sever the TLS session in
/// typical deployments.
///
/// Currently informational; the post-`bd56236` async-native server
/// stack relies on tokio's read/write timeouts rather than
/// kernel-level `SO_KEEPALIVE`. Kept as a documented constant so a
/// future re-introduction matches the RFC cadence.
pub const RFC9289_KEEPALIVE_INTERVAL_SECS: u64 = 60;

/// Start the NFS TCP server supporting both NFSv3 and NFSv4.2.
///
/// Spawns a thread per connection. The first RPC call determines the
/// version for that connection.
pub async fn run_nfs_server<G: GatewayOps + Send + Sync + 'static>(
    addr: SocketAddr,
    gateway: NfsGateway<G>,
    tenant_id: OrgId,
    namespace_id: NamespaceId,
) {
    run_nfs_server_with_peers(addr, gateway, tenant_id, namespace_id, Vec::new()).await;
}

/// Start the NFS server with pNFS storage node addresses for layout delegation.
pub async fn run_nfs_server_with_peers<G: GatewayOps + Send + Sync + 'static>(
    addr: SocketAddr,
    gateway: NfsGateway<G>,
    tenant_id: OrgId,
    namespace_id: NamespaceId,
    storage_nodes: Vec<String>,
) {
    let listener = TcpListener::bind(addr).unwrap_or_else(|e| {
        tracing::error!(addr = %addr, error = %e, "NFS bind failed");
        std::process::exit(1);
    });
    serve_nfs_listener(
        listener,
        gateway,
        tenant_id,
        namespace_id,
        storage_nodes,
        None,
        None,
    )
    .await;
}

/// Run the NFS server on an already-bound listener with an optional
/// shutdown signal. Tests can pre-bind on `127.0.0.1:0` and pass the
/// listener directly (avoiding a bind→drop→rebind race). Production
/// callers should use [`run_nfs_server`] which binds for them.
///
/// When `shutdown` is `Some` and the flag flips to `true`, the accept
/// loop exits after the current iteration; in-flight per-connection
/// threads are detached and exit on their own.
///
/// The `tls` parameter wires NFS-over-TLS (RFC 9289 / ADR-038 §D4.1).
/// When `Some`, every accepted `TcpStream` is wrapped in
/// `rustls::StreamOwned` before being handed to the per-connection
/// handler. When `None`, plaintext TCP is used (only allowed under
/// the audited `[security].allow_plaintext_nfs` fallback per
/// ADR-038 §D4.2).
#[allow(clippy::needless_pass_by_value)]
pub async fn serve_nfs_listener<G: GatewayOps + Send + Sync + 'static>(
    listener: TcpListener,
    gateway: NfsGateway<G>,
    tenant_id: OrgId,
    namespace_id: NamespaceId,
    storage_nodes: Vec<String>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
    tls: Option<NfsTls>,
) {
    serve_nfs_listener_with_mgr(
        listener,
        gateway,
        tenant_id,
        namespace_id,
        storage_nodes,
        None,
        shutdown,
        tls,
    )
    .await;
}

/// How often an idle server checks that what it holds in memory may stay.
const NAME_KEY_CHECK: std::time::Duration = std::time::Duration::from_secs(60);

/// I-L7: every request checks the tenant's key before it uses the names and
/// the data that this server holds in memory. With no requests, this check removes them
/// after a crypto-shred. It also stores what was written long ago.
pub(crate) async fn end_names_with_their_keys<G: GatewayOps>(ctx: std::sync::Weak<NfsShared<G>>) {
    loop {
        tokio::time::sleep(NAME_KEY_CHECK).await;
        let Some(ctx) = ctx.upgrade() else { return };
        ctx.end_what_is_not_known();
        if ctx.holds_clear_text() {
            // A missing key is not a shred: what is held stays.
            let _ = ctx.names_readable().await;
            ctx.store_old(NAME_KEY_CHECK).await;
        }
    }
}

/// Store what clients wrote when the node's memory for that is full.
async fn make_room<G: GatewayOps>(ctx: std::sync::Weak<NfsShared<G>>) {
    /// Before the same files are tried again.
    const PAUSE: std::time::Duration = std::time::Duration::from_millis(50);
    while let Some(here) = ctx.upgrade() {
        let (memory, tenant) = (Arc::clone(here.memory()), here.tenant_id);
        drop(here);
        let wanted = memory.wanted_from(tenant);
        if tokio::time::timeout(NAME_KEY_CHECK, wanted).await.is_err() {
            continue; // Is the server still there?
        }
        if let Some(here) = ctx.upgrade() {
            here.make_room().await;
        }
        tokio::time::sleep(PAUSE).await;
    }
}

/// Run both for `ctx` for as long as it is there.
pub(crate) fn watch<G: GatewayOps + Send + Sync + 'static>(ctx: &Arc<NfsShared<G>>) {
    tokio::spawn(end_names_with_their_keys(Arc::downgrade(ctx)));
    tokio::spawn(make_room(Arc::downgrade(ctx)));
}

/// Phase 15c.4 — same as `serve_nfs_listener` plus an optional
/// production `MdsLayoutManager`. When threaded through, the kernel's
/// LAYOUTGET path returns Flex Files layouts pointing at real DS
/// endpoints instead of the legacy FILES-layout stub.
#[allow(clippy::too_many_arguments, clippy::needless_pass_by_value)]
pub async fn serve_nfs_listener_with_mgr<G: GatewayOps + Send + Sync + 'static>(
    listener: TcpListener,
    gateway: NfsGateway<G>,
    tenant_id: OrgId,
    namespace_id: NamespaceId,
    storage_nodes: Vec<String>,
    mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
    tls: Option<NfsTls>,
) {
    let files = files(
        gateway,
        tenant_id,
        namespace_id,
        storage_nodes,
        mds_layout_manager,
    );
    serve_files(listener, files, shutdown, tls).await;
}

/// The files of a namespace, for whoever comes over NFS and
/// does not say who they are (ADR-059 D3).
pub fn files<G: GatewayOps>(
    gateway: NfsGateway<G>,
    tenant_id: OrgId,
    namespace_id: NamespaceId,
    storage_nodes: Vec<String>,
    mds_layout_manager: Option<Arc<crate::pnfs::MdsLayoutManager>>,
) -> Arc<NfsContext<G>> {
    Arc::new(NfsContext::with_storage_nodes_and_mgr(
        gateway,
        Requester::unidentified(tenant_id),
        namespace_id,
        storage_nodes,
        mds_layout_manager,
    ))
}

/// The same for a file layer that others on this node use too.
pub async fn serve_files<G: GatewayOps + Send + Sync + 'static>(
    listener: TcpListener,
    ctx: Arc<NfsContext<G>>,
    shutdown: Option<Arc<std::sync::atomic::AtomicBool>>,
    tls: Option<NfsTls>,
) {
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(addr = %addr, "NFS server listening (NFSv3 + NFSv4.2)");
    }
    watch(ctx.shared());
    let door = Arc::new(Door::new(tls));
    // Convert to tokio listener for async accept. The std listener
    // was set_nonblocking(true) + busy-looped before; tokio's
    // listener gives us proper readiness notification + cooperative
    // shutdown via the cancellation token check between accepts.
    let _ = listener.set_nonblocking(true);
    let listener = match tokio::net::TcpListener::from_std(listener) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "NFS listener: std → tokio conversion failed");
            return;
        }
    };

    loop {
        if let Some(ref s) = shutdown {
            if s.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::info!("NFS server shutting down");
                return;
            }
        }
        // Accept with a 50ms cancellation-aware timeout so the
        // shutdown flag is polled promptly without busy-looping.
        let accepted =
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept()).await;
        let (stream, peer) = match accepted {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                tracing::error!(error = %e, "NFS accept error");
                continue;
            }
            Err(_) => continue, // timeout — re-check shutdown.
        };

        let ctx = Arc::clone(&ctx);
        let door = Arc::clone(&door);
        // Spawn a tokio task per connection — no OS thread per
        // connection, no block_on per request. Native-equivalent
        // scheduling for NFS handlers.
        tokio::spawn(async move {
            door.serve(stream, peer, ctx.as_ref()).await;
        });
    }
}

impl<G: GatewayOps + Send + Sync + 'static> Service for NfsContext<G> {
    const LOWEST: u32 = 3;

    fn tenant(&self) -> OrgId {
        self.shared().tenant_id
    }

    fn in_the_clear(
        &self,
        header: &RpcCallHeader,
        message: &[u8],
        tickets: bool,
    ) -> Option<Vec<u8>> {
        crate::nfs3_mount::in_the_clear(header, message, self, tickets)
    }

    fn for_everybody(
        &self,
        header: &RpcCallHeader,
        message: &[u8],
        tickets: bool,
    ) -> Option<Vec<u8>> {
        let mount = header.program == crate::nfs3_mount::MOUNT3_PROGRAM;
        mount.then(|| crate::nfs3_mount::answer(header, message, self, tickets))
    }

    async fn answer(&self, header: &RpcCallHeader, message: &[u8], by: Caller) -> Vec<u8> {
        let files = self.asked_by(by.who).with_own_uid(by.own_uid);
        let files = files.with_way(by.way);
        let files = files.with_recording(self.edges().cloned());
        if header.version == 4 {
            handle_nfs4_first_compound(header, message, &files, &self.sessions).await
        } else {
            handle_nfs3_first_message(header, message, &files).await
        }
    }
}
