# System Overview

Kiseki is a distributed storage system designed for HPC and AI workloads.
It provides a unified data fabric with POSIX (FUSE), NFS, and S3 access
paths, two-layer encryption, and pluggable HPC transports
(CXI/Slingshot, InfiniBand, RoCEv2). Tenant-controlled crypto-shred is
specified (I-K5) but has no production caller today.

What the system must guarantee is stated once in
[The Correctness Theorem](theorem.md): the filesystem is the fold of a
replicated, append-only log over a durable base, and every other store
is a cache of it. This page describes the shipped structure; where it
falls short of the theorem it says so, and the defects are tracked in
[`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

## Workspace structure

The codebase is a single Rust workspace with 24 crates (22 production
+ 2 test-only):

| Crate | Purpose |
|---|---|
| `kiseki-common` | Shared types, HLC, identifiers, errors, verified scalar kernels |
| `kiseki-proto` | Generated protobuf/gRPC code and Native Gateway decision kernel |
| `kiseki-tracing` | OpenTelemetry tracing helpers (span macros, exporter glue) |
| `kiseki-crypto` | AEAD (AES-256-GCM), envelope encryption, chunk-ID derivation; FIPS mode opt-in via the `fips` feature (off by default) |
| `kiseki-raft` | Shared Raft config, fjall log store, TCP transport |
| `kiseki-transport` | Transport abstraction: TCP+TLS, RDMA verbs, CXI/libfabric |
| `kiseki-log` | Log context: delta ordering, shard lifecycle, Raft consensus |
| `kiseki-block` | Raw block device I/O, bitmap allocator, superblock (ADR-029) |
| `kiseki-chunk` | Chunk storage: placement, erasure coding, GC, device management |
| `kiseki-chunk-cluster` | Cross-node chunk replication: gRPC fabric peers, EC fan-out, scrub (Phase 16) |
| `kiseki-composition` | Composition context: namespace, refcount, multipart, persistent CompositionStore (ADR-040) |
| `kiseki-view` | View materialization: stream processors, MVCC pins |
| `kiseki-gateway` | Protocol gateway: Native gRPC/TCP/CXI (ADR-042), NFSv3/v4.1, pNFS Flex Files (ADR-038/039), S3 |
| `kiseki-fuse-sys` | Low-level FFI bindings to `libfuse3` (`fuse_lowlevel.h`, ADR-043) |
| `kiseki-fuse` | Safe Rust FUSE session, reply discipline, async bridge, zeroization, watchdog (ADR-043) |
| `kiseki-client` | Native client: FUSE mount, C FFI, transport selection, client-side cache, pooled NFSv3/v4 clients |
| `kiseki-keymanager` | System key store, tenant KMS provider implementations, Raft key store (the server runs the per-node `PersistentKeyStore`; the Raft store is not wired) |
| `kiseki-audit` | Append-only audit log with per-tenant shards (the server runs the in-memory `AuditLog`; records do not survive a restart) |
| `kiseki-advisory` | Workflow advisory: hints, telemetry, budgets (ADR-020/021) |
| `kiseki-backup` | Snapshot + restore: FS / S3 backends, AES-GCM-sealed (ADR-016) |
| `kiseki-control` | Control plane: tenancy, IAM, policy, federation |
| `kiseki-server` | Storage node binary (composes all server-side crates) |
| `kiseki-acceptance` | BDD acceptance tests (cucumber-rs) — test-only |
| `kiseki-profile` | Single-node profile-driver matrix (5 protocols × 3 shapes) — test-only |

## Bounded contexts

The domain is organized into eight bounded contexts
(`specs/domain-model.md`), each with a distinct responsibility, failure
domain, and scaling concern:

1. **Log** -- Delta ordering, Raft consensus, shard lifecycle
2. **Chunk Storage** -- Encrypted chunk persistence, placement, EC, GC
3. **Composition** -- Tenant-scoped metadata assembly, namespace management
4. **View Materialization** -- Protocol-shaped materialized projections
5. **Protocol Gateway** -- NFS and S3 wire protocol translation
6. **Native Client** -- Client-side library on compute nodes: FUSE, native API, transport selection, cache
7. **Key Management** -- System DEK/KEK, tenant KMS providers, crypto-shred
8. **Control Plane** -- Tenancy, IAM, quota, policy, federation

**Workflow Advisory** is cross-cutting, not a bounded context, and
**Block I/O** handles raw device management underneath chunk storage.

## Data path

```
Client (plaintext) ──► Gateway (encrypts)
                              │
                              ▼
                         Composition
                         (assemble chunks, record delta)
                              │
               ┌──────────────┴──────────────┐
               ▼                             ▼
     Intent store → Log (Raft)          Chunk Storage
     (quorum-durable intent;            (write encrypted
      Raft orders it later)              chunk to device)
```

**Write path**: The gateway encrypts chunk data with a system DEK; the
tenant KEK wraps access to it. On the shipped system this is the gateway
for every client, the FUSE client included — it sends plaintext, and
client-side encryption (domain model §6) is specified, not built. The
composition layer assembles chunk references and records a delta. For
S3, object and native writes the acknowledgement comes once the chunks
(I-L5) and the delta's intent are durable on a quorum of replicas
(I-L2, ADR-047); Raft incorporates the intent into the shard log
afterwards. POSIX surfaces apply synchronously. Until incorporation the
write lives in the intent set (theorem [D2b](theorem.md)).

**Read path**: The client issues a view lookup. The view is derived from
the shard's truth — the shard base plus the retained deltas (I-V1,
theorem D4–D5). The view resolves chunk references. Chunks are read from
devices, decrypted, and returned to the client.

## Control path

```
Admin ──► Control Plane (gRPC)
              │
              ├── Tenant / Namespace / Quota / Policy
              ├── Flavor management
              ├── Federation (async cross-site)
              └── Advisory policy (hint budgets, profiles)
```

The control plane manages tenant lifecycle, IAM, quotas, compliance tags,
placement policy, and federation. It communicates with storage nodes via
gRPC on the management network. The `kiseki-control` crate depends only
on `kiseki-common`, `kiseki-proto` and `kiseki-tracing` (crate-graph
firewall, ADR-027); it is linked into `kiseki-server`, not shipped as a
separate binary.

## Advisory path (ADR-020)

```
Client ──hints──► Advisory Runtime ──telemetry──► Client
                      │
                      ├── Route hints to Chunk / View / Composition
                      ├── Emit caller-scoped telemetry feedback
                      └── Audit advisory events
```

The workflow advisory system is a cross-cutting concern (not a bounded
context). It carries two flows over a bidirectional gRPC channel per
declared workflow:

- **Hints** (client to storage): advisory steering signals for prefetch,
  affinity, priority, and phase-adaptive tuning. Never authoritative (I-WA1).
- **Telemetry feedback** (storage to client): caller-scoped signals about
  backpressure, locality, materialization lag, and QoS headroom (I-WA5).

The advisory runtime runs on a dedicated tokio runtime, isolated from the
data path. Advisory failures never block data-path operations (I-WA2).

## Network ports

| Port | Purpose |
|---|---|
| 9100 | Data-path gRPC (Log, Chunk, Composition, View, Discovery) |
| 9101 | Advisory gRPC (WorkflowAdvisoryService) |
| 9102 | Advisory stream (`KISEKI_ADVISORY_STREAM_ADDR`) |
| 9000 | S3 HTTP gateway |
| 2049 | NFS MDS (v3 + v4.1 + v4.2) |
| 111 | Portmapper (`KISEKI_PORTMAP_ADDR`; `disabled` turns it off) |
| 2052 | pNFS Data Server (NFSv4.1 Flex Files layout) |
| 9090 | Prometheus metrics + health + admin UI |
| — | Raft (`KISEKI_RAFT_ADDR`; no default). **Plaintext TCP** — see [Raft](raft.md#transport-and-security) |

Defaults from `crates/kiseki-server/src/config.rs`. TLS on these
listeners is enabled only when `KISEKI_CA_PATH`, `KISEKI_CERT_PATH` and
`KISEKI_KEY_PATH` are all set; otherwise the server runs plaintext.

## Binaries

| Binary | Contents | Deployment |
|---|---|---|
| `kiseki-server` | Log, Chunk, Composition, View, Gateway, Audit, Advisory, control plane, per-node key store | Every storage node |
| `kiseki-client` | Client CLI: staging, cache, FUSE mount (`kiseki-client mount`) | Compute nodes |
| `kiseki-admin` | Remote administration CLI over the REST API (`:9090`) | Operator workstation |
| `kiseki-storage` | gRPC client for `StorageAdminService` (ADR-025) | Operator workstation |

There is no separate key-server or control-plane binary. ADR-007's
Raft-replicated key manager exists as `OpenRaftKeyStore` in
`kiseki-keymanager` but is not wired into the server.

## Formal verification

24 Anneal units prove per-function contracts of 153 production Rust
functions against their compiled MIR
([Anneal](https://github.com/google/anneal), `make verify-lean`), with
zero code duplication between `crates/` and `verification/`. 14 Lean 4
protocol modules (93 replayed theorems) prove lemma-level statements
over abstract models that are bound to no production code. 202 of the
211 invariants are named by some `.lean` file: that counts attribution,
not enforcement, and a proven kernel function is not necessarily called
by the shipped path. The [correctness theorem](theorem.md) is not
mechanized (its §8). See
[Formal Verification (Lean 4)](formal-verification.md).
