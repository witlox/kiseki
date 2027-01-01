#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Port reservation for spawned `kiseki-server` processes.
//!
//! Dependency-free so `tests/ports.rs` can include it as an ordinary
//! test target: the acceptance binary runs with `harness = false`, so
//! a `#[test]` beside the cucumber steps would never run.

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
    /// Advisory TCP stream (`KISEKI_ADVISORY_STREAM_ADDR`, default
    /// `:9102`). Unset, every node raced for 9102.
    pub advisory_stream: u16,
    /// Native TCP-framed binding (`KISEKI_NATIVE_TCP_ADDR`, ADR-042 §2.2,
    /// default `:9103`). Unset, every node raced for 9103.
    pub native_tcp: u16,
    /// Cluster management listener (`KISEKI_MGMT_ADDR`, D38b S1). Bound
    /// only by a node started with `KISEKI_MGMT_ADDR=per-node`; reserved
    /// for every node so a cluster can opt in without a second layout.
    pub grpc_mgmt: u16,
    /// The sealed link (`KISEKI_NATIVE_SEALED_ADDR`, ADR-056). Bound on a cluster that has TLS.
    pub sealed_link: u16,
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

/// The offset at which `kiseki-server` binds its TCP-framed fabric
/// listener: `0.0.0.0:(grpc_data + 50)` (`runtime.rs`,
/// `fabric_tcp_port_offset`). Keep in step with the server.
pub const FABRIC_TCP_OFFSET: u16 = 50;

/// Holds 11 bound `TcpListener`s for the lifetime of the reservation,
/// plus another on the node's fabric port (`grpc_data +
/// FABRIC_TCP_OFFSET`), which the server binds but `ServerPorts` does
/// not name. `release()` drops the listeners and hands back the port
/// numbers for immediate child-process binding. Concurrent reservations
/// across multiple nodes never collide because each reservation keeps
/// its own listeners alive until release, and no reservation ever hands
/// out a port that is some node's fabric port (GH #361).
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

    /// Bind 11 TCP sockets from the non-ephemeral band and hold them open.
    pub fn allocate() -> Self {
        let mut listeners = Vec::with_capacity(12);
        let mut ports = Vec::with_capacity(11);
        // The cursor is process-global and only moves forward. It must NOT
        // be re-seeded per call: a reservation hands its ports to a child
        // that binds them progressively over ~1 s, so a second reservation
        // restarting at the same base finds those ports still unbound,
        // hands them out again, and both children race -- the S3 listener
        // loses and panics (`s3_server.rs:1440`), aborting the node. A
        // monotonic cursor gives every reservation a disjoint window.
        //
        // The cursor records where the previous reservation *ended*, not
        // where it started plus 7 (GH #361). A reservation that skips a busy
        // or fabric port spans more than 7 ports; with a fixed stride the
        // next one began inside it and handed out a port that had been
        // released but not yet bound. The lock is held for the whole
        // allocation, which is a few dozen `bind` calls.
        let mut cursor = Cursor::lock();
        while ports.len() < 11 {
            let (port, sock) = cursor.next_free();
            if ports.is_empty() {
                // The data port: its fabric port must be free too, and is
                // held with the reservation. The server binds it on
                // 0.0.0.0, so probe there.
                let Some(fabric) = port.checked_add(FABRIC_TCP_OFFSET) else {
                    continue;
                };
                let Ok(fabric_sock) = std::net::TcpListener::bind(("0.0.0.0", fabric)) else {
                    continue;
                };
                kept_ports().lock().unwrap().insert(fabric);
                listeners.push(fabric_sock);
            }
            ports.push(sock.local_addr().expect("local_addr").port());
            listeners.push(sock);
        }
        drop(cursor);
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
                advisory_stream: ports[7],
                native_tcp: ports[8],
                grpc_mgmt: ports[9],
                sealed_link: ports[10],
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

/// Where the next port is looked for. It is locked for a whole allocation.
struct Cursor(std::sync::MutexGuard<'static, Option<u32>>);

impl Cursor {
    fn lock() -> Self {
        static CURSOR: std::sync::Mutex<Option<u32>> = std::sync::Mutex::new(None);
        Self(
            CURSOR
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    /// The next port of the band that is free and not kept for somebody.
    fn next_free(&mut self) -> (u16, std::net::TcpListener) {
        const LO: u16 = PortReservation::BAND_LO;
        const HI: u16 = PortReservation::BAND_HI;
        let span = u32::from(HI - LO);
        for _ in 0..span {
            // Seed once per process so two concurrent test binaries don't walk
            // in lockstep; afterwards each allocation resumes where the last
            // ended.
            let candidate = self
                .0
                .unwrap_or_else(|| u32::from(LO) + (std::process::id() * 7) % span);
            let next = candidate + 1;
            *self.0 = Some(if next < u32::from(HI) {
                next
            } else {
                u32::from(LO)
            });
            let port = u16::try_from(candidate).unwrap_or(LO);
            // GH #361: a port that is some node's fabric port is never
            // handed out, whether or not that node has bound it yet. The
            // monotonic cursor reaches a node's `grpc_data + 50` about
            // seven reservations later; while that node is still booting
            // the port probes free, and the two children then race for it.
            if kept_ports().lock().unwrap().contains(&port) {
                continue;
            }
            // An in-use port simply fails to bind; step past it. This is
            // also what keeps concurrent reservations in one process
            // disjoint, since each holds its listeners open.
            if let Ok(sock) = std::net::TcpListener::bind(("127.0.0.1", port)) {
                return (port, sock);
            }
        }
        panic!("no free ports in {LO}..{HI}");
    }
}

/// A port for a process that a scenario stops and starts again. Nobody else
/// gets it meanwhile, neither from here nor from the kernel.
///
/// The keyserver once had one of the kernel's ephemeral ports. While it was
/// stopped, the traffic recorder of another scenario's cluster got the port:
/// the keyserver could not come back, and the TLS hellos meant for it went to
/// that cluster's Raft port (CI run 51920049816).
pub fn lasting_port() -> u16 {
    let (port, _) = Cursor::lock().next_free();
    kept_ports().lock().unwrap().insert(port);
    port
}

/// Ports that are never handed out: every fabric port (`grpc_data +
/// FABRIC_TCP_OFFSET`) this process has assigned to a node (GH #361), and
/// those of [`lasting_port`].
fn kept_ports() -> &'static std::sync::Mutex<std::collections::HashSet<u16>> {
    static KEPT: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<u16>>> =
        std::sync::OnceLock::new();
    KEPT.get_or_init(Default::default)
}
