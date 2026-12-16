# Kiseki

Kiseki is a distributed storage system built for HPC and AI workloads.
It provides a unified data plane that serves files and objects through
multiple protocol gateways (S3, NFS, FUSE) while handling encryption,
replication, and caching transparently.

What Kiseki must guarantee is stated once, as a theorem, in
[The Correctness Theorem](architecture/theorem.md). The architecture and
security pages describe the design that statement requires (the soll).
The administration, API, guide, operations and performance pages describe
how the current build is run (the ist); each says it has not been
re-checked against the code. Where the shipped system falls short of the
soll, the gap is tracked in `specs/escalations/`, as summarised below.

> **Known gaps in the shipped system (2026-12-15).** Several features
> below are specified but not enforced. Verified against source and
> tracked in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md):
> S3 authentication is not enforced; Raft is plaintext unless TLS is configured; the
> audit log is in memory and lost on restart; the system key manager is
> per node, not Raft-replicated, and is "bootstrapped with a fixed key"
> per the code's own comment; crypto-shred has no production caller;
> certificate revocation (`KISEKI_CRL_PATH`) is checked by the storage
> node's TLS listeners but not by the keyserver's gRPC listener (#339);
> NFSv4 WRITE replies `FILE_SYNC` while buffering, so NFSv4 data is
> durable only after CLOSE. Do not expose the S3 or Raft ports to untrusted
> networks.

## Key Features

- **S3 and NFS gateways** -- access the same data through S3-compatible
  HTTP, NFSv3/v4.2, or a native FUSE mount. Protocol gateways translate
  wire protocols into operations on the shared log-structured data model.

- **Client-side cache with staging** -- a two-tier cache (L1 in-memory,
  L2 local NVMe) on compute nodes eliminates repeated fabric traversals.
  Three modes (pinned, organic, bypass) match the dominant workload
  patterns: epoch-reuse training, mixed inference, and streaming ingest.

- **Per-shard Raft consensus** -- every shard is a single-tenant Raft
  group. Deltas (metadata mutations) are totally ordered within a shard.
  S3, object and native writes are acknowledged once the delta's intent
  and its chunks are durable on a quorum, before Raft orders it
  (ADR-047); POSIX surfaces apply synchronously.

- **Erasure coding and placement** -- chunks are stored across affinity
  pools with configurable EC profiles. The placement engine distributes
  data across device classes (fast-NVMe, bulk-NVMe) and rebuilds lost
  chunks from parity.

- **Encryption at rest** -- always-on, two-layer envelope encryption.
  System DEKs (AES-256-GCM via aws-lc-rs) encrypt chunk data; tenant
  KEKs wrap the DEKs for access control. FIPS mode is **opt-in and off
  by default**: it needs the `kiseki-crypto/fips` build feature and
  `KISEKI_CHUNK_HASH=sha256` (the default chunk hash, BLAKE3, is not
  FIPS-approved). Tenant KMS: ADR-028 specifies five backends
  (Internal, Vault, KMIP 2.1, AWS KMS, PKCS#11). Internal, Vault, AWS,
  GCP and Azure providers exist in `kiseki-keymanager` but every one is
  constructed only in tests; KMIP and PKCS#11 are not built. The server
  uses a per-node key store (`PersistentKeyStore`).

- **Fabric transports** -- `kiseki-transport` provides libfabric/CXI
  (Slingshot) and RDMA verbs behind feature flags, plus TCP+TLS, with a
  priority-based selector. GPU-direct is planned, not built. The shipped
  `kiseki-client mount` connects over plaintext TCP and sends plaintext:
  the server encrypts. Client-side encryption is specified
  (domain model §6), not built.

- **Multi-tenant isolation** -- tenant hierarchy
  (organization / project / workload) with per-level quotas, compliance
  tags, and key isolation. Shards are single-tenant. Cross-tenant data
  access is out of scope by design. Under default dedup, whether two
  tenants hold the same plaintext, and plaintext lengths, are
  observable by design (I-T1; theorem D12). Org/workload quotas are
  specified (I-T2) but not enforced: `check_quota_consumption` has no
  caller.

- **OIDC and mTLS authentication** -- Keycloak (or any OIDC provider)
  for identity; Cluster CA-signed mTLS certificates for data-fabric
  authentication. Certificates work on the SAN with no control plane
  access needed on the hot path. TLS is enabled only when
  `KISEKI_CA_PATH`, `KISEKI_CERT_PATH` and `KISEKI_KEY_PATH` are all
  set; with TLS configured, Raft requires mTLS with storage-node certificates — see
  [Security Model](security/model.md#encryption-in-transit).

- **Post-quantum key exchange** -- TLS 1.3 handshakes negotiate the
  hybrid group X25519MLKEM768 (ML-KEM-768 per FIPS 203 concatenated
  with classical X25519), so recorded TLS traffic is not exposed to
  harvest-now-decrypt-later. This protects only connections that use
  TLS; Raft traffic does not. Signatures remain ECDSA P-256 by design --
  see [Security Model](security/model.md#post-quantum-posture).

- **Workflow advisory** -- a bidirectional advisory channel carries
  workload hints (access pattern, prefetch range, priority) inbound and
  telemetry feedback (backpressure, locality, staleness) outbound. The
  advisory path is side-by-side with the data path -- it never blocks or
  delays data operations.

- **Formal verification (Lean 4 + Anneal)** -- the [correctness
  theorem](architecture/theorem.md) is mechanized: its safety clauses
  (T)(O)(D)(R)(I)(N)(A) are derived in Lean from the invariants they rest
  on, and shown jointly satisfiable. Progress (P) is stated, not proved.
  Protocol modules prove properties of abstract models and are bridged to
  the theorem's lemmas. Separately, Anneal proves contracts of individual
  production Rust functions against their compiled MIR. A proof says what
  the design guarantees; whether the shipped code calls a proven function
  is a separate question. See
  [Formal Verification (Lean 4)](architecture/formal-verification.md).

## Architecture at a Glance

Kiseki is a single-language Rust system organized as 22 production
crates in a Cargo workspace, plus 2 test-only crates (total 24):

| Layer | Crates |
|-------|--------|
| Foundation | `kiseki-common`, `kiseki-proto`, `kiseki-crypto`, `kiseki-transport`, `kiseki-tracing` |
| Data path | `kiseki-log`, `kiseki-block`, `kiseki-chunk`, `kiseki-chunk-cluster`, `kiseki-composition`, `kiseki-view` |
| Backup / DR | `kiseki-backup` (ADR-016: FS + S3 backends, AES-GCM-sealed snapshots) |
| Protocol | `kiseki-gateway` (Native gRPC/TCP/CXI, NFSv3/v4.1/pNFS, S3) |
| Client | `kiseki-client` (FUSE, C FFI, Python via PyO3), `kiseki-fuse`, `kiseki-fuse-sys` |
| Infrastructure | `kiseki-raft`, `kiseki-keymanager`, `kiseki-audit`, `kiseki-advisory`, `kiseki-control` |
| Integration | `kiseki-server` |
| Test-only | `kiseki-acceptance` (BDD/cucumber), `kiseki-profile` (perf-driver) |

The data model is log-structured: mutations are recorded as **deltas**
appended to per-shard Raft logs. **Compositions** describe how
content-addressed, encrypted **chunks** assemble into files or objects.
**Views** are materialized projections of shard state, maintained
incrementally by stream processors and served by protocol gateways.

Binaries produced (`[[bin]]` targets):

| Binary | Crate | Role |
|--------|-------|------|
| `kiseki-server` | `kiseki-server` | Storage node (log + chunk + composition + view + gateways + audit + advisory + key store) |
| `kiseki-admin` | `kiseki-server` | Remote cluster-administration CLI (REST API on `:9090`) |
| `kiseki-storage` | `kiseki-server` | gRPC client for `StorageAdminService` (ADR-025) |
| `kiseki-client` | `kiseki-client` | Client CLI: staging, cache management, FUSE mount (`kiseki-client mount`) |
| `kiseki-profile` | `kiseki-profile` | Test-only performance driver |

There is no separate key-server or control-plane binary: the
`kiseki-control` crate is a library linked into `kiseki-server`, and the
system key manager runs per node inside it (not Raft-replicated — see
the known-gaps note above).

## Target Workloads

| Workload | How Kiseki helps |
|----------|-----------------|
| **LLM training** | Tokenized datasets staged once per job, served from local NVMe cache across epochs. Pinned cache mode prevents eviction. |
| **LLM inference** | Model weights cold-started into cache on first load, then served locally for all replicas on the node. |
| **Climate / weather simulation** | Boundary conditions staged with hard deadline via Slurm prolog. Input files cached; checkpoint writes bypass the cache. |
| **HPC checkpoint/restart** | Checkpoint writes go straight to canonical (bypass mode). Restart reads benefit from organic caching if the same node is reused. |

## Quick Links

- [Getting Started](guide/getting-started.md) -- Docker Compose quickstart
- [S3 API](guide/s3-api.md) -- supported operations, examples
- [NFS Access](guide/nfs-access.md) -- NFSv3/v4.2 mount instructions
- [FUSE Mount](guide/fuse-mount.md) -- native client mount
- [Python SDK](guide/python-sdk.md) -- PyO3 bindings
- [Client Cache & Staging](guide/client-cache.md) -- ADR-031 cache modes
- [Formal Verification (Lean 4)](architecture/formal-verification.md) -- Anneal MIR & Lean 4 protocol proofs
- [The Correctness Theorem](architecture/theorem.md) -- what every other page serves
