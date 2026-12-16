#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Server harness — spawns a real `kiseki-server` binary and provides
//! network clients for @integration BDD steps.
//!
//! Steps that are tagged @integration MUST use `world.server()` to get
//! the harness, then call gRPC/HTTP through it. They MUST NOT call
//! domain objects directly. See `.claude/roles/implementer.md`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Allocated ports for one server instance.
#[derive(Debug, Clone)]
pub struct ServerPorts {
    pub grpc_data: u16,
    pub grpc_advisory: u16,
    pub s3_http: u16,
    pub nfs_tcp: u16,
    pub metrics: u16,
    pub raft: u16,
    /// pNFS Data Server port (ADR-038 §D9). The production default
    /// is `:2052`; the harness allocates an ephemeral port per node
    /// so multiple servers in a multi-node cluster can each bind
    /// their own DS listener without colliding on 2052.
    pub ds_tcp: u16,
}

impl ServerPorts {
    /// Bind ephemeral TCP sockets, record ports, close immediately.
    ///
    /// **Single-node only.** Multi-node callers must use
    /// [`PortReservation::allocate`] + [`PortReservation::release`] to
    /// hold all ports open across allocations — without that, the
    /// kernel can recycle a freshly-released ephemeral port to a
    /// later `allocate()` call, and the child whose port was reused
    /// dies on bind with `EADDRINUSE`. Surfaced when scaling
    /// `ClusterHarness` from 3 → 6 nodes (36 ports/cluster).
    pub fn allocate() -> Self {
        PortReservation::allocate().release()
    }
}

/// Holds 7 bound `TcpListener`s for the lifetime of the reservation.
/// `release()` drops the listeners and hands back the port numbers
/// for immediate child-process binding. Concurrent reservations across
/// multiple nodes never collide because each reservation keeps its own
/// listeners alive until release.
///
/// Ports come from a band *below* the kernel's ephemeral range, not
/// from `:0`. An earlier version bound `127.0.0.1:0`, which allocates
/// inside `ip_local_port_range` (32768-60999 on a stock Linux). A
/// released port goes straight back into that pool, and the window
/// before the child binds is not "microseconds" as previously
/// documented -- the child binds its listeners progressively through
/// startup, so the NFS and native ports are still unbound a second or
/// more after `release()`. Meanwhile the harness is polling `/health`
/// and opening gRPC channels, each consuming an ephemeral port. The
/// kernel would hand a just-released reservation to one of those
/// outgoing connections and the server then died with
/// `EADDRINUSE`, taking the node -- and its cluster's leader election
/// -- with it. That is the load-dependent "flakiness" the `@flaky`
/// tags describe. A port the kernel never auto-assigns cannot be
/// stolen.
pub struct PortReservation {
    _listeners: Vec<std::net::TcpListener>,
    ports: ServerPorts,
}

impl PortReservation {
    /// Lowest port of the reservation band. Above the IANA
    /// system/registered split at 1024 and the services this repo
    /// documents around 9100, below the Linux ephemeral floor of 32768.
    const BAND_LO: u16 = 20_000;
    /// Exclusive upper bound, kept clear of the 32768 ephemeral floor.
    const BAND_HI: u16 = 32_700;

    /// Bind 7 TCP sockets from the non-ephemeral band and hold them open.
    pub fn allocate() -> Self {
        let mut listeners = Vec::with_capacity(7);
        let mut ports = Vec::with_capacity(7);
        // The cursor is process-global and only moves forward. It must NOT
        // be re-seeded per call: a reservation hands its ports to a child
        // that binds them progressively over ~1 s, so a second reservation
        // restarting at the same base finds those ports still unbound,
        // hands them out again, and both children race -- the S3 listener
        // loses and panics (`s3_server.rs:1440`), aborting the node. A
        // monotonic cursor gives every reservation a disjoint window.
        let span = u32::from(Self::BAND_HI - Self::BAND_LO);
        static CURSOR: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        // Seed once per process so two concurrent test binaries don't walk
        // in lockstep; afterwards every allocation advances the shared cursor.
        let start = CURSOR.fetch_add(7, std::sync::atomic::Ordering::Relaxed);
        let mut candidate = u32::from(Self::BAND_LO) + (start + std::process::id() * 7) % span;
        let mut attempts = 0u32;
        while ports.len() < 7 {
            attempts += 1;
            assert!(
                attempts < 4 * span,
                "no free ports in {}..{} after {attempts} attempts",
                Self::BAND_LO,
                Self::BAND_HI,
            );
            let port = u16::try_from(candidate).unwrap_or(Self::BAND_LO);
            candidate += 1;
            if candidate >= u32::from(Self::BAND_HI) {
                candidate = u32::from(Self::BAND_LO);
            }
            // An in-use port simply fails to bind; step past it. This is
            // also what keeps concurrent reservations in one process
            // disjoint, since each holds its listeners open.
            if let Ok(sock) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                ports.push(sock.local_addr().expect("local_addr").port());
                listeners.push(sock);
            }
        }
        Self {
            _listeners: listeners,
            ports: ServerPorts {
                grpc_data: ports[0],
                grpc_advisory: ports[1],
                s3_http: ports[2],
                nfs_tcp: ports[3],
                metrics: ports[4],
                raft: ports[5],
                ds_tcp: ports[6],
            },
        }
    }

    /// Drop the held listeners and return the port numbers. Call
    /// this immediately before spawning the child.
    #[must_use]
    pub fn release(self) -> ServerPorts {
        // `_listeners` drops here, freeing the ports for the child to bind.
        self.ports
    }

    /// Borrow the port numbers without releasing the listeners.
    /// Used to build env strings (KISEKI_RAFT_PEERS, etc.) that
    /// reference every node's ports while reservations are still live.
    #[must_use]
    pub fn ports(&self) -> &ServerPorts {
        &self.ports
    }
}

/// A running `kiseki-server` instance with network clients.
///
/// This is the ONLY way @integration steps should interact with the
/// system. It holds a gRPC channel and an HTTP client — steps use
/// these to make real requests and assert on real responses.
pub struct ServerHarness {
    /// The child process.
    process: Child,
    /// Tempdir for KISEKI_DATA_DIR — dropped on harness drop.
    data_dir: tempfile::TempDir,
    /// Allocated ports.
    pub ports: ServerPorts,
    /// gRPC channel to the data-path port.
    pub grpc: tonic::transport::Channel,
    /// HTTP client for S3 requests.
    pub http: reqwest::Client,
    /// S3 base URL.
    pub s3_base: String,
    /// Last response state from network calls.
    pub last_status: Option<u16>,
    pub last_body: Option<Vec<u8>>,
    pub last_etag: Option<String>,
    pub last_grpc_error: Option<String>,
    /// Name → value mappings for cross-step state (from responses only).
    pub response_state: HashMap<String, String>,
    /// The node's keyserver (GH #109). `Drop` kills the server first;
    /// the keyserver goes when this field drops.
    pub keyserver: crate::steps::keyserver_fixture::KeyserverFixture,
    /// The extra environment the server was started with, reused by
    /// [`Self::restart`].
    extra_env: Vec<(String, String)>,
}

impl Drop for ServerHarness {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Where the server's stdout and stderr go, as `(stdout, stderr)`. With
/// `KISEKI_HARNESS_LOG_DIR` set (the same knob `cluster_harness` reads)
/// both go to one file there, so a failed start leaves the server's own
/// account behind. Both are needed: the server logs through `tracing`,
/// which writes to stdout, and an early exit after a logged error prints
/// nothing to stderr (CI run 49795900420 left 208 empty stderr files).
/// Without the knob, stdout is discarded and stderr is piped, read only if
/// the server exits early.
fn output_sinks(s3_port: u16) -> (Stdio, Stdio) {
    if let Some(dir) = std::env::var_os("KISEKI_HARNESS_LOG_DIR") {
        let path = std::path::Path::new(&dir).join(format!("single-s3-{s3_port}.log"));
        // Append: a restart reuses the file and must not erase the run
        // before it.
        if let Ok(f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            if let Ok(g) = f.try_clone() {
                return (Stdio::from(g), Stdio::from(f));
            }
        }
    }
    (Stdio::null(), Stdio::piped())
}

impl ServerHarness {
    /// Spawn a kiseki-server with its keyserver and wait for readiness.
    pub async fn start() -> Result<Self, String> {
        let keyserver = crate::steps::keyserver_fixture::KeyserverFixture::start().await?;
        Self::start_with(keyserver, true, &[]).await
    }

    /// [`Self::start`] with extra environment for the server.
    pub async fn start_with_env(env: &[(&str, &str)]) -> Result<Self, String> {
        let keyserver = crate::steps::keyserver_fixture::KeyserverFixture::start().await?;
        Self::start_with(keyserver, true, env).await
    }

    /// GH #109: spawn a kiseki-server whose keyserver is **not running**.
    /// The node gives up waiting for its key after 1 s and comes up not
    /// ready. Waits for the metrics port only; start the keyserver with
    /// `self.keyserver.start_process()`.
    pub async fn start_with_keyserver_down() -> Result<Self, String> {
        let keyserver = crate::steps::keyserver_fixture::KeyserverFixture::prepare();
        Self::start_with(keyserver, false, &[]).await
    }

    async fn start_with(
        keyserver: crate::steps::keyserver_fixture::KeyserverFixture,
        await_s3: bool,
        extra_env: &[(&str, &str)],
    ) -> Result<Self, String> {
        let ports = ServerPorts::allocate();
        let data_dir = tempfile::tempdir().map_err(|e| format!("tempdir: {e}"))?;
        let extra_env: Vec<(String, String)> = extra_env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let child = Self::spawn_process(&keyserver, &ports, data_dir.path(), await_s3, &extra_env)?;

        let s3_base = format!("http://127.0.0.1:{}", ports.s3_http);
        let http = reqwest::Client::new();

        let mut harness = Self {
            process: child,
            data_dir,
            ports: ports.clone(),
            grpc: tonic::transport::Channel::from_static("http://[::]:1") // placeholder
                .connect_lazy(),
            http,
            s3_base,
            last_status: None,
            last_body: None,
            last_etag: None,
            last_grpc_error: None,
            response_state: HashMap::new(),
            keyserver,
            extra_env,
        };

        harness.wait_ready(await_s3).await?;
        Ok(harness)
    }

    fn spawn_process(
        keyserver: &crate::steps::keyserver_fixture::KeyserverFixture,
        ports: &ServerPorts,
        data_dir: &std::path::Path,
        await_s3: bool,
        extra_env: &[(String, String)],
    ) -> Result<Child, String> {
        let binary = Self::find_binary()?;

        let (out_sink, err_sink) = output_sinks(ports.s3_http);
        let mut cmd = Command::new(&binary);
        cmd.env_clear().envs(keyserver.node_env(1));
        if !await_s3 {
            cmd.env("KISEKI_MASTER_KEY_BOOT_WAIT_SECS", "1");
        }
        cmd.envs(extra_env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        cmd.env("KISEKI_DATA_ADDR", format!("127.0.0.1:{}", ports.grpc_data))
            .env(
                "KISEKI_ADVISORY_ADDR",
                format!("127.0.0.1:{}", ports.grpc_advisory),
            )
            .env("KISEKI_S3_ADDR", format!("127.0.0.1:{}", ports.s3_http))
            .env("KISEKI_NFS_ADDR", format!("127.0.0.1:{}", ports.nfs_tcp))
            // ADR-038 §D9: pNFS Data Server port. Default in
            // production is 2052; here we use the harness-allocated
            // ephemeral port so multiple servers don't collide.
            .env("KISEKI_DS_ADDR", format!("127.0.0.1:{}", ports.ds_tcp))
            .env(
                "KISEKI_METRICS_ADDR",
                format!("127.0.0.1:{}", ports.metrics),
            )
            .env("KISEKI_DATA_DIR", data_dir)
            .env("KISEKI_BOOTSTRAP", "true")
            .env("KISEKI_ALLOW_PLAINTEXT_NFS", "true")
            .env("KISEKI_INSECURE_NFS", "true")
            .env("KISEKI_NODE_ID", "1")
            .env("RUST_LOG", "warn")
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdout(out_sink)
            .stderr(err_sink)
            .spawn()
            .map_err(|e| format!("spawn kiseki-server at {}: {e}", binary.display()))
    }

    /// Wait for the data port, then (with `await_s3`) for the S3 gateway
    /// to accept a write.
    async fn wait_ready(&mut self, await_s3: bool) -> Result<(), String> {
        // Wait for gRPC readiness (60s).
        let grpc_addr = format!("http://127.0.0.1:{}", self.ports.grpc_data);
        let deadline = Instant::now() + Duration::from_secs(60);
        let channel = loop {
            match tonic::transport::Channel::from_shared(grpc_addr.clone())
                .unwrap()
                .connect()
                .await
            {
                Ok(ch) => break ch,
                Err(_) if Instant::now() < deadline => {
                    if let Ok(Some(status)) = self.process.try_wait() {
                        // Drain stderr so CI failures point at the
                        // real reason instead of "exit status: 1".
                        let mut stderr_buf = String::new();
                        if let Some(mut s) = self.process.stderr.take() {
                            use std::io::Read;
                            let _ = s.read_to_string(&mut stderr_buf);
                        }
                        let tail = if stderr_buf.len() > 4096 {
                            &stderr_buf[stderr_buf.len() - 4096..]
                        } else {
                            &stderr_buf
                        };
                        let log = std::env::var_os("KISEKI_HARNESS_LOG_DIR").map_or_else(
                            String::new,
                            |d| {
                                format!(
                                    "\nserver output: {}",
                                    std::path::Path::new(&d)
                                        .join(format!("single-s3-{}.log", self.ports.s3_http))
                                        .display()
                                )
                            },
                        );
                        return Err(format!(
                            "kiseki-server exited early: {status}\nstderr tail:\n{tail}{log}"
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(e) => return Err(format!("gRPC not ready within 60s: {e}")),
            }
        };
        self.grpc = channel;
        if !await_s3 {
            return Ok(());
        }

        // Wait for S3 bootstrap (30s).
        let probe_url = format!("{}/default/__probe__", self.s3_base);
        // Each probe is bounded, and one more always runs once the
        // deadline has passed: a probe task woken late (the runner is
        // shared by concurrent scenarios) must not give up without
        // asking again. Same shape as `cluster_harness::wait_for_admin`.
        let started = Instant::now();
        let deadline = started + Duration::from_secs(30);
        let mut probes = 0u32;
        let mut last: String;
        loop {
            probes += 1;
            let past_deadline = Instant::now() >= deadline;
            match self
                .http
                .put(&probe_url)
                .body("probe")
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => break,
                Ok(resp) => last = format!("HTTP {}", resp.status()),
                Err(e) => last = format!("request error: {e}"),
            }
            if past_deadline {
                return Err(format!(
                    "S3 gateway not ready within 30s ({probes} probes over {:?}; last: {last})",
                    started.elapsed()
                ));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        Ok(())
    }

    /// Stop the server gracefully and start it again on the same data
    /// dir, ports, keyserver and environment; wait until S3 accepts a
    /// write. For steps that check what survives a restart.
    ///
    /// # Errors
    /// The server did not come back.
    pub async fn restart(&mut self) -> Result<(), String> {
        self.restart_with_env(&[]).await
    }

    /// [`Self::restart`] with `overrides` replacing or adding to the
    /// extra environment, for this and later restarts.
    ///
    /// # Errors
    /// The server did not come back.
    pub async fn restart_with_env(&mut self, overrides: &[(&str, &str)]) -> Result<(), String> {
        for (k, v) in overrides {
            self.extra_env.retain(|(ek, _)| ek != k);
            self.extra_env.push(((*k).to_owned(), (*v).to_owned()));
        }
        self.stop();
        self.process = Self::spawn_process(
            &self.keyserver,
            &self.ports,
            self.data_dir.path(),
            true,
            &self.extra_env,
        )?;
        self.wait_ready(true).await
    }

    /// Build an S3 URL for the given path.
    /// The server's `KISEKI_DATA_DIR`. Steps that inspect what the server
    /// persisted (`I-K1`: no plaintext on a device) read it after
    /// [`Self::stop`]. The directory lives until the harness drops.
    #[must_use]
    pub fn data_dir(&self) -> &std::path::Path {
        self.data_dir.path()
    }

    /// Stop the server gracefully: SIGTERM, then up to 5 s for it to exit
    /// and flush its stores, then SIGKILL. Idempotent.
    pub fn stop(&mut self) {
        if matches!(self.process.try_wait(), Ok(Some(_))) {
            return;
        }
        #[cfg(target_os = "linux")]
        // SAFETY: `kill(2)` on our own child's pid; no memory is touched.
        unsafe {
            if let Ok(pid) = i32::try_from(self.process.id()) {
                libc::kill(pid, libc::SIGTERM);
            }
        }
        for _ in 0..100 {
            if matches!(self.process.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.process.kill();
        let _ = self.process.wait();
    }

    pub fn s3_url(&self, path: &str) -> String {
        format!("{}/{}", self.s3_base, path.trim_start_matches('/'))
    }

    /// Get an S3 client (kiseki-client RemoteHttpGateway) connected to
    /// the running server. Implements GatewayOps.
    pub fn s3_client(&self) -> kiseki_client::remote_http::RemoteHttpGateway {
        kiseki_client::remote_http::RemoteHttpGateway::new(&self.s3_base)
    }

    /// Get an NFSv4.1 client connected to the running server.
    pub fn nfs4_client(&self) -> kiseki_client::remote_nfs::v4::Nfs4Client {
        let addr = format!("127.0.0.1:{}", self.ports.nfs_tcp).parse().unwrap();
        kiseki_client::remote_nfs::v4::Nfs4Client::v41(addr)
    }

    /// Get an NFSv3 client connected to the running server.
    pub fn nfs3_client(&self) -> kiseki_client::remote_nfs::v3::Nfs3Client {
        let addr = format!("127.0.0.1:{}", self.ports.nfs_tcp).parse().unwrap();
        kiseki_client::remote_nfs::v3::Nfs3Client::new(addr)
    }

    /// Build an `AdvisoryServiceClient` over a fresh tonic Channel to
    /// the running server's advisory port. ADR-021 §3.b — the data-
    /// path workflow_ref validation needs a workflow declared via this
    /// service to find a hit.
    ///
    /// Returns `Err` when the channel can't be established (advisory
    /// port not bound, server crashed, etc.); the caller should treat
    /// any failure as scenario-fatal.
    pub async fn advisory_grpc_client(
        &self,
    ) -> Result<
        kiseki_proto::v1::workflow_advisory_service_client::WorkflowAdvisoryServiceClient<
            tonic::transport::Channel,
        >,
        String,
    > {
        let addr = format!("http://127.0.0.1:{}", self.ports.grpc_advisory);
        let channel = tonic::transport::Channel::from_shared(addr.clone())
            .map_err(|e| format!("invalid advisory addr {addr}: {e}"))?
            .connect()
            .await
            .map_err(|e| format!("advisory connect {addr}: {e}"))?;
        Ok(
            kiseki_proto::v1::workflow_advisory_service_client::WorkflowAdvisoryServiceClient::new(
                channel,
            ),
        )
    }

    /// Scrape the server's `/metrics` endpoint and return the body.
    /// Used by integration steps that assert on metrics surfaces
    /// (e.g. `kiseki_gateway_workflow_ref_writes_total`).
    pub async fn scrape_metrics(&self) -> Result<String, String> {
        let url = format!("http://127.0.0.1:{}/metrics", self.ports.metrics);
        let resp = self
            .http
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("metrics scrape {url}: {e}"))?;
        resp.text().await.map_err(|e| format!("metrics body: {e}"))
    }

    /// Send an ONC RPC call over TCP to the NFS port and return the
    /// reply body (after the record marker and RPC accept header).
    /// This is the building block for NFS @integration steps.
    pub fn nfs_rpc_call(
        &self,
        program: u32,
        version: u32,
        procedure: u32,
        body: &[u8],
    ) -> Result<Vec<u8>, String> {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let addr = format!("127.0.0.1:{}", self.ports.nfs_tcp);
        let mut stream = TcpStream::connect_timeout(&addr.parse().unwrap(), Duration::from_secs(5))
            .map_err(|e| format!("NFS TCP connect to {addr}: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        // Build ONC RPC call message (RFC 5531 §8)
        let xid: u32 = 0x4b495345; // "KISE"
        let mut rpc = Vec::new();
        rpc.extend_from_slice(&xid.to_be_bytes()); // xid
        rpc.extend_from_slice(&0u32.to_be_bytes()); // msg_type = CALL
        rpc.extend_from_slice(&2u32.to_be_bytes()); // rpc_vers = 2
        rpc.extend_from_slice(&program.to_be_bytes()); // prog
        rpc.extend_from_slice(&version.to_be_bytes()); // vers
        rpc.extend_from_slice(&procedure.to_be_bytes()); // proc
                                                         // AUTH_NONE credentials + verifier
        rpc.extend_from_slice(&0u32.to_be_bytes()); // cred flavor = AUTH_NONE
        rpc.extend_from_slice(&0u32.to_be_bytes()); // cred length = 0
        rpc.extend_from_slice(&0u32.to_be_bytes()); // verf flavor = AUTH_NONE
        rpc.extend_from_slice(&0u32.to_be_bytes()); // verf length = 0
        rpc.extend_from_slice(body);

        // Record marker: last fragment flag + length
        let marker = 0x8000_0000 | (rpc.len() as u32);
        stream
            .write_all(&marker.to_be_bytes())
            .map_err(|e| format!("write marker: {e}"))?;
        stream
            .write_all(&rpc)
            .map_err(|e| format!("write rpc: {e}"))?;
        stream.flush().map_err(|e| format!("flush: {e}"))?;

        // Read reply record marker
        let mut hdr = [0u8; 4];
        stream
            .read_exact(&mut hdr)
            .map_err(|e| format!("read reply marker: {e}"))?;
        let reply_marker = u32::from_be_bytes(hdr);
        let reply_len = (reply_marker & 0x7FFF_FFFF) as usize;

        // Read reply body
        let mut reply = vec![0u8; reply_len];
        stream
            .read_exact(&mut reply)
            .map_err(|e| format!("read reply body: {e}"))?;

        // Parse RPC reply header: xid(4) + msg_type(4) + reply_stat(4)
        // + verifier(8) + accept_stat(4) = 24 bytes minimum
        if reply.len() < 24 {
            return Err(format!("reply too short: {} bytes", reply.len()));
        }
        let reply_xid = u32::from_be_bytes(reply[0..4].try_into().unwrap());
        if reply_xid != xid {
            return Err(format!(
                "xid mismatch: expected {xid:#x}, got {reply_xid:#x}"
            ));
        }
        let accept_stat = u32::from_be_bytes(reply[20..24].try_into().unwrap());
        if accept_stat != 0 {
            return Err(format!("RPC rejected: accept_stat={accept_stat}"));
        }

        // Return everything after the 24-byte RPC accept header
        Ok(reply[24..].to_vec())
    }

    /// Establish an NFSv4.1 session: EXCHANGE_ID → CREATE_SESSION.
    /// Returns (client_id, session_id) for use in subsequent COMPOUNDs.
    pub fn nfs4_establish_session(&self) -> Result<(u64, [u8; 16]), String> {
        // --- Step 1: EXCHANGE_ID ---
        let mut exid_body = Vec::new();
        // COMPOUND: tag(0) + minor_version(1) + 1 op
        exid_body.extend_from_slice(&0u32.to_be_bytes()); // tag len
        exid_body.extend_from_slice(&1u32.to_be_bytes()); // minor_version = 1
        exid_body.extend_from_slice(&1u32.to_be_bytes()); // 1 op
        exid_body.extend_from_slice(&42u32.to_be_bytes()); // op EXCHANGE_ID
                                                           // verifier (8 bytes)
        exid_body.extend_from_slice(&[0u8; 8]);
        // owner_id (opaque): length + data
        let owner = b"bdd-test-client";
        exid_body.extend_from_slice(&(owner.len() as u32).to_be_bytes());
        exid_body.extend_from_slice(owner);
        // Pad to 4-byte boundary
        let pad = (4 - owner.len() % 4) % 4;
        exid_body.extend_from_slice(&vec![0u8; pad]);
        // flags = 0
        exid_body.extend_from_slice(&0u32.to_be_bytes());
        // state_protect = SP4_NONE (0)
        exid_body.extend_from_slice(&0u32.to_be_bytes());
        // impl_id array count = 0
        exid_body.extend_from_slice(&0u32.to_be_bytes());

        let reply = self.nfs_rpc_call(100003, 4, 1, &exid_body)?;
        // Parse: status(4) + tag_len(4) + numresults(4) + op(4) + status(4) + client_id(8)
        if reply.len() < 24 {
            return Err(format!("EXCHANGE_ID reply too short: {}", reply.len()));
        }
        let cmp_status = u32::from_be_bytes(reply[0..4].try_into().unwrap());
        if cmp_status != 0 {
            return Err(format!("EXCHANGE_ID COMPOUND failed: status={cmp_status}"));
        }
        let tag_len = u32::from_be_bytes(reply[4..8].try_into().unwrap()) as usize;
        let base = 8 + tag_len + ((4 - tag_len % 4) % 4) + 4; // after numresults
        let op_status = u32::from_be_bytes(reply[base + 4..base + 8].try_into().unwrap());
        if op_status != 0 {
            return Err(format!("EXCHANGE_ID op failed: status={op_status}"));
        }
        let client_id = u64::from_be_bytes(reply[base + 8..base + 16].try_into().unwrap());

        // --- Step 2: CREATE_SESSION ---
        let mut cs_body = Vec::new();
        cs_body.extend_from_slice(&0u32.to_be_bytes()); // tag len
        cs_body.extend_from_slice(&1u32.to_be_bytes()); // minor_version = 1
        cs_body.extend_from_slice(&1u32.to_be_bytes()); // 1 op
        cs_body.extend_from_slice(&43u32.to_be_bytes()); // op CREATE_SESSION
        cs_body.extend_from_slice(&client_id.to_be_bytes());
        cs_body.extend_from_slice(&1u32.to_be_bytes()); // sequence = 1
        cs_body.extend_from_slice(&0u32.to_be_bytes()); // flags = 0

        let reply = self.nfs_rpc_call(100003, 4, 1, &cs_body)?;
        if reply.len() < 24 {
            return Err(format!("CREATE_SESSION reply too short: {}", reply.len()));
        }
        let cmp_status = u32::from_be_bytes(reply[0..4].try_into().unwrap());
        if cmp_status != 0 {
            return Err(format!(
                "CREATE_SESSION COMPOUND failed: status={cmp_status}"
            ));
        }
        let tag_len = u32::from_be_bytes(reply[4..8].try_into().unwrap()) as usize;
        let base = 8 + tag_len + ((4 - tag_len % 4) % 4) + 4;
        let op_status = u32::from_be_bytes(reply[base + 4..base + 8].try_into().unwrap());
        if op_status != 0 {
            return Err(format!("CREATE_SESSION op failed: status={op_status}"));
        }
        let mut session_id = [0u8; 16];
        session_id.copy_from_slice(&reply[base + 8..base + 24]);

        Ok((client_id, session_id))
    }

    /// Find the kiseki-server binary.
    fn find_binary() -> Result<PathBuf, String> {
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
}
