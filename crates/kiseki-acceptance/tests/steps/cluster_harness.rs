#![allow(clippy::unwrap_used, clippy::expect_used)]
//! 3-node cluster harness — process-level singleton.
//!
//! Spawns three `kiseki-server` children once per test binary lifetime
//! and reuses them across every `@multi-node` scenario. Per-scenario
//! isolation comes from unique S3 bucket names (`bdd-{uuid}`), not from
//! restarting the cluster — startup costs ~5-15s and dwarfs scenario
//! work.
//!
//! Destructive scenarios (kill leader / restart node) take the inner
//! `Mutex` and respawn individual children; the cluster envelope (peer
//! list, ports, data dirs) survives so the next scenario inherits a
//! healed cluster.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// Harness-only key in a spawn's extra env: capture that spawn's output to
/// the named file (S3b review F4). The harness never passes it to the node.
const HARNESS_CAPTURE_ENV: &str = "KISEKI_HARNESS_CAPTURE_TO";

/// Where `restart_node_with_profile` writes the restarted node's output.
pub fn profile_restart_log(data_dir: &std::path::Path) -> std::path::PathBuf {
    data_dir.join("profile-restart.log")
}
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, OnceCell};

use super::harness::{PortReservation, ServerPorts};
use super::keyserver_fixture::KeyserverFixture;

/// 3-node cluster — Replication-3 (`defaults_for(3..=5)` selects this);
/// matches docker-compose.3node.yml.
const NODE_COUNT_3: u64 = 3;

/// 6-node cluster — EC 4+2 (`defaults_for(>=6)` selects this);
/// matches the GCP `default` perf profile and exercises the
/// production-scale code path that 3-node tests don't reach.
const NODE_COUNT_6: u64 = 6;

/// 20-node cluster — same EC 4+2 strategy as 6-node but with
/// non-degenerate placement (`pick_placement` chooses 6 of 20 by
/// rendezvous hash, so each chunk lands on a different subset). The
/// 6-node case is a degenerate special case where placement is
/// always the full set; 20-node exercises the real placement-routing
/// code path. Catches scaling bugs the 6-node test can't.
const NODE_COUNT_20: u64 = 20;

/// 7-node cluster — EC 4+2 over 7 nodes, so each chunk leaves one node
/// free. A drain needs that free node: I-N4 refuses draining a 6-node
/// EC 4+2 cluster, since the 5 left cannot hold 6 fragments (D28k).
const NODE_COUNT_7: u64 = 7;

/// One running `kiseki-server` instance plus its S3 client.
pub struct NodeHandle {
    pub node_id: u64,
    pub ports: ServerPorts,
    /// Tempdir for `KISEKI_DATA_DIR` — preserved across kill/restart so
    /// recovery from on-disk Raft log can be exercised.
    pub data_dir: tempfile::TempDir,
    pub process: Child,
    pub s3_base: String,
    pub http: reqwest::Client,
}

impl NodeHandle {
    pub fn s3_client(&self) -> kiseki_client::remote_http::RemoteHttpGateway {
        kiseki_client::remote_http::RemoteHttpGateway::new(&self.s3_base)
    }

    /// Admin endpoint URL — `/cluster/info`, `/health`, etc.
    pub fn admin_url(&self, path: &str) -> String {
        format!(
            "http://127.0.0.1:{}/{}",
            self.ports.metrics,
            path.trim_start_matches('/'),
        )
    }
}

impl NodeHandle {
    /// Whether the process has exited, without reaping it: its `/proc`
    /// entry is gone or a zombie.
    pub fn has_exited(&self) -> bool {
        match std::fs::read_to_string(format!("/proc/{}/stat", self.process.id())) {
            Err(_) => true,
            // "pid (comm) S ..." — the state follows the last ')'.
            Ok(stat) => stat
                .rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                .is_some_and(|state| state == "Z" || state == "X"),
        }
    }
}

impl Drop for NodeHandle {
    fn drop(&mut self) {
        // A node that already exited (an evicted one, ADR-035) is reaped;
        // signalling its pid could reach an unrelated process.
        if matches!(self.process.try_wait(), Ok(Some(_))) {
            return;
        }
        // SIGTERM first so libc flushes stdio buffers — without this,
        // any tracing/log output buffered in the child is lost on
        // SIGKILL, which makes post-mortem debugging impossible when
        // the child only logs at info/warn level.
        #[cfg(target_os = "linux")]
        unsafe {
            if let Ok(pid) = i32::try_from(self.process.id()) {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        // Brief grace window for graceful shutdown.
        for _ in 0..20 {
            if matches!(self.process.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

pub struct ClusterHarness {
    nodes: BTreeMap<u64, NodeHandle>,
    /// Same value passed to every node — keeps respawns aligned.
    raft_peers_env: String,
    /// Fabric (chunk-fetch) peer override. Required for localhost
    /// multi-node because each child binds a distinct data-path port —
    /// the default fabric derivation in `kiseki-server` assumes a
    /// shared data port (containerized deployments) and can't reach
    /// the right peer otherwise.
    fabric_peers_env: String,
    /// pNFS DS peer override. Same shape + reasoning as
    /// `fabric_peers_env` — every harnessed node binds a distinct
    /// ephemeral DS port so the runtime's host-substitution
    /// fallback (which assumes a shared DS port) can't produce
    /// correct uaddrs. Without this, LAYOUTGET would hand the
    /// kernel pNFS client a list of identical addrs that all
    /// resolve to one node.
    ds_peers_env: String,
    /// Path to the `kiseki-server` binary — resolved once.
    binary: PathBuf,
    /// Optional mTLS material. When `Some`, each spawned child gets
    /// `KISEKI_CA_PATH` / `KISEKI_CERT_PATH` / `KISEKI_KEY_PATH` set
    /// to per-node paths so the data-path gRPC server uses TLS and
    /// the SAN-role interceptor is wired. The harness keeps the
    /// `MtlsCerts` (and its `TempDir`) alive for the cluster's
    /// lifetime so the cert files survive every spawn / restart.
    mtls_certs: Option<Arc<crate::steps::mtls_certs::MtlsCerts>>,
    /// Optional chunk-store device-size cap (`KISEKI_CHUNK_DEVICE_BYTES`),
    /// re-applied on restart. `Some` only for the GH #115 ENOSPC cluster.
    chunk_device_bytes: Option<u64>,
    /// Extra environment for every spawned node, re-applied on restart.
    /// Empty except for clusters that need a non-default server knob.
    extra_env: Vec<(String, String)>,
    /// Phase 24, `I-K2`: when `Some`, every inter-node hop (Raft and
    /// fabric/data) goes through this recording forwarder.
    wire_tap: Option<Arc<WireTap>>,
    /// GH #109: the cluster's keyserver. Every node fetches the system
    /// master key from it with its own `fabric` certificate.
    keyserver: Arc<KeyserverFixture>,
}

impl Drop for ClusterHarness {
    /// Up to a second for each node, and all scenarios share one task: so it is
    /// done beside them, and the keyserver goes last.
    fn drop(&mut self) {
        let nodes = std::mem::take(&mut self.nodes);
        let keyserver = Arc::clone(&self.keyserver);
        std::thread::spawn(move || {
            let ends = nodes
                .into_values()
                .map(|node| std::thread::spawn(move || drop(node)));
            for end in ends.collect::<Vec<_>>() {
                let _ = end.join();
            }
            drop(keyserver);
        });
    }
}

/// Phase 24, `I-K2`: a recording TCP forwarder on the inter-node hops.
///
/// Peers are told to dial the tap's ports (`KISEKI_RAFT_PEERS`,
/// `KISEKI_FABRIC_PEERS`, `KISEKI_PEER_DATA_ADDRS`); each node still binds
/// its real ports, and the tap forwards both directions while scanning for
/// `marker`. Only meaningful on a plaintext-transport cluster: under mTLS
/// the tap would see TLS records, and a plaintext payload could not show.
pub struct WireTap {
    marker: Vec<u8>,
    bytes: std::sync::atomic::AtomicU64,
    hit: std::sync::atomic::AtomicBool,
}

impl WireTap {
    #[must_use]
    pub fn new(marker: &[u8]) -> Arc<Self> {
        Arc::new(Self {
            marker: marker.to_vec(),
            bytes: std::sync::atomic::AtomicU64::new(0),
            hit: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Bytes forwarded so far, both directions, all hops.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether any forwarded byte stream contained the marker.
    #[must_use]
    pub fn marker_seen(&self) -> bool {
        self.hit.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Listen on a fresh port and forward every connection to
    /// `127.0.0.1:upstream`. Returns the listening port.
    async fn forward(self: &Arc<Self>, upstream: u16) -> std::io::Result<u16> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let tap = Arc::clone(self);
        tokio::spawn(async move {
            while let Ok((down, _)) = listener.accept().await {
                let tap = Arc::clone(&tap);
                tokio::spawn(async move {
                    let Ok(up) = tokio::net::TcpStream::connect(("127.0.0.1", upstream)).await
                    else {
                        return;
                    };
                    let _ = down.set_nodelay(true);
                    let _ = up.set_nodelay(true);
                    let (dr, dw) = down.into_split();
                    let (ur, uw) = up.into_split();
                    let a = tokio::spawn(Self::pump(Arc::clone(&tap), dr, uw));
                    let b = tokio::spawn(Self::pump(tap, ur, dw));
                    let _ = tokio::join!(a, b);
                });
            }
        });
        Ok(port)
    }

    async fn pump(
        tap: Arc<Self>,
        mut r: tokio::net::tcp::OwnedReadHalf,
        mut w: tokio::net::tcp::OwnedWriteHalf,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut buf = vec![0u8; 64 * 1024];
        let mut carry: Vec<u8> = Vec::new();
        let keep = tap.marker.len().saturating_sub(1);
        loop {
            let n = match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            tap.bytes
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
            carry.extend_from_slice(&buf[..n]);
            if !tap.marker.is_empty()
                && carry
                    .windows(tap.marker.len())
                    .any(|win| win == tap.marker.as_slice())
            {
                tap.hit.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            if carry.len() > keep {
                carry.drain(..carry.len() - keep);
            }
            if w.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
        let _ = w.shutdown().await;
    }
}

impl ClusterHarness {
    /// Spawn `node_count` kiseki-server children. Node 1 bootstraps the
    /// Raft group; 2..N join. Returns once every node reports the
    /// same non-zero `leader_id` (30s deadline) — i.e. an election
    /// has converged.
    pub async fn start(node_count: u64) -> Result<Self, String> {
        Self::start_inner(node_count, None, None, None, Vec::new()).await
    }

    /// Variant whose inter-node hops all pass through a recording
    /// [`WireTap`] (Phase 24, `I-K2`).
    pub async fn start_tapped(node_count: u64, tap: Arc<WireTap>) -> Result<Self, String> {
        Self::start_inner(node_count, None, None, Some(tap), Vec::new()).await
    }

    /// The cluster's wire tap, if it was started with one.
    #[must_use]
    pub fn wire_tap(&self) -> Option<&WireTap> {
        self.wire_tap.as_deref()
    }

    /// Variant that caps each node's chunk-store device size
    /// (`KISEKI_CHUNK_DEVICE_BYTES`) so a test can fill it quickly and
    /// exercise the real out-of-space path (GH #115 → clean 507).
    pub async fn start_with_device_cap(
        node_count: u64,
        chunk_device_bytes: u64,
    ) -> Result<Self, String> {
        Self::start_inner(node_count, None, Some(chunk_device_bytes), None, Vec::new()).await
    }

    /// Variant that sets extra server environment on every node, e.g.
    /// an operator opt-in that the shared default cluster must not have.
    pub async fn start_with_env(
        node_count: u64,
        extra_env: Vec<(String, String)>,
    ) -> Result<Self, String> {
        Self::start_inner(node_count, None, None, None, extra_env).await
    }

    /// Variant that wires mTLS for the data-path / fabric layer.
    /// Generates a CA + per-node fabric certs (with
    /// `spiffe://cluster/fabric/127.0.0.{id}` SAN URIs) + a tenant cert
    /// (with `spiffe://cluster/org/...` SAN URI). Used by the
    /// "Tenant cert presented to fabric port is rejected" scenario.
    pub async fn start_mtls(node_count: u64) -> Result<Self, String> {
        let node_ids: Vec<u64> = (1..=node_count).collect();
        let certs = Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&node_ids));
        Self::start_inner(node_count, Some(certs), None, None, Vec::new()).await
    }

    /// As [`Self::start_mtls`], with certificates the caller generated
    /// (so it can mint client certs and a CRL before boot) and extra
    /// environment for every node (GH #339).
    pub async fn start_mtls_with(
        node_count: u64,
        certs: Arc<crate::steps::mtls_certs::MtlsCerts>,
        extra_env: Vec<(String, String)>,
    ) -> Result<Self, String> {
        Self::start_inner(node_count, Some(certs), None, None, extra_env).await
    }

    /// Take back what a scenario can hold up or refuse on a node.
    pub async fn lift_holds(&self) {
        let holds = [
            "fabric/slow-ms",
            "fabric/deny-incoming",
            "intent/deny-incoming",
            "hydrator/pause",
            "incorporate/pause",
        ];
        for node in self.nodes() {
            for hold in holds {
                // A node that the scenario stopped does not answer, and
                // starts without any.
                let url = node.admin_url(&format!("admin/test/{hold}/0"));
                let lift = node.http.post(&url).timeout(Duration::from_secs(5));
                let _ = lift.send().await;
            }
        }
    }

    /// The host node `id`'s Raft listener is bound to.
    #[must_use]
    pub fn raft_host(&self, id: u64) -> String {
        own_raft_host(&self.raft_peers_env, id)
    }

    /// Borrow the harness's mTLS certs (if any). The negative
    /// "tenant cert rejected" step uses this to construct a tonic
    /// Channel signed with the TENANT cert.
    #[must_use]
    pub fn mtls_certs(&self) -> Option<&crate::steps::mtls_certs::MtlsCerts> {
        self.mtls_certs.as_deref()
    }

    async fn start_inner(
        node_count: u64,
        mtls_certs: Option<Arc<crate::steps::mtls_certs::MtlsCerts>>,
        chunk_device_bytes: Option<u64>,
        wire_tap: Option<Arc<WireTap>>,
        extra_env: Vec<(String, String)>,
    ) -> Result<Self, String> {
        let binary = find_server_binary()?;
        // ADR-059 D8: nobody can show on a cluster without TLS that they are a tenant's
        // admin, so nobody could let anybody make a bucket there, but under `dev`.
        let profile = if mtls_certs.is_some() { "test" } else { "dev" };
        let keyserver = KeyserverFixture::start_for(profile, mtls_certs.as_deref()).await?;
        let keyserver = Arc::new(keyserver);

        // Reserve all ports up-front and HOLD the listeners for every
        // node. KISEKI_RAFT_PEERS / KISEKI_FABRIC_PEERS are the same
        // env vars on every child, so peers must be known before we
        // spawn any of them. Reservations are released one-at-a-time
        // immediately before each child spawn — without this, the
        // kernel recycles a freshly-released ephemeral port to a
        // later allocation and the unlucky child dies on bind.
        // Surfaced when scaling 3 → 6 nodes.
        let mut reservations: BTreeMap<u64, PortReservation> = BTreeMap::new();
        for id in 1..=node_count {
            reservations.insert(id, PortReservation::allocate());
        }

        // Peer addresses: the nodes' own ports, or the wire tap's
        // forwarders in front of them (Phase 24, I-K2).
        let mut raft_peer_ports: BTreeMap<u64, u16> = BTreeMap::new();
        let mut data_peer_ports: BTreeMap<u64, u16> = BTreeMap::new();
        for (id, r) in &reservations {
            let p = r.ports();
            let (raft, data) = match wire_tap.as_ref() {
                Some(tap) => (
                    tap.forward(p.raft)
                        .await
                        .map_err(|e| format!("wire tap for node-{id} raft: {e}"))?,
                    tap.forward(p.grpc_data)
                        .await
                        .map_err(|e| format!("wire tap for node-{id} data: {e}"))?,
                ),
                None => (p.raft, p.grpc_data),
            };
            raft_peer_ports.insert(*id, raft);
            data_peer_ports.insert(*id, data);
        }
        // An mTLS cluster without a wire tap gives each node its own
        // loopback address for Raft, and its certificate names that address
        // (`mtls_certs.rs`). With every voter at 127.0.0.1 no certificate
        // could bind to one voter (`fabric_binding`), so the leader refused
        // every forwarded audit record on mTLS clusters (2026-12-21). The
        // tap's forwarders listen on 127.0.0.1, so a tapped cluster keeps it.
        let distinct_hosts = mtls_certs.is_some() && wire_tap.is_none();
        let raft_peers_env = raft_peer_ports
            .iter()
            .map(|(id, port)| format!("{id}={}:{port}", raft_host(*id, distinct_hosts)))
            .collect::<Vec<_>>()
            .join(",");
        let fabric_peers_env = data_peer_ports
            .iter()
            .map(|(id, port)| format!("{id}=127.0.0.1:{port}"))
            .collect::<Vec<_>>()
            .join(",");
        // D38b S1: with per-node management listeners, every node learns
        // the others' (KISEKI_MGMT_PEERS) for admin forwarding.
        let mut extra_env = extra_env;
        extra_env.push(("KISEKI_PROFILE".to_owned(), profile.to_owned()));
        if extra_env
            .iter()
            .any(|(k, v)| k == "KISEKI_MGMT_ADDR" && v == "per-node")
        {
            let mgmt_peers = reservations
                .iter()
                .map(|(id, r)| format!("{id}=127.0.0.1:{}", r.ports().grpc_mgmt))
                .collect::<Vec<_>>()
                .join(",");
            extra_env.push(("KISEKI_MGMT_PEERS".to_owned(), mgmt_peers));
        }
        let ds_peers_env = reservations
            .iter()
            .map(|(id, r)| format!("{id}=127.0.0.1:{}", r.ports().ds_tcp))
            .collect::<Vec<_>>()
            .join(",");

        // Write a port map for out-of-band probing. With
        // KISEKI_HARNESS_LOG_DIR set, an external process (curl, ss,
        // python) can read this and probe each node's /metrics + S3
        // ports while the test is running.
        if let Ok(dir) = std::env::var("KISEKI_HARNESS_LOG_DIR") {
            let _ = std::fs::create_dir_all(&dir);
            let lines: Vec<String> = reservations
                .iter()
                .map(|(id, r)| {
                    let p = r.ports();
                    format!(
                        "node-{id} grpc_data={} grpc_advisory={} s3={} nfs={} metrics={} raft={} ds={}",
                        p.grpc_data, p.grpc_advisory, p.s3_http, p.nfs_tcp, p.metrics, p.raft, p.ds_tcp,
                    )
                })
                .collect();
            let _ = std::fs::write(format!("{dir}/ports.txt"), lines.join("\n") + "\n");
        }

        // Spawn node 1 first (bootstrap). Wait for its bootstrap shard
        // to come up before starting 2..N — followers that race past
        // the leader's `initialize` call get stuck waiting for a vote.
        let mut nodes = BTreeMap::new();
        let ports1 = reservations
            .remove(&1)
            .expect("node 1 reservation")
            .release();
        let mut n1 = spawn_node(
            &binary,
            1,
            &ports1,
            &raft_peers_env,
            &fabric_peers_env,
            &ds_peers_env,
            true,
            mtls_certs.as_deref(),
            chunk_device_bytes,
            &extra_env,
            &keyserver,
        )?;
        wait_for_admin(&mut n1, admin_ready_timeout()).await?;
        nodes.insert(1, n1);

        for id in 2..=node_count {
            let ports = reservations
                .remove(&id)
                .expect("node reservation")
                .release();
            let mut node = spawn_node(
                &binary,
                id,
                &ports,
                &raft_peers_env,
                &fabric_peers_env,
                &ds_peers_env,
                false,
                mtls_certs.as_deref(),
                chunk_device_bytes,
                &extra_env,
                &keyserver,
            )?;
            wait_for_admin(&mut node, admin_ready_timeout()).await?;
            nodes.insert(id, node);
        }

        let mut cluster = Self {
            nodes,
            raft_peers_env,
            fabric_peers_env,
            ds_peers_env,
            binary,
            mtls_certs,
            chunk_device_bytes,
            extra_env,
            wire_tap,
            keyserver,
        };
        cluster
            .wait_for_quorum(Duration::from_secs(30))
            .await
            .map_err(|e| format!("cluster never elected a leader: {e}"))?;
        cluster
            .wait_for_data_path(Duration::from_secs(30))
            .await
            .map_err(|e| format!("cluster data path never came up: {e}"))?;
        Ok(cluster)
    }

    /// Wait until every node's data-path gRPC port accepts a TCP
    /// connection.
    ///
    /// Without this a cluster could be "ready" with its data path
    /// still unbound. `wait_for_admin` gates on the metrics/admin HTTP
    /// port, which the server binds early
    /// (`kiseki-server/src/runtime.rs:2729`), and `wait_for_quorum`
    /// scrapes that same endpoint. Neither says anything about
    /// `KISEKI_DATA_ADDR`, which tonic binds **last** — the
    /// `router.serve_with_shutdown(cfg.data_addr, …)` at the very end
    /// of `run_main` (`runtime.rs:3696`), after chunk-store
    /// construction, the composition boot drain and every service
    /// registration.
    ///
    /// The gap is a per-cluster-start race, and the harness is a lazy
    /// process-level singleton, so it only ever hit the **first**
    /// scenario whose Background dials that port
    /// (`native-gateway.feature:20` →
    /// `native_gateway.rs:given_native_client_configured`, a single
    /// `Endpoint::connect()` with no retry). Observed as a 1-in-29
    /// `connect: transport error` on the same scenario every time,
    /// in a Tier 1 `@smoke` step — i.e. merge-blocking in `ci.yml`.
    ///
    /// A TCP accept is the right signal: tonic binds and serves in one
    /// step, so a socket that accepts has the services behind it.
    async fn wait_for_data_path(&self, deadline: Duration) -> Result<(), String> {
        let stop = Instant::now() + deadline;
        for node in self.nodes.values() {
            let addr = format!("127.0.0.1:{}", node.ports.grpc_data);
            loop {
                if tokio::net::TcpStream::connect(&addr).await.is_ok() {
                    break;
                }
                if Instant::now() >= stop {
                    return Err(format!(
                        "node-{} data-path port {addr} never accepted a connection \
                         within {deadline:?}{}",
                        node.node_id,
                        log_hint(node),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        Ok(())
    }

    /// Borrow a node by id (panics if unknown — scenarios pass ids 1..=3).
    /// The keyserver every node of this cluster fetches its system master
    /// keys from (GH #109, #358).
    pub fn keyserver(&self) -> &KeyserverFixture {
        &self.keyserver
    }

    pub fn node(&self, id: u64) -> &NodeHandle {
        self.nodes
            .get(&id)
            .unwrap_or_else(|| panic!("unknown node {id} (have {:?})", self.nodes.keys()))
    }

    /// Nodes whose process is still running. An evicted node exits
    /// (ADR-035), so cluster-wide reads skip it.
    pub fn running_nodes(&self) -> impl Iterator<Item = &NodeHandle> {
        self.nodes.values().filter(|n| !n.has_exited())
    }

    /// Borrow a node mutably, to check whether its process has exited.
    pub fn node_mut(&mut self, id: u64) -> &mut NodeHandle {
        let known: Vec<u64> = self.nodes.keys().copied().collect();
        self.nodes
            .get_mut(&id)
            .unwrap_or_else(|| panic!("unknown node {id} (have {known:?})"))
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeHandle> {
        self.nodes.values()
    }

    /// Read `leader_id` from node 1's `/cluster/info`. Returns `None`
    /// while an election is in progress.
    pub async fn leader_id(&self) -> Option<u64> {
        leader_id_for(&self.nodes[&1]).await
    }

    /// Kill node `id` (SIGKILL) and wait for it to exit. The data dir
    /// stays — `restart_node` will reopen it.
    pub async fn kill_node(&mut self, id: u64) -> Result<(), String> {
        let node = self
            .nodes
            .get_mut(&id)
            .ok_or_else(|| format!("unknown node {id}"))?;
        node.process
            .kill()
            .map_err(|e| format!("kill node-{id}: {e}"))?;
        node.process
            .wait()
            .map_err(|e| format!("wait node-{id}: {e}"))?;
        Ok(())
    }

    fn signal(&self, id: u64, signal: i32) {
        let pid = i32::try_from(self.nodes[&id].process.id()).expect("a pid");
        // SAFETY: `kill` takes no pointers, and the child is not reaped yet, so the pid is its.
        let sent = unsafe { libc::kill(pid, signal) };
        assert_eq!(sent, 0, "node-{id} is gone");
    }

    /// Tell node `id` to stop, as an operator does, and wait until it has.
    pub async fn stop_node(&mut self, id: u64) -> Result<(), String> {
        self.signal(id, libc::SIGTERM);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        let node = self.nodes.get_mut(&id).expect("a node");
        while node
            .process
            .try_wait()
            .map_err(|e| e.to_string())?
            .is_none()
        {
            if tokio::time::Instant::now() > deadline {
                return Err(format!("node-{id} did not stop within 40 s"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(())
    }

    /// Node `id` does nothing any more, and keeps its connections, until [`Self::thaw`].
    pub fn freeze(&self, id: u64) {
        self.signal(id, libc::SIGSTOP);
    }

    pub fn thaw(&self, id: u64) {
        self.signal(id, libc::SIGCONT);
    }

    /// Respawn a previously-killed node with the same node_id, ports,
    /// and data dir. The new child rejoins via the existing peer config.
    pub async fn restart_node(&mut self, id: u64) -> Result<(), String> {
        self.restart_node_inner(id).await?;
        self.wait_for_quorum(Duration::from_secs(30)).await?;
        // A restarted child rebinds its data path just as late as a
        // fresh one — see `wait_for_data_path`.
        self.wait_for_data_path(Duration::from_secs(30)).await
    }

    /// As [`Self::restart_node`], while another node stays dead: it waits for this node only.
    pub async fn restart_node_beside_a_dead_one(&mut self, id: u64) -> Result<(), String> {
        self.restart_node_inner(id).await
    }

    /// Kill node `id`, delete its composition store
    /// (`<data_dir>/metadata/compositions`, the default `CompositionMeta`
    /// tier; the harness sets no tier pointer) and restart it. Everything
    /// else in the data dir, the Raft state included, survives: this is
    /// the composition-store loss ADR-040 §D6.2 must repair.
    pub async fn wipe_composition_store(&mut self, id: u64) -> Result<(), String> {
        self.kill_node(id).await?;
        let root = self
            .nodes
            .get(&id)
            .ok_or_else(|| format!("unknown node {id}"))?
            .data_dir
            .path()
            .to_path_buf();
        // The store sits wherever the boot pointer resolves the
        // `CompositionMeta` tier; find it rather than assume the default.
        let dir = find_dir_named(&root, "composition-meta")
            .or_else(|| find_dir_named(&root, "compositions"))
            .ok_or_else(|| {
                format!(
                    "node-{id} has no composition store under {}",
                    root.display()
                )
            })?;
        std::fs::remove_dir_all(&dir).map_err(|e| format!("remove {}: {e}", dir.display()))?;
        self.restart_node(id).await
    }

    /// Kill node `id`, take its file-backed chunk device away and start it
    /// again: a node with a dead disk, whose records are on another one.
    pub async fn restart_without_chunk_device(&mut self, id: u64) -> Result<(), String> {
        self.kill_node(id).await?;
        let device = self
            .node(id)
            .data_dir
            .path()
            .join("chunks")
            .join("data.dev");
        std::fs::remove_file(&device).map_err(|e| format!("remove {}: {e}", device.display()))?;
        self.restart_node(id).await
    }

    /// Kill node `id` and start it with an empty disk under the same id.
    pub async fn replace_disk(&mut self, id: u64) -> Result<(), String> {
        self.kill_node(id).await?;
        let dir = self.node(id).data_dir.path();
        let kept = std::fs::read_dir(dir).map_err(|e| e.to_string())?;
        for entry in kept {
            let path = entry.map_err(|e| e.to_string())?.path();
            let gone = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            gone.map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
        self.restart_node(id).await
    }

    /// Add a node as the administrator's manual says ("Adding a node"): start it
    /// with a list that names it, and restart the others with the same list.
    pub async fn grow(&mut self) -> Result<u64, String> {
        assert!(
            self.wire_tap.is_none() && self.mtls_certs.is_none(),
            "only a plain cluster grows here"
        );
        let new = self.nodes.keys().max().copied().unwrap_or(0) + 1;
        let reserved = PortReservation::allocate();
        let ports = reserved.ports().clone();
        for (list, port) in [
            (&mut self.raft_peers_env, ports.raft),
            (&mut self.fabric_peers_env, ports.grpc_data),
            (&mut self.ds_peers_env, ports.ds_tcp),
        ] {
            write!(list, ",{new}=127.0.0.1:{port}").map_err(|e| e.to_string())?;
        }
        let old: Vec<u64> = self.nodes.keys().copied().collect();
        for id in old {
            self.restart_node_inner(id).await?;
        }
        let mut node = spawn_node(
            &self.binary,
            new,
            &reserved.release(),
            &self.raft_peers_env,
            &self.fabric_peers_env,
            &self.ds_peers_env,
            false,
            None,
            self.chunk_device_bytes,
            &self.extra_env,
            &self.keyserver,
        )?;
        wait_for_admin(&mut node, admin_ready_timeout()).await?;
        self.nodes.insert(new, node);
        self.wait_for_quorum(Duration::from_secs(30)).await?;
        self.wait_for_data_path(Duration::from_secs(30)).await?;
        Ok(new)
    }

    /// Restart a batch of previously-killed nodes. Spawns each child
    /// sequentially, waits for admin readiness on each, then performs
    /// a single `wait_for_quorum`. Calling `restart_node` per id would
    /// deadlock at the first quorum check — wait_for_quorum scrapes
    /// EVERY node, and the still-dead ones return None for leader_id,
    /// so consensus is never observed.
    pub async fn restart_nodes(&mut self, ids: &[u64]) -> Result<(), String> {
        for id in ids {
            self.restart_node_inner(*id).await?;
        }
        self.wait_for_quorum(Duration::from_secs(30)).await?;
        self.wait_for_data_path(Duration::from_secs(30)).await
    }

    /// Stop every node, and then start them all. Each waits for a majority before it is ready, so
    /// [`Self::restart_nodes`], which waits for one after the other, cannot do this.
    pub async fn restart_all(&mut self) -> Result<(), String> {
        for node in self.nodes.values_mut() {
            let _ = node.process.kill();
            let _ = node.process.wait();
        }
        let ids: Vec<u64> = self.nodes.keys().copied().collect();
        for id in &ids {
            self.respawn(*id)?;
        }
        for node in self.nodes.values_mut() {
            wait_for_admin(node, admin_ready_timeout()).await?;
        }
        self.wait_for_quorum(Duration::from_secs(30)).await?;
        self.wait_for_data_path(Duration::from_secs(30)).await
    }

    /// Restart node `id` with `KISEKI_PROFILE` set to `profile` instead of
    /// the cluster's, without waiting for it to become ready: the cluster
    /// profile rule (owner decision, 2026-12-19) should stop it.
    ///
    /// The node's output goes to [`profile_restart_log`], so a step can
    /// check which rule stopped it.
    pub fn restart_node_with_profile(&mut self, id: u64, profile: &str) -> Result<(), String> {
        let mut env = self.extra_env.clone();
        env.push(("KISEKI_PROFILE".into(), profile.into()));
        let node = self
            .nodes
            .get_mut(&id)
            .ok_or_else(|| format!("unknown node {id}"))?;
        env.push((
            HARNESS_CAPTURE_ENV.into(),
            profile_restart_log(node.data_dir.path())
                .to_string_lossy()
                .into_owned(),
        ));
        let _ = node.process.kill();
        let _ = node.process.wait();
        node.process = spawn_with_env(
            &self.binary,
            node.node_id,
            &node.ports,
            &self.raft_peers_env,
            &self.fabric_peers_env,
            &self.ds_peers_env,
            false,
            node.data_dir.path(),
            self.mtls_certs.as_deref(),
            self.chunk_device_bytes,
            &env,
            &self.keyserver,
        )?;
        Ok(())
    }

    async fn restart_node_inner(&mut self, id: u64) -> Result<(), String> {
        self.respawn(id)?;
        // Readiness needs &mut for the liveness probe.
        let node = self.nodes.get_mut(&id).ok_or("the node is gone")?;
        wait_for_admin(node, admin_ready_timeout()).await
    }

    fn respawn(&mut self, id: u64) -> Result<(), String> {
        let node = self
            .nodes
            .get_mut(&id)
            .ok_or_else(|| format!("unknown node {id}"))?;
        // Defensive: if the prior child is still running, kill it.
        let _ = node.process.kill();
        let _ = node.process.wait();
        let new_child = spawn_with_env(
            &self.binary,
            node.node_id,
            &node.ports,
            &self.raft_peers_env,
            &self.fabric_peers_env,
            &self.ds_peers_env,
            false,
            node.data_dir.path(),
            self.mtls_certs.as_deref(),
            self.chunk_device_bytes,
            &self.extra_env,
            &self.keyserver,
        )?;
        // Replace in place — Drop on the old Child has already run via
        // `kill`+`wait` above; we just need to swap the field.
        let old_child = std::mem::replace(&mut node.process, new_child);
        // Old child already reaped; drop it explicitly to be tidy.
        drop(old_child);
        Ok(())
    }

    /// Wait until every live node reports the same non-zero `leader_id`.
    pub async fn wait_for_quorum(&self, deadline: Duration) -> Result<(), String> {
        let stop = Instant::now() + deadline;
        let mut last_seen: Option<u64> = None;
        while Instant::now() < stop {
            let mut leaders = Vec::new();
            for n in self.nodes.values() {
                leaders.push(leader_id_for(n).await);
            }
            if let Some(first) = leaders.first().copied().flatten() {
                if leaders.iter().all(|l| *l == Some(first)) {
                    return Ok(());
                }
                last_seen = Some(first);
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(format!(
            "no consistent leader after {:?}; last partial sighting: {last_seen:?}",
            deadline
        ))
    }

    /// Bucket name guaranteed unique across scenarios — use this in
    /// every `@multi-node` step that writes data.
    pub fn unique_bucket(&self) -> String {
        format!("bdd-{}", uuid::Uuid::new_v4().simple())
    }
}

// ---------------------------------------------------------------------------
// Process-level singletons (one per cluster size)
// ---------------------------------------------------------------------------

/// A process-level cluster singleton.
///
/// Holds a `Result`, not a bare handle, so a failed boot is cached.
/// `OnceCell::get_or_try_init` deliberately does *not* cache errors: on
/// `Err` the cell stays uninitialised and the next caller retries. For a
/// cluster boot that is the wrong trade -- see [`acquire_cached`].
type ClusterCell = OnceCell<Result<Arc<Mutex<ClusterHarness>>, String>>;

/// Boot `cell`'s cluster once, and remember the outcome either way.
///
/// The previous `get_or_try_init` form retried the full boot for every
/// scenario that asked for a cluster that could not start. At a per-node
/// readiness budget of 180 s that cost `scenarios x nodes x 180 s` of
/// dead wall-clock with no upper bound, which is how `bdd.yml` reached
/// 185 minutes on 2026-12-12 without a single job timeout firing. A
/// cluster that failed to boot will not boot on retry inside the same
/// process -- the ports, certs and binary are identical -- so the only
/// thing retrying bought was latency. Report it once, reuse it after.
/// Serializes cluster *boots* across every singleton.
///
/// `OnceCell` already serializes initialisation per cell, but nothing
/// stopped three different cells booting at once. With
/// `max_concurrent_scenarios(4)`, the first scenarios to ask for the
/// 3-node, 6-node and 20-node clusters spawned 29 `kiseki-server`
/// processes concurrently, each racing for CPU during Raft election and
/// fjall recovery. That is the documented cause of the `@flaky` tag on
/// the 6-node EC scenario ("occasionally hits node-1 /health timeout
/// when the BDD process is concurrently spinning up 3-node + 6-node +
/// 20-node singletons"). Boots are one-time and sequential within a
/// cluster anyway, so serializing them across clusters costs almost no
/// wall-clock and removes the thrash.
static BOOT_LOCK: Mutex<()> = Mutex::const_new(());

async fn acquire_cached<F, Fut>(
    cell: &ClusterCell,
    label: &str,
    start: F,
) -> Result<Arc<Mutex<ClusterHarness>>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<ClusterHarness, String>>,
{
    if let Some(Err(e)) = cell.get() {
        return Err(format!(
            "cluster `{label}` failed to boot earlier in this run and was not retried: {e}"
        ));
    }
    cell.get_or_init(|| async {
        let _boot = BOOT_LOCK.lock().await;
        start()
            .await
            .map(|c| Arc::new(Mutex::new(c)))
            .map_err(|e| format!("cluster `{label}`: {e}"))
    })
    .await
    .clone()
}

/// Boot a cluster for one scenario, which ends with it. All clusters of a run
/// together hardly fit into the memory of CI's machine: about 130 servers left
/// 0.6 of 16 GB (run 52629137068), and the machine of run 52651053832 was shut
/// down in the middle of it. One that more scenarios use is [`acquire_cached`].
pub async fn acquire_own<F, Fut>(
    label: &str,
    start: F,
) -> Result<Arc<Mutex<ClusterHarness>>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<ClusterHarness, String>>,
{
    let _boot = BOOT_LOCK.lock().await;
    let made = start()
        .await
        .map_err(|e| format!("cluster `{label}`: {e}"))?;
    Ok(Arc::new(Mutex::new(made)))
}

static CLUSTER_3: ClusterCell = OnceCell::const_new();
static CLUSTER_6: ClusterCell = OnceCell::const_new();

/// Acquire the shared 3-node cluster handle (Replication-3 path).
/// First caller pays the ~5-15s startup.
pub async fn acquire_cluster() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3, "3-node", || ClusterHarness::start(NODE_COUNT_3)).await
}

/// Acquire the shared 6-node cluster handle (EC 4+2 path) — mirrors
/// the GCP `default` perf profile, the production-scale configuration
/// where `defaults_for(6)` selects EC. Different singleton from the
/// 3-node cluster so both can coexist within one test binary.
pub async fn acquire_cluster_6() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_6, "6-node", || ClusterHarness::start(NODE_COUNT_6)).await
}

static CLUSTER_3_MTLS: ClusterCell = OnceCell::const_new();

/// Acquire the shared 3-node cluster handle in mTLS mode. Used by
/// the multi-node-raft "Tenant cert presented to fabric port is
/// rejected" scenario. Distinct singleton from the plaintext
/// 3-node cluster so mTLS-mode and plaintext-mode scenarios can
/// coexist within one test binary.
pub async fn acquire_cluster_3_mtls() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_MTLS, "3-node mTLS", || {
        ClusterHarness::start_mtls(NODE_COUNT_3)
    })
    .await
}

/// Acquire a 3-node mTLS cluster in which every node serves the cluster
/// management services on its own listener (`KISEKI_MGMT_ADDR`, D38b S1)
/// and knows the others' (`KISEKI_MGMT_PEERS`).
pub async fn acquire_cluster_3_mtls_mgmt() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node mTLS with management listeners", || {
        ClusterHarness::start_mtls_with(
            NODE_COUNT_3,
            Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1, 2, 3])),
            vec![("KISEKI_MGMT_ADDR".to_owned(), "per-node".to_owned())],
        )
    })
    .await
}

static CLUSTER_3_AUDIT_XREAD: ClusterCell = OnceCell::const_new();

/// Acquire a 3-node cluster started with `KISEKI_AUDIT_CROSS_TENANT_READ`
/// (the operator opt-in for tenant-scoped audit queries through the admin
/// surface). Distinct singleton: the default cluster must keep refusing
/// those queries (I-A3 scenario). Used by the I-A2 export-isolation scenario.
pub async fn acquire_cluster_3_audit_xread() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_AUDIT_XREAD, "3-node audit cross-read", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![("KISEKI_AUDIT_CROSS_TENANT_READ".to_owned(), "1".to_owned())],
        )
    })
    .await
}

static CLUSTER_3_MTLS_AUDIT_XREAD: ClusterCell = OnceCell::const_new();

/// As [`acquire_cluster_3_audit_xread`], over mTLS: a keyserver commits its
/// key records only to a storage node it can authenticate (I-A7).
pub async fn acquire_cluster_3_mtls_audit_xread() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(
        &CLUSTER_3_MTLS_AUDIT_XREAD,
        "3-node mTLS audit cross-read",
        || {
            ClusterHarness::start_mtls_with(
                NODE_COUNT_3,
                Arc::new(crate::steps::mtls_certs::MtlsCerts::generate(&[1, 2, 3])),
                vec![("KISEKI_AUDIT_CROSS_TENANT_READ".to_owned(), "1".to_owned())],
            )
        },
    )
    .await
}

/// Acquire a 3-node cluster whose nodes check their master-key epochs
/// every second (GH #358). Distinct singleton because its scenario
/// rotates the keyserver's system master key, which no other scenario
/// on a shared cluster expects.
pub async fn acquire_cluster_3_epoch_watch() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node epoch watch", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![("KISEKI_MASTER_KEY_POLL_SECS".to_owned(), "1".to_owned())],
        )
    })
    .await
}

/// Acquire a 3-node cluster whose leader never runs its periodic intent pull
/// (I-L2), so that only a read barrier can fetch a write the leader missed.
/// Used by I-V3.
pub async fn acquire_cluster_3_no_intent_pull() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node no intent pull", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![(
                "KISEKI_INTENT_PULL_INTERVAL_MS".to_owned(),
                "86400000".to_owned(),
            )],
        )
    })
    .await
}

static CLUSTER_3_FAST_WATERMARK: ClusterCell = OnceCell::const_new();

/// Acquire a 3-node cluster whose watermark round runs every 500 ms
/// instead of the harness's 24 h pin. Distinct singleton: the default
/// cluster's lifecycle scenarios need an unpruned shard. Used by I-X3.
pub async fn acquire_cluster_3_fast_watermark() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_FAST_WATERMARK, "3-node fast watermark", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![(
                "KISEKI_WATERMARK_ADVANCE_INTERVAL_MS".to_owned(),
                "500".to_owned(),
            )],
        )
    })
    .await
}

/// Acquire a 4-node cluster with a 500 ms watermark round (I-L4, D4): a
/// namespace shard there has 3 voters and one learner (ADR-026), so the
/// round's member set can be seen to include the learner. A member that lacks
/// more than 3 deltas is reported.
pub async fn acquire_cluster_4_fast_watermark() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("4-node fast watermark", || {
        let env = [
            ("KISEKI_WATERMARK_ADVANCE_INTERVAL_MS", "500"),
            ("KISEKI_MEMBER_BEHIND_DELTAS", "3"),
        ];
        let env = env.map(|(name, value)| (name.to_owned(), value.to_owned()));
        ClusterHarness::start_with_env(4, env.to_vec())
    })
    .await
}

/// As [`acquire_cluster_4_fast_watermark`], with pruning that waits 2 s
/// for a member it cannot reach instead of a day (GH #540). A singleton of
/// its own: the scenario stops a node.
pub async fn acquire_cluster_4_short_member_wait() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("4-node short member wait", || {
        ClusterHarness::start_with_env(
            4,
            vec![
                (
                    "KISEKI_WATERMARK_ADVANCE_INTERVAL_MS".to_owned(),
                    "500".to_owned(),
                ),
                ("KISEKI_PRUNE_MEMBER_WAIT_S".to_owned(), "2".to_owned()),
            ],
        )
    })
    .await
}

/// Acquire a 3-node cluster for the shard-base-transfer scenario (ADR-040
/// §D6.2): a 500 ms watermark round, as for I-X3, in a singleton of its
/// own because the scenario destroys a node's composition store.
pub async fn acquire_cluster_3_base_transfer() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node base transfer", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![(
                "KISEKI_WATERMARK_ADVANCE_INTERVAL_MS".to_owned(),
                "500".to_owned(),
            )],
        )
    })
    .await
}

/// Acquire a 3-node cluster whose shards build a Raft snapshot every 5
/// entries, so that a member that was away soon needs one to catch up. A
/// singleton of its own: the scenario stops a node.
pub async fn acquire_cluster_3_snapshots() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node snapshots", || {
        let often = ("KISEKI_RAFT_SNAPSHOT_LOGS".to_owned(), "5".to_owned());
        ClusterHarness::start_with_env(NODE_COUNT_3, vec![often])
    })
    .await
}

/// Acquire a 3-node cluster whose system disks are over their hard limit: that is 1 %, and the
/// disk of any machine has more than that on it.
pub async fn acquire_cluster_3_full_system_disks() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node full system disks", || {
        let limits = [
            ("KISEKI_META_SOFT_LIMIT_PCT", "1"),
            ("KISEKI_META_HARD_LIMIT_PCT", "1"),
            ("KISEKI_INLINE_THRESHOLD_RECOMPUTE_S", "2"),
        ];
        let env = limits.map(|(k, v)| (k.to_owned(), v.to_owned()));
        ClusterHarness::start_with_env(NODE_COUNT_3, env.into())
    })
    .await
}

static CLUSTER_3_SPLIT_ROUTING: ClusterCell = OnceCell::const_new();

/// Acquire a 3-node cluster of its own for split-routing scenarios, which
/// move the bootstrap shard's Raft leadership away from the control-plane
/// leader. Distinct singleton so the shared cluster keeps its layout.
pub async fn acquire_cluster_3_split_routing() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_SPLIT_ROUTING, "3-node split routing", || {
        ClusterHarness::start_with_env(NODE_COUNT_3, Vec::new())
    })
    .await
}

/// A 7-node cluster (D28k: a 6-node drain is refused) for the #342 drain
/// scenario. A drain leaves the node
/// without a slot, so sharing the 6-node singleton left the next scenario
/// on it (GH #255) writing through a drained node: Tier 2 on #391 timed
/// out twice that way.
pub async fn acquire_cluster_6_drain() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("7-node drain", || ClusterHarness::start(NODE_COUNT_7)).await
}

/// A 7-node cluster whose drains time out at once
/// (`KISEKI_DRAIN_TIMEOUT_SECS=0`), for the ADR-035 abort scenario.
pub async fn acquire_cluster_6_drain_abort() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("7-node drain abort", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_7,
            vec![("KISEKI_DRAIN_TIMEOUT_SECS".to_owned(), "0".to_owned())],
        )
    })
    .await
}

static CLUSTER_3_FAST_GC: ClusterCell = OnceCell::const_new();

/// A 3-node cluster whose periodic chunk GC runs every second
/// (`KISEKI_CHUNK_GC_INTERVAL_S=1`) and frees after two, so a reclaim is seen within a
/// scenario. For the D28e retention-hold scenario.
pub async fn acquire_cluster_3_fast_gc() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_FAST_GC, "3-node fast GC", || {
        ClusterHarness::start_with_env(
            NODE_COUNT_3,
            vec![
                ("KISEKI_CHUNK_GC_INTERVAL_S".to_owned(), "1".to_owned()),
                ("KISEKI_SMALL_GC_INTERVAL_S".to_owned(), "1".to_owned()),
                ("KISEKI_CHUNK_RECLAIM_GRACE_S".to_owned(), "2".to_owned()),
                ("KISEKI_ORPHAN_TTL_S".to_owned(), "8".to_owned()),
            ],
        )
    })
    .await
}

static CLUSTER_3_TWO_DISKS: ClusterCell = OnceCell::const_new();

/// Acquire the 3-node cluster whose nodes have two data devices each (ADR-050).
pub async fn acquire_cluster_3_two_disks() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_3_TWO_DISKS, "3-node two disks", || {
        let disks = ("KISEKI_RAW_DEVICES".to_owned(), "disk-a,disk-b".to_owned());
        ClusterHarness::start_with_env(NODE_COUNT_3, vec![disks])
    })
    .await
}

static CLUSTER_1_MTLS: ClusterCell = OnceCell::const_new();

/// Acquire the shared single-node cluster handle in mTLS mode. Used
/// by the @native scenarios — the SAN-canonicalization checks at the
/// proto-handler boundary only fire when TLS material is present, and
/// the test surface for ADR-042 is single-tenant single-node by
/// default (multi-tenant routing is exercised via per-cert dialing
/// against the same 1-node cluster).
pub async fn acquire_cluster_1_mtls() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_cached(&CLUSTER_1_MTLS, "1-node mTLS", || {
        ClusterHarness::start_mtls(1)
    })
    .await
}

/// Acquire a 5-node cluster of its own (three whole copies per chunk) for the
/// scenario that adds a sixth node, from which on chunks are EC 4+2.
pub async fn acquire_cluster_5_grows() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("5-node that grows", || ClusterHarness::start(5)).await
}

/// Acquire the shared 20-node cluster handle. Same EC 4+2 strategy
/// as the 6-node singleton but exercises the non-degenerate
/// placement-routing path: each chunk lands on a `pick_placement`-
/// chosen subset of 6 from 20 (vs the full set on 6-node).
pub async fn acquire_cluster_20() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("20-node", || ClusterHarness::start(NODE_COUNT_20)).await
}

/// Acquire a dedicated 3-node cluster whose inter-node traffic passes
/// through a recording [`WireTap`] scanning for `marker` (Phase 24,
/// `I-K2`). Plaintext transport, so a plaintext payload would be visible.
/// The marker is fixed by the first caller.
pub async fn acquire_cluster_3_tapped(
    marker: &'static [u8],
) -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("3-node wire-tapped", || {
        ClusterHarness::start_tapped(NODE_COUNT_3, WireTap::new(marker))
    })
    .await
}

/// Acquire a dedicated single-node cluster whose chunk-store device is
/// capped to 16 MiB (`KISEKI_CHUNK_DEVICE_BYTES`). Used only by the
/// GH #115 ENOSPC scenario: a handful of S3 PUTs fills the device and
/// the gateway must return a clean 507 (not the pre-#115 500 /
/// `quorum lost`). Distinct singleton so filling it can't starve any
/// other scenario's cluster.
pub async fn acquire_cluster_enospc() -> Result<Arc<Mutex<ClusterHarness>>, String> {
    acquire_own("1-node ENOSPC", || {
        ClusterHarness::start_with_device_cap(1, 16 * 1024 * 1024)
    })
    .await
}

// ---------------------------------------------------------------------------
// Spawn helpers
// ---------------------------------------------------------------------------

fn spawn_node(
    binary: &Path,
    node_id: u64,
    ports: &ServerPorts,
    raft_peers_env: &str,
    fabric_peers_env: &str,
    ds_peers_env: &str,
    bootstrap: bool,
    mtls_certs: Option<&crate::steps::mtls_certs::MtlsCerts>,
    chunk_device_bytes: Option<u64>,
    extra_env: &[(String, String)],
    keyserver: &KeyserverFixture,
) -> Result<NodeHandle, String> {
    let data_dir = tempfile::tempdir().map_err(|e| format!("tempdir for node-{node_id}: {e}"))?;
    let child = spawn_with_env(
        binary,
        node_id,
        ports,
        raft_peers_env,
        fabric_peers_env,
        ds_peers_env,
        bootstrap,
        data_dir.path(),
        mtls_certs,
        chunk_device_bytes,
        extra_env,
        keyserver,
    )?;
    Ok(NodeHandle {
        node_id,
        ports: ports.clone(),
        data_dir,
        process: child,
        s3_base: format!("http://127.0.0.1:{}", ports.s3_http),
        http: reqwest::Client::new(),
    })
}

/// The loopback host node `id`'s Raft listener uses.
fn raft_host(id: u64, distinct: bool) -> String {
    if distinct {
        assert!(id < 255, "node-{id}: no distinct loopback address");
        format!("127.0.0.{id}")
    } else {
        "127.0.0.1".to_owned()
    }
}

/// The host node `id`'s own entry in `KISEKI_RAFT_PEERS` names: a node
/// listens where its peers dial (the port is its own; a wire tap's entry
/// names the tap's port on the same host).
fn own_raft_host(raft_peers_env: &str, id: u64) -> String {
    let prefix = format!("{id}=");
    raft_peers_env
        .split(',')
        .find_map(|e| e.strip_prefix(prefix.as_str()))
        .and_then(|addr| addr.rsplit_once(':').map(|(h, _)| h.to_owned()))
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// The paths of the disks with these `names` in `data_dir`. They are made for a node that never
/// ran: one that is taken away later stays away.
fn disks_in(data_dir: &Path, names: &str) -> Result<String, String> {
    let new = !data_dir.join("chunks").exists();
    let mut paths = Vec::new();
    for name in names.split(',') {
        let path = data_dir.join(name);
        if new {
            let made = std::fs::File::create(&path).and_then(|f| f.set_len(512 << 20));
            made.map_err(|e| format!("{}: {e}", path.display()))?;
        }
        paths.push(path.display().to_string());
    }
    Ok(paths.join(","))
}

#[allow(clippy::too_many_arguments)] // peer-config trio + bootstrap + tls bundle is intrinsically wide
fn spawn_with_env(
    binary: &Path,
    node_id: u64,
    ports: &ServerPorts,
    raft_peers_env: &str,
    fabric_peers_env: &str,
    ds_peers_env: &str,
    bootstrap: bool,
    data_dir: &Path,
    mtls_certs: Option<&crate::steps::mtls_certs::MtlsCerts>,
    chunk_device_bytes: Option<u64>,
    extra_env: &[(String, String)],
    keyserver: &KeyserverFixture,
) -> Result<Child, String> {
    let mut cmd = Command::new(binary);
    cmd.env_clear()
        .env("KISEKI_DATA_ADDR", format!("127.0.0.1:{}", ports.grpc_data))
        .env(
            "KISEKI_ADVISORY_ADDR",
            format!("127.0.0.1:{}", ports.grpc_advisory),
        )
        .env("KISEKI_S3_ADDR", format!("127.0.0.1:{}", ports.s3_http))
        .env("KISEKI_NFS_ADDR", format!("127.0.0.1:{}", ports.nfs_tcp))
        .env("KISEKI_DS_ADDR", format!("127.0.0.1:{}", ports.ds_tcp))
        .env(
            "KISEKI_ADVISORY_STREAM_ADDR",
            format!("127.0.0.1:{}", ports.advisory_stream),
        )
        .env(
            "KISEKI_NATIVE_TCP_ADDR",
            format!("127.0.0.1:{}", ports.native_tcp),
        )
        .env(
            "KISEKI_METRICS_ADDR",
            format!("127.0.0.1:{}", ports.metrics),
        )
        .env(
            "KISEKI_RAFT_ADDR",
            format!("{}:{}", own_raft_host(raft_peers_env, node_id), ports.raft),
        )
        .env("KISEKI_DATA_DIR", data_dir)
        .env("KISEKI_NODE_ID", node_id.to_string())
        .env("KISEKI_RAFT_PEERS", raft_peers_env)
        .env("KISEKI_FABRIC_PEERS", fabric_peers_env)
        // #103: explicit per-node native-data endpoints so the append
        // forwarder can reach peers on their real ephemeral ports
        // (localhost-multi-node). Same id→grpc_data map as the fabric;
        // without it the proxy derives `<peer>:<my own data port>` and
        // the proxied write hangs — which is why the forwarding scenarios
        // were `@deferred-feature`.
        .env("KISEKI_PEER_DATA_ADDRS", fabric_peers_env)
        .env("KISEKI_DS_PEERS", ds_peers_env)
        .env("KISEKI_BOOTSTRAP", if bootstrap { "true" } else { "false" })
        // 2026-06-01: the runtime now defaults to TCP-framed fabric
        // (ADR-042 §2.2 applied to the inter-node hop) and binds the
        // listener on `data_port + 50`. The BDD harness allocates
        // ephemeral ports for `grpc_data`, and `+50` from one node's
        // grpc_data can collide with another node's allocated ports.
        // Pin the harness to gRPC fabric until the harness learns to
        // allocate a fabric-tcp port and thread `KISEKI_FABRIC_TCP_*`
        // env vars through. Production stays on TCP-framed by default
        // (no env var → default = tcp). Tracked in #161. Observed
        // 2026-12-15: under this pin the server still binds the
        // TCP-framed listener on `data_port + 50`, and a 20-node start
        // hit `Address already in use` there.
        .env("KISEKI_FABRIC_TRANSPORT", "grpc")
        .env("KISEKI_ALLOW_PLAINTEXT_NFS", "true")
        .env("KISEKI_INSECURE_NFS", "true")
        // Enables `/admin/test/...` endpoints (drop fragment, fabric
        // slow-down, fabric deny-incoming) on the spawned server.
        // Only set in the BDD harness — production deployments leave
        // it unset, so the test endpoints respond 403.
        .env("KISEKI_ENABLE_TEST_KNOBS", "1")
        // BDD steps hit /cluster/info, /admin/chunk, /admin/composition
        // and the /admin/test/* knobs directly without presenting a
        // Bearer. Default-ON HTTP RBAC (web::auth) is bypassed in the
        // harness so existing scenarios continue to drive the spawned
        // server unchanged. Production deployments leave both flags
        // unset and a token must be configured.
        .env("KISEKI_ADMIN_AUTH_DISABLED", "true")
        .env("KISEKI_CLUSTER_INFO_PUBLIC", "true")
        // How full the disk of the machine is that runs the tests must not
        // decide whether small objects are kept inline (I-SF2).
        .env("KISEKI_META_SOFT_LIMIT_PCT", "100")
        .env("KISEKI_META_HARD_LIMIT_PCT", "100")
        // GH #115: refresh the capacity/dedup gauges every 2s (default
        // 30s) so the capacity-observability scenario can assert shortly
        // after writing without a long sleep.
        .env("KISEKI_CAPACITY_REFRESH_INTERVAL_S", "2")
        // Pin the watermark-advance round effectively OFF (24 h): the
        // cluster is a process-level singleton shared by every @multi-node
        // scenario, and none of them is about pruned entries.
        .env("KISEKI_WATERMARK_ADVANCE_INTERVAL_MS", "86400000");
    if let Some(bytes) = chunk_device_bytes {
        // GH #115 ENOSPC scenario: cap the file-backed chunk device so
        // a handful of PUTs fills it and the gateway returns a clean 507.
        cmd.env("KISEKI_CHUNK_DEVICE_BYTES", bytes.to_string());
    }
    let mut capture_to: Option<String> = None;
    for (k, v) in extra_env {
        // `NAME@4` is set for node-4 only.
        let (k, only) = k
            .split_once('@')
            .map_or((k.as_str(), None), |(k, n)| (k, Some(n)));
        if only.is_some_and(|only| only != node_id.to_string()) {
            continue;
        }
        // Harness-only: capture this spawn's output to a file, so a step
        // can check why the node stopped (S3b review F4). Not passed on.
        if k == HARNESS_CAPTURE_ENV {
            capture_to = Some(v.clone());
            continue;
        }
        // D38b S1: `KISEKI_MGMT_ADDR=per-node` gives each node its own
        // reserved management port.
        if k == "KISEKI_MGMT_ADDR" && v == "per-node" {
            cmd.env(k, format!("127.0.0.1:{}", ports.grpc_mgmt));
        } else if k == "KISEKI_RAW_DEVICES" {
            cmd.env(k, disks_in(data_dir, v)?);
        } else {
            cmd.env(k, v);
        }
    }
    cmd.envs(keyserver.node_env(node_id));
    if let Some(certs) = mtls_certs {
        let node = certs.node(node_id);
        // The keyserver has the cluster's CA, and a node is the same one there and here.
        for of in ["CA", "CERT", "KEY"] {
            cmd.env_remove(format!("KISEKI_KEYSERVER_{of}_PATH"));
        }
        cmd.env("KISEKI_CA_PATH", &node.ca)
            .env("KISEKI_CERT_PATH", &node.cert)
            .env("KISEKI_KEY_PATH", &node.key)
            .env(
                "KISEKI_NATIVE_SEALED_ADDR",
                format!("127.0.0.1:{}", ports.sealed_link),
            )
            // ADR-038 §D4.2.4: plaintext NFS is single-tenant only, and a
            // TLS cluster admits tenants by certificate, so it serves NFS
            // over TLS (the node refuses to start with the fallback flags).
            .env_remove("KISEKI_ALLOW_PLAINTEXT_NFS")
            .env_remove("KISEKI_INSECURE_NFS");
    }
    cmd
        .env(
            "RUST_LOG",
            std::env::var("KISEKI_HARNESS_RUST_LOG").unwrap_or_else(|_| "warn".to_owned()),
        )
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        // stdout AND stderr → tempfile when KISEKI_HARNESS_LOG_DIR is
        // set, otherwise /dev/null. kiseki-server's tracing-subscriber
        // fmt::layer() defaults to stdout, so a previous "stderr-only"
        // capture would silently drop every tracing log line — making
        // post-mortem debugging impossible (e.g. when chasing the GCP
        // 2026-05-02 leader-fragment crypto bug). We previously piped
        // stderr but never drained it, so the kernel's ~64 KiB pipe
        // buffer would fill mid-test under RUST_LOG=warn and block the
        // child's next write — the file path avoids that.
        ;
    if let Some(path) = capture_to {
        let f = std::fs::File::create(&path).map_err(|e| format!("capture {path}: {e}"))?;
        let f2 = f.try_clone().map_err(|e| format!("capture {path}: {e}"))?;
        cmd.stdout(Stdio::from(f));
        cmd.stderr(Stdio::from(f2));
    } else if let Ok(dir) = std::env::var("KISEKI_HARNESS_LOG_DIR") {
        let _ = std::fs::create_dir_all(&dir);
        // Each scenario spawns fresh node-1/2/3; without a unique
        // suffix every scenario appends to the same node-N.log and
        // post-mortem requires guessing which run a log section
        // belongs to. The data_dir basename is a unique tempdir name
        // per spawn, so it cleanly partitions logs per scenario run.
        let suffix = data_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        let path = format!("{dir}/node-{node_id}-{suffix}.log");
        let opened = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path);
        match opened {
            Ok(f) => {
                let f2 = f.try_clone().expect("dup log fd");
                cmd.stdout(Stdio::from(f));
                cmd.stderr(Stdio::from(f2));
            }
            Err(_) => {
                cmd.stdout(Stdio::null());
                cmd.stderr(Stdio::null());
            }
        }
    } else {
        cmd.stdout(Stdio::null());
        cmd.stderr(Stdio::null());
    }
    install_pdeathsig(&mut cmd);
    // Route through the supervisor thread so PR_SET_PDEATHSIG is
    // anchored to a thread that lives the entire test-binary
    // lifetime (not a transient tokio worker that may exit between
    // scenarios). See the `supervisor` module above for why.
    supervisor::spawn(cmd).map_err(|e| {
        format!(
            "spawn kiseki-server (node-{node_id}) at {}: {e}",
            binary.display()
        )
    })
}

/// Install the pre_exec hook that ties spawned children's lifetime
/// to the BDD test binary's lifetime.
///
/// Two pieces:
///
/// 1. `setsid()` — each child runs in its own session + process group
///    so the harness's `Drop` (and the supervisor-thread atexit path
///    below) can `killpg(pgid, …)` cleanly without taking down siblings.
///
/// 2. `prctl(PR_SET_PDEATHSIG, SIGKILL)` — kernel asynchronously
///    SIGKILLs the child when its **spawning thread** exits.
///
/// History of (2): a previous version of this helper added PDEATHSIG
/// here and then removed it because, under tokio's multi-thread
/// runtime, the worker thread that called `Command::spawn` may die
/// between batched scenarios — children received the signal mid-test.
///
/// The fix is **not** to drop PDEATHSIG; it's to make sure all spawns
/// happen from a thread that lives the entire test-binary lifetime.
/// That's what [`spawn_via_supervisor`] does: a single dedicated OS
/// thread, parked on an mpsc channel, performs every `Command::spawn`.
/// PDEATHSIG then ties children to the supervisor — and the
/// supervisor only dies when the test-binary process exits, including
/// SIGKILL. Children get SIGKILL'd by the kernel within
/// microseconds, no host-port leak, no orphaned `kiseki-server`s
/// surviving the run.
///
/// SAFETY: pre_exec runs in the forked child between fork() and
/// execve(); `setsid` and `prctl(PR_SET_PDEATHSIG, …)` are both
/// async-signal-safe.
#[cfg(target_os = "linux")]
pub(crate) fn install_pdeathsig(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn install_pdeathsig(_cmd: &mut Command) {
    // No-op on non-Linux. macOS / *BSD have no PR_SET_PDEATHSIG
    // analogue; children may outlive the test binary on crash.
    // Acceptable because the BDD suite's `make test-fast` /
    // `make test-slow` only target Linux (kiseki itself is Linux-only
    // per `project_macos_not_target` memory).
}

/// Supervisor thread: owns every `Command::spawn` performed by the
/// cluster harness. Parks on an mpsc receiver for the lifetime of the
/// test binary; PR_SET_PDEATHSIG (installed by [`install_pdeathsig`])
/// ties spawned children to this thread, so they die exactly when
/// the test binary dies — including SIGKILL of `cargo test`.
///
/// Why a singleton thread instead of an ad-hoc tokio block_in_place:
/// PDEATHSIG fires on the spawning **thread**'s exit, not the
/// process's. tokio workers come and go between batched scenarios;
/// pinning to a long-lived OS thread is the only stable anchor.
pub(crate) mod supervisor {
    use std::process::{Child, Command};
    use std::sync::mpsc;
    use std::sync::OnceLock;

    type SpawnFn = Box<dyn FnOnce() -> std::io::Result<Child> + Send + 'static>;
    type Reply = mpsc::SyncSender<std::io::Result<Child>>;

    struct Req {
        spawn: SpawnFn,
        reply: Reply,
    }

    static TX: OnceLock<mpsc::Sender<Req>> = OnceLock::new();

    fn tx() -> &'static mpsc::Sender<Req> {
        TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<Req>();
            // Detached: parks forever on `rx`, terminates only with
            // the process. Std doesn't have a join handle we keep —
            // that's intentional, the OS reaps on process death.
            std::thread::Builder::new()
                .name("kiseki-bdd-spawn-supervisor".to_owned())
                .spawn(move || {
                    while let Ok(req) = rx.recv() {
                        let result = (req.spawn)();
                        let _ = req.reply.send(result);
                    }
                })
                .expect("spawn cluster-harness supervisor thread");
            tx
        })
    }

    /// Run `cmd.spawn()` on the supervisor thread. Synchronous from
    /// the caller's perspective — sends + waits for the reply.
    pub fn spawn(mut cmd: Command) -> std::io::Result<Child> {
        let (rtx, rrx) = mpsc::sync_channel::<std::io::Result<Child>>(1);
        let req = Req {
            spawn: Box::new(move || cmd.spawn()),
            reply: rtx,
        };
        tx().send(req)
            .map_err(|_| std::io::Error::other("supervisor thread gone"))?;
        rrx.recv()
            .map_err(|_| std::io::Error::other("supervisor reply lost"))?
    }
}

// ---------------------------------------------------------------------------
// Readiness probes
// ---------------------------------------------------------------------------

/// Per-node readiness budget.
///
/// This was a hardcoded 180 s. A healthy node answers `/health` in
/// ~1-3 s locally and well under 10 s on a cold CI runner, so 180 s
/// never distinguished "slow" from "never" — it only decided how long
/// a broken boot stalled the suite. With the liveness check in
/// [`wait_for_admin`] a crashed child now fails immediately, so this
/// budget only has to cover a node that is genuinely alive and slow.
/// Overridable for constrained runners.
fn admin_ready_timeout() -> Duration {
    std::env::var("KISEKI_HARNESS_READY_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::from_secs(60), Duration::from_secs)
}

/// Where this node's captured log went, as a post-mortem hint appended
/// to boot failures. Mirrors the naming in `spawn_with_env`.
fn log_hint(node: &NodeHandle) -> String {
    match std::env::var("KISEKI_HARNESS_LOG_DIR") {
        Ok(dir) => {
            let suffix = node
                .data_dir
                .path()
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown");
            let path = format!("{dir}/node-{}-{suffix}.log", node.node_id);
            match std::fs::read_to_string(&path) {
                // The tail is what matters — a panic or a bind error is
                // the last thing written before the child dies.
                Ok(body) => {
                    let tail: Vec<&str> = body.lines().rev().take(20).collect();
                    let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
                    format!("\n--- tail of {path} ---\n{tail}\n--- end ---")
                }
                Err(e) => format!(" (log {path} unreadable: {e})"),
            }
        }
        // Without this hint a CI failure says only "never reached ready",
        // which is why the 2026-12-12 hang needed a local repro to read.
        Err(_) => " (set KISEKI_HARNESS_LOG_DIR to capture server logs)".to_owned(),
    }
}

/// Block until `/health` returns 200 on the metrics port. The metrics
/// HTTP server is the last thing the runtime starts, so once it's up
/// the gRPC + S3 listeners are too.
///
/// Checks child liveness on every iteration. Without that, a server
/// that crashes during startup is polled for the entire deadline: the
/// child sits unreaped as a zombie while the harness waits for a
/// corpse to answer HTTP. That turned every startup crash into a
/// multi-minute stall per scenario and was the mechanism behind the
/// unbounded `bdd.yml` runs (2026-12-12).
async fn wait_for_admin(node: &mut NodeHandle, deadline: Duration) -> Result<(), String> {
    let url = node.admin_url("health");
    let started = Instant::now();
    let stop = started + deadline;
    let mut last: String;
    let mut probes = 0u32;
    loop {
        match node.process.try_wait() {
            Ok(Some(status)) => {
                return Err(format!(
                    "node-{} exited before becoming ready ({status}){}",
                    node.node_id,
                    log_hint(node),
                ));
            }
            Ok(None) => {}
            Err(e) => {
                return Err(format!("node-{} liveness probe failed: {e}", node.node_id));
            }
        }
        // Every probe is bounded, and one more always runs once the deadline
        // has passed: in the 20-node start (Phase 24 step 0) node-10 served
        // `/health` 5 s after spawn, yet this loop woke 36 s past its
        // deadline and gave up without asking again.
        probes += 1;
        match node
            .http
            .get(&url)
            .timeout(Duration::from_secs(2))
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => return Ok(()),
            Ok(resp) => last = format!("HTTP {}", resp.status()),
            Err(e) => last = format!("request error: {e}"),
        }
        if Instant::now() >= stop {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(format!(
        "node-{} admin endpoint never reached ready within {:?}: {url} \
         ({probes} probes over {:?}; last: {last}){}",
        node.node_id,
        deadline,
        started.elapsed(),
        log_hint(node),
    ))
}

async fn leader_id_for(node: &NodeHandle) -> Option<u64> {
    let url = node.admin_url("cluster/info");
    let resp = node.http.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: serde_json::Value = resp.json().await.ok()?;
    json.get("leader_id")?.as_u64()
}

// ---------------------------------------------------------------------------
// Binary lookup (mirrors ServerHarness::find_binary so we don't depend
// on it being public).
// ---------------------------------------------------------------------------

fn find_server_binary() -> Result<PathBuf, String> {
    if let Ok(p) = std::env::var("KISEKI_SERVER_BIN") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
    }
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let workspace = manifest
        .ancestors()
        .find(|p| p.join("Cargo.lock").exists())
        .unwrap_or(manifest.as_path());
    for profile in ["release", "debug"] {
        let candidate = workspace.join("target").join(profile).join("kiseki-server");
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Err("kiseki-server binary not found. Build first: \
         `cargo build -p kiseki-server` or set KISEKI_SERVER_BIN"
        .into())
}

/// Depth-first search for a directory called `name` under `root`.
fn find_dir_named(root: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == name) {
                return Some(p);
            }
            if let Some(found) = find_dir_named(&p, name) {
                return Some(found);
            }
        }
    }
    None
}
