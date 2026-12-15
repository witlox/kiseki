# Transport Layer

The `kiseki-transport` crate provides a pluggable transport abstraction
for bidirectional byte-stream connections. It ships with a TCP+TLS
reference implementation and feature-flagged support for HPC fabric
transports.

---

## Transport trait

The `Transport` trait is the core abstraction:

```rust
// crates/kiseki-transport/src/traits.rs
pub trait Connection: AsyncRead + AsyncWrite + Send + Unpin + 'static {
    fn peer_identity(&self) -> &PeerIdentity;
    fn remote_addr(&self) -> SocketAddr;
}

pub trait Transport: Debug + Send + Sync + 'static {
    type Conn: Connection;
    fn connect(&self, addr: SocketAddr)
        -> impl Future<Output = Result<Self::Conn, TransportError>> + Send;
    fn name(&self) -> &'static str;
}
```

`kiseki-server` and `kiseki-client` depend on `kiseki-transport`. Raft
does **not**: `kiseki-raft` has its own TCP transport
(`kiseki-raft/src/tcp_transport.rs`), which the server runs without TLS
— see [Raft: transport and security](raft.md#transport-and-security).

---

## TCP+TLS (reference implementation)

The `TcpTlsTransport` is always available and serves as the universal
fallback:

- **mTLS**: Cluster CA validation with per-tenant certificates (I-Auth1,
  I-K13)
- **SPIFFE**: SAN-based SVID validation for workload identity (I-Auth3)
- **CRL**: `TlsConfig::server_config_with_crl` accepts a revocation
  list, but **the server never applies one**: `KISEKI_CRL_PATH` is parsed
  into the config and then only copied, never passed to a TLS builder, so
  a revoked certificate keeps access
  ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) #7)
- **Connection pooling**: Configurable pool size per peer
- **Keepalive**: TCP keepalive for connection health
- **Timeouts**: Configurable connect, read, and write timeouts

Configuration: `TlsConfig` with CA cert, node cert, node key, and
optional CRL path.

---

## RDMA verbs (feature: `verbs`)

Native InfiniBand and RoCEv2 support for low-latency HPC fabrics:

- **InfiniBand**: Direct RDMA over InfiniBand fabric (`VerbsIb`)
- **RoCEv2**: RDMA over Converged Ethernet (`VerbsRoce`)
- **Device selection**: Auto-detects the first available IB device, or
  uses the device named in `KISEKI_IB_DEVICE`
- **Zero-copy**: RDMA read/write for chunk data transfer

The verbs module uses `unsafe` code for FFI calls to `libibverbs`.
Each unsafe block has a per-block SAFETY comment.

---

## CXI/libfabric (feature: `cxi`)

HPE Slingshot fabric support via libfabric:

- **CXI provider**: Lowest-latency transport on Slingshot-equipped systems
- **libfabric**: Uses the libfabric API (`fi_*` calls) for fabric
  operations
- **Feature-flagged**: Only compiled when `cxi` feature is enabled

The CXI module uses `unsafe` code for FFI calls to libfabric.

---

## FabricSelector

The `FabricSelector` provides priority-based transport selection with
automatic failover:

```
Priority 0: CXI        (Slingshot, lowest latency)
Priority 1: VerbsIb    (InfiniBand)
Priority 2: VerbsRoce  (RoCEv2)
Priority 3: TcpTls     (always available, universal fallback)
```

At boot, the selector probes for available transports (hardware presence
check). On connection, it selects the highest-priority available transport.
On failure, it falls back to the next-best transport.

The `TransportHealthTracker` monitors transport health and marks transports
as unhealthy after repeated failures, temporarily removing them from
selection until they recover.

---

## GPU-direct (planned)

Future support for direct GPU memory access:

- **NVIDIA cuFile** (feature: `gpu-cuda`): GPUDirect Storage for direct
  NVMe-to-GPU data transfer
- **AMD ROCm** (feature: `gpu-rocm`): ROCm-based GPU direct access

These features bypass CPU memory for chunk data, reducing latency for
AI training workloads.

---

## NUMA-aware thread pinning

The `NumaTopology` module provides NUMA-aware thread pinning for optimal
memory locality:

- Auto-detects NUMA topology on Linux via `sched_setaffinity`
- Pins I/O threads to the NUMA node closest to the network device
- Reduces cross-NUMA memory access latency for high-throughput workloads

---

## Metrics and health

The transport layer exports Prometheus metrics via `TransportMetrics`:

- Connection count per transport type
- Bytes sent/received per transport
- Connection errors and failover events
- Latency histograms per transport

Health tracking (`TransportHealthTracker`) provides per-transport health
status for the selector's failover decisions.

---

## Invariant mapping

| Invariant | What `TcpTlsTransport` provides | Shipped gaps |
|---|---|---|
| I-K2 | TLS on connections made through it | The server enables TLS only when `KISEKI_CA_PATH`, `KISEKI_CERT_PATH` and `KISEKI_KEY_PATH` are all set, otherwise plaintext; the chunk fabric falls back to plaintext if its TLS build fails (`runtime.rs`); Raft never uses TLS; `kiseki-client mount` connects with `connect_plaintext` |
| I-K13 | mTLS with Cluster CA validation | Not on Raft, nor on the FUSE client's native connection |
| I-Auth1 | Client certificate required | As for I-K13; revocation not applied (see CRL above) |
| I-Auth3 | SPIFFE SVID validation via SAN matching (RFC 3986 percent-decode & SAN uniqueness proven in `inplace_spiffe_san_kernel`; see [Formal Verification](formal-verification.md)) | — |

Confidentiality on the wire is part of clause (N) of
[The Correctness Theorem](theorem.md), whose adversaries include the
network observer (A-E4).
