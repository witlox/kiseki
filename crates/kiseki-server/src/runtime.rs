//! Runtime composition — wires all contexts and starts gRPC servers.

use std::net::SocketAddr;
use std::sync::Arc;

use kiseki_advisory::grpc::AdvisoryGrpc;
use kiseki_audit::operations::Surface;
use kiseki_common::advisory::HintBudget;
use kiseki_control::grpc::ControlGrpc;
use kiseki_keymanager::grpc::KeyManagerGrpc;
use kiseki_log::grpc::LogGrpc;
use kiseki_proto::v1::control_service_server::ControlServiceServer;
use kiseki_proto::v1::key_manager_service_server::KeyManagerServiceServer;
use kiseki_proto::v1::log_service_server::LogServiceServer;
use kiseki_proto::v1::workflow_advisory_service_server::WorkflowAdvisoryServiceServer;
use kiseki_view::ViewOps;
use tonic::transport::{Certificate, Identity};

use crate::config::{ServerConfig, TlsFiles};
use kiseki_gateway::rates::Rates;
use kiseki_gateway::s3_identity::S3Access;

/// ADR-038: each node's pNFS DS address, keyed by node id. Same rules as
/// `compute_storage_ds_addrs`, which lists the same addresses unkeyed.
fn compute_storage_ds_by_node(
    ds_peers: &[(u64, String)],
    raft_peers: &[(u64, String)],
    ds_addr: Option<SocketAddr>,
) -> std::collections::BTreeMap<u64, String> {
    if !ds_peers.is_empty() {
        return ds_peers.iter().cloned().collect();
    }
    let ds_port = ds_addr.map_or(2052, |a| a.port());
    raft_peers
        .iter()
        .map(|(id, addr)| {
            let host = addr.split(':').next().unwrap_or(addr);
            (*id, format!("{host}:{ds_port}"))
        })
        .collect()
}

/// Pick the DS uaddrs the MDS will advertise via GETDEVICEINFO.
///
/// Precedence:
/// 1. `KISEKI_DS_PEERS` (explicit per-node DS endpoints) — required
///    for localhost-multi-node where each node binds a distinct
///    ephemeral DS port.
/// 2. `raft_peers` host-substitution + `ds_addr.port()` — the
///    containerized/hostnamed case where every node uses the same
///    DS port (typically 2052).
/// 3. Single-node fallback: when no peers are known but the local
///    node has a `ds_addr` configured, advertise *that* address.
///    Without this branch single-node clusters with an ephemeral
///    DS port (e.g. the profile harness) silently advertised the
///    hard-coded `127.0.0.1:2052` from `MdsLayoutConfig::default()`,
///    so every pNFS read got `Connection refused`.
fn compute_storage_ds_addrs(
    ds_peers: &[(u64, String)],
    raft_peers: &[(u64, String)],
    ds_addr: Option<SocketAddr>,
) -> Vec<String> {
    if !ds_peers.is_empty() {
        return ds_peers.iter().map(|(_, addr)| addr.clone()).collect();
    }
    if !raft_peers.is_empty() {
        let ds_port = ds_addr.map_or(2052, |a| a.port());
        return raft_peers
            .iter()
            .map(|(_, addr)| {
                let host = addr.split(':').next().unwrap_or(addr);
                format!("{host}:{ds_port}")
            })
            .collect();
    }
    // Single-node: the local node *is* the storage DS.
    if let Some(addr) = ds_addr {
        return vec![addr.to_string()];
    }
    Vec::new()
}

/// Build the `NodeId → "host:port"` map the S3 router uses to fill
/// `307 Location:` headers. The local S3 port is substituted into
/// each `raft_peers` entry's host — same pattern as
/// `compute_storage_ds_addrs` for the DS uaddrs — assuming the
/// cluster uses a uniform per-node S3 port (the normal container
/// deployment). Localhost-multi-node deployments (each node on a
/// distinct ephemeral S3 port) need a separate peer-list env var;
/// follow-up. Empty `raft_peers` → empty map → the 307 path
/// gracefully falls back to 503 + `Retry-After`.
pub(crate) fn compute_s3_peer_addrs(
    raft_peers: &[(u64, String)],
    local_s3_addr: SocketAddr,
) -> std::collections::HashMap<u64, String> {
    let s3_port = local_s3_addr.port();
    raft_peers
        .iter()
        .map(|(node_id, raft_peer_addr)| {
            let host = raft_peer_addr.split(':').next().unwrap_or(raft_peer_addr);
            (*node_id, format!("{host}:{s3_port}"))
        })
        .collect()
}

/// Parse `KISEKI_PEER_DATA_ADDRS=id=host:port,id=host:port,…` into
/// `(node_id, "host:port")` pairs for the append forwarder (#103).
/// Malformed entries (no `=`, non-numeric id) are skipped — the caller
/// falls back to uniform-port derivation if the result is empty.
/// Mirrors the `KISEKI_DS_PEERS` shape used for the fabric.
fn parse_peer_data_addrs(env: Option<&str>) -> Vec<(u64, String)> {
    let Some(raw) = env else {
        return Vec::new();
    };
    raw.split(',')
        .filter_map(|entry| {
            let (id, addr) = entry.trim().split_once('=')?;
            let id = id.trim().parse::<u64>().ok()?;
            let addr = addr.trim();
            if addr.is_empty() {
                return None;
            }
            Some((id, addr.to_owned()))
        })
        .collect()
}

/// Pick the per-node identity source for the at-rest key store
/// (Phase 14e). Precedence: SPIFFE > mTLS > file-in-data-dir.
///
/// Returns `Err` only if every source is unavailable — which shouldn't
/// happen here because the file fallback always succeeds when the
/// data dir exists.
fn select_node_identity_or_die(
    cfg: &ServerConfig,
    data_dir: &std::path::Path,
) -> Result<Box<dyn kiseki_keymanager::node_identity::NodeIdentitySource>, Box<dyn std::error::Error>>
{
    use kiseki_keymanager::node_identity::{select_node_identity, NodeIdentityInputs};
    let mtls_key = cfg.tls.as_ref().map(|t| t.key_path.as_path());
    select_node_identity(&NodeIdentityInputs {
        spiffe_path: cfg.spiffe_socket.as_deref(),
        mtls_key_path: mtls_key,
        data_dir: Some(data_dir),
    })
    .ok_or_else(|| "no node identity source available".into())
}

/// I-C2, I-SF6: how long what no object uses is kept before its bytes go.
fn reclaim_grace() -> std::time::Duration {
    let set = std::env::var("KISEKI_CHUNK_RECLAIM_GRACE_S").ok();
    let set = set.and_then(|s| s.parse().ok());
    grace_of(set, crate::web::api::test_knobs_enabled())
}

/// ADR-030, "A write that comes late": a write is stamped up to half the grace period, or 60 s, after
/// it asked for its chunks, by a clock that may be 20 s ahead. With less than [`MIN_GRACE_S`] nothing
/// is left for the clock of the node that frees.
fn grace_of(set: Option<u64>, is_test: bool) -> std::time::Duration {
    let least = if is_test { 0 } else { MIN_GRACE_S };
    set.map_or(kiseki_chunk::dying::DEFAULT_GRACE, |s| {
        std::time::Duration::from_secs(s.max(least))
    })
}

const MIN_GRACE_S: u64 = 60;

/// Build a per-peer fabric `Channel` to a peer's data-path gRPC. The
/// peer endpoint is host:port; this function strips the colon-port,
/// rewrites the URI scheme to `https://` (or `http://` for plaintext),
/// and applies mTLS using the shared cluster CA + this node's identity
/// when `tls_files` is `Some`. Phase 16a step 12.
fn build_fabric_channel(
    peer_addr: &str,
    tls_files: Option<&TlsFiles>,
) -> Result<tonic::transport::Channel, Box<dyn std::error::Error + Send + Sync>> {
    use tonic::transport::{ClientTlsConfig, Endpoint};

    let scheme = if tls_files.is_some() { "https" } else { "http" };
    // Default the SNI to the host portion of peer_addr; the
    // shared-cluster cert lists all node DNS names as SANs (see
    // tests/e2e/gen-tls-certs.sh).
    let host = peer_addr
        .split(':')
        .next()
        .ok_or("peer addr missing host")?
        .to_owned();
    let uri: tonic::transport::Uri = format!("{scheme}://{peer_addr}")
        .parse()
        .map_err(|e| format!("peer URI parse: {e}"))?;

    let mut endpoint = Endpoint::from(uri)
        .timeout(std::time::Duration::from_secs(10))
        .connect_timeout(std::time::Duration::from_secs(5))
        // HTTP/2 flow-control windows. Tonic / hyper default is
        // 64 KiB per stream — for kiseki's 64+ MiB fabric envelopes
        // that's 1024+ WINDOW_UPDATE round-trips per call. On a
        // cross-AZ link with ~1 ms RTT that adds ≥1 s of pure
        // bookkeeping latency. The 2026-05-03 GCP transport-profile
        // run measured 2 s avg fabric PutFragment on a 28 Gbps
        // wire, with 71 % of S3 PUTs hitting `quorum_lost` because
        // peer ops missed the 5 s timeout. 16 MiB stream window
        // collapses the round-trip count for a 64 MiB body to 4.
        .initial_stream_window_size(16 * 1024 * 1024)
        .initial_connection_window_size(32 * 1024 * 1024);

    if let Some(files) = tls_files {
        let ca_pem = std::fs::read(&files.ca_path)
            .map_err(|e| format!("read fabric CA {}: {e}", files.ca_path.display()))?;
        let cert_pem = std::fs::read(&files.cert_path)
            .map_err(|e| format!("read fabric cert {}: {e}", files.cert_path.display()))?;
        let key_pem = std::fs::read(&files.key_path)
            .map_err(|e| format!("read fabric key {}: {e}", files.key_path.display()))?;
        let tls = ClientTlsConfig::new()
            .ca_certificate(Certificate::from_pem(&ca_pem))
            .identity(Identity::from_pem(&cert_pem, &key_pem))
            .domain_name(host);
        endpoint = endpoint
            .tls_config(tls)
            .map_err(|e| format!("fabric TLS config: {e}"))?;
    }

    let channel = endpoint.connect_lazy(); // lazy: failed peers don't block startup
    Ok(channel)
}

/// The TLS client config for node-to-node calls to a peer's data port:
/// the cluster CA and this node's fabric certificate. The caller sets the
/// SNI per peer. A read failure stops the node.
fn peer_client_tls(files: &TlsFiles) -> Result<tonic::transport::ClientTlsConfig, String> {
    let read = |path: &std::path::Path, what: &str| {
        std::fs::read(path).map_err(|e| format!("peer TLS: read {what} {}: {e}", path.display()))
    };
    Ok(tonic::transport::ClientTlsConfig::new()
        .ca_certificate(Certificate::from_pem(read(&files.ca_path, "CA")?))
        .identity(Identity::from_pem(
            read(&files.cert_path, "cert")?,
            read(&files.key_path, "key")?,
        )))
}

/// Map a Raft peer address to the fabric endpoint on the same node.
///
/// `cfg.raft_peers` carries `host:RAFT_PORT` entries (the addresses
/// the consensus log uses), but `ClusterChunkService` binds to
/// `cfg.data_addr`'s port — a different gRPC server on the same
/// host. Without this remapping, fabric `PutFragment` fan-out lands
/// on the Raft port and quorum collapses to leader-only.
///
/// Strategy: split off the trailing `:port`, keep everything before
/// it as the host (preserving bracketed IPv6 literals), and append
/// `:data_port`. Returns the original string if it doesn't carry a
/// port (defensive — the caller logs and skips).
pub(crate) fn fabric_addr_from_raft_peer(raft_peer: &str, data_port: u16) -> String {
    raft_peer.rsplit_once(':').map_or_else(
        || raft_peer.to_owned(),
        |(host, _port)| format!("{host}:{data_port}"),
    )
}

/// Install the node's Raft TLS (GH #339). Both halves require the peer
/// to carry the storage-node role (`spiffe://cluster/fabric/<id>`), so a
/// tenant certificate from the same cluster CA cannot speak Raft, and the
/// server half applies the CRL. Without TLS configured, Raft stays
/// plaintext (dev profile). Any read or build failure stops the node.
fn install_raft_tls(files: Option<&TlsFiles>) -> Result<(), String> {
    use kiseki_transport::roles::ROLE_FABRIC;
    let Some(files) = files else {
        tracing::warn!("Raft transport: PLAINTEXT (no TLS configured; development only)");
        return Ok(());
    };
    let read = |path: &std::path::Path, what: &str| {
        std::fs::read(path).map_err(|e| format!("Raft TLS: read {what} {}: {e}", path.display()))
    };
    let ca = read(&files.ca_path, "CA")?;
    let cert = read(&files.cert_path, "cert")?;
    let key = read(&files.key_path, "key")?;
    let crl = files
        .crl_path
        .as_deref()
        .map(|p| read(p, "CRL"))
        .transpose()?;
    let client = kiseki_transport::TlsConfig::client_config_requiring_server_role(
        &ca,
        &cert,
        &key,
        ROLE_FABRIC,
    )
    .map_err(|e| format!("Raft TLS client config: {e}"))?;
    let server = kiseki_transport::TlsConfig::server_config_requiring_client_role(
        &ca,
        &cert,
        &key,
        crl.as_deref(),
        ROLE_FABRIC,
    )
    .map_err(|e| format!("Raft TLS server config: {e}"))?;
    kiseki_raft::tcp_transport::install_cluster_tls(Arc::new(client), Arc::new(server))?;
    tracing::info!(
        "Raft transport: mTLS (fabric role required, CRL {})",
        if crl.is_some() {
            "applied"
        } else {
            "not configured"
        }
    );
    Ok(())
}

/// D38b S3b: refuse, under the production profile, a peer list or a node
/// certificate that audit forwarding could not bind (D32a, D39c); warn under
/// dev and test. A repeated id or a malformed host refuses in every profile.
fn startup_peer_verdicts(
    tls: Option<&TlsFiles>,
    node_id: u64,
    raft_peers: &[(u64, String)],
    production: bool,
) -> Result<(), String> {
    use kiseki_transport::fabric_binding::{own_binding_verdict, raft_peer_verdict};
    use rustls::pki_types::pem::PemObject;
    for w in raft_peer_verdict(raft_peers, production)? {
        tracing::warn!(warning = %w, "raft peers (D38b S3b)");
    }
    let Some(files) = tls else {
        return Ok(());
    };
    let pem = std::fs::read(&files.cert_path)
        .map_err(|e| format!("read cert {}: {e}", files.cert_path.display()))?;
    let leaf = rustls::pki_types::CertificateDer::pem_slice_iter(&pem)
        .next()
        .transpose()
        // Not the parser's words: they quote the file.
        .map_err(|_| format!("{} is not valid PEM", files.cert_path.display()))?;
    let fabric_id = leaf.as_ref().and_then(fabric_id_in);
    if let Some(w) = own_binding_verdict(fabric_id.as_deref(), node_id, raft_peers, production)? {
        tracing::warn!(warning = %w, "node certificate (D38b S3b)");
    }
    Ok(())
}

fn fabric_id_in(leaf: &rustls::pki_types::CertificateDer<'_>) -> Option<String> {
    kiseki_transport::roles::unique_cluster_role_id(leaf, kiseki_transport::roles::ROLE_FABRIC)
}

/// The name that the keyservers know this node by.
fn own_fabric_id(files: &TlsFiles) -> Option<String> {
    use rustls::pki_types::pem::PemObject;
    let pem = std::fs::read(&files.cert_path).ok()?;
    let leaf = rustls::pki_types::CertificateDer::pem_slice_iter(&pem).next()?;
    fabric_id_in(&leaf.ok()?)
}

/// I-A7: production does not start with the test knobs on.
fn test_knob_verdict(production: bool, knobs: bool) -> Result<(), String> {
    if production && knobs {
        return Err(
            "KISEKI_ENABLE_TEST_KNOBS=1 is refused under the production profile: the knobs \
             inject faults and read tenants' object records without their approval (I-A7)"
                .to_owned(),
        );
    }
    Ok(())
}

/// A setting that makes every message between nodes wait is for measurements.
fn fake_rtt_verdict(production: bool, fake_rtt: bool) -> Result<(), String> {
    if production && fake_rtt {
        return Err(
            "KISEKI_RAFT_FAKE_RTT_US is refused under the production profile: it delays every \
             message between the nodes, and is there to measure with"
                .to_owned(),
        );
    }
    Ok(())
}

/// The admin pages and routes show data of the whole cluster.
fn open_admin_verdict(production: bool, open: bool) -> Result<(), String> {
    if production && open {
        return Err(
            "KISEKI_ADMIN_AUTH_DISABLED=true is refused under the production profile: everybody \
             who reaches the metrics port could use the admin routes. Set KISEKI_ADMIN_TOKEN"
                .to_owned(),
        );
    }
    Ok(())
}

/// D29a 2d-3c, following D39a: a production leader refuses a plaintext
/// audit forward, so a production multi-node cluster without TLS could
/// commit no follower's audit record, and every audited action on a
/// follower would fail. ADR-058 D3: a single node would serve S3 to anybody
/// who reaches it. Refuse to start instead, saying why.
fn production_tls_verdict(tls: bool, production: bool) -> Result<(), String> {
    if production && !tls {
        return Err(
            "the production profile needs TLS: without it S3 cannot tell who asks \
             (ADR-058), and nodes cannot forward audit records to each other (D39a)"
                .into(),
        );
    }
    Ok(())
}

/// ADR-059 D8: the tenant whose namespaces are open to everybody who reaches the cluster
/// for as long as nobody set rights. With TLS its admin can set them, whatever the profile.
fn open_for_development(
    dev: bool,
    tls: bool,
    first: kiseki_common::ids::OrgId,
) -> Option<kiseki_common::ids::OrgId> {
    (dev && !tls).then_some(first)
}

/// ADR-058 D3: whom S3 serves. Without TLS every request is `everybody`'s.
/// With it a request shows whose it is, also on a server that has no
/// control-plane group and so no access keys: there only a certificate does.
fn s3_access(
    tls: bool,
    everybody: kiseki_common::ids::OrgId,
    keys: impl FnOnce() -> Option<Arc<dyn kiseki_gateway::s3_identity::AccessKeys>>,
) -> S3Access {
    if !tls {
        return S3Access::Everybody(everybody);
    }
    let none = || Arc::new(kiseki_gateway::s3_auth::AccessKeyStore::new()) as _;
    S3Access::Judged(keys().unwrap_or_else(none))
}

/// Whether this node runs the multi-node Raft groups. One predicate for the
/// group opening and the audit membership check (add-voter review F1:
/// node id 0 with several peers runs single-node, and the check must
/// compare against what was opened).
fn runs_multi_node_raft(node_id: u64, raft_peers: &[(u64, String)]) -> bool {
    node_id > 0 && raft_peers.len() > 1
}

/// The members this node's audit group was initialized with: all peers when
/// it runs multi-node, else its own entry (`OpenRaftAuditStore::new` with
/// `own`).
fn configured_audit_members(
    node_id: u64,
    raft_peers: &[(u64, String)],
) -> std::collections::BTreeMap<u64, String> {
    let peers: std::collections::BTreeMap<u64, String> =
        if runs_multi_node_raft(node_id, raft_peers) {
            raft_peers.iter().cloned().collect()
        } else {
            raft_peers
                .iter()
                .filter(|(id, _)| *id == node_id)
                .cloned()
                .collect()
        };
    kiseki_audit::raft::initial_members(node_id, &peers)
}

/// Compare the audit group's stored voters with the configured ones
/// (2d-3c review F7). No path adds a voter to a running cluster (ADR-035's
/// join transition is unbuilt), so the group's membership is fixed at its
/// first boot. A node restarted with other peers, say from single-node to
/// multi-node, keeps the old membership: the new voters never join, and
/// every audited action on them fails closed. Under production the node
/// stops; in dev and test it warns (D26c). Nothing is stored on a first
/// boot, so an empty `stored` passes.
///
/// Addresses count as well as ids: the group dials the stored addresses, so
/// a re-addressed peer list leaves the group dialling the old hosts
/// (add-voter review F6). A membership that could not be read in time
/// warns in every profile and is not refused: a node that saved a vote
/// before any membership reached it holds state with no membership, and
/// refusing it would stop a legitimate restart (add-voter review F4).
///
/// A node that was evicted may be in either and not in the other (ADR-035): it gave up its vote,
/// or the list of peers is the new one.
fn audit_membership_verdict(
    stored: &kiseki_audit::raft::StoredMembership,
    configured: &std::collections::BTreeMap<u64, String>,
    evicted: &std::collections::BTreeSet<u64>,
    production: bool,
) -> Result<Option<String>, String> {
    use kiseki_audit::raft::StoredMembership;
    let stored = match stored {
        StoredMembership::FirstBoot => return Ok(None),
        StoredMembership::Unread => {
            return Ok(Some(
                "the audit group's stored membership was not loaded in time, so it \
                 was not compared with the configured peers"
                    .into(),
            ))
        }
        StoredMembership::Voters(v) => v,
    };
    let stays = |(id, _): &(&u64, &String)| !evicted.contains(*id);
    if stored
        .iter()
        .filter(stays)
        .eq(configured.iter().filter(stays))
    {
        return Ok(None);
    }
    let why = format!(
        "the audit group's stored voters {stored:?} differ from the configured \
         peers {configured:?}. Membership is fixed at first boot (no node join, \
         ADR-035), so the missing or moved voters cannot commit an audit record. \
         Restore the original KISEKI_RAFT_PEERS or rebuild the cluster's data \
         directories"
    );
    if production {
        Err(why)
    } else {
        Ok(Some(why))
    }
}

/// [`audit_membership_verdict`], once this node knows who was evicted. One that was away when that
/// happened, or whose disk is new, hears of it only after its start.
async fn audit_membership_check(
    group: &kiseki_audit::raft::OpenRaftAuditStore,
    configured: &std::collections::BTreeMap<u64, String>,
    control: Option<&crate::cluster_control::OpenRaftControlStore>,
    production: bool,
) -> Result<Option<String>, String> {
    const HEARS_WITHIN: std::time::Duration = std::time::Duration::from_secs(15);
    let began = std::time::Instant::now();
    loop {
        let stored = group.stored_membership(std::time::Duration::from_secs(5));
        let stored = stored.await;
        let evicted = match control {
            Some(control) => control.state().evicted_nodes().await,
            None => std::collections::BTreeSet::new(),
        };
        let evicted = evicted.iter().map(|node| node.0).collect();
        let verdict = audit_membership_verdict(&stored, configured, &evicted, production);
        let differs = matches!(stored, kiseki_audit::raft::StoredMembership::Voters(_))
            && verdict != Ok(None);
        if !differs || control.is_none() || began.elapsed() >= HEARS_WITHIN {
            return verdict;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// This node's audit origin: the host of its own Raft peer entry, the
/// identity the leader binds a forward to (D32a, D39e). When another voter
/// shares that host (co-located dev and test nodes, which production
/// refuses at startup), the whole peer address, which a plaintext
/// declaration binds exactly (2d-3c). A single node with no peer entry is
/// `localhost`.
fn audit_origin_fabric_id(node_id: u64, raft_peers: &[(u64, String)]) -> String {
    use kiseki_transport::fabric_binding::{classify_peer_host, NodeIdentity};
    let host_of = |addr: &str| {
        classify_peer_host(addr)
            .ok()
            .flatten()
            .map(|identity| match identity {
                NodeIdentity::Name(n) => n,
                NodeIdentity::Ipv4(ip) => ip.to_string(),
            })
    };
    let Some((_, own)) = raft_peers.iter().find(|(id, _)| *id == node_id) else {
        return "localhost".to_owned();
    };
    let Some(host) = host_of(own) else {
        return "localhost".to_owned();
    };
    let shared = raft_peers
        .iter()
        .any(|(id, addr)| *id != node_id && host_of(addr).as_deref() == Some(host.as_str()));
    if shared {
        own.to_ascii_lowercase()
    } else {
        host
    }
}

/// The rustls config for a listener that terminates TLS itself: S3, NFS
/// and the fabric TCP-framed listener (GH #339).
///
/// `Ok(None)` only when TLS is not configured. Any failure (reading the
/// CA, certificate, key or CRL, or building the config) is an error, and
/// the node refuses to start rather than serve that listener in plaintext
/// or without revocation checks. Until #339 each of the three listeners
/// fell back to plaintext on a build failure, and `KISEKI_CRL_PATH` was
/// parsed but never read.
fn listener_tls(files: Option<&TlsFiles>) -> Result<Option<Arc<rustls::ServerConfig>>, String> {
    listener_tls_for(files, ListenerCheck::None)
}

/// The tenant count ADR-038 §D4.2.4 bounds for the plaintext NFS
/// fallback, as an architect reading (2026-12-22), not the ADR's own
/// per-namespace count, which nothing tracks ("reject if `tenant_count > 1`: plaintext is single-tenant
/// only"). A cluster with TLS configured admits tenants by certificate at
/// any time, so its count is not bounded at boot: it counts as more than
/// one, and the fallback is refused. Without TLS no request carries a
/// tenant binding at all, so there is one. Until 2026-12-22 the runtime
/// passed a literal 1, so a TLS cluster could serve plaintext NFS, as the
/// bootstrap tenant, to anyone on the network, other tenants included
/// (I-T1).
const fn nfs_listener_tenant_count(tls_configured: bool) -> usize {
    if tls_configured {
        usize::MAX
    } else {
        1
    }
}

/// The NFS transport gate as the runtime calls it: ADR-038 §D4 with the
/// tenant count from [`nfs_listener_tenant_count`].
fn nfs_security_gate(
    allow_plaintext_cfg: bool,
    insecure_env_set: bool,
    tls_configured: bool,
    layout_ttl_seconds: u64,
) -> Result<kiseki_gateway::nfs_security::NfsSecurity, kiseki_gateway::nfs_security::NfsSecurityError>
{
    kiseki_gateway::nfs_security::evaluate(
        allow_plaintext_cfg,
        insecure_env_set,
        tls_configured,
        layout_ttl_seconds,
        nfs_listener_tenant_count(tls_configured),
    )
}

/// Each open, or why it is not. What that means the chunk store knows.
fn open_raw_devices(paths: &[String]) -> Vec<Result<Arc<dyn kiseki_block::DeviceBackend>, String>> {
    let open = |path: &String| {
        let device = kiseki_block::RawBlockDevice::open_or_init(std::path::Path::new(path));
        let device = device.map(|d| Arc::new(d) as Arc<dyn kiseki_block::DeviceBackend>);
        if let Ok(ref device) = device {
            let id = uuid::Uuid::from_bytes(device.device_id());
            tracing::info!(%path, device = %id, "chunk store: raw device open");
        }
        device.map_err(|e| format!("{path} of KISEKI_RAW_DEVICES cannot be opened: {e}"))
    };
    paths.iter().map(open).collect()
}

/// The NFS listener's TLS: as [`listener_tls`], and a client
/// certificate naming a tenant other than `bootstrap` fails the
/// handshake (I-T1). NFS serves every request as the bootstrap
/// tenant (escalation 2026-12-15 row 1), so until 2026-12-22 another
/// tenant's certificate read the bootstrap tenant's objects through it.
fn single_tenant_listener_tls(
    files: Option<&TlsFiles>,
    bootstrap: kiseki_common::ids::OrgId,
) -> Result<Option<Arc<rustls::ServerConfig>>, String> {
    listener_tls_for(files, ListenerCheck::BootstrapTenant(bootstrap))
}

/// The fabric TCP-framed listener's TLS: as [`listener_tls`], and the
/// client certificate must carry the fabric role
/// (`spiffe://cluster/fabric/<id>`), as the Raft listener already
/// requires. Until 2026-12-19 this listener used [`listener_tls`], which
/// accepts any certificate from the cluster CA, tenant certificates
/// included, and checked no role after the handshake. So a tenant could
/// call `PutFragment`, `GetFragment` and `DeleteFragment` on the default
/// fabric path.
fn fabric_listener_tls(
    files: Option<&TlsFiles>,
) -> Result<Option<Arc<rustls::ServerConfig>>, String> {
    listener_tls_for(
        files,
        ListenerCheck::Role(kiseki_transport::roles::ROLE_FABRIC),
    )
}

/// The TCP-framed fabric client's TLS: the cluster CA and this node's
/// fabric certificate, and the server must carry the fabric role too.
/// `Ok(None)` without TLS (dev profile). Until 2026-12-19 the runtime
/// built every TCP-framed peer in plaintext, even on an mTLS cluster, so
/// the default fabric could not reach a TLS listener.
fn fabric_peer_tls(files: Option<&TlsFiles>) -> Result<Option<Arc<rustls::ClientConfig>>, String> {
    let Some(files) = files else {
        return Ok(None);
    };
    let read = |path: &std::path::Path, what: &str| {
        std::fs::read(path)
            .map_err(|e| format!("fabric peer TLS: read {what} {}: {e}", path.display()))
    };
    kiseki_transport::TlsConfig::client_config_requiring_server_role(
        &read(&files.ca_path, "CA")?,
        &read(&files.cert_path, "cert")?,
        &read(&files.key_path, "key")?,
        kiseki_transport::roles::ROLE_FABRIC,
    )
    .map(|c| Some(Arc::new(c)))
    .map_err(|e| format!("fabric peer TLS config: {e}"))
}

/// A lazily connecting TCP-framed fabric peer: TLS when `tls` is set,
/// with the SNI taken from the host part of `addr` (the cluster
/// certificate lists every node's DNS name, as for the gRPC fabric).
fn tcp_fabric_peer(
    name: String,
    addr: String,
    tls: Option<&Arc<rustls::ClientConfig>>,
) -> Result<Arc<kiseki_chunk_cluster::TcpFramedFabricPeer>, String> {
    let Some(tls) = tls else {
        return Ok(kiseki_chunk_cluster::TcpFramedFabricPeer::new_lazy(
            name, addr,
        ));
    };
    let host = addr
        .rsplit_once(':')
        .map_or(addr.as_str(), |(h, _)| h)
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let server_name = rustls::pki_types::ServerName::try_from(host)
        .map_err(|e| format!("fabric peer {name} at {addr}: server name: {e}"))?;
    Ok(kiseki_chunk_cluster::TcpFramedFabricPeer::new_lazy_tls(
        name,
        addr,
        Arc::clone(tls),
        server_name,
    ))
}

/// What a self-terminating listener checks of a client certificate
/// beyond the cluster CA.
#[derive(Clone, Copy)]
enum ListenerCheck {
    None,
    Role(&'static str),
    BootstrapTenant(kiseki_common::ids::OrgId),
    /// S3: a certificate is optional, and any one tenant's will do.
    AnyTenantIfPresent,
}

fn listener_tls_for(
    files: Option<&TlsFiles>,
    check: ListenerCheck,
) -> Result<Option<Arc<rustls::ServerConfig>>, String> {
    let Some(files) = files else {
        return Ok(None);
    };
    let read = |path: &std::path::Path, what: &str| {
        std::fs::read(path).map_err(|e| format!("read {what} {}: {e}", path.display()))
    };
    let ca_pem = read(&files.ca_path, "CA")?;
    let cert_pem = read(&files.cert_path, "cert")?;
    let key_pem = read(&files.key_path, "key")?;
    let crl_pem = files
        .crl_path
        .as_deref()
        .map(|p| read(p, "CRL"))
        .transpose()?;
    match check {
        ListenerCheck::Role(role) => {
            kiseki_transport::TlsConfig::server_config_requiring_client_role(
                &ca_pem,
                &cert_pem,
                &key_pem,
                crl_pem.as_deref(),
                role,
            )
        }
        ListenerCheck::BootstrapTenant(t) => kiseki_transport::TlsConfig::server_config_for_nfs(
            &ca_pem,
            &cert_pem,
            &key_pem,
            crl_pem.as_deref(),
            t,
        ),
        ListenerCheck::AnyTenantIfPresent => {
            kiseki_transport::TlsConfig::server_config_with_optional_tenant(
                &ca_pem,
                &cert_pem,
                &key_pem,
                crl_pem.as_deref(),
            )
        }
        ListenerCheck::None => kiseki_transport::TlsConfig::server_config_with_crl(
            &ca_pem,
            &cert_pem,
            &key_pem,
            crl_pem.as_deref(),
        ),
    }
    .map(Arc::new)
    .map(Some)
    .map_err(|e| {
        format!(
            "TLS server config (CRL {}): {e}",
            if crl_pem.is_some() { "set" } else { "unset" }
        )
    })
}

/// 2026-06-01: derive the TCP-framed-postcard fabric address from the
/// gRPC fabric address by adding a fixed port offset. ADR-042 §2.2
/// reserves the gRPC port for back-compat; the TCP-framed listener
/// binds a separate port (default = `data_port + 50`). Same host,
/// different port — so the existing per-peer hostname derivation
/// (gRPC) feeds straight into this with no new resolver step.
fn derive_tcp_fabric_addr(grpc_fabric_addr: &str, offset: u16) -> String {
    grpc_fabric_addr.rsplit_once(':').map_or_else(
        || grpc_fabric_addr.to_owned(),
        |(host, port_s)| {
            let port: u16 = port_s.parse().unwrap_or(0);
            format!("{host}:{}", port.saturating_add(offset))
        },
    )
}

/// Where a Raft peer (`host:raft_port`) serves its metrics. The others serve
/// theirs where this node does (`KISEKI_METRICS_ADDR`), unless
/// `KISEKI_METRICS_PORT` says otherwise.
fn metrics_of_raft_peer(raft_peer: &str, own: std::net::SocketAddr) -> String {
    let metrics_port: u16 = std::env::var("KISEKI_METRICS_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| own.port());
    let host = raft_peer
        .rsplit_once(':')
        .map_or(raft_peer, |(host, _)| host);
    format!("{host}:{metrics_port}")
}

/// ADR-030 §3 multi-voter aggregation: the metrics scrape URL of a Raft peer.
fn metrics_url_from_raft_peer(raft_peer: &str, own: std::net::SocketAddr) -> String {
    format!("http://{}/metrics", metrics_of_raft_peer(raft_peer, own))
}

/// GH #192: `NamespaceRegistrar` impl that bridges control-plane
/// `CreateNamespace` applies (live submit, restart log replay,
/// snapshot install) into the gateway's volatile namespace registry.
///
/// Mirrors the local-registration half of what the admin handler
/// (`api_create_sharded_namespace`, issue #93 block) and
/// `register_new_namespace` do: register the namespace in the
/// composition store + the gateway's lock-free `namespace_meta`
/// cache. Unlike those paths it does NOT emit a `NamespaceCreate`
/// delta — the apply hook fires on EVERY node, so each node
/// registers locally and no cross-node replication is needed (and
/// re-emitting on every restart replay would be wrong).
///
/// PR #232: the command carries the full creation-time fidelity
/// (`tier_policy`, `size_band_pools`, flags), so every registration
/// this bridge performs — including restart log replay and snapshot
/// install — restores the creator's exact policy, not defaults.
pub(crate) struct GatewayNamespaceRegistrar {
    pub(crate) gw: Arc<kiseki_gateway::InMemoryGateway>,
}

impl crate::cluster_control::NamespaceRegistrar for GatewayNamespaceRegistrar {
    fn register_namespace(
        &self,
        namespace_id: &str,
        tenant_id: kiseki_common::ids::OrgId,
        fidelity: &crate::cluster_control::NamespaceFidelity,
    ) {
        // The control-plane keys namespaces by string id; the
        // composition store by `NamespaceId(Uuid)`. The CLI / bench /
        // admin API pass UUID strings; legacy non-UUID ids skip
        // gateway registration — same contract as the admin handler.
        let Ok(ns_uuid) = uuid::Uuid::parse_str(namespace_id) else {
            return;
        };
        let ns_id = kiseki_common::ids::NamespaceId(ns_uuid);
        // Keep-first. This check-then-insert is not atomic against
        // the admin handler's concurrent `add_namespace` (the
        // responder fires before the apply hook, so the handler can
        // resume mid-race) — but both writers now carry the SAME
        // creation-time fidelity from the command, so either ordering
        // converges on the identical record. Keep-first additionally
        // preserves post-create policy updates (the size-band-pools /
        // tier-policy admin routes mutate the live registration
        // in-place) against a late snapshot-install replay.
        if self.gw.compositions_handle().namespace(ns_id).is_some() {
            return;
        }
        // Primary/fallback shard pointer — same convention as the
        // admin handler and `register_new_namespace`. Actual write
        // routing goes through the shard_map (`route_to_shard`),
        // which the control-plane apply hydrates independently.
        let ns = fidelity.to_namespace(
            ns_id,
            tenant_id,
            kiseki_common::ids::ShardId(uuid::Uuid::from_u128(1)),
        );
        self.gw.add_namespace_sync(ns);
        tracing::info!(
            namespace_id,
            tenant_id = %tenant_id.0,
            "gateway namespace registry: re-hydrated from control-plane topology \
             with creation-time fidelity (GH #192 / PR #232)",
        );
    }
}

/// I-CS2: the gateway's view of the control plane's confirmed read.
struct ControlReadIndexAdapter(Arc<crate::cluster_control::current::Current>);

#[async_trait::async_trait]
impl kiseki_gateway::mem_gateway::ControlReadIndex for ControlReadIndexAdapter {
    async fn read_index(&self) -> Result<u64, String> {
        self.0
            .store()
            .confirmed_read_index()
            .await
            .map_err(|e| e.to_string())
    }

    fn applied_index(&self) -> u64 {
        self.0.store().applied_index()
    }

    async fn staleness_terms(
        &self,
        namespace: kiseki_common::ids::NamespaceId,
        tenant: kiseki_common::ids::OrgId,
    ) -> kiseki_gateway::mem_gateway::StalenessTerms {
        let state = self.0.store().state();
        state.staleness_terms(namespace, tenant).await
    }

    async fn compresses(
        &self,
        namespace: kiseki_common::ids::NamespaceId,
        tenant: kiseki_common::ids::OrgId,
    ) -> bool {
        crate::cluster_control::compression::compresses(&self.0, namespace, tenant).await
    }

    async fn client_decrypts(
        &self,
        namespace: kiseki_common::ids::NamespaceId,
        tenant: kiseki_common::ids::OrgId,
    ) -> Option<bool> {
        crate::cluster_control::crypto_boundary::client_decrypts(&self.0, namespace, tenant).await
    }

    async fn capacity_of(
        &self,
        tenant: kiseki_common::ids::OrgId,
    ) -> Result<Option<Arc<kiseki_gateway::mem_gateway::CapacityTerms>>, String> {
        crate::cluster_control::quotas::capacity_of(&self.0, tenant).await
    }
}

/// Recursive directory size in bytes. Tolerates I/O errors (returns
/// the partial sum). Used by the periodic composition-store gauge —
/// fjall is a keyspace directory rather than a single file.
fn dir_size_recursive(path: &std::path::Path) -> u64 {
    let Ok(read) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in read.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_recursive(&entry.path()));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Run the main data-path server.
///
/// `advisory` is shared with the advisory runtime — see
/// `main.rs`. The data-path gateway uses it to validate the
/// `x-kiseki-workflow-ref` header (ADR-021 §3.b / I-WA1).
#[allow(clippy::too_many_lines)]
pub async fn run_main(
    cfg: ServerConfig,
    advisory: AdvisoryLinks,
) -> Result<(), Box<dyn std::error::Error>> {
    let production = kiseki_common::profile::Profile::from_env()?.is_production();
    test_knob_verdict(production, crate::web::api::test_knobs_enabled())?;
    open_admin_verdict(
        production,
        crate::web::auth::AuthConfig::from_env().admin_auth_disabled,
    )?;
    fake_rtt_verdict(
        production,
        std::env::var_os("KISEKI_RAFT_FAKE_RTT_US").is_some_and(|us| us != "0"),
    )?;
    // GH #339: Raft (control plane, shard groups, aux channels) runs over
    // mTLS whenever TLS is configured. Installed before any Raft group or
    // listener exists, so every one of them picks it up.
    install_raft_tls(cfg.tls.as_ref())?;
    // D38b S3b: the peer list and this node's own certificate are checked
    // before any Raft group joins.
    startup_peer_verdicts(
        cfg.tls.as_ref(),
        cfg.node_id,
        &cfg.raft_peers,
        kiseki_common::profile::Profile::from_env()?.is_production(),
    )?;

    // D38b S1: node-to-node admin forwarding dials the peers' management
    // listeners when this node has one, and refuses to start if a voter
    // has none (review F1). Without a management listener, the fabric peers
    // as before.
    // D29a 2d-3c review F4: refused before this node joins any group.
    production_tls_verdict(
        cfg.tls.is_some(),
        kiseki_common::profile::Profile::from_env()?.is_production(),
    )?;
    if let Some(dir) = &cfg.data_dir {
        crate::chunk_names::stay_the_same(dir)?;
    }
    let admin_peers = crate::config::admin_forward_peers(
        cfg.mgmt_addr,
        &cfg.mgmt_peers,
        &cfg.fabric_peers,
        &cfg.raft_peers,
        cfg.node_id,
        cfg.data_addr.port(),
    )?;
    tracing::info!(peers = ?admin_peers, "admin forwarding peers (D38b S1)");
    // D38b S1 review F4: the data listener's shutdown also stops the
    // management listener, so both drain on SIGTERM.
    let (mgmt_stop_tx, mgmt_stop_rx) = tokio::sync::watch::channel(false);
    let stopping = mgmt_stop_rx.clone();
    let (evicted, was_evicted) = tokio::sync::watch::channel(false);

    // --- Context construction ---

    // System disk detection (ADR-030). Boot-time snapshot — metric
    // emission happens after the metrics handle exists; here we just
    // log + warn so operators see the device class in the boot trace.
    let boot_capacity = cfg.data_dir.as_ref().map(|dir| {
        let capacity = crate::system_disk::compute_capacity(
            dir,
            cfg.meta_soft_limit_pct,
            cfg.meta_hard_limit_pct,
        );
        crate::system_disk::warn_if_rotational(capacity.media_type);
        tracing::info!(
            media_type = ?capacity.media_type,
            total_gb = capacity.total_bytes / (1024 * 1024 * 1024),
            soft_limit_gb = capacity.soft_limit_bytes / (1024 * 1024 * 1024),
            budget_gb = capacity.small_file_budget_bytes / (1024 * 1024 * 1024),
            cluster_max_files_estimate =
                capacity.soft_limit_bytes / crate::system_disk::PER_FILE_METADATA_FOOTPRINT_BYTES,
            "system disk detected (ADR-030 metadata-role device)",
        );
        capacity
    });

    // Node identity for multi-node Raft.
    if cfg.node_id > 0 {
        tracing::info!(
            node_id = cfg.node_id,
            peers = cfg.raft_peers.len(),
            raft_addr = ?cfg.raft_addr,
            "node identity configured",
        );
    }

    // Key Manager: persistent (fjall) if KISEKI_DATA_DIR set, otherwise in-memory.
    // Phase 14e: every persisted entry is wrapped in AES-GCM keyed off
    // a per-node identity (SPIFFE > mTLS > file fallback).
    let salt = cfg.node_id.to_be_bytes();
    let key_store = if let Some(ref dir) = cfg.data_dir {
        std::fs::create_dir_all(dir.join("keys")).ok();
        let identity = select_node_identity_or_die(&cfg, dir)?;
        tracing::info!(source = identity.kind(), "key store at-rest identity");
        let store = kiseki_keymanager::PersistentKeyStore::open(
            &dir.join("keys").join("epochs"),
            &*identity,
            &salt,
        )
        .map_err(|e| format!("persistent key store: {e}"))?;
        tracing::info!(
            epoch = store.health().current_epoch.unwrap_or(0),
            "key manager: persistent (fjall) ready",
        );
        store
    } else {
        // In-memory: use a process-scoped tempdir for both the
        // keyspace and the file-based node identity. Ephemeral by
        // design.
        let tmp = kiseki_common::tmp_root().join(format!("kiseki-keys-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).ok();
        let identity = kiseki_keymanager::node_identity::FileIdentitySource::new(
            tmp.join("node-identity.key"),
        )
        .map_err(|e| format!("ephemeral node identity: {e}"))?;
        let store =
            kiseki_keymanager::PersistentKeyStore::open(&tmp.join("epochs"), &identity, &salt)
                .map_err(|e| format!("key store init: {e}"))?;
        tracing::info!(
            epoch = store.health().current_epoch.unwrap_or(0),
            "key manager: in-memory (ephemeral) ready",
        );
        store
    };
    let key_store_inner = Arc::new(key_store);

    // ADR-049 phase 5a continued: load the pointer file that the
    // PRIOR boot's phase5_boot wrote. From here through the chunk
    // store init, every fjall keyspace consults `boot_paths` for
    // its resolved path.
    //
    // First-boot path: no pointer file exists yet. We can't call
    // `phase5_boot::run` because the control-plane Raft isn't up yet.
    // Instead, `first_boot_local_resolve` does a *local* resolution
    // using only this node's inventory + the built-in default policy
    // (which every node carries identically), writes the pointer
    // file, and the same boot then opens fjall stores at the resolved
    // paths. The mounts a single node picks are stable regardless of
    // cluster size, so this is consistent with what `phase5_boot::run`
    // would produce once Raft is up — and the I-CP-Move check inside
    // `phase5_boot::run` later this boot would Ok on the freshly-
    // written pointer.
    //
    // A corrupt pointer file is treated as RefuseToOpen (Q23 / N-2):
    // refuse to start rather than silently relocating data.
    let boot_paths: crate::cluster_control::boot_paths::BootTierPaths = if let Some(ref dir) =
        cfg.data_dir
    {
        // Best-effort first-boot resolve. Errors are logged but
        // don't block startup — fall back to data_dir-relative
        // paths if the resolver fails (matches pre-ADR-049
        // behaviour on degenerate single-disk deployments).
        let tags_env = std::env::var("KISEKI_DEVICE_TAGS").unwrap_or_default();
        let tags = crate::cluster_control::device_discovery::DeviceTagMap::parse(&tags_env);
        match crate::cluster_control::phase5_boot::first_boot_local_resolve(
            kiseki_common::ids::NodeId(cfg.node_id),
            dir,
            &tags,
        ) {
            Ok(true) => tracing::info!("ADR-049 first-boot local resolve: pointer file written"),
            Ok(false) => {} // pointer already existed
            Err(e) => tracing::warn!(
                error = %e,
                "ADR-049 first-boot local resolve failed — falling back to data_dir paths"
            ),
        }
        crate::cluster_control::boot_paths::BootTierPaths::load(dir).map_err(|e| {
            format!(
                "ADR-049 boot tier-paths pointer file unreadable at {} — \
                     refuse to start (corrupt pointer file is not first-boot, \
                     see ADR-049 Q23 / N-2). Underlying error: {e}",
                dir.display(),
            )
        })?
    } else {
        crate::cluster_control::boot_paths::BootTierPaths::default()
    };
    if boot_paths.has_resolved() {
        tracing::info!("ADR-049 boot using pointer-resolved tier paths (kiseki-tier-paths.json)");
    } else {
        tracing::info!("ADR-049 boot: no pointer file — using data_dir-relative tier paths");
    }

    // Small object store for inline files (ADR-030).
    // Created before the log store so Raft state machines can use it.
    // Captures the flusher for the gateway `fsync_pending` hook when
    // group commit is on (#212) — registered further down next to the
    // chunk + composition hooks.
    let mut small_flusher_for_fsync: Option<kiseki_chunk::SmallObjectFlusher> = None;
    let small_store: Option<std::sync::Arc<kiseki_chunk::SmallObjectStore>> =
        if let Some(ref dir) = cfg.data_dir {
            // ADR-022 rev-5 (#129 unblock): SmallObjectStore moved
            // from redb to fjall. ADR-049 phase 5a continued: path
            // now comes from `boot_paths` — pointer-resolved mount
            // with `kiseki/small-object/` subdir when pointer
            // present, else falls back to `<data_dir>/small/objects`.
            let path = boot_paths.small_object(dir);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            let store = kiseki_chunk::SmallObjectStore::open(&path)
                .map_err(|e| format!("small object store at {}: {e}", path.display()))?
                .with_grace(reclaim_grace());
            // Group commit (#212): this store is hit once per inline
            // PUT on the gateway ack path AND per-entry in every
            // hosted shard's Raft apply — all through one fjall
            // journal whose per-write `SyncAll` serialized the node.
            // Relax to page-cache-per-write (I-L5 durability point;
            // intent quorum + retained-log replay recover the local
            // window) with a periodic fsync bounding power loss.
            // `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS=0` opts back
            // into strict per-write fsync.
            let flush_interval_ms = std::env::var("KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(100);
            if flush_interval_ms > 0 {
                store.set_sync_per_write(false);
                let flusher = store.flusher();
                small_flusher_for_fsync = Some(flusher.clone());
                tokio::spawn(async move {
                    let mut tick =
                        tokio::time::interval(std::time::Duration::from_millis(flush_interval_ms));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tick.tick().await;
                        let f = flusher.clone();
                        let res = tokio::task::spawn_blocking(move || f.flush())
                            .await
                            .ok()
                            .and_then(Result::ok);
                        if res.is_none() {
                            tracing::warn!(
                                "small object store group-commit flush failed; retry next tick"
                            );
                        }
                    }
                });
            }
            tracing::info!(
                path = %path.display(),
                resolved = boot_paths.has_resolved(),
                group_commit = flush_interval_ms > 0,
                flush_interval_ms,
                "small object store: persistent (fjall, ADR-022 rev-5, ADR-049-routed)",
            );
            Some(std::sync::Arc::new(store))
        } else {
            None
        };

    // Metrics: built early so per-shard `RaftRpcListener` metrics
    // (ADR-041 §"Observability") are wired into the listener BEFORE
    // the first shard's lazy-init binds. Other subsystems (fabric,
    // gateway, etc.) thread `Arc<...>` clones from this same struct
    // throughout setup.
    let metrics = crate::metrics::KisekiMetrics::new();
    let master_key_gauges = (
        metrics.master_key_epoch.clone(),
        metrics.master_key_epochs_held.clone(),
    );

    // ADR-030 amendment §"admin-driven metadata device role": seed
    // the per-node metadata-capacity gauges from the boot-time
    // snapshot so the cluster aggregator has a real value before the
    // first periodic tick (30 s default).
    if let Some(ref cap) = boot_capacity {
        crate::system_disk::emit_capacity_metrics(&metrics, cap);
    }
    if let Some(ref dir) = cfg.data_dir {
        let shared = crate::shared_disk::shared_here(dir, &boot_paths);
        crate::shared_disk::report(&shared, &metrics);
    }

    // Observability opt-out for performance benchmarks. Defaults
    // ON for production deployments; the `infra/gcp/transport`
    // perf profile sets `KISEKI_OBSERVABILITY=off` so the GCP run
    // gets a clean baseline (no metric-record overhead, no
    // wrapper vtable dispatch on the data path). The hot-path
    // tracing spans are already at `level = "debug"`, so they
    // short-circuit at production INFO/WARN regardless of this
    // flag.
    let observability_enabled = std::env::var("KISEKI_OBSERVABILITY").map_or(true, |v| {
        !matches!(
            v.to_lowercase().as_str(),
            "off" | "0" | "false" | "disabled"
        )
    });
    if !observability_enabled {
        tracing::info!(
            "observability: wrappers disabled via KISEKI_OBSERVABILITY \
             — metric records on the LogOps / KeyManagerOps hot paths skipped"
        );
    }

    // Wrap the key store with `InstrumentedKeyManager` for
    // metric recording + tracing spans. When observability is
    // disabled, hand the bare `Arc<PersistentKeyStore>` to the
    // gRPC handler instead. `KeyManagerGrpc<T: ?Sized>` accepts
    // both the wrapper concrete type and the underlying trait
    // object so the choice is at runtime construction.
    let key_store: Arc<dyn kiseki_keymanager::KeyManagerOps> = if observability_enabled {
        Arc::new(kiseki_keymanager::InstrumentedKeyManager::new(
            key_store_inner,
            Arc::clone(&metrics.keymanager),
        ))
    } else {
        key_store_inner
    };

    // Log store: Raft (multi-node), persistent (fjall), or in-memory.
    // One constant with the control plane's implicit split root (D41).
    let bootstrap_shard = crate::cluster_control::state_machine::BOOTSTRAP_SHARD;
    let bootstrap_tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));

    // Holds the control-plane Raft store on multi-node deployments.
    // None on single-node / persistent / in-memory paths — those run
    // without cluster consensus on the namespace shard map (ADR-033
    // §4 only applies when there's a real cluster to coordinate
    // across).
    let mut cluster_control_store: Option<Arc<crate::cluster_control::OpenRaftControlStore>> = None;
    // Typed `RaftShardStore` handle for the storage admin RPCs. Same
    // gating as `cluster_control_store` — only set on multi-node.
    let mut raft_shard_store_for_admin: Option<Arc<kiseki_log::RaftShardStore>> = None;
    // `None`: there are no other nodes whose clocks could disagree with this one's.
    let mut clocks: Option<Arc<crate::clock_watch::Clocks>> = None;
    // ADR-033 §5: gateway-readable shard map. Hydrated by the control-
    // plane apply (every node) so the gateway's `route_to_shard`
    // engages on the hot path. `None` on single-node smoke paths
    // where the control plane is also absent.
    let mut shard_map_store_for_gateway: Option<
        Arc<kiseki_control::shard_topology::NamespaceShardMapStore>,
    > = None;
    // Holds the concrete `ShardStoreApplyHook` Arc so the
    // composition-hydrator registry can be attached after the
    // gateway's `CompositionStore` is built. Multi-shard hydration
    // depends on this attachment: every shard the apply hook
    // registers also gets a hydrator task. None on single-node /
    // persistent / in-memory paths where there's no control plane.
    let mut apply_hook_for_registry: Option<Arc<crate::cluster_control::ShardStoreApplyHook>> =
        None;
    // ADR-051 rev 2 Alternative C (D28e): no chunk data is reclaimed on
    // this node while any retention hold exists. With a control-plane
    // Raft the fence starts closed and the control state opens it; a
    // node without one can hold no replicated hold, and `SetRetentionHold`
    // refuses there.
    let reclaim_fence = Arc::new(if cfg.node_id > 0 && cfg.raft_peers.len() > 1 {
        kiseki_chunk::ReclaimFence::new()
    } else {
        kiseki_chunk::ReclaimFence::open_without_holds()
    });
    // Phase 16b step 3: pick durability defaults (copies + min_acks)
    // from the cluster size. 1-node → local-only (min_acks=1, won't
    // deadlock single-node tests). 2-node → Replication-2, both peers
    // ack. 3+ nodes → Replication-3 with 2-of-3 quorum.
    let cluster_size = cfg.raft_peers.len().max(1);
    let durability = kiseki_chunk_cluster::defaults_for(cluster_size);
    // D28k (`I-N5`), `I-L5`: the chunks that are not where this node would
    // compute them to be, because a drain moved them or the cluster had other
    // nodes when they were stored. The log state machine of every shard writes
    // it on apply; the chunk store reads it.
    let nodes: Vec<u64> = cfg.raft_peers.iter().map(|(id, _)| *id).collect();
    let computed = move |c: &kiseki_common::ids::ChunkId| {
        kiseki_chunk_cluster::pick_placement(c, &nodes, usize::from(durability.copies))
    };
    let placement_overrides =
        Arc::new(kiseki_common::placement_overrides::PlacementOverrides::beside(computed));
    // D29a 2d-3c: the multi-node audit group, opened beside the
    // control-plane group below; a single node opens its own further down.
    let mut audit_group: Option<Arc<kiseki_audit::raft::OpenRaftAuditStore>> = None;
    let node_starts = match cfg.data_dir {
        Some(ref dir) => {
            crate::starts::count_start(dir).map_err(|e| format!("count this start: {e}"))?
        }
        None => crate::starts::random_start(),
    };
    let log_store: Arc<dyn kiseki_log::LogOps + Send + Sync> = if runs_multi_node_raft(
        cfg.node_id,
        &cfg.raft_peers,
    ) {
        // Multi-node Raft: consensus-replicated log store.
        let peers: std::collections::BTreeMap<u64, String> =
            cfg.raft_peers.iter().cloned().collect();
        let raft_addr_str = cfg
            .raft_addr
            .map_or_else(|| "0.0.0.0:9300".to_owned(), |a| a.to_string());
        // ADR-047 decoupled-ack is THE write path for async-eligible
        // surfaces (S3, Native) — no capability gate. POSIX surfaces
        // (NFS, FUSE) keep the synchronous semantic via
        // `WriteSurface::is_async_ack_eligible` (ADR-013/014).
        let mut store =
            kiseki_log::RaftShardStore::new(cfg.node_id, peers.clone(), cfg.data_dir.clone())
                .with_placement_overrides(Arc::clone(&placement_overrides))
                .with_node_starts(node_starts);
        if let Some(ref ss) = small_store {
            store = store.with_inline_store(std::sync::Arc::clone(ss)
                as std::sync::Arc<dyn kiseki_common::inline_store::InlineStore>);
        }
        // ADR-049 phase 5a continued: tell RaftShardStore where each
        // per-shard FjallIntentStore should open. With the pointer
        // file present, this routes intents to the fast-tier mount
        // (typically NVMe) instead of the boot disk. Without it,
        // `intent_store_base == data_dir` and behaviour matches the
        // pre-ADR-049 path.
        if let Some(ref dir) = cfg.data_dir {
            store = store.with_intent_store_base(boot_paths.intent_store_base(dir));
        }
        // ADR-041 §"Observability": wire transport metrics BEFORE the
        // first create_shard so the lazy-init listener picks them up.
        store.set_transport_metrics(std::sync::Arc::clone(&metrics.raft_transport));

        // ADR-033 §4: bring up the multiplexed Raft listener BEFORE
        // any per-shard `create_shard` so the control-plane group can
        // share it. Returns the registry handle for the
        // control-plane group's `register_shard`.
        let registry = store.ensure_listener_started(&raft_addr_str);

        // All nodes in the cluster register the shard's per-shard
        // Raft handle with the multiplexed listener. Membership
        // initialization is a separate, explicit step (the
        // `initialize_shard` call below on the bootstrap node)
        // — see the ADR-033 §4 doc on `RaftShardStore::create_shard`.
        store.create_shard(
            bootstrap_shard,
            bootstrap_tenant,
            kiseki_common::ids::NodeId(cfg.node_id),
            kiseki_log::ShardConfig::default(),
            Some(&raft_addr_str),
        );
        // Bootstrap node begins the bootstrap shard's group, once every other
        // node has answered that it does not have it. Followers do not — they
        // learn membership via AppendEntries from the leader.
        if cfg.bootstrap {
            store.begin_shard_when_safe(bootstrap_shard);
        }
        tracing::info!(
            node_id = cfg.node_id,
            peers = cfg.raft_peers.len(),
            "log store: Raft",
        );

        let store_arc = Arc::new(store);

        // ADR-033 §4: control-plane Raft group. Built on the same
        // tokio runtime as the per-shard groups (mixing runtimes
        // deadlocks openraft). Apply hook bridges to RaftShardStore
        // so PrepareSplit on every node creates the new shard's
        // per-shard Raft group locally — closes the cluster-wide
        // split gap surfaced by the @shard-mgmt BDD scenarios.
        let raft_rt = store_arc.raft_runtime_handle();
        // Hold the concrete `ShardStoreApplyHook` Arc so the
        // composition-hydrator registry can be attached later (after
        // the gateway's `CompositionStore` is built). The hook is
        // also passed into `OpenRaftControlStore::new` via the
        // `ApplyHook` trait object — same `Arc`, two references.
        let apply_hook_concrete = Arc::new(crate::cluster_control::ShardStoreApplyHook::new(
            Arc::clone(&store_arc),
            cfg.node_id,
        ));
        apply_hook_for_registry = Some(Arc::clone(&apply_hook_concrete));
        let apply_hook: Arc<dyn crate::cluster_control::ApplyHook> = apply_hook_concrete;
        // ADR-033 §5: shared shard map between (a) the control-plane
        // state machine's apply path (populates it on every node) and
        // (b) the gateway's `shard_map` field (consults it for
        // `route_to_shard`). Single source of truth — see
        // `ControlStateMachine::hydrate_shard_map`.
        let shard_map_store =
            Arc::new(kiseki_control::shard_topology::NamespaceShardMapStore::new());
        let shard_map_for_ctrl = Arc::clone(&shard_map_store);
        let peers_for_ctrl = peers.clone();
        let bootstrap_flag = cfg.bootstrap;
        let data_dir_for_ctrl = cfg.data_dir.clone();
        // Construct on the dedicated Raft runtime (block_on inside a
        // spawned thread so we don't nest runtimes — the same pattern
        // RaftShardStore uses for create_shard).
        let registry_for_ctrl = registry.clone();
        let ctrl_metrics = Arc::clone(&metrics.cluster_control);
        let fence_for_ctrl = Arc::clone(&reclaim_fence);
        let ctrl_store_res: Result<
            Arc<crate::cluster_control::OpenRaftControlStore>,
            std::io::Error,
        > = std::thread::spawn(move || {
            raft_rt.block_on(async move {
                crate::cluster_control::OpenRaftControlStore::new(
                    cfg.node_id,
                    &peers_for_ctrl,
                    data_dir_for_ctrl.as_deref(),
                    &registry_for_ctrl,
                    apply_hook,
                    bootstrap_flag,
                    Some(ctrl_metrics),
                    Some(shard_map_for_ctrl),
                    Some(fence_for_ctrl),
                )
                .await
                .map(Arc::new)
            })
        })
        .join()
        .map_err(|_| "control-plane raft thread panicked".to_owned())?;

        let ctrl_store = ctrl_store_res.map_err(|e| format!("control-plane raft init: {e}"))?;
        // D28e: the fence opens only once this node has applied everything
        // the current leader committed, and closes when it stops being so.
        ctrl_store.spawn_reclaim_fence_watch(Arc::clone(&reclaim_fence));
        // The profile is per cluster (owner decision, 2026-12-19): record
        // it once, and stop this node if its own differs.
        crate::cluster_control::profile_watch::spawn_cluster_profile_watch(
            cfg.node_id,
            kiseki_common::profile::Profile::from_env()?,
            Arc::clone(&ctrl_store),
            &store_arc.raft_runtime_handle(),
        );
        // D29a 2d-3c: the audit group, on the same Raft runtime and the same
        // multiplexed listener as the control-plane group (ADR-041; mixing
        // runtimes deadlocks openraft).
        let registry_for_audit = registry.clone();
        let peers_for_audit = peers.clone();
        let data_dir_for_audit = cfg.data_dir.clone();
        let audit_rt = store_arc.raft_runtime_handle();
        let node_for_audit = cfg.node_id;
        let audit = std::thread::spawn(move || {
            audit_rt.block_on(async move {
                kiseki_audit::raft::OpenRaftAuditStore::open(
                    node_for_audit,
                    &peers_for_audit,
                    data_dir_for_audit.as_deref(),
                    Some(&registry_for_audit),
                )
                .await
                .map(Arc::new)
            })
        })
        .join()
        .map_err(|_| "audit raft thread panicked".to_owned())?
        .map_err(|e| format!("audit raft init: {e}"))?;
        // ADR-035, D28k exit: an Evicted node serves no traffic.
        crate::drain_driver::spawn_self_eviction_watch(
            cfg.node_id,
            Arc::clone(&ctrl_store),
            &store_arc.raft_runtime_handle(),
            evicted.clone(),
            vec![ctrl_store.left().clone(), audit.left().clone()],
        );
        audit_group = Some(audit);
        tracing::info!(
            node_id = cfg.node_id,
            peers = cfg.raft_peers.len(),
            "control-plane Raft group: up (ADR-033 §4)",
        );

        // System namespaces are NOT seeded at boot anymore. Pre-#77
        // (1bb0db0) seeded both `bootstrap_namespace` and `default`
        // with 3×node_count shards. That was wrong: per ADR-033 §1
        // the formula is for **tenant-admin-created** namespaces, not
        // system internals — and applying it at boot forced sequential
        // workloads (BDD scenarios, casual `aws s3 cp`, bench
        // `default_ids()`) to pay 18× per-shard Raft apply + hydrator
        // overhead under load, with no parallelism benefit because the
        // workloads only touch one key at a time.
        //
        // Today:
        // * `bootstrap_shard` is created inline above (per-shard Raft
        //   group with full cluster voter set). NFS / FUSE / S3 GET-
        //   by-id paths use it via the legacy single-shard local
        //   registration in `register_new_namespace`.
        // * Fresh tenant namespaces (created via
        //   `POST /admin/topology/namespaces` or first-touch through
        //   `ControlPlaneNamespaces`) get the formula's full
        //   `max(min(3×N, 64), 3)` shards. That's where the multi-
        //   shard fanout actually pays off — tenants run parallel
        //   workloads across many keys.
        //
        // Perf-test harnesses MUST create their own tenant namespace
        // (admin API + dedicated `--bench-namespace`) rather than
        // targeting `default`. See `infra/gcp/benchmarks/setup-shards.sh`
        // for the operator script.

        // ADR-049 phase 5a: now that the control-plane Raft is up,
        // run the boot helper. This: (1) discovers local devices via
        // `/proc/mounts`, (2) submits `UpsertNodeInventory` to the
        // catalog, (3) reads policy, (4) computes resolved tier
        // paths, (5) checks I-CP-Move against the prior pointer
        // file, (6) saves the pointer file with the resolved paths.
        // The stores are open already, at the paths of the file as it
        // was (`BootTierPaths::load` above). What is written here counts
        // at the next start, and nothing moves data from one path to another.
        if let Some(ref data_dir) = cfg.data_dir {
            use crate::cluster_control::{device_discovery, phase5_boot};
            let tags_env = std::env::var("KISEKI_DEVICE_TAGS").unwrap_or_default();
            let tags = device_discovery::DeviceTagMap::parse(&tags_env);
            let catalog_for_phase5 = Arc::new(ctrl_store.state());
            let ctrl_for_submit = Arc::clone(&ctrl_store);
            let submit: phase5_boot::SubmitInventoryFn = Box::new(move |cmd| {
                Box::pin(async move {
                    ctrl_for_submit
                        .submit(cmd)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("UpsertNodeInventory submit: {e}"))
                })
            });
            let boot_inputs = phase5_boot::Phase5BootInputs {
                node_id: kiseki_common::ids::NodeId(cfg.node_id),
                data_dir: data_dir.as_path(),
                tags: &tags,
                catalog: catalog_for_phase5,
                submit_inventory: submit,
            };
            match phase5_boot::run(boot_inputs).await {
                Ok(resolved) => {
                    tracing::info!(
                        node_id = cfg.node_id,
                        devices = resolved.inventory.devices.len(),
                        "ADR-049 phase 5a boot: catalog populated, pointer file saved",
                    );
                }
                Err(phase5_boot::Phase5BootError::PathVersionMismatch {
                    tier_label,
                    prior,
                    resolved,
                    ..
                }) => {
                    return Err(format!(
                        "the store for {tier_label} has data at {}, and the settings say {}. Nothing \
                         was changed. Give the old mount its tag in KISEKI_DEVICE_TAGS again, or move \
                         the data: see \"Move metadata or small files to another disk\" in the docs \
                         (I-CP-Move)",
                        prior.display(),
                        resolved.display(),
                    )
                    .into());
                }
                Err(e) => {
                    // Non-fatal at phase 5a: log + continue so the
                    // cluster doesn't refuse to boot under partial
                    // ADR-049 wiring. The pointer file gets written
                    // on the next successful boot once the issue is
                    // resolved (catalog reachable, policy set, etc.).
                    tracing::warn!(error = %e, "ADR-049 phase 5a boot non-fatal error (continuing)");
                }
            }
        }

        // I-T6: the nodes compare their clocks.
        let (control, this) = (Arc::clone(&ctrl_store), cfg.node_id);
        let others = move || {
            let mut all = control.voters();
            all.retain(|(id, _)| *id != this);
            all
        };
        let told = Arc::default();
        clocks = Some(Arc::clone(&told));
        let watch = crate::clock_watch::ClockWatch {
            clocks: told,
            others: Box::new(others),
        };
        tokio::spawn(watch.run());

        cluster_control_store = Some(ctrl_store);
        raft_shard_store_for_admin = Some(Arc::clone(&store_arc));
        // Hand the shard map to the gateway-construction block below.
        // Until `gw.set_shard_map(...)` is called the map sits idle —
        // the apply path still hydrates it (so admin RPC reads work),
        // but the data path doesn't consult it.
        shard_map_store_for_gateway = Some(Arc::clone(&shard_map_store));

        store_arc
    } else if let Some(ref dir) = cfg.data_dir {
        std::fs::create_dir_all(dir.join("raft")).ok();
        // Match the composition + chunk store durability knobs:
        // when KISEKI_RAFT_FLUSH_INTERVAL_MS is set, the Raft log
        // commits with PersistMode::Buffer and a periodic task
        // drives the fsync barrier. Multi-node deployments recover
        // the loss window via Raft replication on restart; single-
        // node deployments accept the documented per-knob loss
        // window in exchange for the throughput lift (PUT path was
        // fsync-bound at ~31 k op/s with sync-per-write).
        let raft_flush_interval_ms = std::env::var("KISEKI_RAFT_FLUSH_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok());
        let log_path = dir.join("raft").join("log");
        let store = if raft_flush_interval_ms.is_some() {
            // #151/W6 barrier metrics are attached only on this arm:
            // the `open` arm fsyncs inline per write, so there is no
            // separate barrier to measure (see `fsync_barrier`'s
            // `sync_per_write` branch).
            kiseki_log::persistent_store::PersistentShardStore::open_eventual_with_metrics(
                &log_path,
                Some(Arc::clone(&metrics.raft_log)),
            )
            .await
        } else {
            kiseki_log::persistent_store::PersistentShardStore::open(&log_path).await
        }
        .map_err(|e| format!("persistent store: {e}"))?;
        // GH #366: with no Raft state machine to apply them, this store
        // writes each delta's inline payloads itself.
        let store = match small_store {
            Some(ref ss) => store.with_inline_payload_store(std::sync::Arc::clone(ss)
                as std::sync::Arc<dyn kiseki_common::inline_store::InlineStore>),
            None => store,
        };
        if cfg.bootstrap {
            store.create_shard(
                bootstrap_shard,
                bootstrap_tenant,
                kiseki_common::ids::NodeId(1),
                kiseki_log::ShardConfig::default(),
            );
        }
        if let Some(interval_ms) = raft_flush_interval_ms {
            // Periodic Raft-log fsync. Same shape as the
            // composition store flusher: cheap memtable + WAL append
            // inline, durability barrier at a bounded cadence.
            // Borrow a flush handle over every per-shard log database
            // for the flush task. The handle also covers shards
            // created after this point.
            let fjall = store.flusher();
            tracing::info!(
                interval_ms,
                "log store: persistent fjall (eventual durability)"
            );
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
                tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    tick.tick().await;
                    if let Err(e) = fjall.flush() {
                        tracing::warn!(error = %e, "raft log periodic flush failed");
                    }
                }
            });
        } else {
            tracing::info!(path = %dir.display(), "log store: persistent (fjall)");
        }
        Arc::new(store)
    } else {
        let store = kiseki_log::MemShardStore::new();
        if cfg.bootstrap {
            store.create_shard(
                bootstrap_shard,
                bootstrap_tenant,
                kiseki_common::ids::NodeId(1),
                kiseki_log::ShardConfig::default(),
            );
        }
        tracing::info!("log store: in-memory (no persistence)");
        Arc::new(store)
    };

    // Wrap in `InstrumentedLogOps` so every LogOps call records to
    // `LogMetrics` and emits a tracing span. The wrapper is opaque
    // to callers (still `Arc<dyn LogOps>`); inner store paths that
    // need concrete types (`RaftShardStore::initialize_shard` for
    // SplitShard's leader-side init) hold their own typed `Arc`.
    //
    // Skipped when `KISEKI_OBSERVABILITY=off` so perf runs measure
    // bare LogOps throughput. See the explanatory comment near the
    // key-store wrap above.
    let log_store: Arc<dyn kiseki_log::LogOps + Send + Sync> = if observability_enabled {
        Arc::new(kiseki_log::InstrumentedLogOps::new(
            log_store,
            Arc::clone(&metrics.log),
        ))
    } else {
        log_store
    };

    // GH #332 / I-K3: every delta payload is sealed for its tenant before
    // it reaches the log. `log_store` stays raw for the log service (a
    // forwarded append arrives already sealed by the follower that built
    // it), for reads and for shard admin; every writer gets `sealed_log`.
    // Tenant keys come from the same source as the master key, held for
    // the I-K15 TTL; the master key from the slot the gateway installs it
    // into, so the codec and the gateway always see the same key.
    let key_source = crate::master_key::MasterKeySource::from_env(cfg.tls.as_ref());
    // D26c-iii: the fixed, public development key never runs in production.
    crate::master_key::dev_key_verdict(&key_source, kiseki_common::profile::Profile::from_env()?)?;
    let master_key_slot = kiseki_gateway::mem_gateway::MasterKeySlot::default();
    // What is set for the cluster and its tenants, as this node has it. `None`: it is the only one.
    let control_copy = cluster_control_store.as_ref();
    let control_copy =
        control_copy.map(|store| crate::cluster_control::current::Current::watch(store.clone()));
    let known_shares: Arc<dyn crate::own_keys::known::Known> = Arc::new(
        crate::own_keys::known::ByTheControlPlane(control_copy.clone()),
    );
    // ADR-028: tenants with keys of their own, whose providers this node asks.
    let vault = crate::own_keys::permitted(&cfg.kms_hosts)?
        .map(|hosts| Arc::new(crate::own_keys::Vault::new(hosts, cfg.tls.clone())));
    let own_keys = vault.as_ref().map(|vault| {
        Arc::new(crate::own_keys::OwnKeys::new(
            Arc::clone(vault) as _,
            metrics.own_keys.clone(),
        ))
    });
    let tenant_key_cache = {
        let slot = Arc::clone(&master_key_slot);
        Arc::new(
            kiseki_gateway::tenant_key_cache::TenantKeyCache::new(
                crate::tenant_keys::fetcher_for(
                    &key_source,
                    own_keys.clone(),
                    Arc::clone(&known_shares),
                ),
                Arc::new(move || slot.load_full()),
                crate::tenant_keys::ttl_from_env(),
            )
            // I-O3 (D26c): under production, tenant keys that cannot be
            // locked in memory are not used.
            .with_locked_keys_required(
                kiseki_common::profile::Profile::from_env()?.is_production(),
            ),
        )
    };
    let delta_codec: Arc<dyn kiseki_composition::sealing::DeltaPayloadCodec> = Arc::new(
        kiseki_gateway::delta_codec::Rev2DeltaCodec::new(Arc::clone(&tenant_key_cache) as _),
    );
    let sealed_log: Arc<dyn kiseki_log::LogOps + Send + Sync> =
        Arc::new(kiseki_composition::sealing::SealedLog::new(
            Arc::clone(&log_store) as _,
            Arc::clone(&delta_codec),
        ));

    if cfg.bootstrap {
        tracing::info!(
            shard = %bootstrap_shard.0,
            tenant = %bootstrap_tenant.0,
            "bootstrap: shard created for tenant",
        );
    }

    // Audit (D29a 2d-3c): the replicated audit log. Every record is
    // committed by the audit group's leader under this node's origin key;
    // reads serve this replica. The admin web UI and `kiseki-admin audit
    // query` read the same log the runtime appends to.
    let audit_production = kiseki_common::profile::Profile::from_env()?.is_production();
    let audit_group = if let Some(g) = audit_group {
        g
    } else {
        let own: std::collections::BTreeMap<u64, String> = cfg
            .raft_peers
            .iter()
            .filter(|(id, _)| *id == cfg.node_id)
            .cloned()
            .collect();
        Arc::new(
            kiseki_audit::raft::OpenRaftAuditStore::new(cfg.node_id, &own, cfg.data_dir.as_deref())
                .await
                .map_err(|e| format!("audit raft init: {e}"))?,
        )
    };
    let configured_audit = configured_audit_members(cfg.node_id, &cfg.raft_peers);
    let membership = audit_membership_check(
        &audit_group,
        &configured_audit,
        cluster_control_store.as_deref(),
        audit_production,
    );
    if let Some(warning) = membership.await? {
        tracing::warn!(target: "kiseki::audit", "{warning}");
    }
    let audit_origin = crate::audit_forward::ForwardOrigin {
        raft_id: cfg.node_id,
        fabric_id: audit_origin_fabric_id(cfg.node_id, &cfg.raft_peers),
    };
    let audit_transport: Arc<crate::audit_forward::GrpcForwardTransport> = match cfg.tls.as_ref() {
        Some(files) => {
            let read = |p: &std::path::Path| {
                std::fs::read(p).map_err(|e| format!("audit forwarding: read {}: {e}", p.display()))
            };
            Arc::new(crate::audit_forward::GrpcForwardTransport::new(
                admin_peers.clone(),
                &read(&files.ca_path)?,
                &read(&files.cert_path)?,
                &read(&files.key_path)?,
            )?)
        }
        // D39a: a plaintext dev or test cluster declares its origin.
        None => Arc::new(crate::audit_forward::GrpcForwardTransport::plaintext(
            admin_peers.clone(),
            audit_origin.fabric_id.clone(),
        )?),
    };
    let audit_forward_handler = Arc::new(crate::audit_forward::AuditForwardHandler::new(
        Arc::clone(&audit_group) as Arc<dyn crate::audit_forward::AuditForwardSink>,
        cfg.node_id,
        // 2d-2 review F5: from the profile, which fails safe when unset.
        audit_production,
    ));
    let audit_forwarder = Arc::new(crate::audit_forward::AuditForwarder::new(
        Arc::clone(&audit_group) as Arc<dyn crate::audit_forward::AuditForwardSink>,
        Arc::clone(&audit_transport) as _,
        audit_origin,
        Arc::new(kiseki_audit::origin::OriginSequence::new()),
        crate::audit_forward::ForwardTiming::default(),
    ));
    let audit_replicated = Arc::new(crate::replicated_audit::ReplicatedAudit::new(
        Arc::clone(&audit_group),
        audit_forwarder,
    )?);
    {
        let (audit, gauge) = (
            Arc::clone(&audit_replicated),
            metrics.audit_background_pending.clone(),
        );
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                tick.tick().await;
                gauge.set(i64::try_from(audit.pending()).unwrap_or(i64::MAX));
            }
        });
    }
    let audit_for_ui: Arc<dyn kiseki_audit::AuditOps + Send + Sync> = audit_replicated;
    // I-WA8: the advisory runtime records lifecycle events in this log,
    // and refuses them until it is set.
    let _ = advisory.audit.set(Arc::clone(&audit_for_ui));
    let keys = Arc::clone(&tenant_key_cache);
    crate::integrity::Watch {
        node: cfg.node_id,
        audit: Arc::clone(&audit_for_ui),
        residents: Arc::new(move || keys.residents()),
    }
    .start(kiseki_common::profile::Profile::from_env()?);
    tracing::info!(
        events = audit_for_ui.total_events(),
        "audit log: replicated (D29a)",
    );

    // Metrics — built early so the cluster-fabric Arc<FabricMetrics>
    // can be threaded into the per-peer client wrappers below.
    // (KisekiMetrics is also constructed before the log-store
    // creation above so `raft_transport` metrics can be wired into
    // the multiplexed listener BEFORE its first `create_shard` call.
    // See `metrics.raft_transport` plumbing in the multi-node path.)
    let _ = &metrics;

    // Captures the chunk-store device handle + composition fjall
    // flusher when their respective group-commit modes are on, so
    // the gateway's `fsync_pending` hook can drive explicit fsyncs
    // from FUSE / NFS `fsync(2)` callers (POSIX-compliance for
    // the eventual-durability optimization). Declared up here so
    // both the chunk-store section below and the composition-store
    // section further down can write into the same scope.
    let mut comp_flusher_for_fsync: Option<kiseki_composition::persistent::FjallFlusher> = None;
    let mut chunk_device: Option<std::sync::Arc<dyn kiseki_block::DeviceBackend>> = None;
    let mut lacks_a_device = false;
    let mut evacuator = None;
    let mut chunk_flusher_for_fsync: Option<kiseki_chunk::ChunkFlusher> = None;

    // GH #39 wiring: the `io_uring` Cargo feature on `kiseki-block`
    // adds a `UringFileBackedDevice` alongside `FileBackedDevice`.
    // `kiseki_block::open_or_init_device` reads `KISEKI_IO_URING` and
    // returns the appropriate `Arc<dyn DeviceBackend>` (falling back
    // to `FileBackedDevice` when the feature isn't compiled in or
    // when the kernel rejects ring setup). We feed that handle into
    // `PersistentChunkStore::from_device` so the chunk store's data
    // plane actually points at the operator's choice — without
    // this, the env var was just a log line.

    // Local chunk store: persistent (raw block device) if KISEKI_DATA_DIR
    // set, otherwise in-memory. Wrapped via SyncBridge so it satisfies
    // AsyncChunkOps — the cluster fabric and the gateway both consume the
    // async surface (Phase 16a, D-7).
    let grace = reclaim_grace();
    if grace < kiseki_chunk::dying::SAFE_GRACE {
        tracing::warn!(
            grace_s = grace.as_secs(),
            least_s = MIN_GRACE_S,
            safe_s = kiseki_chunk::dying::SAFE_GRACE.as_secs(),
            "KISEKI_CHUNK_RECLAIM_GRACE_S is so short that it must be the same on every node, and that the nodes' clocks must agree",
        );
    }
    let dying_chunks = Arc::new(kiseki_chunk::dying::DyingChunks::new(grace));
    let local_chunk_store: Arc<dyn kiseki_chunk::AsyncChunkOps> = if let Some(ref dir) =
        cfg.data_dir
    {
        std::fs::create_dir_all(dir.join("chunks")).ok();
        // ADR-022 rev-4: chunk meta moved off JSON to fjall. Path
        // is now a keyspace directory (no extension).
        // ADR-049 phase 5a continued: ChunkMeta tier resolved via
        // boot_paths. The raw chunk data still lives on the
        // `KISEKI_RAW_DEVICES` block-device pool — only the fjall
        // envelope/extent metadata moves to the resolved mount.
        let meta_path = boot_paths.chunk_meta(dir);
        if let Some(parent) = meta_path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        // ADR-024 + ADR-029: when the operator provisioned raw JBOD
        // data devices (`KISEKI_RAW_DEVICES`), open each as a
        // `RawBlockDevice` — probe-driven `O_DIRECT` for SSD/NVMe,
        // buffered for HDD — and span them into one capacity pool so
        // the node uses its full provisioned storage. Otherwise fall
        // back to a single file-backed device on `KISEKI_DATA_DIR`
        // (VMs / CI / single-node dev), sized from
        // `KISEKI_CHUNK_DEVICE_BYTES` (default 4 GiB). The hard-coded
        // 4 GiB file was GH #115 — it capped every node at 4 GiB and
        // silently ignored the provisioned NVMe.
        let (paths, devices) = if cfg.raw_devices.is_empty() {
            let dev_path = dir.join("chunks").join("data.dev");
            let size = std::env::var("KISEKI_CHUNK_DEVICE_BYTES")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(4 * 1024 * 1024 * 1024);
            tracing::info!(
                path = %dev_path.display(),
                size_gb = size / (1024 * 1024 * 1024),
                "chunk store: file-backed device (no KISEKI_RAW_DEVICES configured)",
            );
            let device = kiseki_block::open_or_init_device(&dev_path, size)
                .map_err(|e| format!("chunk device backend init: {e}"))?;
            (vec![dev_path], vec![Ok(device)])
        } else {
            let paths = cfg.raw_devices.iter().map(std::path::PathBuf::from);
            (paths.collect(), open_raw_devices(&cfg.raw_devices))
        };
        let opened = devices.iter().zip(paths);
        let paths_of_devices = opened
            .filter_map(|(device, path)| Some((device.as_ref().ok()?.device_id(), path)))
            .collect();
        let store = kiseki_chunk::PersistentChunkStore::from_devices(devices, &meta_path)
            .map_err(|e| format!("persistent chunk store: {e}"))?;
        tracing::info!(
            devices = store.device_handle().device_breakdown().len(),
            total_gb = store.device_handle().capacity().1 / (1024 * 1024 * 1024),
            "chunk store: open",
        );
        // Receiver-side write_chunk phase histogram so /metrics shows
        // dedup_check / extent_io / save_meta / device_sync per write.
        store.set_write_phase_metric(Arc::new(
            metrics.chunk_persistent_write_phase_duration.clone(),
        ));
        // Group commit: per-write fsync was serializing concurrent
        // fabric receivers through the kernel sync. Disable inline
        // sync; the periodic flush task below keeps disk state fresh.
        // Crash safety: Raft replication ensures cross-node durability;
        // a single-node loss of ≤ flush_interval-ms of writes is
        // recovered by the under-replication scrub when the node
        // returns. See `PersistentChunkStore::sync_per_write` doc.
        store.set_sync_per_write(false);
        let flusher = store.flusher();
        // Capture for the gateway `fsync_pending` hook so explicit
        // `fsync(2)` from FUSE / NFS clients forces a real sync of
        // data and records rather than waiting for the periodic task.
        chunk_flusher_for_fsync = Some(flusher.clone());
        chunk_device = Some(store.device_handle());
        lacks_a_device = store.lacks_a_device();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(chunk_flush_interval());
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let flusher = flusher.clone();
                let res = tokio::task::spawn_blocking(move || flusher.flush())
                    .await
                    .ok()
                    .and_then(Result::ok);
                if res.is_none() {
                    tracing::warn!("chunk store group-commit flush failed; will retry next tick",);
                }
            }
        });
        tracing::info!(
            path = %dir.display(),
            interval = ?chunk_flush_interval(),
            "chunk store: persistent (raw block, group commit)",
        );
        let store = kiseki_chunk::SyncBridge::new(store)
            .with_reclaim_fence(Arc::clone(&reclaim_fence))
            .with_dying(Arc::clone(&dying_chunks));
        evacuator = Some((store.evacuator(), paths_of_devices, dir.clone()));
        Arc::new(store)
    } else {
        tracing::info!("chunk store: in-memory (no persistence)");
        Arc::new(
            kiseki_chunk::SyncBridge::new(kiseki_chunk::ChunkStore::new())
                .with_reclaim_fence(Arc::clone(&reclaim_fence))
                .with_dying(Arc::clone(&dying_chunks)),
        )
    };

    // GH #36 — the periodic chunk sweep, which is what gives device space
    // back. Where the log counts chunk references (every Raft store), the
    // rows of all shards decide what is freed (`ReclaimSweep`). `gc` frees what
    // the node's own refcount says is unused, where no log counts references.
    //
    // Cadence: 60 s default, override via `KISEKI_CHUNK_GC_INTERVAL_S`.
    // Cheap when there's nothing to do — `gc()` is an in-memory
    // filter over the chunks map keyed on `refcount == 0`. Per-record
    // fjall removes only run for chunks that actually became
    // garbage.
    {
        let gc_store = Arc::clone(&local_chunk_store);
        let sweep = raft_shard_store_for_admin.as_ref().map(|store| {
            let hosted = Arc::clone(store);
            kiseki_chunk_cluster::ReclaimSweep::new(
                Arc::clone(&log_store) as Arc<dyn kiseki_log::LogOps>,
                Arc::clone(&local_chunk_store),
                Arc::clone(&dying_chunks),
                Arc::new(move || hosted.shard_ids()),
            )
        });
        let gc_interval_s = std::env::var("KISEKI_CHUNK_GC_INTERVAL_S")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(60);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(gc_interval_s));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip the first immediate tick — let the server settle
            // before the first sweep. Subsequent ticks fire on schedule.
            tick.tick().await;
            loop {
                tick.tick().await;
                let mut freed = gc_store.gc().await;
                if let Some(ref sweep) = sweep {
                    match sweep.run_once().await {
                        Ok(n) => freed += n,
                        Err(e) => tracing::warn!(error = %e, "chunk reclaim: postponed"),
                    }
                }
                if freed > 0 {
                    tracing::info!(freed_chunks = freed, "chunk GC freed unused chunks");
                } else {
                    tracing::debug!("chunk GC: nothing to reclaim");
                }
            }
        });
        tracing::info!(gc_interval_s, "chunk store: periodic GC task spawned");
    }

    // Capacity + dedup metrics refresher (GH #115). Populates the
    // node-level storage gauges (used to be dead) and the per-device
    // breakdown gauge from `storage_stats()` + `device_breakdown()`.
    // These feed the cluster aggregator and `kiseki-admin capacity`.
    {
        let stats_store = Arc::clone(&local_chunk_store);
        let stats_device = chunk_device.clone();
        let g_used = metrics.storage_device_used_bytes.clone();
        let g_total = metrics.storage_device_total_bytes.clone();
        let g_logical = metrics.storage_logical_bytes.clone();
        let g_physical = metrics.storage_physical_bytes.clone();
        let g_count = metrics.storage_chunk_count.clone();
        let g_meta = metrics.storage_meta_bytes.clone();
        let g_small = metrics.storage_small_bytes.clone();
        // ADR-030 2026-05-31 amendment §"admin-driven metadata device
        // role" — clone the metrics handle + capture data_dir for
        // periodic NodeMetadataCapacity refresh inside the same tick.
        let metrics_for_meta = metrics.clone();
        let meta_data_dir = cfg.data_dir.clone();
        let meta_soft_pct = cfg.meta_soft_limit_pct;
        let meta_hard_pct = cfg.meta_hard_limit_pct;
        // System-disk tier dirs (ADR-030 last-resort tier guardrail).
        let meta_dir = cfg.data_dir.as_ref().map(|d| d.join("metadata"));
        let small_dir = cfg.data_dir.as_ref().map(|d| d.join("small"));
        let interval_s = std::env::var("KISEKI_CAPACITY_REFRESH_INTERVAL_S")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(30);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(interval_s));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut shown = std::collections::BTreeSet::new();
            loop {
                tick.tick().await;
                let s = stats_store.storage_stats().await;
                let to_i64 = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
                g_used.set(to_i64(s.device_used_bytes));
                g_total.set(to_i64(s.device_total_bytes));
                g_logical.set(to_i64(s.logical_bytes));
                g_physical.set(to_i64(s.physical_bytes));
                g_count.set(to_i64(s.chunk_count));
                if let Some(ref md) = meta_dir {
                    g_meta.set(to_i64(dir_size_recursive(md)));
                }
                if let Some(ref sd) = small_dir {
                    g_small.set(to_i64(dir_size_recursive(sd)));
                }
                if let Some(dev) = &stats_device {
                    metrics_for_meta.show_devices(&dev.device_breakdown(), &mut shown);
                }
                // ADR-030 2026-05-31 amendment — refresh the
                // metadata-role device's capacity snapshot in the same
                // tick. `compute_capacity` is df(1) + a sysfs read,
                // cheap relative to the 30s cadence. used_bytes drifts
                // as the data_dir fills; total/soft/hard are stable
                // for any sane mount.
                if let Some(ref dir) = meta_data_dir {
                    let cap =
                        crate::system_disk::compute_capacity(dir, meta_soft_pct, meta_hard_pct);
                    crate::system_disk::emit_capacity_metrics(&metrics_for_meta, &cap);
                }
            }
        });
        tracing::info!(
            interval_s,
            "chunk store: capacity/dedup metrics refresher spawned"
        );
    }

    // ADR-030 §3 + 2026-05-31 amendment §"throughput guard" —
    // per-shard inline-threshold recompute task (leader-only). Polls
    // the metrics handle for the local node's `small_file_budget`,
    // and per shard the delta_count + current ShardConfig. The
    // formula clamps to `[inline_floor, inline_ceiling]`; the
    // throughput guard drops the effective value to floor when the
    // shard's recent inline write rate exceeds
    // `KISEKI_RAFT_INLINE_MBPS` (default 10 MB/s, ADR-030 SF-ADV-1).
    //
    // Only fires `set_shard_config` when the new value differs from
    // the current — keeps the Raft log noise-free and avoids spurious
    // apply-hook work.
    //
    // KISEKI_INLINE_THRESHOLD_RECOMPUTE_S sets the poll interval
    // (default 60 s). `0` disables the task entirely — nothing is
    // spawned and each shard's inline threshold stays wherever it was
    // last committed (benchmark runs pin the small-object path this
    // way). Unset or unparsable keeps the default.
    let recompute_interval_s = std::env::var("KISEKI_INLINE_THRESHOLD_RECOMPUTE_S")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(60);
    // ADR-030 §3 — gateway slot the recompute task pushes the
    // committed per-shard threshold into. Constructed here so the
    // task can capture a clone; the gateway-build block below stores
    // a `Weak<InMemoryGateway>` once the gateway exists. Until then
    // the slot holds `None` and the per-shard push step no-ops
    // (still drives the Raft commit + multi-voter aggregation).
    let gateway_for_threshold_push: Arc<
        parking_lot::RwLock<Option<std::sync::Weak<kiseki_gateway::InMemoryGateway>>>,
    > = Arc::new(parking_lot::RwLock::new(None));
    if recompute_interval_s == 0 {
        tracing::info!(
            "ADR-030 inline-threshold recompute task disabled (KISEKI_INLINE_THRESHOLD_RECOMPUTE_S=0)"
        );
    } else if let Some(ref shard_store_for_recompute) = raft_shard_store_for_admin {
        // Another node's `/metrics` says how full its system disk is. One that
        // does not answer is taken as it was for three rounds, and then left out.
        let (peers, this) = (cfg.raft_peers.clone(), cfg.node_id);
        let serves = cfg.metrics_addr;
        let control = cluster_control_store.clone();
        let others = move || {
            let joined = control.as_ref().map(|c| c.voters()).unwrap_or_default();
            let all = peers.iter().cloned().chain(joined);
            let others = all.filter(|(id, _)| *id != this);
            let node = kiseki_common::ids::NodeId;
            let url =
                |(id, addr): (u64, String)| (node(id), metrics_url_from_raft_peer(&addr, serves));
            others.map(url).collect()
        };
        let mbps_limit = std::env::var("KISEKI_RAFT_INLINE_MBPS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|s| *s > 0)
            .unwrap_or(10);
        let thresholds = crate::inline_threshold::InlineThresholds {
            log: Arc::clone(shard_store_for_recompute),
            metrics: metrics.clone(),
            gateway: Arc::clone(&gateway_for_threshold_push),
            node: kiseki_common::ids::NodeId(cfg.node_id),
            others: Box::new(others),
            mbps_limit,
            every: std::time::Duration::from_secs(recompute_interval_s),
        };
        tokio::spawn(thresholds.run());
        tracing::info!(
            interval_s = recompute_interval_s,
            mbps_limit,
            "ADR-030 inline-threshold recompute task spawned (leader-only per shard)",
        );
    }

    // Cluster chunk fabric (Phase 16a step 12). For each *other* peer
    // in raft_peers we open a lazy mTLS gRPC Channel to its data-path
    // port and wrap it in GrpcFabricPeer. For a 1-node cluster peers
    // is empty and the store degenerates to local-only (D-6); the
    // existing single-node tests stay green by construction.
    //
    // The data-path port carries both the data services AND the
    // ClusterChunkService — peers reuse the same port. The SAN-role
    // interceptor (step 5) gates fabric methods to certs that carry
    // a `spiffe://cluster/fabric/<node-id>` SAN URI.
    let bootstrap_tenant_for_cluster = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
    let mut fabric_peers: Vec<Arc<dyn kiseki_chunk_cluster::FabricPeer>> = Vec::new();
    let data_port = cfg.data_addr.port();
    // 2026-06-01 fabric transport selection. ADR-042 §2.2 calls for
    // TCP-framed-postcard as the default to escape the gRPC/h2 tax;
    // the 2026-06-01 3-node loopback profile confirmed the fabric edge
    // was paying ~14× the receiver-work cost in gRPC overhead alone.
    // **DEFAULT IS TCP** — gRPC stays only as an explicit fallback so
    // a future implementer cannot regress this silently:
    //
    //   KISEKI_FABRIC_TRANSPORT=tcp     (default; ADR-042 §2.2)
    //   KISEKI_FABRIC_TRANSPORT=grpc    (explicit fallback)
    //
    // The TCP-framed fabric listener binds on `data_port + 50`; the
    // gRPC fabric service stays on `data_port` for back-compat during
    // rolling upgrades. Peers chosen at startup based on this flag.
    let fabric_transport_is_tcp = std::env::var("KISEKI_FABRIC_TRANSPORT")
        .ok()
        .map(|v| v.to_ascii_lowercase())
        .is_none_or(|v| !matches!(v.as_str(), "grpc" | "g"));
    let fabric_tcp_port_offset: u16 = 50;
    tracing::info!(
        transport = if fabric_transport_is_tcp {
            "tcp-framed-postcard (ADR-042 §2.2 default)"
        } else {
            "grpc (KISEKI_FABRIC_TRANSPORT=grpc fallback)"
        },
        "fabric peer transport selected",
    );
    // Build a peer-id → fabric address map. `KISEKI_FABRIC_PEERS`
    // (cfg.fabric_peers) overrides the per-port derivation below,
    // which is the only path that works when every node binds a
    // distinct data-path port (e.g. localhost multi-node, BDD).
    let fabric_override: std::collections::HashMap<u64, &str> = cfg
        .fabric_peers
        .iter()
        .map(|(id, addr)| (*id, addr.as_str()))
        .collect();
    // The TCP-framed fabric's client TLS, built once (2026-12-19). A build
    // failure stops the node rather than dial peers in plaintext.
    let fabric_tls = fabric_peer_tls(cfg.tls.as_ref())?;
    for (peer_id, raft_peer_addr) in &cfg.raft_peers {
        if *peer_id == cfg.node_id {
            continue; // skip ourselves
        }
        let fabric_addr = fabric_override.get(peer_id).map_or_else(
            || fabric_addr_from_raft_peer(raft_peer_addr, data_port),
            |s| (*s).to_owned(),
        );
        let name = format!("node-{peer_id}");
        if fabric_transport_is_tcp {
            // TCP-framed-postcard fabric (ADR-042 §2.2 default).
            // Derive the TCP-framed address by adding the port
            // offset to the gRPC fabric address; same host, port+50.
            // Lazy construction — the connect happens on first call,
            // matching tonic Channel semantics. The runtime can come
            // up regardless of peer reachability at startup.
            let tcp_addr = derive_tcp_fabric_addr(&fabric_addr, fabric_tcp_port_offset);
            let peer = tcp_fabric_peer(name.clone(), tcp_addr.clone(), fabric_tls.as_ref())?;
            fabric_peers.push(peer);
            tracing::info!(
                peer_id,
                fabric_addr = %tcp_addr,
                transport = "tcp-framed-postcard (lazy connect)",
                "fabric peer registered for cross-node chunks",
            );
        } else {
            // gRPC fabric (legacy fallback).
            match build_fabric_channel(&fabric_addr, cfg.tls.as_ref()) {
                Ok(channel) => {
                    fabric_peers.push(Arc::new(
                        kiseki_chunk_cluster::GrpcFabricPeer::new(name, channel)
                            .with_metrics(Arc::clone(&metrics.fabric)),
                    ));
                    tracing::info!(
                        peer_id,
                        fabric_addr,
                        transport = "grpc",
                        "fabric peer registered for cross-node chunks",
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        peer_id, fabric_addr, error = %e,
                        "fabric peer channel build failed — peer skipped (cluster may run degraded)",
                    );
                }
            }
        }
    }
    if !fabric_peers.is_empty() {
        tracing::info!(
            peers = fabric_peers.len(),
            "cross-node chunk replication enabled (Phase 16a)",
        );
    } else if cfg.raft_peers.len() > 1 {
        tracing::warn!(
            "cross-node fabric is empty despite raft_peers > 1 — cluster running in local-only mode",
        );
    }
    tracing::info!(
        cluster_size,
        copies = durability.copies,
        min_acks = durability.min_acks,
        strategy = ?durability.strategy,
        "cluster durability defaults",
    );
    // Phase 16e step 1: thread the per-cluster-size strategy into
    // ClusterCfg.ec_strategy so write_chunk / read_chunk dispatch
    // (16d steps 1+5) routes a 6+ node cluster through the EC
    // path, honoring I-C4 ("EC is the default") + I-D1 ("repaired
    // from EC parity").
    // A list of one node is a node by itself, whatever id it has: its copy is here.
    let nodes = Some(&cfg.raft_peers).filter(|nodes| nodes.len() > 1);
    let cluster_nodes_for_cfg: Vec<u64> = nodes.into_iter().flatten().map(|n| n.0).collect();
    let cluster_cfg =
        kiseki_chunk_cluster::ClusterCfg::new(bootstrap_tenant_for_cluster, "default")
            .with_min_acks(durability.min_acks)
            .with_ec_strategy(durability.strategy)
            .with_cluster_nodes(cluster_nodes_for_cfg.clone())
            .with_self_node_id(cfg.node_id);
    // Phase 16d step 4: clone the peer list before it's moved into
    // ClusteredChunkStore so the scrub-scheduler adapters can build
    // a parallel by-id index for HasFragment + repair calls.
    let fabric_peers_for_scrub: Vec<Arc<dyn kiseki_chunk_cluster::FabricPeer>> =
        fabric_peers.iter().map(Arc::clone).collect();
    let mut peers_and_self = fabric_peers_for_scrub.clone();
    // D28k (`I-N5`): the chunk evacuator copies slots to and from any
    // node, this one included, so it also gets a loopback peer to the
    // local fabric listener: the same handler every remote copy reaches.
    let chunk_evacuation: Option<crate::drain_driver::ChunkEvacuation> = cfg
        .raft_peers
        .iter()
        .find(|(id, _)| *id == cfg.node_id)
        .filter(|_| !fabric_peers.is_empty())
        .map(|(id, raft_addr)| {
            let fabric_addr = fabric_override.get(id).map_or_else(
                || fabric_addr_from_raft_peer(raft_addr, data_port),
                |s| (*s).to_owned(),
            );
            let name = format!("node-{id}");
            let own: Option<Arc<dyn kiseki_chunk_cluster::FabricPeer>> = if fabric_transport_is_tcp
            {
                let tcp_addr = derive_tcp_fabric_addr(&fabric_addr, fabric_tcp_port_offset);
                tcp_fabric_peer(name, tcp_addr, fabric_tls.as_ref())
                    .ok()
                    .map(|p| p as Arc<dyn kiseki_chunk_cluster::FabricPeer>)
            } else {
                build_fabric_channel(&fabric_addr, cfg.tls.as_ref())
                    .ok()
                    .map(|channel| {
                        Arc::new(kiseki_chunk_cluster::GrpcFabricPeer::new(name, channel))
                            as Arc<dyn kiseki_chunk_cluster::FabricPeer>
                    })
            };
            peers_and_self.extend(own);
            crate::drain_driver::ChunkEvacuation {
                nodes: cfg.raft_peers.iter().map(|(n, _)| *n).collect(),
                durability,
                oracle: Arc::new(
                    kiseki_chunk_cluster::FabricAvailabilityOracle::new(&fabric_peers_for_scrub)
                        .with_local(cfg.node_id, Arc::clone(&local_chunk_store)),
                ),
                repairer: Arc::new(kiseki_chunk_cluster::FabricRepairer::new(&peers_and_self)),
            }
        });
    // ADR-048 §"Decision" — keep a typed Arc to the ClusteredChunkStore
    // so we can hand it to `FabricSlabStore::open` after the gateway is
    // built (the trait-object form below can't be down-cast back to the
    // concrete type).
    let clustered_chunk_store: Arc<kiseki_chunk_cluster::ClusteredChunkStore> = Arc::new(
        kiseki_chunk_cluster::ClusteredChunkStore::new(
            Arc::clone(&local_chunk_store),
            fabric_peers,
            cluster_cfg,
        )
        .with_metrics(Arc::clone(&metrics.fabric))
        .with_placement_overrides(Arc::clone(&placement_overrides)),
    );
    let chunk_store: Arc<dyn kiseki_chunk::AsyncChunkOps> =
        Arc::clone(&clustered_chunk_store) as Arc<dyn kiseki_chunk::AsyncChunkOps>;

    // Also a node without peers has one: it says what is still in use (ADR-050 D7). Only
    // with peers it looks at all chunks from time to time (Phase 16d step 4).
    let scrub_log = Arc::clone(&log_store) as Arc<dyn kiseki_log::traits::LogOps>;
    // Every shard this node hosts (all of them under D28g stage
    // 1). Before 2026-12-19 the scrub read shard 1 only.
    let scrub_shards: kiseki_chunk_cluster::ShardSource = match raft_shard_store_for_admin.as_ref()
    {
        Some(store) => {
            let store = Arc::clone(store);
            Arc::new(move || store.shard_ids())
        }
        None => Arc::new(Vec::new),
    };
    let scrub_local = Arc::clone(&local_chunk_store);
    let scrub_oracle: Arc<dyn kiseki_chunk_cluster::FragmentAvailabilityOracle> = Arc::new(
        kiseki_chunk_cluster::FabricAvailabilityOracle::new(&fabric_peers_for_scrub)
            .with_local(cfg.node_id, Arc::clone(&local_chunk_store)),
    );
    let scrub_repairer: Arc<dyn kiseki_chunk_cluster::Repairer> =
        Arc::new(kiseki_chunk_cluster::FabricRepairer::new(&peers_and_self));
    let scrub_scheduler = Arc::new(
        kiseki_chunk_cluster::ScrubScheduler::new(
            scrub_log,
            scrub_local,
            scrub_oracle,
            scrub_repairer,
            scrub_shards,
            kiseki_chunk_cluster::UnderReplicationPolicy {
                target_copies: durability.copies,
                min_acks: durability.min_acks,
            },
        )
        // Phase 16e step 3: thread the EC strategy so the scrub
        // dispatches via repair_ec on EC clusters (≥6 nodes per
        // the defaults table). Replication-N stays on the legacy
        // repair() path via the trait default.
        .with_strategy(durability.strategy)
        .with_nodes(cluster_nodes_for_cfg),
    );
    let scrub_scheduler_handle: Option<Arc<kiseki_chunk_cluster::ScrubScheduler>> =
        if fabric_peers_for_scrub.is_empty() {
            None
        } else {
            // Phase 16e step 4: build a shutdown channel + spawn the
            // scheduler with it. On Ctrl-C the data-path serve loop
            // exits via serve_with_shutdown; we send true on the
            // scrub channel so its loop drains cleanly + the
            // JoinHandle joins before the runtime shuts down. Today
            // the runtime doesn't have a shared shutdown signal hook,
            // so the scrub channel sender is leaked here — the
            // process exit terminates the loop. When the runtime
            // grows a unified shutdown registry this sender goes in
            // there.
            let (scrub_shutdown_tx, scrub_shutdown_rx) = tokio::sync::watch::channel(false);
            let scrub_handle = Arc::clone(&scrub_scheduler)
                .start_periodic(std::time::Duration::from_secs(600), scrub_shutdown_rx);
            // Detach: the channel sender + JoinHandle stay alive for
            // the process lifetime. Wiring a unified shutdown signal
            // is a runtime-wide concern tracked in
            // `specs/escalations/`.
            std::mem::drop((scrub_shutdown_tx, scrub_handle));
            if lacks_a_device {
                let pause = std::time::Duration::from_secs(10);
                drop(Arc::clone(&scrub_scheduler).repair_soon(cfg.node_id, pause, 30));
            }
            tracing::info!(
                "scrub scheduler: spawned (under-replication, 10-min cadence, drain-on-shutdown)",
            );
            // ADR-025 W4: also hand the scheduler to
            // `StorageAdminGrpc::with_scrub` so the admin RPC can
            // call `trigger_now()` and `repair_one_chunk()`.
            Some(Arc::clone(&scrub_scheduler))
        };

    // Raw device discovery (KISEKI_RAW_DEVICES) is no longer a
    // separate log-only phase: the chunk-store construction above opens
    // each device as a `RawBlockDevice` and spans them into a
    // `DevicePool` (GH #115). This block previously only logged and
    // dropped the devices on the floor.

    // Composition: wired to log for delta emission. ADR-040 + ADR-022
    // successor: when KISEKI_DATA_DIR is set we back the comp_id →
    // Composition map with a fjall keyspace at
    // `<data_dir>/metadata/compositions/`, so hydrated state survives
    // restart and a node that joins late resumes from durable
    // `last_applied_seq`. Single-node / no-data-dir deployments keep
    // the in-memory backend (MemoryStorage) — same behavior as
    // pre-ADR-040.
    // Captures the keyspace directory so the periodic gauge refresher
    // can stat the on-disk footprint; None when the composition store
    // is in-memory.
    let mut comp_store_path: Option<std::path::PathBuf> = None;
    // The composition index looks like pure derived state — the Raft
    // log is authoritative and the scrub note above says lost
    // compositions re-replicate. It is tempting to hold it in memory
    // and rebuild it at boot, deleting the F3 fsync and the ~9
    // per-shard hydrators that share one fjall journal mutex (the
    // shape ADR-049 I-DI12 names as losing ~5x under concurrent
    // writers).
    //
    // **That does not work, and the reason is delta pruning.**
    // `prune_deltas_below_gc_boundary`
    // (`kiseki-log/src/raft/state_machine.rs:799`) does
    // `self.deltas.drain(..cut)`, and `snapshot_bytes` serialises that
    // same `Vec` — so pruned deltas leave the snapshot too. A rebuild
    // has nothing to replay below the boundary, halts (I-CP5b), and
    // those compositions are unrecoverable. Pinned by
    // `kiseki_composition::hydrator::tests::boot_rebuild_cannot_restore_a_pruned_shard_and_says_so`.
    //
    // So this store's durability is load-bearing: it is the record
    // that survives pruning, and it is what licenses pruning at all.
    // It can be made cheaper (group commit, below) but not deleted.
    // `comp_flusher_for_fsync` declared at the runtime scope above
    // (before chunk-store construction) so both the chunk and
    // composition sections can populate it for the gateway
    // `fsync_pending` hook registration further down.
    let comp_storage: Box<dyn kiseki_composition::persistent::CompositionStorage> =
        if let Some(ref dir) = cfg.data_dir {
            // ADR-049 phase 5a continued: CompositionMeta resolved
            // via boot_paths. Falls back to `<data_dir>/metadata/
            // compositions/` when the pointer doesn't supply a
            // CompositionMeta tier.
            let path = boot_paths.composition_meta(dir);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    format!(
                        "create persistent composition dir {}: {e}",
                        parent.display()
                    )
                })?;
            }
            // Group commit (FUSE p99 fix): every put / bind_name
            // would otherwise trigger an inline fsync. fjall's
            // `PersistMode::Buffer` + a periodic flusher that calls
            // `PersistMode::SyncAll` gives the same crash-safety
            // contract as the previous redb write-behind queue at a
            // bounded loss-window equal to the flush interval.
            // `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` enables eventual
            // durability; multi-node deployments are safe because
            // Raft re-replicates lost compositions via the under-
            // replication scrub on restart.
            let flush_interval_ms = std::env::var("KISEKI_COMPOSITION_FLUSH_INTERVAL_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok());
            let store = kiseki_composition::persistent::FjallStorage::open(&path)
                .map_err(|e| format!("open persistent composition store: {e}"))?;
            let store = if flush_interval_ms.is_some() {
                let store = store.with_eventual_durability(true);
                let flusher = store.flusher();
                // Hand the same flusher to the gateway via
                // `register_fsync_hook` further below, so explicit
                // `fsync(2)` from FUSE / NFS clients forces a real
                // fsync rather than waiting up to `interval_ms` for
                // the periodic task.
                comp_flusher_for_fsync = Some(flusher.clone());
                let interval_ms = flush_interval_ms.unwrap_or(100).max(1);
                // Periodic WAL fsync. The LSM memtable + WAL append
                // happens inline on every write (cheap, in-memory);
                // this task drives the durability barrier at a bounded
                // cadence. Same contract as the previous redb
                // write-behind drainer's flush loop.
                tokio::spawn(async move {
                    let mut tick =
                        tokio::time::interval(std::time::Duration::from_millis(interval_ms));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tick.tick().await;
                        if let Err(e) = flusher.flush() {
                            tracing::warn!(error=%e, "composition store periodic fsync failed");
                        }
                    }
                });
                tracing::info!(
                    path = %path.display(),
                    interval_ms,
                    "composition store: persistent (fjall, eventual durability)",
                );
                store
            } else {
                tracing::info!(
                    path = %path.display(),
                    "composition store: persistent (fjall, immediate fsync)",
                );
                store
            };
            comp_store_path = Some(path);
            Box::new(store)
        } else {
            tracing::info!("composition store: in-memory (no KISEKI_DATA_DIR)");
            Box::new(kiseki_composition::persistent::MemoryStorage::new())
        };
    let comp_store = kiseki_composition::composition::CompositionStore::with_storage(comp_storage)
        .with_log(Arc::clone(&sealed_log));

    // View: shared between gateway (staleness check) and stream
    // processor. With KISEKI_DATA_DIR set, persist views via the
    // ADR-040 sibling so descriptors + watermarks survive restart;
    // otherwise fall back to in-memory.
    let view_storage: Box<dyn kiseki_view::persistent::ViewStorage> = if let Some(ref dir) =
        cfg.data_dir
    {
        let meta_dir = dir.join("metadata");
        std::fs::create_dir_all(&meta_dir)
            .map_err(|e| format!("create persistent view dir {}: {e}", meta_dir.display()))?;
        // ADR-022 rev-7: `views.redb` (a file) became `views/`
        // (a fjall directory). `open` refuses while the old file
        // is still there rather than booting on an empty view
        // set — ADR-004, no migration tool pre-1.0.
        let path = meta_dir.join("views");
        let store = kiseki_view::persistent::PersistentFjallStorage::open(&path)
            .map_err(|e| format!("open persistent view store: {e}"))?;
        tracing::info!(path = %path.display(), "view store: persistent (fjall-backed, ADR-040)");
        Box::new(store)
    } else {
        tracing::info!("view store: in-memory (no KISEKI_DATA_DIR)");
        Box::new(kiseki_view::persistent::MemoryStorage::new())
    };
    // parking_lot::RwLock — read-mostly. The mem_gateway read path
    // takes a read lock to check view staleness on every gateway
    // read; std::sync::Mutex was 9.78% of CPU at 64 KiB GET on the
    // perf flame because all c=16 readers serialized through it.
    // Stream processor (advances watermarks every 100 ms) takes a
    // write lock briefly.
    let view_store = Arc::new(parking_lot::RwLock::new(
        kiseki_view::view::ViewStore::with_storage(view_storage),
    ));

    // Bootstrap namespace + view for protocol gateways. The IDs are
    // deterministic (UUID-from-u128(1) for shard/view, UUIDv5 of
    // "default" for the namespace), and the records are pure
    // convention — a multi-node cluster's followers need them
    // installed locally so the Phase 16f composition hydrator can
    // resolve their `namespace_id` field. Creating them on every node
    // is idempotent. The Raft-specific seeding (initialize the group
    // vs. join as a follower) is the only thing gated on
    // `cfg.bootstrap`.
    let bootstrap_tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1));
    let bootstrap_ns = crate::cluster_control::bootstrap_namespace();
    let bootstrap_view = kiseki_common::ids::ViewId(uuid::Uuid::from_u128(1));
    comp_store.add_namespace(kiseki_composition::namespace::Namespace {
        id: bootstrap_ns,
        tenant_id: bootstrap_tenant,
        shard_id: bootstrap_shard,
        read_only: false,
        versioning_enabled: false,
        compliance_tags: Vec::new(),
        tier_policy: Vec::new(),

        size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools::default(),
        read_staleness_pref_ms: None,
    });
    // ADR-040 §D11: without a control plane a namespace exists only as a
    // `NamespaceCreate` delta, which a restart does not replay. With one,
    // the control plane is the truth and re-registers them below (GH #192).
    if cluster_control_store.is_none() {
        match comp_store.restore_namespaces() {
            Ok(n) => tracing::info!(namespaces = n, "namespaces restored from the store"),
            Err(e) => tracing::error!(
                error = %e,
                "namespaces not restored: their objects answer 503 until each is re-created",
            ),
        }
    }
    let _ = view_store.write().create_view(kiseki_view::ViewDescriptor {
        view_id: bootstrap_view,
        tenant_id: bootstrap_tenant,
        source_shards: vec![bootstrap_shard],
        protocol: kiseki_view::ProtocolSemantics::Posix,
        consistency: kiseki_view::ConsistencyModel::ReadYourWrites,
        discardable: true,
        version: 1,
    });
    if cfg.bootstrap {
        tracing::info!("bootstrap: namespace 'default' + view installed (Raft seed node)");
    } else {
        tracing::info!(
            "bootstrap: namespace 'default' + view installed (Raft follower; will hydrate compositions from log)",
        );
    }

    // Shared gateway: wires composition + chunk + crypto. Used by S3 and NFS.
    // GH #109: the system master key comes from the key manager
    // (`kiseki-keyserver`, ADR-007) over mTLS, never from a constant.
    // Without it the node still comes up, but NOT READY: `/health` answers
    // 503, the gateway refuses every read and write with a typed
    // ServiceUnavailable, and a background task keeps trying. Derivations
    // that must exist at boot (native signing keys, the pNFS layout MAC)
    // start from a random ephemeral key that never seals data and is
    // replaced when the real key arrives. See `master_key.rs`.
    let latest_epoch = Arc::new(match &cfg.data_dir {
        Some(dir) => crate::master_key::LatestEpoch::open(dir)?,
        None => crate::master_key::LatestEpoch::in_memory(),
    });
    let boot_key = crate::master_key::acquire_at_boot(
        &key_source,
        &latest_epoch,
        crate::master_key::boot_wait_from_env(),
    )
    .await;
    let master_key_ready = Arc::new(std::sync::atomic::AtomicBool::new(boot_key.is_some()));
    let master_key = boot_key
        .as_ref()
        .map_or_else(crate::master_key::ephemeral_boot_key, |r| {
            let k = r.current();
            kiseki_crypto::keys::SystemMasterKey::new(*k.material(), k.epoch)
        });
    // ADR-042 §9.1: derive the native-service signing keys (handle
    // tokens, DEK fetch tickets, multipart upload IDs) from the master
    // key BEFORE moving it into the gateway. The grace window is
    // tunable via KISEKI_MASTER_KEY_ROTATION_GRACE_MS (default 5 min).
    let native_grace_ms: u64 = std::env::var("KISEKI_MASTER_KEY_ROTATION_GRACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300_000);
    let native_signing_keys = std::sync::Arc::new(
        kiseki_gateway::native::signing_keys::SigningKeys::new(&master_key, native_grace_ms),
    );
    // Phase 16b step 2: pass the cluster's node-id list as the
    // placement for every fresh chunk. In a 1-node cluster this is
    // empty (the gateway carries vec![] in NewChunkMeta), matching
    // the single-node-degenerate path.
    let cluster_placement: Vec<u64> = cfg.raft_peers.iter().map(|(id, _)| *id).collect();
    // ADR-042 §4 / #103 / #111: the channel pool of the gateway's
    // append-forwarder (forward writes/deletes/multipart to a remote
    // shard leader for every ingress). Peer
    // registration precedence: `KISEKI_PEER_DATA_ADDRS` (localhost-multi-
    // node test harness) else uniform per-node data port (prod posture).
    let mut peers_to_forward_to = kiseki_gateway::native::proxy_client::ProxyClient::new();
    if let Some(files) = &cfg.tls {
        let read = |path: &std::path::Path| {
            std::fs::read(path).map_err(|e| format!("forwarding: read {}: {e}", path.display()))
        };
        peers_to_forward_to = peers_to_forward_to
            .with_tls(
                &read(&files.ca_path)?,
                &read(&files.cert_path)?,
                &read(&files.key_path)?,
            )
            .map_err(|e| format!("forwarding: TLS: {e}"))?;
    }
    let peers_to_forward_to = std::sync::Arc::new(peers_to_forward_to);
    {
        let registered =
            parse_peer_data_addrs(std::env::var("KISEKI_PEER_DATA_ADDRS").ok().as_deref());
        if registered.is_empty() {
            let peer_data_port = cfg.data_addr.port();
            for (peer_id, peer_addr) in &cfg.raft_peers {
                if *peer_id == cfg.node_id {
                    continue;
                }
                let host = peer_addr
                    .rsplit_once(':')
                    .map_or(peer_addr.as_str(), |(h, _)| h);
                peers_to_forward_to.register_node(
                    kiseki_common::ids::NodeId(*peer_id),
                    format!("{host}:{peer_data_port}"),
                );
            }
        } else {
            for (peer_id, data_addr) in registered {
                if peer_id == cfg.node_id {
                    continue;
                }
                peers_to_forward_to.register_node(kiseki_common::ids::NodeId(peer_id), data_addr);
            }
        }
    }
    let mut gw_builder =
        kiseki_gateway::InMemoryGateway::new_keyless(comp_store, Arc::clone(&chunk_store))
            // ADR-047: this node's id seeds the per-node perspective clock
            // (the PerspectiveSeq tie-breaker). Decoupled-ack is THE path for
            // async-eligible surfaces (no capability gate).
            .with_node_id(cfg.node_id, node_starts)
            .with_view_store(Arc::clone(&view_store))
            // ADR-044: tenant-isolated content-addressed dedup.
            // ADR-044 / #110: chunk ids key on each tenant's dedup key,
            // derived from the tenant root (GH #332).
            .with_dedup_policy(kiseki_common::tenancy::DedupPolicy::TenantIsolated)
            // #111: forward a remote-led shard's metadata mutation to the
            // leader's LogService (write/delete/multipart, every ingress).
            // GH #332: the forwarded request is the one the gateway built,
            // not the copy `sealed_log` sealed, so the forwarder seals too.
            .with_append_forwarder(std::sync::Arc::new(
                kiseki_composition::sealing::SealedForwarder::new(
                    std::sync::Arc::new(
                        kiseki_gateway::native::append_forwarder::ProxyAppendForwarder::new(
                            std::sync::Arc::clone(&peers_to_forward_to),
                        ),
                    ),
                    Arc::clone(&delta_codec),
                ),
            ))
            .with_master_key_slot(Arc::clone(&master_key_slot))
            // GH #332: chunk keys (KEK, dedup and secret scope) per tenant.
            .with_tenant_keys(Arc::clone(&tenant_key_cache))
            .with_cluster_placement(cluster_placement)
            // Phase 16c step 2: cap per-chunk placement at the
            // size-derived `copies` so a 6-node Replication-3 cluster
            // doesn't list all 6 nodes in every cluster_chunk_state row.
            .with_target_copies(usize::from(durability.copies))
            .with_reclaim_grace(grace)
            // ADR-040 §D7 + §D10 / F-4 closure: thread the read-path
            // retry counters (`kiseki_gateway_read_retry_total` and
            // `kiseki_gateway_read_retry_exhausted_total`) into the
            // gateway so operators can see whether they're hitting
            // the configurable budget.
            .with_retry_metrics(Arc::clone(&metrics.gateway_retry));
    // #129 — inline write path is now multi-node-correct via Raft replication
    // of `AppendChunkAndDeltaRequest.inline_payloads`. The gateway stages the
    // sealed envelope as `(chunk_id, env_bytes)` on the delta; each replica's
    // state-machine apply writes it to its local SmallObjectStore (ADR-022
    // rev-5 fjall-backed, keyed by chunk_id per ADR-030 §2). Cross-node GETs
    // read the local SmallObjectStore by the same chunk_id that the
    // composition references — no fabric round-trip for small files.
    if let Some(ref ss) = small_store {
        gw_builder = gw_builder.with_inline_threshold(
            kiseki_log::ShardConfig::default().inline_threshold_bytes,
            std::sync::Arc::clone(ss)
                as std::sync::Arc<dyn kiseki_common::inline_store::InlineStore>,
        );
    }
    if let Some(ring) = boot_key {
        gw_builder.install_master_keys(ring);
    }
    let gw = Arc::new(gw_builder);
    // ADR-033 §5: hand the shard map to the gateway so writes route
    // by hashed_key range across all shards in the namespace's
    // topology. The map is hydrated by the control-plane apply path
    // (every node) — without this `set_shard_map` call the gateway's
    // `route_to_shard` lookup never fires and every write goes to
    // the namespace's primary `comp.shard_id`, which is what the
    // 2026-05-17 RCA traced "PUT throughput stuck at 1% of GET" to.
    // Before anything is started that asks the gateway for a shard.
    if let Some(sm) = shard_map_store_for_gateway.as_ref() {
        gw.set_shard_map(Arc::clone(sm), Some(bootstrap_ns));
        tracing::info!("gateway shard_map: wired (ADR-033 §5 routing engaged)",);
    }

    // GH #192: gateway namespace registry re-hydration from the
    // control-plane topology Raft. Two halves:
    //
    // 1. Attach the registrar to the apply hook, so every
    //    `CreateNamespace` applied FROM NOW ON (live submits, the
    //    tail of a restart's log replay, snapshot installs)
    //    registers the namespace with this gateway.
    // 2. Drain the state machine's CURRENT namespace set, covering
    //    every apply that fired BEFORE the attach (boot-time log
    //    replay races runtime construction; pre-attach the hook's
    //    registrar `OnceLock` is empty and skips).
    //
    // Attach-then-drain ordering leaves no window; both paths are
    // idempotent so the overlap is harmless. This runs BEFORE any
    // protocol listener (S3 / native / NFS) spawns, so a restarted
    // node never serves `NamespaceNotFound` for a namespace the
    // control plane has already replayed. Without this block, a
    // `docker compose restart` left `compositions.namespaces` empty
    // (it is volatile; the per-shard `NamespaceCreate` delta was
    // already consumed pre-restart per the durable
    // `last_applied_seq`) and 100% of writes failed until an admin
    // re-ran the namespace-create flow.
    let gw_namespace_registrar = Arc::new(GatewayNamespaceRegistrar {
        gw: Arc::clone(&gw),
    });
    if let Some(hook) = apply_hook_for_registry.as_ref() {
        hook.attach_namespace_registrar(Arc::clone(&gw_namespace_registrar)
            as Arc<dyn crate::cluster_control::NamespaceRegistrar>);
    }
    if let Some(ctrl_store) = cluster_control_store.as_ref() {
        let rehydrated = ctrl_store
            .rehydrate_gateway_namespaces(gw_namespace_registrar.as_ref(), |_shard| {})
            .await;
        tracing::info!(
            namespaces = rehydrated,
            "gateway namespace registry: boot re-hydration pass complete (GH #192)",
        );
    }

    // I-O6. What is set may have changed since a node last heard of it, so it refuses writes until
    // it can tell. Before anything that writes by itself is started.
    if let (Some(copy), Some(log)) = (&control_copy, &raft_shard_store_for_admin) {
        let copy = Arc::clone(copy);
        log.maintenance().go_by(move || copy.is_recent());
    }

    // ADR-048 boot wiring — for every pool flagged
    // `requires_migration`, construct a `FabricSlabStore`, register
    // the per-pool backlog tracker, and spawn the slab-EC compactor
    // task on every node that has a Raft shard. The gateway's
    // cold-path read branch consults the slab store; the gateway's
    // `pool_is_async_ack_eligible` consults the backlog registry;
    // the compactor task emits `MigrateChunkLocations` deltas as it
    // flushes slabs.
    //
    // Wired AFTER `gw` exists so the per-pool calls below can
    // attach. Skipped entirely when no peer fabric is configured
    // (`fabric_peers_for_scrub.is_empty()`) — slab-EC requires the
    // fabric for fragment distribution, and a single-node cluster
    // has nothing to scatter across.
    let slab_backlog_registry: Arc<
        parking_lot::RwLock<
            std::collections::HashMap<
                String,
                Arc<parking_lot::Mutex<kiseki_chunk::slab::SlabBacklog>>,
            >,
        >,
    > = Arc::new(parking_lot::RwLock::new(std::collections::HashMap::new()));
    if let Some(ref data_dir) = cfg.data_dir {
        if fabric_peers_for_scrub.is_empty() {
            tracing::debug!("slab-EC boot: skipped (single-node cluster, no fabric peers)");
        } else {
            let pool_snapshot = chunk_store.snapshot_pools().await;
            let placement_nodes_for_slab: Vec<u64> =
                cfg.raft_peers.iter().map(|(id, _)| *id).collect();
            // Register the backlog tracker on the gateway eagerly —
            // the registry is shared between every pool's
            // compactor and the gateway's `is_async_ack_eligible`
            // gate.
            gw.set_slab_backlog_registry(Arc::clone(&slab_backlog_registry));
            let mut migration_pools: Vec<String> = Vec::new();
            for pool in &pool_snapshot {
                if !pool.requires_migration {
                    continue;
                }
                migration_pools.push(pool.name.clone());
                let ec_strategy = match pool.durability {
                    kiseki_chunk::DurabilityStrategy::ErasureCoding {
                        data_shards,
                        parity_shards,
                    } => kiseki_chunk_cluster::ec::EcStrategy::Ec {
                        data: data_shards,
                        parity: parity_shards,
                    },
                    // Replication pools migrate to EC by default —
                    // the cold tier is EC-4+2 regardless of the
                    // hot-tier replication factor.
                    _ => kiseki_chunk_cluster::ec::EcStrategy::Ec { data: 4, parity: 2 },
                };
                let slab_data_dir = data_dir.join("slab_pools").join(&pool.name);
                let slab_store = match kiseki_chunk_cluster::slab_store::FabricSlabStore::open(
                    Arc::clone(&clustered_chunk_store),
                    placement_nodes_for_slab.clone(),
                    ec_strategy,
                    &slab_data_dir,
                    pool.name.clone(),
                ) {
                    Ok(s) => Arc::new(s),
                    Err(e) => {
                        tracing::warn!(
                            pool = %pool.name,
                            error = %e,
                            "slab-EC boot: FabricSlabStore::open failed (compactor skipped for this pool)",
                        );
                        continue;
                    }
                };
                // Hand the FIRST migration-eligible pool's store to
                // the gateway as the cold-tier resolver. The
                // gateway today routes by chunk_locations' embedded
                // pool name, but it only holds one SlabStore handle;
                // a per-pool handle map is a follow-up if a single
                // cluster runs multiple migration-eligible pools.
                gw.set_slab_store(
                    Arc::clone(&slab_store) as Arc<dyn kiseki_chunk::slab::SlabStore>,
                );
                // Register backlog tracker in the shared registry so
                // the gateway sees it on `pool_is_async_ack_eligible`.
                let backlog = Arc::new(parking_lot::Mutex::new(
                    kiseki_chunk::slab::SlabBacklog::new(),
                ));
                slab_backlog_registry
                    .write()
                    .insert(pool.name.clone(), Arc::clone(&backlog));

                // Spawn the compactor task. `namespaces` is filled
                // by the runtime's namespace-discovery hook at
                // startup; until then the compactor scans the
                // bootstrap namespace (UUIDv4 0..0 + 1 from the
                // bootstrap_view setup at the top of run_main).
                // Subsequent namespaces register dynamically via
                // the control-plane apply path; a periodic
                // namespace-snapshot refresh inside the compactor
                // loop is a follow-up.
                let compositions_for_task = gw.compositions_handle();
                let cfg_for_task = kiseki_chunk_cluster::slab_compactor::CompactorCfg {
                    pool: pool.name.clone(),
                    sweep_interval: std::time::Duration::from_secs(5),
                    data_shards: 4,
                    parity_shards: 2,
                    namespaces: compositions_for_task
                        .list_namespaces()
                        .into_iter()
                        .map(|n| n.id)
                        .collect(),
                };
                // Weak, as the slab store: the task must not keep the gateway.
                let gw_for_shards = Arc::downgrade(&gw);
                let shard_of: Arc<kiseki_chunk_cluster::slab_compactor::ShardOf> =
                    Arc::new(move |row| gw_for_shards.upgrade()?.shard_of(row).ok());
                // Carve out a slab-store handle the compactor owns
                // (separate Arc from the one passed to the gateway).
                let slab_store_for_task: Arc<dyn kiseki_chunk::slab::SlabStore> =
                    Arc::clone(&slab_store) as _;
                let log_for_task: Arc<dyn kiseki_log::traits::LogOps + Send + Sync> =
                    Arc::clone(&sealed_log);
                let registry_for_task =
                    Arc::new(kiseki_chunk_cluster::slab_store::SlabBacklogRegistry::new());
                // Seed the registry with the per-pool backlog so
                // `get_or_insert(pool)` returns the same handle the
                // gateway is reading from. The compactor's `spawn`
                // helper does its own `get_or_insert`; we mirror
                // the entry here.
                {
                    let _ = registry_for_task.get_or_insert(&pool.name);
                }
                let local_for_task: Arc<dyn kiseki_chunk::AsyncChunkOps> =
                    Arc::clone(&local_chunk_store);
                kiseki_chunk_cluster::slab_compactor::spawn(
                    cfg_for_task,
                    compositions_for_task,
                    local_for_task,
                    Arc::clone(&slab_store_for_task),
                    Arc::clone(&log_for_task),
                    Arc::clone(&shard_of),
                    registry_for_task,
                );

                // ADR-048 §"Slab GC" maintenance rewrite pass.
                // Runs at 50 s cadence (10× the compactor sweep) —
                // rewrites a fragmented slab is heavier than
                // flushing a fresh one, so the pass is deliberately
                // slow.
                let maintenance_pool = pool.name.clone();
                let maintenance_store = Arc::clone(&slab_store);
                let maintenance_log = Arc::clone(&log_for_task);
                let maintenance_compositions = gw.compositions_handle();
                let maintenance_threshold = std::env::var("KISEKI_SLAB_REWRITE_RATIO")
                    .ok()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|r| (0.0..=1.0).contains(r))
                    .unwrap_or(0.5);
                tokio::spawn(async move {
                    let mut tick = tokio::time::interval(std::time::Duration::from_secs(50));
                    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                    loop {
                        tick.tick().await;
                        let rewritten = kiseki_chunk_cluster::slab_compactor::run_maintenance_pass(
                            &maintenance_pool,
                            4,
                            2,
                            &*maintenance_store,
                            &kiseki_chunk_cluster::slab_compactor::MigrationLog {
                                log: maintenance_log.as_ref(),
                                compositions: &maintenance_compositions,
                                shard_of: shard_of.as_ref(),
                            },
                            maintenance_threshold,
                        )
                        .await;
                        if rewritten > 0 {
                            tracing::info!(
                                pool = %maintenance_pool,
                                rewritten,
                                "slab-EC maintenance: rewrite pass complete",
                            );
                        }
                    }
                });

                tracing::info!(
                    pool = %pool.name,
                    "slab-EC boot: compactor + maintenance spawned (sweep 5s, rewrite 50s)",
                );
            }
            if migration_pools.is_empty() {
                tracing::debug!("slab-EC boot: no pools flagged requires_migration");
            }
        }
    }

    // ADR-030 §3 — register the gateway with the inline-threshold
    // recompute task so it can push committed per-shard values back
    // into `set_shard_inline_threshold`. Stored as `Weak` so the
    // task doesn't keep the gateway alive past shutdown.
    *gateway_for_threshold_push.write() = Some(Arc::downgrade(&gw));
    // Wire the shared workflow table + Prometheus counter so the
    // gateway's `x-kiseki-workflow-ref` header validation
    // (mem_gateway::write) is fully observable end-to-end. Without
    // this the gateway's atomic counters tick but `/metrics` shows
    // zero — and the BDD harness has nothing to assert on.
    gw.set_known_workflows(Arc::clone(&advisory.known));
    // I-WA5: a tenant is told what it holds itself of this memory.
    let _ = advisory
        .own_use
        .set(kiseki_gateway::GatewayOps::write_memory(&*gw));

    // ADR-059 D2. A server that would fetch from elsewhere than it was told does not start.
    let idp_fetcher =
        crate::idp_fetch::Fetcher::from_config(&cfg.idp_fetch_hosts, cfg.idp_fetch_ca.as_deref())?;
    // Access keys and rights are looked up in `control_copy`.
    // Before any listener: what is made without them has no list.
    let dev = kiseki_common::profile::Profile::from_env()? == kiseki_common::profile::Profile::Dev;
    // I-CS2: object reads confirm the namespace registry and shard map
    // against the control-plane leader within their staleness bound.
    if let Some(copy) = &control_copy {
        gw.set_control_read_index(Arc::new(ControlReadIndexAdapter(Arc::clone(copy))));
    }
    if let Some(clocks) = &clocks {
        gw.set_cluster_clock(crate::clock_watch::to_begin_years(Arc::clone(clocks)));
    }
    // I-WA12. A server of one node has nowhere to set anything: the defaults hold.
    match &control_copy {
        Some(copy) => {
            let copy = Arc::clone(copy);
            let rules = crate::cluster_control::advisory_policy::ByThisCopy::new(copy).await;
            advisory.rules.set(Arc::new(rules));
        }
        None => advisory.rules.fix(HintBudget::default()),
    }
    // I-WA14: what a hint names, and whether it is held.
    let named = crate::cluster_control::advisory_policy::NamedHere {
        store: gw.compositions_handle(),
        copy: control_copy.clone(),
    };
    let _ = advisory.compositions.set(Arc::new(named));
    let development = open_for_development(dev, cfg.tls.is_some(), bootstrap_tenant);
    let kept_rights = control_copy.as_ref().map(|copy| {
        Arc::new(crate::cluster_control::rights::KeptRights::new(
            Arc::clone(copy),
            Arc::clone(&tenant_key_cache) as _,
            development,
        ))
    });
    if let Some(kept) = &kept_rights {
        gw.set_rights_source(Arc::clone(kept) as _);
        if development.is_some() {
            tracing::warn!(
                "ADR-059: KISEKI_PROFILE=dev without TLS: whoever reaches this cluster may do \
                 everything in the first tenant's buckets, and what is made in them stays open"
            );
        } else if cfg.tls.is_none() {
            tracing::warn!(
                "ADR-059: a cluster without TLS knows no tenant's admin, so nobody can set \
                 rights and every bucket is closed: set up TLS, or KISEKI_PROFILE=dev for \
                 development"
            );
        }
    } else {
        gw.set_rights_source(Arc::new(crate::cluster_control::rights::NothingKept) as _);
        tracing::warn!(
            "ADR-059: a server of one node keeps no rights and no identity provider: \
             whoever is of a tenant may read and change all that it has here"
        );
    }

    // I-NG7: after the gateway knows its shards and whose rights it asks for.
    let operation_records = if let Some(dir) = cfg.data_dir.as_deref() {
        let way = crate::operation_records::ToTheLeader {
            group: Arc::clone(&audit_group),
            node: cfg.node_id,
            others: Arc::clone(&audit_transport),
        };
        // Its data devices, or the system disk if the data is there.
        let system_disk = boot_capacity.as_ref().map_or(0, |disk| disk.total_bytes);
        let disks = crate::operation_records::room::Disks::new(
            Arc::clone(&local_chunk_store),
            dir,
            system_disk,
            durability.strategy.stored_percent() as u64,
            crate::shared_disk::data_inside(dir, &cfg.raw_devices),
        );
        let gauges = crate::operation_records::room::Gauges {
            filled: metrics.audit_records_device_permille.clone(),
            waits: metrics.audit_pipeline_oldest_timestamp.clone(),
            ages: crate::operation_records::ages::Gauges {
                marked: metrics.audit_events_marked_timestamp.clone(),
                overdue: metrics.audit_events_overdue_timestamp.clone(),
            },
            stopped: metrics.audit_records_no_room.clone(),
            without: metrics.audit_records_tenants_without_room.clone(),
            spool: [
                metrics.audit_spool_bytes.clone(),
                metrics.audit_spool_max_bytes.clone(),
            ],
        };
        let running = crate::operation_records::running::Running::start(
            dir,
            way,
            &gw,
            object_flush_interval(),
            cluster_control_store.clone().zip(control_copy.clone()),
            (disks, Some(gauges)),
        )
        .map_err(|e| format!("the audit spool in {}: {e}", dir.display()))?;
        running.report(&metrics);
        let _ = advisory.recorder.set(Arc::clone(running.recorder()));
        Some(running)
    } else {
        tracing::warn!(
            "without KISEKI_DATA_DIR operations on data leave no audit records, and no quota \
             limits how many there are in a second"
        );
        None
    };
    // What `ControlService` keeps in the control-plane Raft (D28e, I-T4):
    // an approval then holds on every node, and past a restart. Without a
    // control plane, access requests stay on this node, in memory.
    let control_registry = match cluster_control_store.as_ref() {
        Some(ctrl) => Some(Arc::new(
            crate::cluster_control::hold_registry::ControlRaftRegistry::new(
                Arc::clone(ctrl),
                cfg.node_id,
            )
            .with_forwarding(
                admin_peers.clone(),
                cfg.tls.as_ref().map(peer_client_tls).transpose()?,
            ),
        )),
        None => None,
    };
    let maintenance = match (
        &cluster_control_store,
        &control_registry,
        &raft_shard_store_for_admin,
    ) {
        (Some(control), Some(registry), Some(log)) => {
            let mark = Arc::clone(log.maintenance());
            crate::cluster_control::maintenance::Gauges::register(
                &metrics.registry,
                Arc::clone(&mark),
            )?;
            Some(crate::cluster_control::maintenance::MaintenanceAdmin {
                registry: Arc::clone(registry),
                store: Arc::clone(control),
                mark,
                files: kiseki_gateway::GatewayOps::write_memory(&*gw),
                node_id: cfg.node_id,
            })
        }
        _ => None,
    };
    // GH #716: an upload in parts goes on through every node, and one node has it.
    gw.set_uploads_elsewhere(crate::uploads::asking(
        Arc::clone(&peers_to_forward_to),
        cluster_control_store.clone(),
    ));
    // I-T2: what other nodes count of a tenant that has a quota.
    let mut parts_elsewhere: Option<Arc<dyn kiseki_gateway::mem_gateway::PartsElsewhere>> = None;
    let mut rates: Option<Arc<Rates>> = None;
    if let (Some(registry), Some(store)) = (&control_registry, &cluster_control_store) {
        use crate::quota_counts::{
            needed, recount, ByRpc, ByTheControlPlane, QuotaCounts, RECOUNT_AFTER, RECOUNT_RESTS,
        };
        let counts = QuotaCounts::new(ByRpc::new(Arc::clone(registry)));
        gw.set_parts_elsewhere(Arc::clone(&counts) as _);
        parts_elsewhere = Some(Arc::clone(&counts) as _);
        rates = control_copy
            .clone()
            .map(|copy| Rates::new(Arc::new(ByTheControlPlane(copy))));
        let store = Arc::clone(store);
        let to = rates.clone();
        tokio::spawn(counts.run(to, move || needed(Arc::clone(&store))));
        tokio::spawn(recount(
            gw.compositions_handle(),
            RECOUNT_AFTER,
            RECOUNT_RESTS,
        ));
    }

    // ADR-030, "votes leave slow disks". The directory is there by now.
    let set = std::env::var("KISEKI_SYSTEM_DISK_KIND").ok();
    let fast_disk = crate::by_itself::moves::is_fast(set.as_deref(), cfg.data_dir.as_deref())?;
    tracing::info!(fast = ?fast_disk, is_set = set.is_some(), "the disk with this node's logs");
    // ADR-033 §3b: what this node says before a shard is split by itself.
    let room = crate::by_itself::room::Room {
        compositions: gw.compositions_handle(),
        dirs: cfg.data_dir.as_ref().map_or_else(Vec::new, |dir| {
            vec![dir.clone(), boot_paths.intent_store_base(dir)]
        }),
        soft_pct: cfg.meta_soft_limit_pct,
        quiet: crate::by_itself::Pace::from_env().quiet(),
        votes: crate::by_itself::moves::Here::new(
            fast_disk,
            crate::by_itself::is_off_here(),
            crate::by_itself::Pace::from_env().faster(),
        ),
    };

    let splits_by_itself = metrics.splits_by_itself.clone();
    let votes_gauges = metrics.votes.clone();
    let closing_gauges = metrics.closing.clone();
    let records_of = |surface| {
        let running = operation_records.as_ref()?;
        let edge = kiseki_gateway::recording::Edge::new(
            surface,
            Arc::clone(running.recorder()),
            Arc::new(crate::operation_records::demands::ByTheControlPlane(
                control_copy.clone(),
            )),
            Arc::clone(&tenant_key_cache),
        );
        Some(Arc::new(edge.with_rates(rates.clone())))
    };

    // ADR-033 §1, I-A7: a bucket's first touch creates its namespace, recorded
    // first, in the control plane or, without one, in this node's store.
    let namespace_audit: Arc<dyn kiseki_control::control_audit::ControlAuditRecorder> = Arc::new(
        crate::control_audit::ControlAuditLog::new(Arc::clone(&audit_for_ui), cfg.node_id),
    );
    // ADR-047 R3-13: two admins can force out a dead node although others are missing.
    let forced_removals = match (
        control_registry.as_ref(),
        cluster_control_store.as_ref(),
        raft_shard_store_for_admin.as_ref(),
    ) {
        (Some(registry), Some(control), Some(here)) => {
            use crate::cluster_control::forced::admin::{ClusterShards, ForcedAdmin};
            let shards = Arc::new(ClusterShards {
                here: Arc::clone(here),
                registry: Arc::clone(registry),
            });
            let admin = Arc::new(ForcedAdmin {
                registry: Arc::clone(registry),
                control: Arc::clone(control),
                shards: Arc::clone(&shards) as _,
                recorder: Arc::clone(&namespace_audit),
            });
            Some((admin, shards))
        }
        _ => None,
    };
    if let (Some(control), Some(registry), Some(raft_store)) = (
        cluster_control_store.as_ref(),
        control_registry.as_ref(),
        raft_shard_store_for_admin.as_ref(),
    ) {
        let mut active_nodes: Vec<kiseki_common::ids::NodeId> = cfg
            .raft_peers
            .iter()
            .map(|(id, _)| kiseki_common::ids::NodeId(*id))
            .collect();
        if active_nodes.is_empty() {
            active_nodes.push(kiseki_common::ids::NodeId(cfg.node_id));
        }
        gw.set_namespace_provisioner(Arc::new(crate::first_touch::ControlPlaneNamespaces {
            control: Arc::clone(control),
            registry: Arc::clone(registry),
            audit: Arc::clone(&namespace_audit),
            raft_store: Arc::clone(raft_store),
            active_nodes,
            raft_runtime: raft_store.raft_runtime_handle(),
            keys: Arc::clone(&tenant_key_cache) as _,
        }));
    } else {
        gw.set_namespace_provisioner(Arc::new(crate::first_touch::LocalNamespaces {
            compositions: gw.compositions_handle(),
            audit: Arc::clone(&namespace_audit),
            making: tokio::sync::Mutex::default(),
        }));
    }

    // FUSE / NFS `fsync(2)` correctness under the eventual-durability
    // optimization. Each registered hook drives a real fsync on its
    // backing store. Without these, callers that explicitly issue
    // `fsync(2)` would silently get the periodic-task SLA (≤100 ms
    // window) instead of POSIX's "data is on disk now" guarantee.
    if let Some(flusher) = comp_flusher_for_fsync {
        // fjall's LSM memtable + WAL append happens inline on every
        // write; the hook drives a `PersistMode::SyncAll` so the
        // POSIX `fsync(2)` contract is honored (no extra "drain
        // overlay first" stage — fjall has no separate overlay).
        gw.register_fsync_hook(std::sync::Arc::new(move || {
            flusher.flush().map_err(|e| {
                kiseki_gateway::error::GatewayError::Upstream(format!(
                    "composition store fsync: {e}"
                ))
            })
        }));
        tracing::info!("fsync hook: composition store (fjall) registered");
    }
    if let Some(flusher) = chunk_flusher_for_fsync {
        gw.register_fsync_hook(std::sync::Arc::new(move || {
            flusher.flush().map_err(|e| {
                kiseki_gateway::error::GatewayError::Upstream(format!("chunk fsync: {e}"))
            })
        }));
        tracing::info!("fsync hook: chunk store (device and records) registered");
    }
    if let Some(flusher) = small_flusher_for_fsync {
        // #212: the small-object store runs on group commit by default;
        // explicit fsync(2) forces the inline-tier WAL durable now.
        gw.register_fsync_hook(std::sync::Arc::new(move || {
            flusher.flush().map_err(|e| {
                kiseki_gateway::error::GatewayError::Upstream(format!(
                    "small object store fsync: {e}"
                ))
            })
        }));
        tracing::info!("fsync hook: small-object store (fjall) registered");
    }
    if let Some(ref shard_store) = raft_shard_store_for_admin {
        // #212: per-shard intent stores run at the I-L5 group-commit
        // point (page-cache on min_acks); fsync(2) must still mean
        // "durable on THIS node now" for POSIX surfaces.
        let shard_store = std::sync::Arc::clone(shard_store);
        gw.register_fsync_hook(std::sync::Arc::new(move || {
            shard_store.flush_intent_stores().map_err(|e| {
                kiseki_gateway::error::GatewayError::Upstream(format!("intent store fsync: {e}"))
            })
        }));
        tracing::info!("fsync hook: per-shard intent stores registered");
    }

    gw.set_workflow_ref_writes_metric(Arc::new(metrics.gateway_workflow_ref_writes_total.clone()));
    // Mirror the gateway's atomic byte counters into the registered
    // Prometheus counters so `/metrics` scrapes show live throughput.
    // The GCP 2026-05-02 perf cluster reported these as 0 after
    // 1 GB of writes — i.e. the wiring was missing. Asserted by the
    // protocol-gateway BDD "operational metrics smoke" scenario.
    gw.set_chunk_byte_metrics(
        Arc::new(metrics.chunk_write_bytes.clone()),
        Arc::new(metrics.chunk_read_bytes.clone()),
    );
    gw.set_phase_duration_metrics(
        Arc::new(metrics.gateway_get_phase_duration.clone()),
        Arc::new(metrics.gateway_put_phase_duration.clone()),
    );

    // S3 gateway.
    //
    // ADR-008 rev 2 / ADR-014 / ADR-042 §4 — activate the leader-
    // redirect-capable router. Builds a `NodeId → "host:s3_port"` map
    // from `cfg.raft_peers` using the same host-substitution +
    // local-port pattern as `compute_storage_ds_addrs` above so the
    // 307 `Location:` header points at the right peer. Plumbs the
    // `stale_leader_redirects_total` counter so every 307 emission
    // ticks the metric with the SigV4-resolved tenant label (S8).
    let s3_gw = kiseki_gateway::s3::S3Gateway::new(Arc::clone(&gw));
    let s3_peer_addrs = compute_s3_peer_addrs(&cfg.raft_peers, cfg.s3_addr);
    // ADR-059 D3, D4: what is given for a token of a tenant's identity provider, and counts
    // as long as that: a short-lived S3 key, or a pass for NFS. Both need TLS.
    let sessions = match (&control_copy, &kept_rights) {
        (Some(copy), Some(kept)) if cfg.tls.is_some() => {
            let (copy, kept) = (Arc::clone(copy), Arc::clone(kept));
            let (keys, audit) = (Arc::clone(&tenant_key_cache), Arc::clone(&namespace_audit));
            let sessions =
                crate::cluster_control::access_keys::S3Keys::new(copy, keys, kept, audit);
            Some(Arc::new(sessions))
        }
        _ => None,
    };
    let passes: Arc<dyn kiseki_gateway::nfs_pass::Passes> = match &sessions {
        Some(sessions) => Arc::clone(sessions) as _,
        None => Arc::new(kiseki_gateway::nfs_pass::NoPasses),
    };
    // One for all listeners: a client makes a context at one and uses it at the other.
    let gss = sessions.as_ref().map(|sessions| {
        let tickets = Arc::clone(sessions) as _;
        Arc::new(kiseki_gateway::nfs_gss::Gss::new(bootstrap_tenant, tickets))
    });
    let s3_access = s3_access(cfg.tls.is_some(), bootstrap_tenant, || {
        sessions.map(|sessions| sessions as _)
    });
    let s3_router = kiseki_gateway::s3_server::s3_router_with_peers(
        s3_gw,
        s3_access,
        records_of(Surface::S3),
        Some(Arc::new(metrics.gateway_requests_total.clone())),
        Some(Arc::new(metrics.gateway_request_duration.clone())),
        s3_peer_addrs,
        Some(Arc::new(metrics.stale_leader_redirects_total.clone())),
    );
    let s3_addr = cfg.s3_addr;
    let s3_tls = listener_tls_for(cfg.tls.as_ref(), ListenerCheck::AnyTenantIfPresent)
        .map_err(|e| format!("S3 listener: {e}"))?;
    tokio::spawn(async move {
        kiseki_gateway::s3_server::run_s3_server(s3_addr, s3_router, s3_tls).await;
    });

    let ui_tls = listener_tls(cfg.tls.as_ref()).map_err(|e| format!("web page: {e}"))?;
    let ui_place = crate::web::ui::Place::take(ui_tls, cfg.ui_addr).await?;
    // For the web page, which is there before the handlers that it asks.
    let ui_services: Arc<std::sync::OnceLock<crate::web::ui::Services>> = Arc::default();
    let ui_services_for_spawn = Arc::clone(&ui_services);

    // Prometheus metrics + admin UI server. The KisekiMetrics
    // registry was built earlier so the cluster fabric could plug
    // its FabricMetrics in. Reuse it here.
    let metrics_addr = cfg.metrics_addr;
    // Each node asks the others how they are.
    let peers = cfg.raft_peers.iter();
    let peer_metrics_addrs = peers.map(|(_, addr)| metrics_of_raft_peer(addr, metrics_addr));
    let peer_metrics_addrs: Vec<String> = peer_metrics_addrs.collect();
    let node_info = crate::web::api::NodeInfo {
        node_id: cfg.node_id,
        s3_addr: cfg.s3_addr.to_string(),
        nfs_addr: cfg.nfs_addr.to_string(),
        metrics_addr: cfg.metrics_addr.to_string(),
        raft_peers: cfg.raft_peers.clone(),
    };
    let metrics_log_store = Arc::clone(&log_store) as Arc<dyn kiseki_log::LogOps + Send + Sync>;
    let metrics_compositions = Some(gw.compositions_handle());
    let metrics_local_chunk_store = Some(Arc::clone(&local_chunk_store));
    // Pre-clone the §D10 composition metrics handle: the hydrator + the
    // periodic store-size refresher (spawned later) both need it after
    // `metrics` is moved into the metrics-server task.
    let composition_metrics_for_hydrator = Arc::clone(&metrics.composition);
    let small_objects_freed = metrics.small_objects_freed_total.clone();
    let orphan_chunks_freed = metrics.orphan_chunks_freed_total.clone();
    let chunks_sealed_again = metrics.chunks_sealed_again_total.clone();
    let chunks_under_retiring_keys = metrics.chunks_under_retiring_keys.clone();
    let small_sealed_again = metrics.small_objects_sealed_again_total.clone();
    let small_under_retiring_keys = metrics.small_objects_under_retiring_keys.clone();
    let logs_with_retiring_keys = metrics.logs_with_retiring_keys.clone();
    let replaced_waiting = metrics.replaced_objects_waiting.clone();
    let replaced_removed = metrics.replaced_objects_removed_total.clone();
    let composition_metrics_for_size_refresh = Arc::clone(&metrics.composition);
    // Pre-clone the ADR-025 admin RPC counter; storage_admin_handler
    // is constructed below after `metrics` moves into the spawn.
    let storage_admin_calls_counter = Arc::new(metrics.storage_admin_calls_total.clone());
    // Pre-clone the fabric metrics for the ClusterChunkServer wired
    // further down; same reason — `metrics` moves into the spawn.
    let cluster_chunk_server_fabric = Arc::clone(&metrics.fabric);
    // Pre-clone the cluster-control metrics for `StorageAdminGrpc`'s
    // forwarding paths and `OpenRaftControlStore::with_metrics()`.
    let cluster_control_metrics_for_admin = Arc::clone(&metrics.cluster_control);
    // ADR-008 rev 2: thread the control-plane state machine to the
    // metrics server so `/cluster/info` can project per-shard leader
    // info from `NamespaceShardMap`. `None` on single-node deploys.
    let cluster_control_state_for_ui = cluster_control_store.as_ref().map(|s| Arc::new(s.state()));
    let cluster_control_state_for_orphans = cluster_control_state_for_ui.clone();
    // Writable store handle for the multi-shard namespace endpoint
    // (`POST /admin/topology/namespaces`, #68). Read-only callers
    // already use `cluster_control_state_for_ui` above.
    let cluster_control_store_for_ui = cluster_control_store.clone();
    let cluster_control_store_for_uploads = cluster_control_store.clone();
    let drain_orchestrator: Arc<kiseki_control::node_lifecycle::DrainOrchestrator> =
        Arc::new(kiseki_control::node_lifecycle::DrainOrchestrator::new());
    let access_requests: Arc<dyn kiseki_control::iam::AccessRequestRegistry> =
        match control_registry.as_ref() {
            Some(r) => Arc::clone(r) as _,
            None => Arc::new(kiseki_control::iam::LocalAccessRequests::default()),
        };
    let access_requests_for_spawn = Arc::clone(&access_requests);
    // For the admin UI; the originals go to the gRPC services further down.
    let drain_for_spawn = Arc::clone(&drain_orchestrator);
    let rights_for_spawn = kept_rights.clone();
    let small_objects_for_ui = small_store.clone();
    let audit_for_spawn = Arc::clone(&audit_for_ui);
    let master_keys_for_ui = gw.master_key_slot();
    let master_key_ready_for_health = Arc::clone(&master_key_ready);
    // Phase 18g: kept for the native server, built after `metrics` moves.
    let native_stream_cap_rejected = metrics.native_stream_cap_rejected_total.clone();
    let native_tokens_refused = metrics.native_tokens_refused_total.clone();
    let sealed_link_counters = metrics.sealed_link.clone();
    let told_of_provider_keys = (
        metrics.identity_provider_keys_age.clone(),
        metrics.identity_provider_fetch_failures.clone(),
    );
    let native_writes_unattributed = metrics.native_writes_unattributed_total.clone();
    let native_leases_renewed = metrics.native_lease_renewals_total.clone();
    let key_status: Arc<crate::reseal::count::KeyStatus> = Arc::default();
    let key_status_for_ui = Arc::clone(&key_status);
    // I-NG14: this node's replicated drain, for the leases that its shards give.
    let lease_drain: Arc<kiseki_gateway::native::lease_drain::LeaseDrain> = Arc::default();
    tokio::spawn(async move {
        if let Err(e) = crate::metrics::run_metrics_server(
            metrics_addr,
            metrics,
            peer_metrics_addrs,
            Some(metrics_log_store),
            node_info,
            metrics_compositions,
            metrics_local_chunk_store,
            small_objects_for_ui,
            cluster_control_state_for_ui,
            cluster_control_store_for_ui,
            rights_for_spawn,
            Some(audit_for_spawn),
            master_keys_for_ui,
            key_status_for_ui,
            access_requests_for_spawn,
            Some(drain_for_spawn),
            master_key_ready_for_health,
            ui_place,
            ui_services_for_spawn,
        )
        .await
        {
            tracing::error!(error = %e, "metrics server error");
        }
    });

    // NFS gateway (NFSv3 + NFSv4.2 + pNFS on port 2049).
    //
    // ADR-038 §D4 transport gate: TLS by default, audited plaintext
    // fallback only with both flags set. Gate runs before any listener
    // binds so the server refuses to start cleanly on misconfiguration.
    let env_insecure_nfs =
        std::env::var("KISEKI_INSECURE_NFS").is_ok_and(|v| v == "true" || v == "1");
    let security = nfs_security_gate(
        cfg.allow_plaintext_nfs,
        env_insecure_nfs,
        cfg.tls.is_some(),
        cfg.pnfs.layout_ttl_seconds,
    )
    .map_err(|e| format!("NFS security gate refused start: {e}"))?;

    if security.emit_warn_banner {
        tracing::warn!(target: "kiseki::nfs::security", "{}", kiseki_gateway::nfs_security::PLAINTEXT_WARN_BANNER);
    }
    if let Some(audit_type) = security.audit_event {
        use kiseki_audit::event::AuditEvent;
        use kiseki_common::time::{ClockQuality, DeltaTimestamp, HybridLogicalClock, WallTime};
        use std::time::{SystemTime, UNIX_EPOCH};
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0));
        audit_for_ui.append(AuditEvent {
            sequence: kiseki_common::ids::SequenceNumber(0),
            timestamp: DeltaTimestamp {
                hlc: HybridLogicalClock {
                    physical_ms: now_ms,
                    logical: 0,
                    node_id: kiseki_common::ids::NodeId(cfg.node_id),
                },
                wall: WallTime {
                    millis_since_epoch: now_ms,
                    timezone: "UTC".into(),
                },
                quality: ClockQuality::Ntp,
            },
            event_type: audit_type,
            tenant_id: None,
            actor: "kiseki-server".into(),
            description: "plaintext NFS fallback active per ADR-038 §D4.2 — \
                operator opted in via [security].allow_plaintext_nfs=true \
                AND KISEKI_INSECURE_NFS=true"
                .into(),
            origin_node: None,
        });
    }
    tracing::info!(
        mode = ?security.mode,
        layout_ttl_seconds = security.effective_layout_ttl_seconds,
        "NFS transport posture",
    );

    let nfs_tls = match security.mode {
        kiseki_gateway::nfs_security::NfsTransport::Tls => {
            single_tenant_listener_tls(cfg.tls.as_ref(), bootstrap_tenant)
                .map_err(|e| format!("NFS listener: {e}"))?
                .map(|config| kiseki_gateway::nfs_pass::NfsTls {
                    config,
                    passes: Arc::clone(&passes),
                    gss,
                })
        }
        kiseki_gateway::nfs_security::NfsTransport::Plaintext => None,
    };

    let nfs_gw = kiseki_gateway::nfs::NfsGateway::new(
        Arc::clone(&gw) as Arc<dyn kiseki_gateway::ops::GatewayOps>
    );
    let nfs_addr = cfg.nfs_addr;

    // Phase 15c.4 — construct the shared MdsLayoutManager BEFORE
    // either listener so NFS (MDS) and DS see the same instance and
    // the same fh4 MAC key. The manager governs:
    //   * Layout TTL + LRU eviction (§D9)
    //   * fh4 MAC validation between MDS-issued and DS-presented
    //     layouts (ADR-038 §D4.1)
    //   * The recall log that DS subprotocol consults
    //
    // DS endpoints are derived from raft peers (host portion) +
    // ds_addr's port — e.g. raft peer "kiseki-node1:9300" + ds_addr
    // ":2052" → "kiseki-node1:2052". This is what the kernel pNFS
    // client connects to after GETDEVICEINFO.
    let pnfs_layout_mgr: Option<Arc<kiseki_gateway::pnfs::MdsLayoutManager>> = if cfg.pnfs_enabled {
        let cluster_id_bytes: [u8; 16] = bootstrap_tenant.0.into_bytes();
        let mac_key =
            kiseki_gateway::pnfs::derive_pnfs_fh_mac_key(master_key.material(), &cluster_id_bytes);
        let storage_ds_addrs =
            compute_storage_ds_addrs(&cfg.ds_peers, &cfg.raft_peers, cfg.ds_addr);
        let mgr_cfg = kiseki_gateway::pnfs::MdsLayoutConfig {
            stripe_size_bytes: cfg.pnfs.stripe_size_bytes,
            layout_ttl_ms: cfg.pnfs.layout_ttl_seconds.saturating_mul(1000),
            max_entries: cfg.pnfs.layout_cache_max_entries,
            storage_ds_addrs,
            max_stripes_per_layout: cfg.pnfs.max_stripes_per_layout,
        };
        Some(Arc::new(kiseki_gateway::pnfs::MdsLayoutManager::new(
            mac_key, mgr_cfg,
        )))
    } else {
        None
    };

    // Storage nodes for the legacy LayoutManager fallback path. With
    // pnfs_layout_mgr wired (Phase 15c.4), op_layoutget routes via the
    // production manager; this list is unused but kept for back-compat
    // with the test harness that doesn't set the manager.
    let nfs_storage_nodes: Vec<String> = cfg
        .raft_peers
        .iter()
        .map(|(_, addr)| {
            let host = addr.split(':').next().unwrap_or(addr);
            format!("{host}:2052")
        })
        .collect();
    let nfs_listener =
        std::net::TcpListener::bind(nfs_addr).map_err(|e| format!("NFS bind {nfs_addr}: {e}"))?;
    let nfs_tls_for_thread = nfs_tls.clone();
    let pnfs_layout_mgr_for_nfs = pnfs_layout_mgr.clone();
    // GH #109: a node that booted without its key installs it here when
    // the key manager answers — gateway (with the tenant dedup key),
    // native signing keys and pNFS layout MAC, all replaced outright so
    // nothing minted under the ephemeral boot key survives.
    if !master_key_ready.load(std::sync::atomic::Ordering::Acquire) {
        let (gw, signing, pnfs, ready) = (
            Arc::clone(&gw),
            Arc::clone(&native_signing_keys),
            pnfs_layout_mgr.clone(),
            Arc::clone(&master_key_ready),
        );
        let tenant = bootstrap_tenant;
        crate::master_key::spawn_background_acquisition(
            key_source.clone(),
            Arc::clone(&latest_epoch),
            Arc::new(move |ring: kiseki_gateway::master_keys::MasterKeyRing| {
                let k = ring.current();
                signing.replace(&k);
                if let Some(m) = &pnfs {
                    let now = kiseki_gateway::pnfs_ds_server::default_now_ms();
                    m.rotate_mac_key(
                        kiseki_gateway::pnfs::derive_pnfs_fh_mac_key(
                            k.material(),
                            &tenant.0.into_bytes(),
                        ),
                        now,
                        now,
                    );
                }
                gw.install_master_keys(ring);
                ready.store(true, std::sync::atomic::Ordering::Release);
            }),
        );
    }
    // GH #358: export the epochs held, once a second, from the slot itself.
    {
        let slot = gw.master_key_slot();
        let (g_epoch, g_held) = master_key_gauges;
        tokio::spawn(async move {
            loop {
                let (epoch, held) = slot.load_full().map_or((0, 0), |r| {
                    (
                        i64::try_from(r.current_epoch().0).unwrap_or(i64::MAX),
                        i64::try_from(r.epochs().len()).unwrap_or(i64::MAX),
                    )
                });
                g_epoch.set(epoch);
                g_held.set(held);
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
        });
    }
    let (retiring_tx, retiring) = tokio::sync::watch::channel(None);
    // GH #358 (I-K6): follow the keyserver's epochs. A new current epoch
    // seals from then on; every retained epoch keeps opening. Native
    // tokens rotate with a grace window, and pNFS layouts are recalled
    // and re-minted under the new MAC key.
    {
        let (signing, pnfs) = (Arc::clone(&native_signing_keys), pnfs_layout_mgr.clone());
        let tenant = bootstrap_tenant;
        crate::master_key::spawn_rotation_watch(
            &key_source,
            gw.master_key_slot(),
            latest_epoch,
            crate::master_key::poll_interval_from_env(),
            (retiring_tx, Arc::clone(&key_status)),
            Arc::new(move |k: &kiseki_crypto::keys::SystemMasterKey| {
                let now = kiseki_gateway::pnfs_ds_server::default_now_ms();
                signing.rotate(k, now);
                if let Some(m) = &pnfs {
                    m.rotate_mac_key(
                        kiseki_gateway::pnfs::derive_pnfs_fh_mac_key(
                            k.material(),
                            &tenant.0.into_bytes(),
                        ),
                        now,
                        now,
                    );
                }
            }),
        );
    }
    // Spawn the NFS listener as a tokio task on the main runtime —
    // post-async-native conversion the listener uses tokio::net and
    // each connection becomes a tokio task. No more std::thread::spawn,
    // no more block_on into a dedicated NFS runtime.
    //
    // The native POSIX verbs work on the same file layer: two of them would
    // each hold unsent writes to one file.
    let bootstrap_files = kiseki_gateway::nfs_server::files(
        nfs_gw,
        bootstrap_tenant,
        bootstrap_ns,
        nfs_storage_nodes,
        pnfs_layout_mgr_for_nfs,
    );
    // I-NG7: only what comes over NFS. The native API records at its own edge.
    let nfs_edges = records_of(Surface::Nfs3).zip(records_of(Surface::Nfs4));
    let nfs_edges = nfs_edges.map(|(v3, v4)| kiseki_gateway::nfs_recording::NfsEdges { v3, v4 });
    let anybody = bootstrap_files.asked_by(bootstrap_files.who().clone());
    tokio::spawn(kiseki_gateway::nfs_server::serve_files(
        nfs_listener,
        Arc::new(anybody.with_recording(nfs_edges)),
        None,
        nfs_tls_for_thread,
    ));

    // Bug 10 fix: minimal portmapper / RPCBIND listener (RFC 1057).
    // Without this, unmodified Linux `mount -t nfs -o vers=3` clients
    // fail with "Connection refused" before any NFS RPC because the
    // kernel client first hits portmapper on TCP/111 to discover the
    // NFS / MOUNT port. We always advertise `nfs_addr.port()` for both
    // NFS3 and MOUNT3 since both are dispatched off the same NFS
    // listener by program number.
    if let Some(portmap_addr) = cfg.portmap_addr {
        match std::net::TcpListener::bind(portmap_addr) {
            Ok(listener) => {
                let listener = std::sync::Arc::new(listener);
                let advertised_port = nfs_addr.port();
                tracing::info!(
                    addr = %portmap_addr,
                    advertised_nfs_port = advertised_port,
                    "portmapper listening (NFS3 + MOUNT3 → NFS port)",
                );
                std::thread::spawn(move || {
                    kiseki_gateway::portmap::serve_portmap_listener(&listener, advertised_port);
                });
            }
            Err(e) => {
                // Don't fail server startup if 111 is taken by a host
                // rpcbind or unavailable; log and continue. NFSv4 still
                // works without portmapper.
                tracing::warn!(
                    addr = %portmap_addr,
                    error = %e,
                    "portmapper bind failed — NFSv3 mounts will need explicit mountport=",
                );
            }
        }
    }

    // pNFS Data Server listener (ADR-038 §D2). Only spawned when pNFS
    // is enabled AND `ds_addr` is configured. Shares the same
    // MdsLayoutManager instance as the NFS dispatcher above so DS
    // reads can validate fh4 stamps + honor recalls.
    if cfg.pnfs_enabled {
        if let Some(ds_addr) = cfg.ds_addr {
            let mac_key = pnfs_layout_mgr.as_ref().map_or_else(
                || {
                    let cluster_id_bytes: [u8; 16] = bootstrap_tenant.0.into_bytes();
                    kiseki_gateway::pnfs::derive_pnfs_fh_mac_key(
                        master_key.material(),
                        &cluster_id_bytes,
                    )
                },
                |m| m.current_mac_key(),
            );
            let ds_ctx = Arc::new(kiseki_gateway::pnfs_ds_server::DsContext {
                gateway: Arc::clone(&gw),
                tenant_id: bootstrap_tenant,
                mac_key,
                stripe_size_bytes: cfg.pnfs.stripe_size_bytes,
                rt: tokio::runtime::Handle::current(),
                now_ms: Arc::new(kiseki_gateway::pnfs_ds_server::default_now_ms),
                mds_layout_manager: pnfs_layout_mgr.clone(),
                recording: records_of(Surface::DataServer),
            });
            let ds_tls_for_thread = nfs_tls.clone();
            if let Some(files) = cfg.tls.as_ref().filter(|_| nfs_tls.is_some()) {
                let pem = std::fs::read(&files.cert_path)?;
                let nodes = compute_storage_ds_by_node(&cfg.ds_peers, &cfg.raft_peers, cfg.ds_addr);
                let own = nodes.get(&cfg.node_id).cloned();
                let own = own.unwrap_or_else(|| ds_addr.to_string());
                // The name may have to be looked up.
                tokio::task::spawn_blocking(move || {
                    if let Some(why) = crate::ds_certificate::fault(&pem, &own) {
                        tracing::warn!(
                            why,
                            "clients of pNFS over TLS cannot read directly from this node"
                        );
                    }
                });
            }
            tokio::spawn(async move {
                kiseki_gateway::pnfs_ds_server::run_ds_server(
                    ds_addr,
                    ds_ctx,
                    None,
                    ds_tls_for_thread,
                )
                .await;
            });
            tracing::info!(addr = %ds_addr, "pNFS DS listener spawned");
        }
    }

    // Stream processor: polls deltas from log → advances view watermarks.
    let sp_log = Arc::clone(&log_store);
    let mut sp_views = Arc::clone(&view_store);
    let sp_view_id = kiseki_common::ids::ViewId(uuid::Uuid::from_u128(1));
    tokio::spawn(async move {
        let mut sp = kiseki_view::stream_processor::TrackedStreamProcessor::new(
            sp_log.as_ref(),
            &mut sp_views,
        );
        sp.track(sp_view_id);
        loop {
            sp.poll(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            )
            .await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    });

    // Phase 16f + multi-shard hydrator (2026-05-18): followers
    // reconstruct their CompositionStore from each per-shard Raft
    // log. A single bootstrap-shard hydrator was wrong for the ADR-033
    // §4 / §1 multi-shard topology — every tenant namespace lives on
    // its own shard, so Create deltas on those shards never made it
    // into followers' local CompositionStore. The `HydratorRegistry`
    // owns one hydrator task per known shard; the control-plane
    // `ShardStoreApplyHook` calls `register(shard_id)` on every
    // `CreateNamespace` / `PrepareSplit` commit, so a fresh tenant
    // shard is hydrated immediately after the apply hook installs the
    // local Raft group. Sibling of the view stream processor above;
    // both consume the same delta stream with non-overlapping
    // responsibilities (views: watermarks, compositions: id→metadata).
    //
    // GH #366: every node, not only multi-node ones. A single node's
    // gateway acks async-eligible writes with the composition row in the
    // volatile overlay, exactly as a multi-node leader does; only the
    // hydrator materialises it durably. Gated on `multi_node` until
    // 2026-12-16, so a single node lost every acknowledged object's
    // composition on restart (its chunks and delta survived).
    {
        let hyd_log = Arc::clone(&log_store);
        let hyd_compositions = gw.compositions_handle();
        let hyd_metrics = composition_metrics_for_hydrator;
        // P3 / I-L4: each hydrator poll reports this node's position
        // via the local `report_consumer_position` seam; the shard
        // leader's supervisor gathers all voters' reports and proposes
        // `min` as the replicated `hydrator` watermark, so delta-log
        // pruning can never outrun the slowest node.
        let mut registry =
            kiseki_composition::HydratorRegistry::new(hyd_compositions, hyd_log, Some(hyd_metrics))
                .with_codec(Arc::clone(&delta_codec))
                // I-L7: names are sealed on the way into this node's store.
                .with_name_keys(Arc::clone(&tenant_key_cache) as _);
        // ADR-040 §D6.2 (#370): this node serves its shard bases to peers,
        // and a hydrator that halts on a pruned log pulls one from the
        // shard's other voters over the Raft aux channel, as the watermark
        // gather does (plaintext, like that gather).
        if let Some(ref shard_store) = raft_shard_store_for_admin {
            // #342 (ADR-035 §3): every node drives the drain steps for the
            // shards it leads, from the control plane's draining set.
            let forced =
                forced_removals
                    .as_ref()
                    .map(|(admin, _)| crate::drain_driver::ForcedRemovals {
                        control: Arc::clone(&admin.control),
                        registry: Arc::clone(&admin.registry),
                        admin: Arc::clone(admin),
                        audit: Arc::clone(&audit_for_ui),
                        node_id: cfg.node_id,
                    });
            let claims = crate::drain_queue::Claims::default();
            crate::drain_driver::spawn(
                Arc::clone(shard_store),
                cluster_control_store.clone(),
                forced,
                claims.clone(),
            );
            // D28k (`I-N5`): and moves the chunk slots its rows place on a
            // draining node.
            if let Some(ev) = chunk_evacuation {
                crate::drain_driver::spawn_chunk_evacuator(Arc::clone(shard_store), ev);
            }
            if let Some(ctrl) = cluster_control_store.as_ref() {
                crate::drain_driver::spawn_evictor(
                    Arc::clone(shard_store),
                    Arc::clone(ctrl),
                    Arc::clone(&audit_for_ui),
                    {
                        let group = Arc::clone(&audit_group);
                        move || group.voters().into_iter().map(|v| v.0).collect()
                    },
                );
            }
            if let (Some(control), Some(registry)) =
                (cluster_control_store.as_ref(), control_registry.as_ref())
            {
                let driver = crate::split_driver::SplitDriver {
                    store: Arc::clone(shard_store),
                    control: Arc::clone(control),
                    registry: Arc::clone(registry),
                    audit: Arc::clone(&audit_for_ui),
                    node_id: cfg.node_id,
                };
                driver.spawn();
                let unfinished = crate::by_itself::mover::Unfinished::default();
                let mover = crate::by_itself::mover::Mover {
                    store: Arc::clone(shard_store),
                    control: Arc::clone(control),
                    registry: Arc::clone(registry),
                    audit: Arc::clone(&audit_for_ui),
                    node_id: cfg.node_id,
                    gauges: votes_gauges.clone(),
                    pace: crate::by_itself::Pace::from_env(),
                    here: room.votes,
                    claims,
                    unfinished: unfinished.clone(),
                };
                shard_store.raft_runtime_handle().spawn(mover.run());
                let by_itself = crate::by_itself::SplitsByItself {
                    store: Arc::clone(shard_store),
                    control: Arc::clone(control),
                    registry: Arc::clone(registry),
                    audit: Arc::clone(&audit_for_ui),
                    room: room.clone(),
                    node_id: cfg.node_id,
                    gauges: splits_by_itself.clone(),
                    pace: crate::by_itself::Pace::from_env(),
                    off: crate::by_itself::is_off_here(),
                    unfinished,
                };
                tokio::spawn(by_itself.run());
                let closing = crate::closing::Closing {
                    here: crate::closing::Here {
                        store: Arc::clone(shard_store),
                        control: Arc::clone(control),
                        compositions: gw.compositions_handle(),
                    },
                    registry: Arc::clone(registry),
                    audit: Arc::clone(&audit_for_ui),
                    node_id: cfg.node_id,
                    gauges: closing_gauges.clone(),
                    waits: crate::closing::Waits::default(),
                    faster: crate::by_itself::Pace::from_env().faster(),
                };
                tokio::spawn(closing.run());
            }
            if let Some(ref ss) = small_store {
                crate::payload_repair::spawn(
                    Arc::clone(shard_store),
                    gw.compositions_handle(),
                    Arc::clone(ss) as Arc<dyn kiseki_common::inline_store::InlineStore>,
                );
            }
            let export = Arc::new(kiseki_composition::base_transfer::BaseExportService::new(
                gw.compositions_handle(),
            ));
            shard_store.set_shard_base_source(Arc::new(move |shard, req| {
                let export = Arc::clone(&export);
                Box::pin(async move { export.serve(shard, &req) })
            }));
            // ADR-042 §9.1 L1: a shard's leader gives a lease of a file that the shard has.
            let (files, drain) = (gw.compositions_handle(), Arc::clone(&lease_drain));
            shard_store.set_lease_hooks(kiseki_log::raft_shard_store::LeaseHooks {
                files_here: Arc::new(move |shard, at, asked| {
                    let files = Arc::clone(&files);
                    Box::pin(kiseki_composition::leased::files_here(
                        files, shard, at, asked,
                    ))
                }),
                drains_for: Arc::new(move || drain.left()),
            });
            let call: kiseki_composition::base_transfer::PageCallFn =
                Arc::new(|addr: String, shard, req| {
                    Box::pin(async move {
                        kiseki_log::intent_sync::fetch_shard_base_page(&addr, shard, None, req)
                            .await
                    })
                });
            let peers_of = Arc::clone(shard_store);
            registry = registry.with_base_fetch(Arc::new(move |shard, at_least| {
                let call = Arc::clone(&call);
                let peers = peers_of.shard_peer_addrs(shard);
                Box::pin(async move {
                    let peers = peers.map_err(|e| e.to_string())?;
                    kiseki_composition::base_transfer::pull_shard_base(
                        shard, at_least, &peers, &call,
                    )
                    .await
                })
            }));
        }
        let registry = Arc::new(registry);
        // Collect the shard set FIRST, hydrate nothing yet. The boot
        // rebuild below must finish before any background poll loop
        // starts: two hydrators on one shard share the backend's
        // `last_applied_seq`, so running them concurrently re-applies
        // the same deltas. Applies are idempotent, so this is waste
        // rather than corruption — but it also makes the rebuild's
        // completion unobservable, which is the point of doing it
        // inline.
        let mut boot_shards: Vec<kiseki_common::ids::ShardId> = vec![bootstrap_shard];
        // GH #192 (hydrator half): a restart's control-plane log
        // replay can fire `on_create_namespace` BEFORE the attach
        // below — the hook's registry `OnceLock` was empty, so those
        // shards' Raft groups exist but have no hydrator poll loop
        // (followers would silently stop installing Create deltas
        // for tenant namespaces). Drain the state machine's current
        // namespace set and collect every known shard.
        //
        // This pass is a SNAPSHOT, not a guarantee: it runs before the
        // attach, so an apply landing after it is in neither this set
        // nor the hook's reach. A second drain runs after the attach
        // below to close that window — do not delete it.
        // The namespace registrar half already drained right after
        // gateway construction; re-running it here is a no-op.
        if let Some(ctrl_store) = cluster_control_store.as_ref() {
            ctrl_store
                .rehydrate_gateway_namespaces(gw_namespace_registrar.as_ref(), |shard_id| {
                    boot_shards.push(shard_id);
                })
                .await;
        }
        boot_shards.sort_unstable_by_key(|s| s.0);
        boot_shards.dedup();

        // Drain each shard to its tip BEFORE the protocol listeners
        // bind, instead of letting the background loops catch up
        // asynchronously.
        //
        // This closes the other half of GH #192: re-registering a
        // shard on restart resumes from durable `last_applied_seq`, so
        // the backlog is usually small — but it is not always empty (a
        // node that was down while peers took writes resumes behind
        // the tip), and until it drains this node answers 404 for
        // objects that exist elsewhere in the cluster. Draining inline
        // makes that window unobservable.
        //
        // Cheap: ~1.2 µs/delta, and nothing at all when already
        // current — see
        // `kiseki_composition::hydrator::tests::measure_boot_rebuild_vs_durable_materialisation`
        // and `boot_rebuild_is_a_no_op_once_the_index_is_current`.
        if let Some(own) = &own_keys {
            own.starts();
            // Their shares are looked up in this node's copy of the control plane.
            if let Some(copy) = &control_copy {
                let confirmed =
                    async { while !copy.is_recent() && copy.confirm_now().await.is_err() {} };
                let _ = tokio::time::timeout(crate::own_keys::AT_START, confirmed).await;
            }
        }
        let rebuild = registry.rebuild_blocking(&boot_shards).await;
        if let Some(own) = &own_keys {
            own.has_started();
        }
        if rebuild.halted.is_empty() {
            tracing::info!(
                shards = rebuild.shards,
                deltas = rebuild.deltas_applied,
                elapsed_ms = rebuild.elapsed.as_millis(),
                "composition index rebuilt from the delta log",
            );
        } else {
            // A halted shard serves 503 on lookup-miss rather than 404
            // (I-CP5b), so boot proceeds rather than wedging — but the
            // index for that shard is incomplete and an operator needs
            // to know.
            tracing::error!(
                shards = rebuild.shards,
                deltas = rebuild.deltas_applied,
                elapsed_ms = rebuild.elapsed.as_millis(),
                halted = ?rebuild.halted.iter().map(|s| s.0).collect::<Vec<_>>(),
                "composition index rebuild finished with halted shards — those \
                 shards answer 503 on lookup-miss until the compaction gap is resolved",
            );
        }

        // Now start the background poll loop of the bootstrap shard. The
        // others start below, after the attach: a split that was given up
        // during the rebuild has closed its new shard by then.
        registry.register(bootstrap_shard);
        // Hand the registry to the cluster-control apply hook so
        // every subsequent shard creation also registers a hydrator.
        // Shards created after boot start empty, so they need no
        // rebuild — the background loop is enough.
        if let Some(hook) = apply_hook_for_registry.as_ref() {
            hook.attach_hydrator_registry(Arc::clone(&registry));
            // ADR-038: a drain applied on this node recalls its pNFS
            // layouts naming the draining node's DS.
            if let Some(mgr) = pnfs_layout_mgr.as_ref() {
                hook.attach_pnfs_recall(crate::cluster_control::store::PnfsDrainRecall::new(
                    Arc::clone(mgr),
                    compute_storage_ds_by_node(&cfg.ds_peers, &cfg.raft_peers, cfg.ds_addr),
                ));
            }
        }
        // Attach-then-drain, restored. The pass above runs BEFORE the
        // attach and only takes a SNAPSHOT of the shard set, so a
        // `CreateNamespace` applying between that snapshot and the
        // attach above is covered by neither: it is absent from
        // `boot_shards`, and `create_shard_idempotent` skipped its
        // `registry.register` because the hook's `OnceLock` was still
        // empty. That shard's Raft group would then exist locally with
        // no hydrator poll loop until the next restart — GH #192's
        // hydrator half again, in a window that now contains the whole
        // inline rebuild. Re-enumerate now that the hook is live.
        // Both `rehydrate_gateway_namespaces` and `register` are
        // idempotent, so this is a no-op in the common case; shards
        // created after the attach are registered by the hook itself
        // and start empty, so they need no rebuild.
        if let Some(ctrl_store) = cluster_control_store.as_ref() {
            let late = std::sync::Mutex::new(Vec::new());
            ctrl_store
                .rehydrate_gateway_namespaces(gw_namespace_registrar.as_ref(), |shard_id| {
                    if !boot_shards.contains(&shard_id) {
                        late.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(shard_id);
                    }
                    registry.register(shard_id);
                })
                .await;
            let late = late
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !late.is_empty() {
                tracing::warn!(
                    shards = ?late.iter().map(|s| s.0).collect::<Vec<_>>(),
                    "post-attach drain found shards created during the boot \
                     rebuild window; registered now (GH #192 hydrator half). \
                     These shards start empty, so no rebuild is needed",
                );
            }
        }
        tracing::info!(
            shards = boot_shards.len(),
            "composition hydrator registry spawned (post-rebuild; \
             apply hook will register per-namespace shards)",
        );
    }

    // F-D7: chunks that no row ever named leave too, but not the parts of uploads that go on.
    let orphan_ttl = crate::orphan_chunks::ttl_from_env();
    if let Some(ref hosted) = raft_shard_store_for_admin {
        let hosted = Arc::clone(hosted);
        crate::orphan_chunks::OrphanSweep {
            log: Arc::clone(&log_store) as Arc<dyn kiseki_log::LogOps>,
            rows: gw.compositions_handle(),
            local: Arc::clone(&local_chunk_store),
            dying: Arc::clone(&dying_chunks),
            shards: Arc::new(move || hosted.shard_ids()),
            control: cluster_control_state_for_orphans,
            ttl: orphan_ttl,
            pins_end: crate::orphan_chunks::PINS_END,
            freed: orphan_chunks_freed,
        }
        .spawn();
    }
    let uploads = Arc::clone(&gw);
    let idle = crate::orphan_chunks::upload_idle_from_env();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(crate::orphan_chunks::ask_every(orphan_ttl)).await;
            uploads.keep_open_uploads(idle).await;
        }
    });

    // I-SF6: what no row names any more leaves the small-object store. A store without Raft
    // has the one shard.
    let hosted = raft_shard_store_for_admin.clone();
    let hosts: kiseki_chunk_cluster::ShardSource = Arc::new(move || {
        let hosted = hosted.as_ref().map(|store| store.shard_ids());
        hosted.unwrap_or_else(|| vec![bootstrap_shard])
    });
    if let Some(ref small) = small_store {
        crate::small_reclaim::SmallSweep {
            log: Arc::clone(&log_store) as Arc<dyn kiseki_log::LogOps>,
            rows: gw.compositions_handle(),
            small: Arc::clone(small),
            fence: Arc::clone(&reclaim_fence),
            shards: Arc::clone(&hosts),
            freed: small_objects_freed,
        }
        .spawn(crate::small_reclaim::Pace::from_env());
    }

    let hosted = raft_shard_store_for_admin.clone();
    let leads: kiseki_chunk_cluster::ShardSource = Arc::new(move || {
        let Some(hosted) = &hosted else {
            return vec![bootstrap_shard];
        };
        let mut led = hosted.shard_ids();
        led.retain(|shard| hosted.is_shard_leader(*shard));
        led
    });

    // #365: what is under a system key that is being retired is sealed again (ADR-003 Rev 3).
    let mut nodes: Vec<u64> = cfg.raft_peers.iter().map(|(node, _)| *node).collect();
    nodes.push(cfg.node_id);
    let sealing = Arc::new(crate::reseal::Here {
        gateway: Arc::clone(&gw),
        nodes,
        control: cluster_control_store.clone(),
        closed: crate::reseal::Closed::default(),
    });
    let resealer = Arc::new(kiseki_chunk_cluster::reseal::Resealer::new(
        Arc::clone(&clustered_chunk_store),
        Arc::clone(&scrub_scheduler),
        Arc::clone(&sealing) as _,
        dying_chunks.grace(),
    ));
    let has_room: Arc<dyn Fn() -> bool + Send + Sync> = {
        let data_dir = cfg.data_dir.clone();
        Arc::new(move || {
            data_dir
                .as_deref()
                .is_none_or(crate::system_disk::has_room_for_a_snapshot)
        })
    };
    let (seen_tx, seen) = tokio::sync::watch::channel(None);
    if let (Some(control), Some(registry), Some(shards), Some(opener)) = (
        cluster_control_store.as_ref(),
        control_registry.as_ref(),
        raft_shard_store_for_admin.as_ref(),
        apply_hook_for_registry.as_ref(),
    ) {
        use crate::reseal::count::{Counting, Deciding, OnThisDisk};
        let _ = key_status
            .cluster
            .set((Arc::clone(control), Arc::clone(&sealing) as _));
        Counting {
            chunks: Arc::clone(&local_chunk_store),
            log: Arc::clone(&log_store) as _,
            sealing: Arc::clone(&sealing) as _,
            hosts: Arc::clone(&hosts),
            leftovers: Arc::new(OnThisDisk {
                shards: Arc::clone(shards),
                control: Arc::clone(control),
                opener: Arc::clone(opener),
            }),
            seen,
            counts: Arc::clone(registry) as _,
            status: Arc::clone(&key_status),
            between: crate::reseal::between(dying_chunks.grace()),
        }
        .spawn();
        if let crate::master_key::MasterKeySource::Keyserver(group) = &key_source {
            Deciding {
                control: Arc::clone(control),
                node: cfg.node_id,
                sealing: Arc::clone(&sealing) as _,
                retiring: retiring.clone(),
                group: Arc::new(group.clone()),
                between: crate::reseal::between(dying_chunks.grace()),
            }
            .spawn();
        }
    }
    crate::reseal::OwnCopy {
        log: Arc::clone(&log_store) as _,
        rows: gw.compositions_handle(),
        small: small_store.clone(),
        resealer: Arc::clone(&resealer),
        sealing,
        hosts: Arc::clone(&hosts),
        retiring: retiring.clone(),
        between: crate::reseal::between(dying_chunks.grace()),
        late: crate::reseal::LATE,
        at_once: crate::reseal::AT_ONCE,
        has_room,
        sealed_again: small_sealed_again,
        shards_left: logs_with_retiring_keys,
        small_left: small_under_retiring_keys,
        seen: seen_tx,
    }
    .spawn();
    crate::reseal::Walk {
        resealer,
        log: Arc::clone(&log_store) as _,
        rows: gw.compositions_handle(),
        leads: Arc::clone(&leads),
        retiring,
        between: crate::reseal::between(dying_chunks.grace()),
        sealed_again: chunks_sealed_again,
        left: chunks_under_retiring_keys,
    }
    .spawn();

    // I-C2: a replaced object leaves, and gives up its references (ADR-040 §D12).
    kiseki_gateway::mem_gateway::ReplacedSweep {
        gateway: Arc::clone(&gw),
        leads,
        fence: Arc::clone(&reclaim_fence),
        keep: crate::orphan_chunks::replaced_keep_from_env(dying_chunks.grace()),
        clock: crate::clock_watch::to_end_years(clocks),
        waiting: replaced_waiting,
        removed: replaced_removed,
    }
    .spawn();

    // §D10 — periodic stat of the composition store directory so the
    // `kiseki_composition_store_size_bytes` gauge tracks on-disk
    // growth. fjall is a keyspace = directory of LSM segments + WAL,
    // so we recurse one level (cheap — a few dozen files).
    // Only spawned when the persistent store is active. Also refreshes
    // `kiseki_composition_count` from the live store (cheap — backend
    // `count()` does one len call against the comps partition, no
    // full scan).
    if let Some(path) = comp_store_path {
        let size_metrics = composition_metrics_for_size_refresh;
        let count_compositions = gw.compositions_handle();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                let total = dir_size_recursive(&path);
                size_metrics
                    .store_size_bytes
                    .set(i64::try_from(total).unwrap_or(i64::MAX));
                if let Ok(c) = count_compositions.with_storage_locked(|s| s.count()) {
                    size_metrics.count.set(i64::try_from(c).unwrap_or(i64::MAX));
                }
            }
        });
    }

    // Who sets this counts on a backup that there is not (ADR-016).
    if std::env::var_os("KISEKI_BACKUP_BACKEND").is_some() {
        tracing::error!(
            "KISEKI_BACKUP_BACKEND is set, but there is no backup of the cluster's data: it is \
             not built yet, and no KISEKI_BACKUP_* variable does anything. What protects the \
             data, and how to copy it out, is in docs/operate/backup.md"
        );
    }

    // --- gRPC services ---

    // Control plane (ADR-027: Rust-only).
    let mut control_grpc = ControlGrpc::new();
    // D28e: with a control-plane Raft, retention holds are recorded there
    // and every node's reclaim fence honours them; without one,
    // `SetRetentionHold` refuses.
    if let Some(registry) = control_registry.as_ref() {
        control_grpc = control_grpc.with_hold_registry(Arc::clone(registry) as _);
    }
    if let (Some(registry), Some(store)) = (&control_registry, &cluster_control_store) {
        let keys = crate::cluster_control::access_keys::AccessKeys {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
            tenant_keys: Arc::clone(&tenant_key_cache),
        };
        control_grpc = control_grpc.with_access_keys(Arc::new(keys));
        let organizations = crate::cluster_control::organizations::OrganizationsAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
            keys: Arc::clone(&tenant_key_cache) as _,
        };
        control_grpc = control_grpc.with_organizations(Arc::new(organizations));
        let records = crate::cluster_control::operation_records::RecordsAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_operation_records(Arc::new(records));
        let pins = crate::cluster_control::read_pins::PinAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_pin_limits(Arc::new(pins));
        let kept = crate::cluster_control::by_itself::KeptAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_kept_shards(Arc::new(kept));
        if let (Some(shards), Some(rights)) = (&raft_shard_store_for_admin, &kept_rights) {
            let nodes = cfg.raft_peers.iter();
            let maker = crate::bucket_maker::BucketMaker {
                control: Arc::clone(store),
                registry: Arc::clone(registry),
                shards: Arc::clone(shards),
                raft_runtime: shards.raft_runtime_handle(),
                keys: Arc::clone(&tenant_key_cache) as _,
                rights: Arc::clone(rights),
                room: room.clone(),
                nodes: nodes
                    .map(|(id, _)| kiseki_common::ids::NodeId(*id))
                    .collect(),
                node_id: cfg.node_id,
                wait: crate::first_touch::WRITABLE_WAIT,
                silent: Arc::default(),
                making: Arc::default(),
                off: crate::by_itself::is_off_here(),
                most: crate::by_itself::Most::default(),
            };
            control_grpc = control_grpc.with_first_shards(Arc::new(maker));
        }
        let compression = crate::cluster_control::compression::CompressionAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_compression(Arc::new(compression));
        let boundaries = crate::cluster_control::crypto_boundary::BoundaryAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_crypto_boundaries(Arc::new(boundaries));
        if let Some(kept) = &maintenance {
            control_grpc = control_grpc.with_maintenance(Arc::new(kept.clone()));
        }
        let quotas = crate::cluster_control::quotas::QuotaAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
            compositions: gw.compositions_handle(),
            elsewhere: parts_elsewhere.clone(),
        };
        control_grpc = control_grpc.with_quotas(Arc::new(quotas));
        let advisory = crate::cluster_control::advisory_policy::AdvisoryAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_advisory_policies(Arc::new(advisory));
        let cache = crate::cluster_control::cache_policy::CacheAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
        };
        control_grpc = control_grpc.with_cache_policies(Arc::new(cache));
    }
    if let (Some(vault), Some(own)) = (&vault, &own_keys) {
        tokio::spawn(Arc::clone(own).watch());
        let me = cfg.tls.as_ref().and_then(own_fabric_id);
        if let (crate::master_key::MasterKeySource::Keyserver(group), Some(me)) = (&key_source, me)
        {
            control_grpc = control_grpc.with_own_keys(Arc::new(crate::own_keys::Filling {
                vault: Arc::clone(vault),
                keys: Arc::clone(own),
                group: Arc::new(group.clone()),
                known: Arc::clone(&known_shares),
                records: control_registry.clone().map(|registry| registry as _),
                ttl: crate::tenant_keys::ttl_from_env(),
                me,
            }));
        }
    }
    if operation_records.is_some() {
        let way = crate::operation_records::ToTheLeader {
            group: Arc::clone(&audit_group),
            node: cfg.node_id,
            others: Arc::clone(&audit_transport),
        };
        let segments = crate::operation_records::segments::Segments::new(
            Arc::clone(&gw),
            std::time::Duration::ZERO,
        );
        let keeper = crate::operation_records::keeping::Keeping(way.clone());
        control_grpc = control_grpc.with_records_keeper(Arc::new(keeper));
        let keys = crate::operation_records::keeping::Destroyed(Arc::clone(&tenant_key_cache));
        control_grpc = control_grpc.with_destroyed_keys(Arc::new(keys));
        control_grpc = control_grpc.with_records_reader(Arc::new(
            crate::operation_records::reading::Reading {
                way: kiseki_audit::operations::group::Asked(way),
                segments: Arc::new(segments),
                keys: Arc::clone(&tenant_key_cache),
                readers: crate::operation_records::reading::Readers::default(),
            },
        ));
    }
    let mut provider_keys = None;
    let mut policies = None;
    if let (Some(registry), Some(store), Some(kept)) =
        (&control_registry, &cluster_control_store, kept_rights)
    {
        let rights_admin = Arc::new(crate::cluster_control::rights::RightsAdmin {
            registry: Arc::clone(registry),
            store: Arc::clone(store),
            kept,
            seen: Arc::clone(&gw) as _,
        });
        control_grpc = control_grpc.with_rights(Arc::clone(&rights_admin) as _);
        let changes = crate::cluster_control::policies::PolicyChanges::new(
            &rights_admin,
            Arc::clone(&namespace_audit),
        );
        let changes = Arc::new(changes);
        gw.set_changes_policies(Arc::clone(&changes) as _);
        gw.set_rights_records(Arc::clone(&namespace_audit));
        policies = Some(changes);
        if let Some(fetcher) = idp_fetcher {
            let keys = crate::cluster_control::provider_keys::ProviderKeys::new(
                fetcher,
                rights_admin,
                Arc::clone(&namespace_audit),
                cfg.node_id,
                told_of_provider_keys,
            );
            keys.serve_this_node();
            tokio::spawn(Arc::clone(&keys).run());
            provider_keys = Some(keys);
        }
    } else if idp_fetcher.is_some() {
        tracing::warn!(
            "KISEKI_IDP_FETCH_HOSTS has no effect: a server of one node keeps no identity provider"
        );
    }
    let unnamed = crate::cluster_control::unnamed::Unnamed(Arc::clone(&gw));
    control_grpc = control_grpc
        .with_access_requests(access_requests)
        .with_unnamed_objects(Arc::new(unnamed));
    // I-A7: policy changes (retention holds) are committed to the
    // replicated audit log before they take effect.
    let control_audit: Arc<dyn kiseki_control::control_audit::ControlAuditRecorder> = Arc::new(
        crate::control_audit::ControlAuditLog::new(Arc::clone(&audit_for_ui), cfg.node_id),
    );
    let control_grpc = control_grpc.with_audit_recorder(Arc::clone(&control_audit));
    let control_grpc = Arc::new(control_grpc);
    let control_svc = ControlServiceServer::from_arc(Arc::clone(&control_grpc));
    tracing::info!("control plane: in-process (ControlService on data-path gRPC)");

    let key_svc = KeyManagerServiceServer::new(KeyManagerGrpc::new(key_store));
    // ADR-025 W5: pre-clone the log store handle for the admin
    // service (`SplitShard` / `MergeShards`) before LogGrpc takes
    // ownership.
    let log_for_admin: Arc<dyn kiseki_log::traits::LogOps + Send + Sync> = Arc::clone(&sealed_log);
    let log_svc = LogServiceServer::new(LogGrpc::new(log_store).with_maintenance_recorder(
        Arc::new(crate::control_audit::ShardMaintenanceAudit(control_audit)),
    ));
    let admin_svc = kiseki_proto::v1::admin_service_server::AdminServiceServer::new(
        crate::admin_grpc::AdminGrpc,
    );
    // ADR-025 W2: read-only RPCs (ListPools / GetPool / ListDevices /
    // GetDevice / ClusterStatus / PoolStatus / ListShards / GetShard /
    // ListRepairs) are wired through to the live runtime state.
    let cluster_member_ids: Vec<u64> = cfg.raft_peers.iter().map(|(id, _)| *id).collect();
    // RepairTracker is constructed empty; the scrub-scheduler /
    // RepairChunk paths (W4) will start writing to it. Keeping the
    // shared handle here means the admin endpoint always returns a
    // stable empty list rather than UNIMPLEMENTED while we wire those.
    let repair_tracker = Arc::new(kiseki_chunk_cluster::repair_tracker::RepairTracker::new());
    // ADR-025 W3: cluster-wide tuning store. Persistent (fjall,
    // ADR-022 rev-7) when KISEKI_DATA_DIR is set, in-memory
    // otherwise. Loaded values rehydrate on boot — server defaults
    // apply only on first install or when persistence is
    // unavailable. `open` refuses while a pre-rev-7 `tuning.redb`
    // is still in the directory; booting past it would revert every
    // tuning parameter to its default without saying so.
    let tuning_store = if let Some(ref dir) = cfg.data_dir {
        let p = Arc::new(
            crate::tuning::FjallTuningPersistence::open(&dir.join("tuning"))
                .map_err(|e| format!("tuning store open: {e}"))?,
        );
        tracing::info!(path = %dir.join("tuning").display(), "tuning store: persistent (fjall)");
        crate::tuning::TuningStore::with_persistence(p)
    } else {
        tracing::info!("tuning store: in-memory (no persistence)");
        crate::tuning::TuningStore::in_memory()
    };
    // Each change is in the log of the server too, beside the record in the audit log.
    {
        let mut rx = tuning_store.subscribe();
        tokio::spawn(async move {
            // Skip the initial value; only log changes.
            let _ = rx.borrow_and_update();
            while rx.changed().await.is_ok() {
                let p = *rx.borrow();
                tracing::info!(
                    rebalance_rate_mb_s = p.rebalance_rate_mb_s,
                    "tuning: SetTuningParams applied"
                );
            }
        });
    }
    let devices = evacuator.map(|(evacuator, paths, data_dir)| {
        let around = crate::devices::Around {
            node: cfg.node_id,
            paths,
            data_dir,
            chunks: Arc::clone(&local_chunk_store),
            audit: Arc::clone(&audit_for_ui),
            tuning: tuning_store.clone(),
            scrub: Arc::clone(&scrub_scheduler),
            orphan_after: orphan_ttl,
        };
        let devices = crate::devices::Devices::new(evacuator, around);
        tokio::spawn(Arc::clone(&devices).run());
        devices
    });
    let mut storage_admin_handler = crate::storage_admin::StorageAdminGrpc::from_runtime()
        .with_chunk_store(Arc::clone(&local_chunk_store))
        .with_cluster(cluster_member_ids, cfg.node_id)
        .with_bootstrap_shard(bootstrap_shard)
        .with_repair_tracker(Arc::clone(&repair_tracker))
        // ADR-057 §1: admin-triggered chunk repair is audited. Same
        // `AuditLog` the admin UI reads, so a recorded repair is visible
        // through `/api/audit` rather than only in logs.
        .with_audit(Arc::clone(&audit_for_ui))
        // D29a 2d-3c: mounted before the server serves, so a node with an
        // audit group never answers FAILED_PRECONDITION (S3e review F7(c)).
        .with_audit_forward(Arc::clone(&audit_forward_handler))
        .with_operation_records(crate::operation_records::OperationRecords::new(Arc::clone(
            &audit_group,
        )))
        .with_tuning_store(tuning_store.clone())
        .with_log_store(log_for_admin)
        .with_metrics(Arc::clone(&storage_admin_calls_counter));
    if let Some(kept) = maintenance {
        storage_admin_handler = storage_admin_handler.with_maintenance(kept);
    }
    if let Some(rates) = &rates {
        storage_admin_handler =
            storage_admin_handler.with_quota_counts(gw.compositions_handle(), Arc::clone(rates));
    }
    if let (Some(control), Some(registry)) = (&cluster_control_store, &control_registry) {
        let settings = crate::by_itself::Settings {
            control: Arc::clone(control),
            registry: Arc::clone(registry),
        };
        storage_admin_handler = storage_admin_handler.with_splits_by_itself(settings, room);
    }
    if let (Some(ctrl), Some(raft)) = (
        cluster_control_store.as_ref(),
        raft_shard_store_for_admin.as_ref(),
    ) {
        // ADR-033 §4: route SplitShard / MergeShards through the
        // control-plane Raft group so every node creates the new
        // per-shard Raft group locally on apply.
        // A node that is not the leader forwards admin calls to it.
        storage_admin_handler = storage_admin_handler
            .with_closing(crate::closing::Here {
                store: Arc::clone(raft),
                control: Arc::clone(ctrl),
                compositions: gw.compositions_handle(),
            })
            .with_production_profile(audit_production)
            .with_key_status(Arc::clone(&key_status))
            .with_cluster_control(
                Arc::clone(ctrl),
                Arc::clone(raft),
                admin_peers.clone(),
                Arc::clone(&cluster_control_metrics_for_admin),
            );
    }
    if let Some(files) = cfg.tls.as_ref() {
        storage_admin_handler = storage_admin_handler.with_peer_tls(peer_client_tls(files)?);
    }
    if let Some(policies) = policies {
        storage_admin_handler = storage_admin_handler.with_policies(policies);
    }
    if let Some((admin, shards)) = forced_removals {
        storage_admin_handler = storage_admin_handler.with_forced_removals(admin, shards);
    }
    if let Some(keys) = provider_keys {
        storage_admin_handler = storage_admin_handler.with_provider_keys(keys);
    }
    if let Some(ref s) = scrub_scheduler_handle {
        storage_admin_handler = storage_admin_handler.with_scrub(Arc::clone(s));
    }
    if let Some(devices) = devices {
        storage_admin_handler = storage_admin_handler.with_devices(devices);
    }
    let storage_admin_handler = Arc::new(storage_admin_handler);
    let storage_admin_svc =
        kiseki_proto::v1::storage_admin_service_server::StorageAdminServiceServer::from_arc(
            Arc::clone(&storage_admin_handler),
        );
    let services = crate::web::ui::Services {
        storage: storage_admin_handler,
        control: control_grpc,
    };
    if ui_services.set(services).is_err() {
        return Err("the web page got its handlers twice".into());
    }
    // Phase 16a step 7. The ClusterChunkService gRPC server delegates
    // to the *local* AsyncChunkOps (NOT the ClusteredChunkStore) so a
    // PutFragment from a peer leader stores the fragment on this node
    // without recursing into another fan-out. SAN-role enforcement
    // lives at the interceptor layer; on plaintext (development) the
    // server still functions but rejects cross-node writes only when
    // mTLS is configured (step 12).
    //
    // The interceptor is wired UNCONDITIONALLY when TLS is configured.
    // Otherwise (development plaintext), we install the unwrapped
    // server — the SAN check would always fail with "TLS client info
    // missing" and break local development. The TLS config is
    // mutually exclusive with multi-tenant access on this port, so
    // plaintext-mode is a development-only posture.
    let cluster_chunk_svc_intercepted = cfg.tls.is_some();
    let seals_under = Arc::clone(&gw);
    let cluster_chunk_server =
        kiseki_chunk_cluster::ClusterChunkServer::new(Arc::clone(&local_chunk_store), "default")
            .with_seals_under(Arc::new(move || seals_under.seals_under()))
            // Receiver-side fabric phase histograms — every incoming
            // PutFragment observes its decode + write_chunk latency on
            // `kiseki_fabric_put_recv_phase_duration_seconds`.
            .with_metrics(cluster_chunk_server_fabric);

    let mut builder = tonic::transport::Server::builder()
        // HTTP/2 flow-control windows. Match the fabric Channel
        // settings — both peers need to grant a large window for
        // 64+ MiB envelopes to flow without WINDOW_UPDATE round-trip
        // storm. 2026-05-03 GCP fabric quorum-loss root cause.
        .initial_stream_window_size(16 * 1024 * 1024)
        .initial_connection_window_size(32 * 1024 * 1024);

    // mTLS if configured: rustls with the CRL, accepted outside tonic
    // because tonic's own TLS config takes no CRL (GH #339).
    let data_tls =
        listener_tls(cfg.tls.as_ref()).map_err(|e| format!("data-path gRPC listener: {e}"))?;
    if data_tls.is_some() {
        tracing::info!(addr = %cfg.data_addr, "data-path gRPC listening (mTLS)");
    } else {
        tracing::warn!(
            addr = %cfg.data_addr,
            "data-path gRPC listening (PLAINTEXT — development only)",
        );
    }

    // Wait for SIGINT (ctrl-c) OR SIGTERM (kill <pid>) so the
    // server cleans up — and on a `--features pprof` build the
    // outer main can render a flamegraph SVG before exit. The BDD
    // harness sends SIGTERM; the profile driver does too.
    let shards_to_stop = raft_shard_store_for_admin.clone();
    let shutdown = async move {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        tracing::info!("data-path: SIGINT received, draining...");
                    }
                    _ = sigterm.recv() => {
                        tracing::info!("data-path: SIGTERM received, draining...");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "data-path: SIGTERM listener failed; falling back to SIGINT only");
                let _ = tokio::signal::ctrl_c().await;
                tracing::info!("data-path: SIGINT received, draining...");
            }
        }
        // ADR-047 R3-3: a voter that did not stop cleanly before its machine
        // reboots has to be made good before it counts again. Not after the
        // drain, which a client that stays connected can hold up.
        if let Some(shards) = shards_to_stop {
            if let Err(e) = tokio::task::spawn_blocking(move || shards.stop_acks()).await {
                tracing::error!(error = %e, "the intent stores were not stopped");
            }
        }
        // D38b S1 review F4: the management listener drains with this one.
        let _ = mgmt_stop_tx.send(true);
    };

    // ADR-025: ControlService's admin-only methods check the role the
    // server takes from the client certificate, never a client header.
    let control_interceptor: fn(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> =
        if cfg.tls.is_some() {
            crate::storage_admin::control_tls_interceptor
        } else {
            crate::storage_admin::control_plaintext_interceptor
        };
    let control_svc =
        tonic::service::interceptor::InterceptedService::new(control_svc, control_interceptor);
    // D38b S1: the cluster management services. They are built once as
    // routes and mounted either on their own listener (`KISEKI_MGMT_ADDR`)
    // or, unset, on the data listener with a warning (D38c-a).
    //
    // Escalation 2026-12-20: with TLS, the node's `KeyManagerService` applies
    // the keyserver's role table (`authorize_key_service`) and `AdminService`
    // admits cluster admins only. ADR-025: StorageAdminService is for
    // cluster admins, and for SREs on the closed per-RPC tables of §H5
    // (D29f); its guard records the caller's identity for the audit log
    // (I-A6). The guards stay on whichever listener serves these, since
    // every listener admits any cluster-CA certificate. Without TLS there
    // is no certificate to check (development profile).
    let management_services = if cfg.tls.is_some() {
        tonic::service::Routes::new(control_svc)
            .add_service(crate::storage_admin::StorageAdminAuthz::guarding(
                key_svc,
                crate::storage_admin::authorize_key_service,
            ))
            .add_service(crate::storage_admin::StorageAdminAuthz::guarding(
                admin_svc,
                crate::storage_admin::authorize_admin_service,
            ))
            .add_service(crate::storage_admin::StorageAdminAuthz::new(
                storage_admin_svc,
            ))
    } else {
        tonic::service::Routes::new(control_svc)
            .add_service(key_svc)
            .add_service(admin_svc)
            .add_service(storage_admin_svc)
    };
    let (router, mgmt_router) = if let Some(mgmt_addr) = cfg.mgmt_addr {
        tracing::info!(
            %mgmt_addr,
            "cluster management services on their own listener (D38b)"
        );
        let mgmt_router = builder.clone().add_routes(management_services);
        (
            builder.add_routes(tonic::service::Routes::default()),
            Some((mgmt_addr, mgmt_router)),
        )
    } else {
        tracing::warn!(
            addr = %cfg.data_addr,
            "KISEKI_MGMT_ADDR unset: cluster management services share the data \
             listener (D38c-a; set it to separate the management network)"
        );
        (builder.add_routes(management_services), None)
    };
    // Escalation 2026-12-20 (D-ADV-1): with TLS, `LogService` admits fabric
    // node certificates only. The data listener admits any cluster-CA
    // certificate, a tenant's included, so before this it was open to every
    // tenant workload. It is data-plane (node-internal) and stays here.
    let mut router = if cfg.tls.is_some() {
        router.add_service(crate::storage_admin::StorageAdminAuthz::guarding(
            log_svc,
            crate::storage_admin::authorize_log_service,
        ))
    } else {
        router.add_service(log_svc)
    };
    // GH #716: what the other nodes ask about the uploads in parts that this one has.
    router = router.add_service(crate::uploads::answering(
        Arc::clone(&gw),
        cluster_control_store_for_uploads,
        audit_production,
        cfg.node_id,
    ));
    // 2026-06-01: spawn the TCP-framed fabric listener BEFORE moving
    // `cluster_chunk_server` into the tonic Router. Both listeners
    // share the same handler via Arc — a fragment arriving on either
    // transport hits the same `local` ops. The TCP-framed listener
    // is on by default (ADR-042 §2.2); the gRPC listener stays for
    // peer back-compat during rolling upgrades.
    {
        let fabric_tcp_port = data_port.saturating_add(fabric_tcp_port_offset);
        let fabric_tcp_addr: std::net::SocketAddr = format!("0.0.0.0:{fabric_tcp_port}")
            .parse()
            .expect("valid fabric TCP-framed addr");
        let handler = std::sync::Arc::new(cluster_chunk_server.clone_for_tcp_framed_handler());
        // TLS posture matches the gateway TCP-framed listener: API is
        // wired (`TcpFramedFabricListener::with_tls`) but the runtime
        // builds a rustls::ServerConfig from cfg.tls only when set.
        // Plaintext development mode otherwise — same posture the
        // gRPC fabric service takes when cfg.tls is None.
        // GH #339: a TLS build failure stops the node; it no longer
        // falls back to plaintext on an mTLS-configured cluster.
        let listener = match fabric_listener_tls(cfg.tls.as_ref())
            .map_err(|e| format!("fabric TCP-framed listener: {e}"))?
        {
            Some(sc) => {
                tracing::info!(
                    addr = %fabric_tcp_addr,
                    "fabric TCP-framed: mTLS enabled (cluster CA chain)",
                );
                kiseki_chunk_cluster::TcpFramedFabricListener::with_tls(
                    fabric_tcp_addr,
                    handler,
                    sc,
                )
            }
            None => kiseki_chunk_cluster::TcpFramedFabricListener::new(fabric_tcp_addr, handler),
        };
        tokio::spawn(async move {
            if let Err(e) = listener.run().await {
                tracing::error!(error = %e, addr = %fabric_tcp_addr, "fabric TCP-framed listener exited");
            }
        });
        tracing::info!(
            addr = %fabric_tcp_addr,
            "fabric TCP-framed listener spawned (ADR-042 §2.2 default for inter-node hop)",
        );
    }
    if cluster_chunk_svc_intercepted {
        router = router.add_service(cluster_chunk_server.into_tonic_server_with_san_check());
        tracing::info!(
            "ClusterChunkService gRPC: SAN-role interceptor active (mTLS) — kept for back-compat"
        );
    } else {
        router = router.add_service(cluster_chunk_server.into_tonic_server());
        tracing::warn!(
            "ClusterChunkService gRPC: NO SAN interceptor (plaintext development mode — \
             cross-node fabric is not protected against tenant certs); TCP-framed is the perf path",
        );
    }
    // ADR-042 Phase 4: register the native GatewayDataService alongside
    // the other data-path services. The interceptor wraps the same
    // tower stack; in plaintext development mode it falls through to a
    // synthetic dev principal (the runtime is single-tenant in that
    // posture). A refusal is recorded in the cluster audit log (I-NG7's
    // rejection half, I-A7); before 2026-12-19 this was `NullAuditSink`.
    let native_audit: std::sync::Arc<dyn kiseki_gateway::native::san_interceptor::AuditSink> =
        std::sync::Arc::new(crate::native_audit::AuditLogSink::new(
            Arc::clone(&audit_for_ui),
            cfg.node_id,
        ));
    // ADR-056: what clients decrypt themselves may come over a connection without TLS.
    let sealed_link = crate::sealed_link::Settings::of(|name| std::env::var(name).ok())?;
    let sealed_link = match sealed_link {
        Some(settings) => {
            let audit = std::sync::Arc::clone(&native_audit);
            let opened = settings.open(cfg.tls.as_ref(), audit, sealed_link_counters);
            Some(opened.await?)
        }
        None => None,
    };
    let native_intercept = std::sync::Arc::new(
        kiseki_gateway::native::san_interceptor::SanInterceptor::new(
            std::sync::Arc::clone(&native_audit),
            cfg.tls.is_some(),
        ),
    );
    let native_server = std::sync::Arc::new(
        kiseki_gateway::native::ServerImpl::new(
            std::sync::Arc::clone(&gw) as std::sync::Arc<dyn kiseki_gateway::ops::GatewayOps>,
            native_signing_keys,
        )
        // I-NG23: lease grants and releases are recorded.
        .with_audit(Arc::clone(&audit_for_ui))
        .with_passes(passes)
        .with_cache_rules(Arc::new(
            crate::cluster_control::cache_policy::ByTheControlPlane(control_copy.clone()),
        ))
        .with_recording(records_of(Surface::Native))
        .with_sealed_link(sealed_link)
        .with_stream_cap_rejected_counter(native_stream_cap_rejected)
        .with_tokens_refused_counter(native_tokens_refused)
        // I-NG19: the default policy counts unattributed writes. No tenant
        // requires workflow_ref until the tenant store carries the flag (D34a).
        .with_unattributed_writes_counter(native_writes_unattributed)
        .with_renewed_leases_counter(native_leases_renewed)
        .with_lease_drain(Arc::clone(&lease_drain)),
    );
    native_server.files().insert(&bootstrap_files);
    // ADR-042 §16.1 phase 6 / I-NG14: this node's replicated drain puts
    // the leases into drain mode (and a cancel takes them out).
    if let Some(hook) = apply_hook_for_registry.as_ref() {
        hook.attach_lease_drain(lease_drain);
    }
    // ADR-042 §3.1 + §16.1 phase 4: the BindingSelector orchestrates
    // the three-phase startup. Each binding ships a probe; the
    // selector probes them all, detects port collisions, applies the
    // operator pin (`KISEKI_NATIVE_TRANSPORT`), and emits a plan in
    // priority order (Rdma > Low > Standard).
    let pin = match kiseki_transport::native::OperatorPin::parse(
        std::env::var("KISEKI_NATIVE_TRANSPORT").ok().as_deref(),
    ) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(error = %e, "KISEKI_NATIVE_TRANSPORT parse failed");
            return Err(std::io::Error::other(e.to_string()).into());
        }
    };
    let mut selector = kiseki_transport::native::BindingSelector::new();
    selector.register(Box::new(kiseki_gateway::native::grpc::GrpcProbe::new(
        cfg.data_addr.to_string(),
    )));
    // Port plan: 9100 data-gRPC, 9101 advisory, 9102 advisory-stream,
    // 9103 native TCP-framed. ADR-042 §2.2 originally specified 9101
    // for TCP-framed which collided with ADR-021's advisory listener
    // (both used `KISEKI_*_ADDR` defaults at 9101). The collision was
    // silent on the 2026-05-07 GCP run — the advisory listener won
    // the race and TCP-framed exited with EADDRINUSE.
    selector.register(Box::new(
        kiseki_gateway::native::tcp_framed::TcpFramedProbe::new("0.0.0.0:9103"),
    ));
    let selector = selector.with_pin(pin);
    let (plan, report) = match selector.plan().await {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(error = %e, "native binding selector failed");
            return Err(std::io::Error::other(e.to_string()).into());
        }
    };
    let banner = kiseki_transport::native::selector::render_banner(&plan, &report);
    for line in banner.lines() {
        tracing::info!("{}", line);
    }

    // ADR-042 §1.7: publish the local node's binding set into the
    // TopologyInjector so `GetTopology` carries the per-node
    // BindingEndpoint list every client needs for §3.2 per-edge
    // selection. Single-node deployment: this node's bindings ARE
    // the topology. Multi-node deployments augment via control-
    // plane gossip (a follow-up — once gossip lands, this same
    // helper produces the LOCAL entry while the cluster-wide list
    // is assembled across nodes).
    {
        let local_node_info = kiseki_gateway::native::topology_proto::node_info_from_plan(
            cfg.node_id,
            kiseki_proto::v1::native::NodeState::Active,
            &plan,
        );
        native_server
            .topology()
            .replace(kiseki_gateway::native::server::TopologySnapshot {
                nodes: vec![local_node_info],
                shards_by_tenant: std::collections::HashMap::new(),
            });
    }

    // ADR-042 §1.8: the binding-agnostic handler (`ServerImpl`) is
    // wrapped by per-binding adapters. Same `ServerImpl` instance
    // backs every binding the plan includes — multiple bindings
    // concurrently when the operator hasn't pinned one.
    let mut tcp_framed_listener_to_spawn: Option<
        kiseki_gateway::native::tcp_framed::TcpFramedListener,
    > = None;
    for binding in &plan.spawn_order {
        match binding.binding_id {
            kiseki_proto::native_contract::BindingId::Grpc => {
                let adapter = kiseki_gateway::native::grpc::GrpcAdapter::new(
                    std::sync::Arc::clone(&native_server),
                );
                let native_intercept_for_tonic = std::sync::Arc::clone(&native_intercept);
                let native_inner = kiseki_proto::v1::native::gateway_data_service_server::GatewayDataServiceServer::new(
                    adapter,
                )
                // Streaming PUT can deliver up to the configured
                // per-stream cap (default 64 MiB, env
                // KISEKI_NATIVE_STREAM_CAP overrides). The server-
                // side decoded-message-size default is 4 MiB; raise
                // to match the per-stream cap so a single
                // PutObjectChunk payload doesn't get OutOfRange'd at
                // the codec boundary. Encoding cap covers GET
                // responses with similarly large payloads.
                .max_decoding_message_size(kiseki_proto::native_contract::GRPC_MAX_MESSAGE)
                .max_encoding_message_size(kiseki_proto::native_contract::GRPC_MAX_MESSAGE);
                let native_svc = tonic::service::interceptor::InterceptedService::new(
                    native_inner,
                    move |req: tonic::Request<()>| native_intercept_for_tonic.intercept(req),
                );
                router = router.add_service(native_svc);
                tracing::info!(
                    require_tls = cfg.tls.is_some(),
                    "gRPC native binding registered on shared data_addr (ADR-042 §2.1)",
                );
            }
            kiseki_proto::native_contract::BindingId::TcpFramed => {
                let addr_str = if let kiseki_proto::native_contract::ListenAddr::HostPort(s) =
                    &binding.addr
                {
                    s.clone()
                } else {
                    // TCP-framed should always have a host:port —
                    // FabricDescriptor is RDMA-only.
                    tracing::warn!("TCP-framed binding probed with non-HostPort addr; skipping",);
                    continue;
                };
                tcp_framed_listener_to_spawn = Some(
                    kiseki_gateway::native::tcp_framed::TcpFramedListener::new(
                        addr_str.clone(),
                        std::sync::Arc::clone(&native_server),
                        // Same verifier (CA + CRL) as every other
                        // listener (I-Auth1, GH #339). Before, this was
                        // `None`, so with TLS configured the listener
                        // refused to start at all.
                        listener_tls(cfg.tls.as_ref())
                            .map_err(|e| format!("native TCP-framed listener: {e}"))?,
                        /* allow_plaintext = */ cfg.tls.is_none(),
                    )
                    // A refused certificate reaches the cluster audit log,
                    // as on the gRPC path (I-NG7's rejection half).
                    .with_audit_sink(std::sync::Arc::clone(&native_audit)),
                );
                tracing::info!(
                    addr = %addr_str,
                    require_tls = cfg.tls.is_some(),
                    "TCP-framed native binding registered (ADR-042 §2.2)",
                );
            }
            kiseki_proto::native_contract::BindingId::Ibverbs => {
                tracing::warn!(
                    "ibverbs native binding probed but listener not yet implemented (ADR-042 phase 9)",
                );
            }
            kiseki_proto::native_contract::BindingId::Libfabric { .. } => {
                tracing::warn!(
                    "libfabric native binding probed but listener not yet implemented (ADR-042 phase 10)",
                );
            }
        }
    }

    // Spawn the TCP-framed listener (if any) on the runtime — it
    // owns its socket separately from the cfg.data_addr router.
    if let Some(listener) = tcp_framed_listener_to_spawn {
        tokio::spawn(async move {
            if let Err(e) = listener.run().await {
                tracing::error!(error = %e, "TCP-framed native binding listener exited");
            }
        });
    }

    // D38b S1: the cluster management listener, when configured. Same TLS
    // as the data listener (CA + CRL); the per-service guards decide who
    // may call what. A bind failure stops the node.
    if let Some((mgmt_addr, mgmt_router)) = mgmt_router {
        let mgmt_tls =
            listener_tls(cfg.tls.as_ref()).map_err(|e| format!("management gRPC listener: {e}"))?;
        let listener = tokio::net::TcpListener::bind(mgmt_addr)
            .await
            .map_err(|e| format!("management gRPC bind {mgmt_addr}: {e}"))?;
        if mgmt_tls.is_some() {
            tracing::info!(%mgmt_addr, "management gRPC listening (mTLS)");
        } else {
            tracing::warn!(%mgmt_addr, "management gRPC listening (PLAINTEXT — development only)");
        }
        let mut mgmt_stop_rx = mgmt_stop_rx;
        let mgmt_stop = async move {
            let _ = mgmt_stop_rx.wait_for(|stop| *stop).await;
        };
        tokio::spawn(async move {
            let served = match mgmt_tls {
                Some(sc) => {
                    mgmt_router
                        .serve_with_incoming_shutdown(
                            kiseki_transport::grpc_tls::incoming(listener, &sc, "management"),
                            mgmt_stop,
                        )
                        .await
                }
                None => {
                    mgmt_router
                        .serve_with_incoming_shutdown(
                            tokio_stream::wrappers::TcpListenerStream::new(listener),
                            mgmt_stop,
                        )
                        .await
                }
            };
            if let Err(e) = served {
                tracing::error!(error = %e, "management gRPC listener exited");
            }
        });
    }

    let serving = async {
        match data_tls {
            Some(sc) => {
                let listener = tokio::net::TcpListener::bind(cfg.data_addr)
                    .await
                    .map_err(|e| format!("data-path gRPC bind {}: {e}", cfg.data_addr))?;
                let incoming = kiseki_transport::grpc_tls::incoming(listener, &sc, "data-path");
                let served = router.serve_with_incoming_shutdown(incoming, shutdown);
                served.await?;
            }
            None => router.serve_with_shutdown(cfg.data_addr, shutdown).await?,
        }
        Ok(())
    };
    let served: Result<(), Box<dyn std::error::Error>> = tokio::select! {
        served = serving => served,
        () = async {
            said(stopping).await;
            tokio::time::sleep(DRAIN_MAX).await;
        } => {
            tracing::warn!("data-path: clients that are still connected are not waited for");
            Ok(())
        }
        () = said(was_evicted) => Ok(()),
    };

    // I-NG7: what happened here is handed over before the process ends, whatever ends it.
    if let Some(running) = operation_records {
        // I-WA8: the other runtime may not have heard of the end yet.
        if let Some(advisory) = advisory.service.get() {
            advisory.stop();
        }
        running.stop().await;
    }
    served?;
    tracing::info!("data-path: shut down");
    Ok(())
}

/// How long a node that stops waits for the clients of the data path. A supervisor kills it
/// some time after it asked, and then what it has recorded of operations is not handed over.
const DRAIN_MAX: std::time::Duration = std::time::Duration::from_secs(10);

/// Returns when it is said, and never if nobody is left to say it.
async fn said(mut what: tokio::sync::watch::Receiver<bool>) {
    if what.wait_for(|said| *said).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// How often this node writes the chunks that it took to its disks for certain.
fn chunk_flush_interval() -> std::time::Duration {
    flush_interval("KISEKI_CHUNK_FLUSH_INTERVAL_MS")
}

/// The same for any object, also a small one, which is no chunk, and for its place in the
/// shard's log.
fn object_flush_interval() -> std::time::Duration {
    slowest_flush(flush_interval)
}

fn slowest_flush(interval: impl Fn(&str) -> std::time::Duration) -> std::time::Duration {
    let of = |what| interval(&format!("KISEKI_{what}_FLUSH_INTERVAL_MS"));
    of("CHUNK").max(of("SMALL_OBJECT")).max(of("INTENT"))
}

fn flush_interval(setting: &str) -> std::time::Duration {
    flush_interval_of(std::env::var(setting).ok().as_deref())
}

/// A timer of no length ends the process, so 0 is as soon as it can be.
fn flush_interval_of(set: Option<&str>) -> std::time::Duration {
    let ms: u64 = set.and_then(|s| s.parse().ok()).unwrap_or(100);
    std::time::Duration::from_millis(ms.max(1))
}

/// Put the tenant of the caller's workload certificate into the request
/// (I-WA8: lifecycle records go to that tenant's audit shard). With TLS a
/// certificate that speaks for no tenant is refused; without TLS (the
/// development profile) there is no certificate and no tenant.
///
/// # Errors
/// `PermissionDenied` for a TLS peer whose certificate names no tenant.
#[allow(
    clippy::result_large_err,
    reason = "tonic's interceptor signature returns Result<_, Status>"
)]
pub fn advisory_tenant_interceptor(
    mut req: tonic::Request<()>,
) -> Result<tonic::Request<()>, tonic::Status> {
    let Some(tls) = req
        .extensions()
        .get::<tonic::transport::server::TlsConnectInfo<tonic::transport::server::TcpConnectInfo>>(
        )
    else {
        return Ok(req);
    };
    let leaf = tls
        .peer_certs()
        .and_then(|certs| certs.first().map(|c| c.as_ref().to_vec()));
    let tenant = advisory_caller_tenant(leaf.as_deref())?;
    let until = leaf.as_deref().and_then(advisory_caller);
    let until = until.and_then(|caller| caller.until_ms).unwrap_or(0);
    req.extensions_mut()
        .insert(kiseki_advisory::grpc::CallerTenant(tenant));
    req.extensions_mut()
        .insert(kiseki_advisory::grpc::CallerUntil(until));
    Ok(req)
}

/// Whom a certificate speaks for at the advisory service, and until when. `None` if no tenant.
#[must_use]
pub fn advisory_caller(certificate: &[u8]) -> Option<kiseki_advisory::grpc::Caller> {
    use kiseki_transport::roles::{tenant_identity, valid_until_ms};
    let tenant = Some(tenant_identity(certificate)?);
    // An end that cannot be read is over.
    let until_ms = Some(valid_until_ms(certificate).unwrap_or(0));
    Some(kiseki_advisory::grpc::Caller { tenant, until_ms })
}

/// The tenant a TLS advisory caller speaks for: its workload
/// certificate's one canonical tenant SAN (I-WA8).
///
/// # Errors
/// `PermissionDenied` when the certificate names no tenant.
#[allow(
    clippy::result_large_err,
    reason = "the interceptor returns tonic's Status"
)]
pub fn advisory_caller_tenant(
    leaf: Option<&[u8]>,
) -> Result<kiseki_common::ids::OrgId, tonic::Status> {
    leaf.and_then(kiseki_transport::roles::tenant_identity)
        .ok_or_else(|| {
            tonic::Status::permission_denied("advisory requires a tenant workload certificate")
        })
}

/// What the advisory service and the data path share. [`run_main`] fills the slots.
#[derive(Clone)]
pub struct AdvisoryLinks {
    /// I-WA12: what holds for tenants. Until this is set the service refuses every call.
    pub rules: kiseki_advisory::rules::RulesSlot,
    /// Whose the workflows are, for the gateway.
    pub known: Arc<kiseki_advisory::workflow::Known>,
    /// I-WA8: set once the audit log exists.
    pub audit: kiseki_advisory::grpc::AuditSlot,
    /// I-WA5: set once the gateway exists.
    pub own_use: kiseki_advisory::served::OwnUseSlot,
    /// I-WA14: set once the gateway exists.
    pub compositions: kiseki_advisory::bounds::CompositionsSlot,
    /// I-WA8: set once there is where the records of operations go.
    pub recorder: kiseki_advisory::counting::RecorderSlot,
    /// The service, once it runs. Its last counts are recorded before the recorder closes.
    pub service: Arc<std::sync::OnceLock<AdvisoryGrpc>>,
}

/// Run the advisory runtime on its isolated tokio runtime.
///
/// Starts both the gRPC service (on `addr`) and a TCP stream server
/// (on `stream_addr`) for non-gRPC clients. The TCP stream uses
/// length-prefixed JSON for lightweight hint submission from
/// `kiseki-client` without requiring a tonic dependency.
pub async fn run_advisory(
    addr: SocketAddr,
    stream_addr: SocketAddr,
    tls_files: Option<&TlsFiles>,
    workflow_table: Arc<std::sync::Mutex<kiseki_advisory::WorkflowTable>>,
    links: AdvisoryLinks,
) -> Result<(), Box<dyn std::error::Error>> {
    // I-WA8: every lifecycle occurrence is recorded on the caller's
    // tenant shard; `advisory_tenant_interceptor` names the tenant.
    let advisory = AdvisoryGrpc::with_table(workflow_table)
        .with_audit_slot(links.audit)
        .with_own_use(links.own_use)
        .with_compositions(links.compositions)
        .with_counts(kiseki_advisory::counting::Counts {
            to: links.recorder,
            unnamed: kiseki_common::ids::OrgId(uuid::Uuid::from_u128(1)),
        })
        // Review of the I-WA8 build (Medium-2): a production node never
        // records a lifecycle event without its tenant, even if it
        // serves advisory without TLS.
        .with_tenant_required(
            kiseki_common::profile::Profile::from_env()
                .map_err(|e| format!("advisory: {e}"))?
                .is_production(),
        );
    // A tenant's hints over the TCP stream count with those over gRPC.
    let tenants = advisory.tenants();
    let ticking = advisory.clone();
    let stopping = advisory.clone();
    let _ = links.service.set(advisory.clone());
    tokio::spawn(async move {
        let mut seconds = tokio::time::interval(std::time::Duration::from_secs(1));
        seconds.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            seconds.tick().await;
            ticking.tick();
        }
    });
    let advisory_svc = tonic::service::interceptor::InterceptedService::new(
        WorkflowAdvisoryServiceServer::new(advisory)
            .max_decoding_message_size(kiseki_advisory::grpc::MESSAGE_MAX),
        advisory_tenant_interceptor,
    );

    // Start TCP advisory stream server alongside gRPC. It terminates TLS
    // with the same verifier (CA + CRL) as every other listener; a
    // config that cannot be built stops the node (I-Auth1, GH #339).
    let stream_tls =
        listener_tls(tls_files).map_err(|e| format!("advisory TCP stream listener: {e}"))?;
    let stream_tls = stream_tls.map(|config| kiseki_advisory::stream::Tls {
        config,
        caller: advisory_caller,
    });
    tokio::spawn(async move {
        if let Err(e) =
            kiseki_advisory::stream::run_advisory_stream_server(stream_addr, tenants, stream_tls)
                .await
        {
            tracing::error!(error = %e, "advisory TCP stream server error");
        }
    });

    let mut builder = tonic::transport::Server::builder();

    // GH #339: rustls with the CRL, as on the data path.
    let advisory_tls =
        listener_tls(tls_files).map_err(|e| format!("advisory gRPC listener: {e}"))?;
    if advisory_tls.is_some() {
        tracing::info!(%addr, "advisory gRPC listening (mTLS)");
    } else {
        tracing::warn!(%addr, "advisory gRPC listening (PLAINTEXT — development only)");
    }

    // Wait for SIGINT or SIGTERM. The advisory runtime is awaited
    // by `main` after the data-path completes; if it doesn't honor
    // SIGTERM the binary hangs after a `kill <pid>` and (on
    // `--features pprof` builds) the flamegraph SVG never renders.
    let shutdown = async {
        let Ok(mut sigterm) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("advisory: SIGINT received, draining...");
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("advisory: SIGINT received, draining...");
            }
            _ = sigterm.recv() => {
                tracing::info!("advisory: SIGTERM received, draining...");
            }
        }
    };

    let shutdown = async move {
        shutdown.await;
        // Subscriptions have no end of their own for hours, and the server waits for each.
        stopping.stop();
    };
    let router = builder.add_service(advisory_svc);
    match advisory_tls {
        Some(sc) => {
            let listener = tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|e| format!("advisory gRPC bind {addr}: {e}"))?;
            router
                .serve_with_incoming_shutdown(
                    kiseki_transport::grpc_tls::incoming(listener, &sc, "advisory"),
                    shutdown,
                )
                .await?;
        }
        None => router.serve_with_shutdown(addr, shutdown).await?,
    }

    tracing::info!("advisory: shut down");
    Ok(())
}

#[cfg(test)]
mod startup_peer_verdict_tests {
    use super::{
        audit_membership_verdict, audit_origin_fabric_id, configured_audit_members,
        open_for_development, production_tls_verdict, s3_access, startup_peer_verdicts, S3Access,
    };
    use crate::config::TlsFiles;
    use kiseki_common::ids::OrgId;

    /// ADR-058 D3: a server that has no access keys is not open to everybody.
    #[tokio::test]
    async fn s3_over_tls_judges_every_request() {
        let tenant = OrgId(uuid::Uuid::from_u128(1));
        let S3Access::Judged(keys) = s3_access(true, tenant, || None) else {
            panic!("everybody is served");
        };
        assert_eq!(
            keys.find("KEY", None).await,
            Err(kiseki_gateway::s3_identity::NoKey::Unknown)
        );
        let open = s3_access(false, tenant, || None);
        assert!(matches!(open, S3Access::Everybody(t) if t == tenant));
    }

    fn files_with_fabric_cert(dir: &std::path::Path, fabric_id: &str) -> TlsFiles {
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.subject_alt_names = vec![rcgen::SanType::URI(
            rcgen::string::Ia5String::try_from(format!("spiffe://cluster/fabric/{fabric_id}"))
                .unwrap(),
        )];
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert_path = dir.join("node.pem");
        std::fs::write(&cert_path, cert.pem()).unwrap();
        TlsFiles {
            ca_path: dir.join("unused-ca.pem"),
            cert_path,
            key_path: dir.join("unused-key.pem"),
            crl_path: None,
        }
    }

    /// D38b S3b: the startup check reads this node's certificate from disk
    /// and refuses, in production, one that binds to another voter; dev
    /// and test run. The peer list itself is checked in every case.
    #[test]
    fn startup_refuses_a_certificate_bound_to_another_voter_in_production() {
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(base).unwrap();
        let peers = vec![
            (1, "n1.example:9300".to_owned()),
            (2, "n2.example:9300".to_owned()),
        ];
        let own = files_with_fabric_cert(dir.path(), "n1.example");
        assert_eq!(startup_peer_verdicts(Some(&own), 1, &peers, true), Ok(()));
        let other = files_with_fabric_cert(dir.path(), "n2.example");
        assert!(startup_peer_verdicts(Some(&other), 1, &peers, true).is_err());
        assert_eq!(
            startup_peer_verdicts(Some(&other), 1, &peers, false),
            Ok(())
        );
        let ip = vec![
            (1, "10.0.0.10:9300".to_owned()),
            (2, "10.0.0.11:9300".to_owned()),
        ];
        assert!(
            startup_peer_verdicts(None, 1, &ip, true).is_err(),
            "no TLS: peers still checked"
        );
        assert_eq!(startup_peer_verdicts(None, 1, &ip, false), Ok(()));

        // A key without its line breaks, in the certificate's place.
        let line = "-----BEGIN PRIVATE KEY-----\\nc2VjcmV0\\n-----END PRIVATE KEY-----";
        std::fs::write(&own.cert_path, line).unwrap();
        let why = startup_peer_verdicts(Some(&own), 1, &peers, true).unwrap_err();
        // The parser quotes the bytes as numbers: "c2V" is 99, 50, 86.
        assert!(why.ends_with("is not valid PEM"), "not said");
        assert!(!why.contains("99, 50, 86"), "the key is told");
    }

    #[test]
    fn production_refuses_test_knobs() {
        assert!(super::test_knob_verdict(true, true).is_err());
        assert!(super::test_knob_verdict(true, false).is_ok());
        assert!(super::test_knob_verdict(false, true).is_ok());
    }

    #[test]
    fn production_refuses_open_admin_routes() {
        assert!(super::open_admin_verdict(true, true).is_err());
        assert!(super::open_admin_verdict(true, false).is_ok());
        assert!(super::open_admin_verdict(false, true).is_ok());
    }

    #[test]
    fn production_refuses_a_made_up_delay() {
        assert!(super::fake_rtt_verdict(true, true).is_err());
        assert!(super::fake_rtt_verdict(true, false).is_ok());
        assert!(super::fake_rtt_verdict(false, true).is_ok());
    }

    /// @lemma I-Acc2. ADR-059 D8: with TLS there is an admin who can set rights, so
    /// nothing is open that nobody opened.
    #[test]
    fn buckets_are_open_only_for_development_without_tls() {
        let first = OrgId(uuid::Uuid::from_u128(1));
        for (dev, tls, open) in [
            (true, false, Some(first)),
            (true, true, None),
            (false, false, None),
            (false, true, None),
        ] {
            assert_eq!(open_for_development(dev, tls, first), open);
        }
    }

    /// D39a and ADR-058 D3: nothing serves in production without TLS, a
    /// single node included.
    #[test]
    fn production_without_tls_refuses_to_start() {
        assert!(production_tls_verdict(false, true).is_err());
        assert_eq!(production_tls_verdict(true, true), Ok(()));
        assert_eq!(production_tls_verdict(false, false), Ok(()));
    }

    /// The audit origin is the host of this node's own Raft peer entry,
    /// normalised as the leader binds it; `localhost` with none.
    #[test]
    fn the_audit_origin_is_the_own_peer_host() {
        let peers = vec![
            (1, "N1.Example.org:9300".to_owned()),
            (2, "10.0.0.2:9300".to_owned()),
        ];
        assert_eq!(audit_origin_fabric_id(1, &peers), "n1.example.org");
        assert_eq!(audit_origin_fabric_id(2, &peers), "10.0.0.2");
        assert_eq!(audit_origin_fabric_id(3, &peers), "localhost");
        // Co-located nodes sharing a host are told apart by address.
        let loopback = vec![
            (1, "127.0.0.1:9301".to_owned()),
            (2, "127.0.0.1:9302".to_owned()),
        ];
        assert_eq!(audit_origin_fabric_id(2, &loopback), "127.0.0.1:9302");
        // An IPv6 or malformed own entry falls back to localhost.
        assert_eq!(
            audit_origin_fabric_id(1, &[(1, "[::1]:9300".to_owned())]),
            "localhost"
        );
        assert_eq!(
            audit_origin_fabric_id(1, &[(1, "n1".to_owned())]),
            "localhost"
        );
    }

    /// 2d-3c review F7: a stored membership other than the configured one
    /// stops a production node and warns elsewhere; a first boot (nothing
    /// stored) and a matching restart pass.
    #[test]
    fn a_changed_audit_membership_is_refused_in_production() {
        use kiseki_audit::raft::StoredMembership;
        let none = std::collections::BTreeSet::new();
        let three: std::collections::BTreeMap<u64, String> = (1..=3)
            .map(|i| (i, format!("n{i}.example.org:9300")))
            .collect();
        let one: std::collections::BTreeMap<u64, String> =
            [(1, "n1.example.org:9300".to_owned())].into();
        let voters =
            |m: &std::collections::BTreeMap<u64, String>| StoredMembership::Voters(m.clone());
        assert_eq!(
            audit_membership_verdict(&StoredMembership::FirstBoot, &three, &none, true),
            Ok(None)
        );
        assert_eq!(
            audit_membership_verdict(&voters(&three), &three, &none, true),
            Ok(None)
        );
        let refused = audit_membership_verdict(&voters(&one), &three, &none, true)
            .expect_err("production refuses a changed membership");
        assert!(refused.contains("differ from the configured"), "{refused}");
        assert!(matches!(
            audit_membership_verdict(&voters(&one), &three, &none, false),
            Ok(Some(_))
        ));
        // The other direction: a multi-node group restarted single-node.
        assert!(audit_membership_verdict(&voters(&three), &one, &none, true).is_err());
        // Same ids, moved hosts (review F6).
        let moved: std::collections::BTreeMap<u64, String> = (1..=3)
            .map(|i| (i, format!("m{i}.example.org:9300")))
            .collect();
        assert!(audit_membership_verdict(&voters(&moved), &three, &none, true).is_err());
        // A node that was evicted is in one of them only. One that was not is missed still.
        let gone = [3].into();
        let two: std::collections::BTreeMap<u64, String> =
            three.clone().into_iter().filter(|n| n.0 != 3).collect();
        for (stored, configured) in [(&two, &three), (&three, &two)] {
            let verdict =
                |evicted| audit_membership_verdict(&voters(stored), configured, evicted, true);
            assert_eq!(verdict(&gone), Ok(None));
            assert!(verdict(&none).is_err());
            assert!(verdict(&[2].into()).is_err());
        }
        assert!(audit_membership_verdict(&voters(&one), &three, &gone, true).is_err());
        // Unread warns and is not refused, even in production (review F4).
        assert!(matches!(
            audit_membership_verdict(&StoredMembership::Unread, &three, &none, true),
            Ok(Some(_))
        ));
    }

    /// Add-voter review F1/F2: the configured members are what the group
    /// was opened with. A multi-node node gets every peer, so its matching
    /// restart passes; node id 0 runs single-node whatever its peers.
    #[test]
    fn the_configured_audit_members_match_what_was_opened() {
        let peers: Vec<(u64, String)> = (1..=3)
            .map(|i| (i, format!("n{i}.example.org:9300")))
            .collect();
        assert_eq!(
            configured_audit_members(2, &peers),
            peers.iter().cloned().collect()
        );
        let zero: Vec<(u64, String)> = vec![
            (0, "n0.example.org:9300".to_owned()),
            (1, "n1.example.org:9300".to_owned()),
        ];
        assert_eq!(
            configured_audit_members(0, &zero),
            [(0, "n0.example.org:9300".to_owned())].into()
        );
        assert_eq!(
            configured_audit_members(1, &[]),
            [(1, "localhost:9103".to_owned())].into()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::nfs_security_gate;

    #[test]
    fn a_grace_period_leaves_room_for_the_clocks() {
        let grace = |set, is_test| super::grace_of(set, is_test).as_secs();
        assert_eq!((grace(None, false), grace(None, true)), (300, 300));
        assert_eq!((grace(Some(2), false), grace(Some(2), true)), (60, 2));
        assert_eq!(grace(Some(400), false), 400);
    }

    /// ADR-038 §D4.2.4 and I-T1: a TLS cluster refuses the plaintext NFS
    /// fallback, since another tenant could reach the bootstrap tenant's
    /// data through it; a cluster without TLS may still opt in.
    /// `I-SF1`: a leader asks the other nodes where it serves its own metrics.
    #[test]
    fn the_other_nodes_are_asked_at_the_port_of_this_one() {
        let own = "0.0.0.0:9190".parse().unwrap();
        let url = super::metrics_url_from_raft_peer("10.0.0.2:9100", own);
        assert_eq!(url, "http://10.0.0.2:9190/metrics");
    }

    #[test]
    fn a_tls_cluster_refuses_the_plaintext_nfs_fallback() {
        let tls = nfs_security_gate(true, true, true, 300);
        assert!(tls.is_err(), "a TLS cluster served plaintext NFS: {tls:?}");
        let dev = nfs_security_gate(true, true, false, 300);
        assert!(dev.is_ok(), "{dev:?}");
        assert!(
            nfs_security_gate(false, false, true, 300).is_ok(),
            "TLS NFS refused"
        );
    }

    use std::collections::HashSet;
    use std::path::PathBuf;

    /// Mint a CA, a node certificate (fabric role, `localhost`), and a
    /// client certificate carrying `client_uri`; write the node's files.
    fn fabric_test_pki(
        dir: &std::path::Path,
        client_uri: &str,
    ) -> (super::TlsFiles, String, String) {
        use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair, KeyUsagePurpose, SanType};
        let ca_key = KeyPair::generate().expect("ca key");
        let mut ca = CertificateParams::new(vec![]).expect("ca params");
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca_pem = ca.self_signed(&ca_key).expect("ca").pem();
        let issuer = rcgen::Issuer::new(ca, ca_key);
        let mint = |uri: &str, dns: bool| {
            let key = KeyPair::generate().expect("key");
            let mut p = CertificateParams::new(if dns {
                vec!["localhost".to_owned()]
            } else {
                vec![]
            })
            .expect("params");
            let mut sans = vec![SanType::URI(uri.try_into().expect("uri"))];
            if dns {
                sans.push(SanType::DnsName("localhost".try_into().expect("dns")));
            }
            p.subject_alt_names = sans;
            (
                p.signed_by(&key, &issuer).expect("signed").pem(),
                key.serialize_pem(),
            )
        };
        let (node_cert, node_key) = mint("spiffe://cluster/fabric/node-1", true);
        let (client_cert, client_key) = mint(client_uri, false);
        let write = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, body).expect("write pem");
            path
        };
        let files = super::TlsFiles {
            ca_path: write("ca.pem", &ca_pem),
            cert_path: write("node.pem", &node_cert),
            key_path: write("node.key", &node_key),
            crl_path: None,
        };
        (files, format!("{ca_pem}{client_cert}"), client_key)
    }

    /// Complete a TLS handshake in memory against `server`, presenting
    /// the client certificate in `ca_and_cert` (CA first) and `key`.
    async fn handshake(
        server: std::sync::Arc<rustls::ServerConfig>,
        ca_and_cert: &str,
        key: &str,
    ) -> bool {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
        let mut certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(ca_and_cert.as_bytes())
                .collect::<Result<_, _>>()
                .expect("certs");
        let ca = certs.remove(0);
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).expect("root");
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_client_auth_cert(
                certs,
                PrivateKeyDer::from_pem_slice(key.as_bytes()).expect("key"),
            )
            .expect("client config");
        let (c, s) = tokio::io::duplex(64 * 1024);
        let acceptor = tokio_rustls::TlsAcceptor::from(server);
        let connector = tokio_rustls::TlsConnector::from(std::sync::Arc::new(client));
        let name = ServerName::try_from("localhost").expect("name");
        let srv = tokio::spawn(async move { acceptor.accept(s).await.is_ok() });
        let cli = connector.connect(name, c).await;
        // TLS 1.3 reports a refused client certificate to the client only
        // on its first read, so the server's verdict is the one to trust.
        let server_ok = srv.await.expect("server task");
        drop(cli);
        server_ok
    }

    /// The fabric TCP-framed listener accepts a fabric-role client and
    /// refuses a tenant certificate from the same CA. Before 2026-12-19 it
    /// used the generic listener config and accepted both.
    #[tokio::test]
    async fn the_fabric_tcp_listener_refuses_a_tenant_certificate() {
        // nextest runs each test in its own process; nothing else installs
        // the provider here (production does in `main`).
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        for (uri, expect) in [
            ("spiffe://cluster/fabric/node-2", true),
            (
                "spiffe://cluster/org/00000000-0000-0000-0000-000000000001",
                false,
            ),
            // The shape real tenant certificates carry (`roles.rs`).
            (
                "spiffe://kiseki/tenant/00000000-0000-0000-0000-000000000001",
                false,
            ),
        ] {
            let dir = tempfile::tempdir_in(&base).expect("tempdir");
            let (files, client, key) = fabric_test_pki(dir.path(), uri);
            let server = super::fabric_listener_tls(Some(&files))
                .expect("config")
                .expect("tls");
            assert_eq!(handshake(server, &client, &key).await, expect, "{uri}");
        }
    }

    /// A TCP-framed fabric peer built the way the runtime builds it
    /// reaches a TLS fabric listener and gets an answer. Before
    /// 2026-12-19 the runtime built every such peer in plaintext, so on an
    /// mTLS cluster the default fabric reached no peer.
    #[tokio::test]
    async fn a_runtime_built_tls_fabric_peer_reaches_a_tls_listener() {
        use kiseki_chunk_cluster::FabricPeer as _;
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let base = std::env::var_os("TMPDIR").map_or_else(std::env::temp_dir, Into::into);
        let dir = tempfile::tempdir_in(&base).expect("tempdir");
        // The node's own certificate is the client certificate too, as in
        // production: one fabric identity per node.
        let (files, _, _) = fabric_test_pki(dir.path(), "spiffe://cluster/fabric/unused");
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
            .expect("free port");
        let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().expect("addr");
        let store = kiseki_chunk::store::ChunkStore::new();
        let local: std::sync::Arc<dyn kiseki_chunk::AsyncChunkOps> =
            std::sync::Arc::new(kiseki_chunk::SyncBridge::new(store));
        let handler = std::sync::Arc::new(kiseki_chunk_cluster::ClusterChunkServer::new(
            local, "default",
        ));
        let listener = kiseki_chunk_cluster::TcpFramedFabricListener::with_tls(
            addr,
            handler,
            super::fabric_listener_tls(Some(&files))
                .expect("config")
                .expect("tls"),
        );
        tokio::spawn(async move {
            let _ = listener.run().await;
        });
        let tls = super::fabric_peer_tls(Some(&files)).expect("client config");
        let peer = super::tcp_fabric_peer(
            "node-1".to_owned(),
            format!("localhost:{port}"),
            tls.as_ref(),
        )
        .expect("peer");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        // Each call is bounded: a peer dialling plaintext into the TLS
        // listener hangs rather than failing, because the client sets no
        // per-call timeout.
        let answer = loop {
            let call = peer.fragment_sets(kiseki_common::ids::ChunkId([9; 32]), 0);
            match tokio::time::timeout(std::time::Duration::from_secs(2), call).await {
                Ok(Ok(present)) => break present,
                outcome => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "no answer over TLS: {outcome:?}"
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        };
        assert!(answer.is_empty(), "an empty store holds no fragment");
    }

    /// GH #192 / PR #232: the gateway namespace registrar (a)
    /// registers a control-plane namespace into the gateway's
    /// composition store WITH the command's full creation-time
    /// fidelity (tier policy, size-band pools) so restart replay
    /// restores the creator's policy and writes stop failing with
    /// `NamespaceNotFound`, (b) is idempotent (keep-first: a live
    /// registration — possibly carrying post-create policy updates —
    /// is preserved), and (c) skips legacy non-UUID namespace ids
    /// like the admin handler does.
    #[tokio::test]
    async fn gateway_namespace_registrar_wires_full_fidelity_and_is_idempotent() {
        use crate::cluster_control::NamespaceRegistrar;

        let gw = std::sync::Arc::new(kiseki_gateway::InMemoryGateway::new(
            kiseki_composition::composition::CompositionStore::new(),
            kiseki_chunk::arc_async(kiseki_chunk::store::ChunkStore::new()),
            kiseki_crypto::keys::SystemMasterKey::new(
                [0xAB; 32],
                kiseki_common::tenancy::KeyEpoch(1),
            ),
        ));
        let registrar = super::GatewayNamespaceRegistrar {
            gw: std::sync::Arc::clone(&gw),
        };

        let tenant = kiseki_common::ids::OrgId(uuid::Uuid::from_u128(42));
        let ns_uuid = uuid::Uuid::from_u128(0x192);
        let ns_id = kiseki_common::ids::NamespaceId(ns_uuid);
        let fidelity = crate::cluster_control::NamespaceFidelity {
            tier_policy: vec![kiseki_composition::namespace::TierQuota {
                tier: "fast".to_owned(),
                quota_bytes: 2048,
            }],
            size_band_pools: kiseki_composition::namespace::NamespaceSizeBandPools {
                ec: Some("bulk".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };

        // Restart-shaped: the namespace exists in the control-plane
        // Raft but not in the (volatile) gateway registry.
        assert!(gw.compositions_handle().namespace(ns_id).is_none());
        registrar.register_namespace(&ns_uuid.to_string(), tenant, &fidelity);
        let ns = gw
            .compositions_handle()
            .namespace(ns_id)
            .expect("registrar registered the namespace");
        assert_eq!(ns.tenant_id, tenant);
        // PR #232: full fidelity from the command — restart replay no
        // longer re-registers with defaults.
        assert_eq!(ns.tier_policy, fidelity.tier_policy);
        assert_eq!(ns.size_band_pools, fidelity.size_band_pools);
        assert!(!ns.read_only);

        // Keep-first: install an updated registration (read_only
        // flipped as the post-create-update marker), re-run the
        // registrar, and assert the existing registration is
        // preserved.
        let mut updated = ns.clone();
        updated.read_only = true;
        gw.add_namespace_sync(updated);
        registrar.register_namespace(&ns_uuid.to_string(), tenant, &fidelity);
        assert!(
            gw.compositions_handle()
                .namespace(ns_id)
                .expect("still registered")
                .read_only,
            "re-registration must be a no-op on an existing namespace",
        );

        // Legacy non-UUID ids: skipped without panicking.
        registrar.register_namespace("not-a-uuid", tenant, &fidelity);
    }

    /// The canonical persistent store paths that the runtime
    /// constructs under `data_dir`. All but the chunk device are fjall
    /// databases (directories); all must be in distinct subdirectories
    /// under `data_dir`.
    ///
    /// Layout (from `runtime::run_main`):
    ///   raft/log/           — Raft log shard store (fjall, dir)
    ///   keys/epochs/        — Key manager epochs (fjall, dir)
    ///   chunks/meta/        — Chunk + fragment meta (fjall, dir; ADR-022 rev-4)
    ///   small/objects/      — Small object inline store (fjall, dir;
    ///                         ADR-022 rev-5 — `boot_paths.small_object`
    ///                         fallback when no ADR-049 pointer resolves)
    ///   metadata/views/     — Persistent `ViewStore` (fjall, dir;
    ///                         ADR-040 / ADR-022 rev-7)
    ///   tuning/             — ADR-025 tuning params (fjall, dir;
    ///                         ADR-022 rev-7)
    ///   chunks/data.dev     — Raw block device for chunk ciphertext
    ///
    /// This list is a restatement of `run_main`, not a reference to it,
    /// so it drifts silently. It said `small/objects.redb` until
    /// ADR-022 rev-7 — a path rev-5 had already changed.
    fn canonical_store_paths(data_dir: &std::path::Path) -> [PathBuf; 7] {
        [
            data_dir.join("raft").join("log"),
            data_dir.join("keys").join("epochs"),
            data_dir.join("chunks").join("meta"),
            data_dir.join("small").join("objects"),
            data_dir.join("metadata").join("views"),
            data_dir.join("tuning"),
            data_dir.join("chunks").join("data.dev"),
        ]
    }

    #[test]
    fn store_layout_paths_are_distinct_and_under_data_dir() {
        let data_dir =
            std::env::temp_dir().join(format!("kiseki-store-layout-test-{}", std::process::id()));
        std::fs::create_dir_all(&data_dir).unwrap();

        let paths = canonical_store_paths(&data_dir);

        // All paths must be distinct.
        let unique: HashSet<&PathBuf> = paths.iter().collect();
        assert_eq!(
            unique.len(),
            paths.len(),
            "all store paths must be distinct: {paths:?}"
        );

        // Each path must be under data_dir.
        for path in &paths {
            assert!(
                path.starts_with(&data_dir),
                "store path {path:?} must be under data_dir {data_dir:?}"
            );
        }

        // Every fjall database is a directory with no extension —
        // ADR-022 rev-7 removed the last `.redb` path. Only the chunk
        // device file carries an extension (`.dev`).
        let (fjall_paths, device_path) = paths.split_at(paths.len() - 1);
        for fjall_path in fjall_paths {
            assert!(
                fjall_path.extension().is_none(),
                "fjall database path must have no extension: {fjall_path:?}"
            );
        }
        assert_eq!(
            device_path[0].extension().and_then(|e| e.to_str()),
            Some("dev"),
            "chunk device path must have .dev extension: {device_path:?}"
        );

        // Subdirectories must collapse to {raft, keys, chunks, small,
        // metadata, tuning} — chunks/meta + chunks/data.dev share the
        // same first component.
        let subdirs: HashSet<_> = paths
            .iter()
            .filter_map(|p| {
                p.strip_prefix(&data_dir)
                    .ok()
                    .and_then(|rel| rel.components().next())
                    .map(|c| c.as_os_str().to_owned())
            })
            .collect();
        assert_eq!(
            subdirs.len(),
            6,
            "stores collapse to 6 distinct first-level subdirs \
             (chunks/meta + chunks/data.dev share `chunks`): {subdirs:?}"
        );

        // Cleanup.
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    /// Phase 16 e2e fix: fabric peer addresses must point at the
    /// data-path port (where `ClusterChunkService` listens), not the
    /// Raft port. Pre-fix: `PutFragment` fan-out hit the Raft gRPC
    /// server, returned an unimplemented error, and quorum collapsed
    /// to leader-only.
    #[test]
    fn fabric_addr_remaps_raft_port_to_data_port() {
        assert_eq!(
            super::fabric_addr_from_raft_peer("kiseki-node2:9300", 9100),
            "kiseki-node2:9100",
        );
        assert_eq!(
            super::fabric_addr_from_raft_peer("10.0.0.5:9300", 9100),
            "10.0.0.5:9100",
        );
    }

    /// IPv6 host literals are bracketed. `rsplit_once(':')` keeps the
    /// brackets on the host side, which is the form `tonic::Uri` parses.
    #[test]
    fn fabric_addr_preserves_ipv6_brackets() {
        assert_eq!(
            super::fabric_addr_from_raft_peer("[2001:db8::1]:9300", 9100),
            "[2001:db8::1]:9100",
        );
    }

    /// Defensive — if the caller passed a port-less string we return
    /// it verbatim so the existing log-and-skip branch in `run_main`
    /// fires on the resulting connect error rather than silently
    /// fabricating an address.
    #[test]
    fn fabric_addr_passes_through_when_port_missing() {
        assert_eq!(
            super::fabric_addr_from_raft_peer("kiseki-node2", 9100),
            "kiseki-node2",
        );
    }

    // ---------------------------------------------------------------------
    // compute_storage_ds_addrs — what the MDS will hand out via
    // GETDEVICEINFO. Wrong answers here send pNFS clients to the wrong
    // host:port and every read fails with `Connection refused`.
    // ---------------------------------------------------------------------

    /// `KISEKI_DS_PEERS` wins outright — it's the only mode that can
    /// represent localhost-multi-node where every peer has a distinct
    /// ephemeral DS port.
    /// #103: `KISEKI_PEER_DATA_ADDRS` parses to per-node native-data
    /// endpoints; malformed entries are skipped; absent → empty (caller
    /// falls back to uniform-port derivation).
    #[test]
    fn parse_peer_data_addrs_explicit_and_malformed() {
        assert_eq!(
            super::parse_peer_data_addrs(None),
            [] as [(u64, std::string::String); 0]
        );
        assert_eq!(
            super::parse_peer_data_addrs(Some("")),
            [] as [(u64, std::string::String); 0]
        );
        let got = super::parse_peer_data_addrs(Some(
            "1=127.0.0.1:41001, 2=127.0.0.1:41002 ,bad,3=,=127.0.0.1:9,4=127.0.0.1:41004",
        ));
        assert_eq!(
            got,
            vec![
                (1, "127.0.0.1:41001".to_string()),
                (2, "127.0.0.1:41002".to_string()),
                (4, "127.0.0.1:41004".to_string()),
            ],
            "explicit entries parsed; `bad` (no =), `3=` (empty addr), `=…` (empty id) skipped"
        );
    }

    #[test]
    fn ds_peers_take_priority() {
        let ds_peers = vec![
            (1, "127.0.0.1:40001".to_string()),
            (2, "127.0.0.1:40002".to_string()),
        ];
        let raft_peers = vec![(1, "127.0.0.1:9301".to_string())];
        let local: std::net::SocketAddr = "127.0.0.1:9999".parse().unwrap();
        let got = super::compute_storage_ds_addrs(&ds_peers, &raft_peers, Some(local));
        assert_eq!(got, vec!["127.0.0.1:40001", "127.0.0.1:40002"]);
    }

    /// No `ds_peers` but `raft_peers` present → host-substitute each
    /// peer with the local DS port. The container/hostnamed deployment.
    #[test]
    fn raft_peers_substitute_local_ds_port() {
        let raft_peers = vec![
            (1, "kiseki-node1:9300".to_string()),
            (2, "kiseki-node2:9300".to_string()),
        ];
        let local: std::net::SocketAddr = "127.0.0.1:2052".parse().unwrap();
        let got = super::compute_storage_ds_addrs(&[], &raft_peers, Some(local));
        assert_eq!(got, vec!["kiseki-node1:2052", "kiseki-node2:2052"]);
    }

    /// Single-node with no peers but a configured `ds_addr` MUST
    /// advertise that address. Regression: pre-fix this returned an
    /// empty Vec, `MdsLayoutManager` defaulted to `127.0.0.1:2052`, and
    /// every pNFS read failed with `Connection refused` whenever the
    /// real DS bound to a different port (e.g. ephemeral in tests).
    #[test]
    fn single_node_advertises_local_ds() {
        let local: std::net::SocketAddr = "127.0.0.1:40577".parse().unwrap();
        let got = super::compute_storage_ds_addrs(&[], &[], Some(local));
        assert_eq!(got, vec!["127.0.0.1:40577"]);
    }

    /// Single-node with the canonical port still advertises it — the
    /// fix doesn't special-case 2052.
    #[test]
    fn single_node_default_port_still_advertised() {
        let local: std::net::SocketAddr = "127.0.0.1:2052".parse().unwrap();
        let got = super::compute_storage_ds_addrs(&[], &[], Some(local));
        assert_eq!(got, vec!["127.0.0.1:2052"]);
    }

    /// No peers and no `ds_addr` → empty Vec. The caller upstack
    /// (`MdsLayoutManager`) makes its own decision; we don't fabricate.
    #[test]
    fn no_peers_no_local_addr_returns_empty() {
        let got = super::compute_storage_ds_addrs(&[], &[], None);
        assert_eq!(got, [] as [std::string::String; 0]);
    }

    // === ADR-008 rev 2 / ADR-014 — S3 307 peer map for `runtime` ===

    /// Each `raft_peers` entry's host gets the local S3 port
    /// substituted. The 307 `Location:` header in `s3_server` uses
    /// this map to look up the leader hint by `NodeId`.
    #[test]
    fn s3_peer_addrs_substitutes_local_s3_port() {
        let raft_peers = vec![
            (1, "kiseki-node1:9300".to_string()),
            (2, "kiseki-node2:9300".to_string()),
            (3, "kiseki-node3:9300".to_string()),
        ];
        let local_s3: std::net::SocketAddr = "0.0.0.0:9000".parse().unwrap();
        let got = super::compute_s3_peer_addrs(&raft_peers, local_s3);
        assert_eq!(got.len(), 3);
        assert_eq!(got.get(&1).map(String::as_str), Some("kiseki-node1:9000"));
        assert_eq!(got.get(&2).map(String::as_str), Some("kiseki-node2:9000"));
        assert_eq!(got.get(&3).map(String::as_str), Some("kiseki-node3:9000"));
    }

    /// Single-node / empty `raft_peers` → empty peer map. The 307
    /// helper in `s3_server` falls back to 503 + `Retry-After` in
    /// that case (no peer to redirect to).
    #[test]
    fn s3_peer_addrs_empty_raft_peers_returns_empty_map() {
        let local_s3: std::net::SocketAddr = "0.0.0.0:9000".parse().unwrap();
        let got = super::compute_s3_peer_addrs(&[], local_s3);
        assert!(got.is_empty());
    }

    /// Raft peer entry that has no port colon still parses cleanly:
    /// the whole string is treated as the host. Defensive against
    /// misconfigured peer lists (the 307 path's peer-map lookup
    /// works against any string; bad host → DNS / connect failure
    /// at the client, not a panic on the server).
    #[test]
    fn s3_peer_addrs_handles_hostonly_entry() {
        let raft_peers = vec![(1, "kiseki-node1".to_string())];
        let local_s3: std::net::SocketAddr = "0.0.0.0:9000".parse().unwrap();
        let got = super::compute_s3_peer_addrs(&raft_peers, local_s3);
        assert_eq!(got.get(&1).map(String::as_str), Some("kiseki-node1:9000"));
    }

    #[cfg(test)]
    mod advisory_tenant_tests {
        use crate::runtime::advisory_caller_tenant;

        fn cert(ou: Option<&str>, san: Option<&str>) -> Vec<u8> {
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "caller");
            if let Some(ou) = ou {
                params
                    .distinguished_name
                    .push(rcgen::DnType::OrganizationalUnitName, ou);
            }
            if let Some(san) = san {
                params.subject_alt_names = vec![rcgen::SanType::URI(
                    rcgen::string::Ia5String::try_from(san).unwrap(),
                )];
            }
            let key = rcgen::KeyPair::generate().unwrap();
            params.self_signed(&key).unwrap().der().to_vec()
        }

        /// I-WA8: a workload's lifecycle records go to the tenant its
        /// certificate names; a certificate naming none is refused.
        #[test]
        fn an_advisory_caller_is_the_tenant_its_workload_certificate_names() {
            let org = uuid::Uuid::from_u128(7);
            let san = format!("spiffe://kiseki/tenant/{org}");
            assert_eq!(
                advisory_caller_tenant(Some(&cert(None, Some(&san)))).expect("tenant"),
                kiseki_common::ids::OrgId(org)
            );
            for refused in [cert(Some("admin"), None), cert(None, None)] {
                assert_eq!(
                    advisory_caller_tenant(Some(&refused))
                        .expect_err("no tenant")
                        .code(),
                    tonic::Code::PermissionDenied
                );
            }
            assert!(advisory_caller_tenant(None).is_err());
        }

        /// ADR-021 §12: a stream ends with the certificate that opened it.
        #[test]
        fn an_advisory_caller_is_one_until_its_certificate_ends() {
            let org = uuid::Uuid::from_u128(7);
            let key = rcgen::KeyPair::generate().unwrap();
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            let san = format!("spiffe://kiseki/tenant/{org}").try_into().unwrap();
            params.subject_alt_names = vec![rcgen::SanType::URI(san)];
            params.not_after = rcgen::date_time_ymd(2031, 2, 3);
            let der = params.self_signed(&key).unwrap().der().to_vec();
            let caller = crate::runtime::advisory_caller(&der).expect("a tenant");
            assert_eq!(caller.tenant, Some(kiseki_common::ids::OrgId(org)));
            assert_eq!(caller.until_ms, Some(1_927_843_200_000));
            assert!(crate::runtime::advisory_caller(&cert(None, None)).is_none());
        }
    }

    /// I-NG7: a file of the audit spool goes when its segment is on every node's disk, and
    /// the segment is a chunk or a small object, with a place in the log.
    #[test]
    fn a_segment_is_waited_for_as_long_as_the_slowest_flush() {
        use std::time::Duration;
        for slow in ["CHUNK", "SMALL_OBJECT", "INTENT"] {
            let slow = format!("KISEKI_{slow}_FLUSH_INTERVAL_MS");
            let interval =
                |setting: &str| Duration::from_millis(if setting == slow { 900 } else { 100 });
            assert_eq!(
                super::slowest_flush(interval),
                Duration::from_millis(900),
                "{slow}"
            );
        }
    }

    /// The timer's `interval` panics for zero, and the server ends with it.
    #[test]
    fn no_flush_interval_is_zero() {
        let ms = |set| super::flush_interval_of(set).as_millis();
        assert_eq!((ms(None), ms(Some("7")), ms(Some("often"))), (100, 7, 100));
        assert_eq!(ms(Some("0")), 1);
    }
}
