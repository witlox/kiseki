# System Overview

Kiseki is a distributed storage system for HPC and AI workloads. The
same data can be reached through a mount (FUSE), NFS, S3 and a native
API. It is encrypted in two layers, so that a tenant can make its own data
unreadable. All of this runs over TCP with TLS. Code for InfiniBand, RoCE and
Slingshot exists, and [no program uses it](transports.md).

What the system must guarantee is stated once, in
[The Correctness Theorem](theorem.md): the filesystem is the fold of a
replicated, append-only log over a durable base, and every other store
is a projection of it. This page describes the design that discharges
the theorem, and says where something is designed and not built. What is known
to be broken is in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations).

## Bounded contexts

The domain has eight bounded contexts
([`specs/domain-model.md`](https://github.com/witlox/kiseki/blob/main/specs/domain-model.md)),
each with its own responsibility, failure domain and scaling concern:

1. **Log**: delta ordering, Raft consensus per shard, shard lifecycle.
2. **Chunk Storage**: encrypted chunk persistence, placement, EC, GC.
3. **Composition**: tenant-scoped assembly of chunks into files and
   objects; namespace management.
4. **View Materialization**: protocol-shaped projections of shards.
5. **Protocol Gateway**: NFS and S3 wire-protocol translation.
6. **Native Client**: the client on compute nodes (FUSE, native API,
   cache).
7. **Key Management**: the system master key, tenant KMS providers,
   rotation, crypto-shred.
8. **Control Plane**: tenancy, IAM, quota, policy, placement.

**Workflow Advisory** is cross-cutting, not a bounded context. **Block
I/O** manages raw devices underneath Chunk Storage (ADR-029). See
[Bounded Contexts](bounded-contexts.md) for each context's invariants.

## Workspace structure

The system is a single Rust workspace (ADR-027). The context-to-crate
map is
[`specs/architecture/module-graph.md`](https://github.com/witlox/kiseki/blob/main/specs/architecture/module-graph.md):

| Crate | Purpose |
|---|---|
| `kiseki-common` | Shared types, HLC, identifiers, errors, advisory domain types (ADR-021) |
| `kiseki-proto` | Generated protobuf/gRPC code; the wire boundary between contexts |
| `kiseki-tracing` | Tracing and telemetry helpers (ADR-015) |
| `kiseki-crypto` | AEAD (AES-256-GCM), envelopes, key derivation, tenant KMS provider trait (ADR-003, ADR-028) |
| `kiseki-raft` | Shared Raft configuration, log store and multiplexed transport (ADR-026, ADR-041) |
| `kiseki-transport` | TCP with TLS, and roles of certificates. Also RDMA verbs and CXI/libfabric, behind features that no program turns on |
| `kiseki-log` | Log context: deltas, shards, intent store, Raft groups |
| `kiseki-block` | Raw block device I/O, bitmap allocator (ADR-029) |
| `kiseki-chunk` | Chunk Storage: placement, erasure coding, GC, devices |
| `kiseki-chunk-cluster` | Cross-node chunk fragment fabric |
| `kiseki-composition` | Composition context: namespaces, refcounts, composition store (ADR-040) |
| `kiseki-view` | View Materialization: stream processors, MVCC pins |
| `kiseki-gateway` | Protocol Gateway: NFS, pNFS (ADR-038), S3, native data service (ADR-042) |
| `kiseki-fuse-sys`, `kiseki-fuse` | FUSE bindings and session (ADR-043) |
| `kiseki-client` | Native Client: FUSE mount, cache (ADR-031). Its C and Python libraries [read and write no objects yet](../clients/python-and-c.md) |
| `kiseki-keymanager` | System key manager (ADR-007) |
| `kiseki-audit` | Append-only audit log, replicated (ADR-009) |
| `kiseki-advisory` | Workflow advisory runtime (ADR-020, ADR-021) |
| `kiseki-backup` | A library for snapshots (ADR-016). No program uses it: there is [no backup](../operate/backup.md) |
| `kiseki-control` | Control plane: tenancy, IAM, policy (ADR-027) |
| `kiseki-server` | The storage node, and `kiseki-admin` |

`kiseki-keymanager` has the program `kiseki-keyserver`, and `kiseki-client` the program of the same name.

## Data path

```
Client ──► Gateway (seals every write)
                     │
                     ▼
                Composition
       (chunk references, build delta)
                     │
          ┌──────────┴───────────┐
          ▼                      ▼
     Chunk Storage          Intent store
   (encrypted chunks,      (delta intent on
    durable on min_acks)    min_acks replicas)
          └──────────┬───────────┘
                     │  ack once both are durable
                     ▼
              Shard log (Raft)
     (incorporates intents in perspective-sequence order)
```

**Write path.** Chunk data is encrypted with a per-object system DEK
before it leaves the component acting for the tenant (I-K1, I-K2). The
server seals every write, for NFS, S3 and native clients alike; a
native client's `crypto_boundary` changes reads only (ADR-042 §10). The
composition layer records the chunk
references and builds a delta. A write is acknowledged once its chunks
(I-L5) and its delta's intent (I-L2) are durable on a quorum
(`min_acks`) of replicas, with an ingress-assigned perspective sequence
(ADR-047). Raft incorporates the intent into the shard log afterwards,
which gives the single per-shard order (I-L1) and reader visibility.
Until then the write is in the shard's intent set (theorem
[D2b](theorem.md)). POSIX surfaces (NFS, FUSE) apply synchronously, so
their acknowledged writes are already visible (ADR-047 Rev-2 F-3).

**Read path.** A read resolves a path or key through a view, which is a
projection of a prefix of the shard's truth: the shard base plus the
retained deltas (I-V1, I-V2; theorem D4, D5, D9). The view yields chunk
references; chunks are read, decrypted and returned. POSIX surfaces see
every write whose close or fsync completed first; S3 and native reads
may be bounded-stale (I-CS2), and a client that presents its
perspective sequence reads its own writes (I-V5).

See [Data Flow](data-flow.md) for the full paths.

## Key hierarchy

Encryption has two layers (ADR-002, ADR-003):

- The **system master key** (one per key epoch) is held by the system
  key manager, a Raft-replicated service (ADR-007, I-K12).
- The **tenant KEK** is held by the tenant's KMS (ADR-028). It wraps
  each object's **object secret** and the tenant root.
- A **system DEK** is never stored. It is derived per object in two
  stages: `sys_key = HKDF(system_master_key[epoch], object_id)`, then
  `DEK = HKDF(sys_key ‖ object_secret, object_id)`. Neither the master
  key nor the tenant KEK alone yields a DEK (I-K3, I-K4).

Destroying the tenant KEK is crypto-shred (I-K5): the tenant's objects
become unreadable to everyone, Kiseki included. Equal content is stored once
within a tenant and never shared between tenants (I-K10, I-X2). See
[Encryption](encryption.md).

## Control path

```
Admin ──► Control Plane (gRPC)
              │
              ├── Tenant / Namespace / Quota / Policy
              ├── Flavor management
              ├── Namespace shard map (I-L15)
              └── Advisory policy (hint budgets, profiles)
```

The control plane manages tenants, rights, quotas, compliance
tags and placement. Its state is a Raft log of its
own (theorem D5b), which holds the namespace shard map (I-L15) and node
and device lifecycle. `kiseki-control` depends only on `kiseki-common`
and `kiseki-proto`; the crate-graph firewall keeps it off the data path
(ADR-027). If the control plane is unavailable, the data path continues
on last-known configuration.

Federation between sites is designed (theorem C8) and not built: no data goes
to another cluster.

## Advisory path (ADR-020)

```
Client ──hints──► Advisory Runtime ──telemetry──► Client
                      │
                      ├── Count and answer hints
                      ├── Emit caller-scoped telemetry feedback
                      └── Audit advisory events
```

The workflow advisory system carries two flows over one bidirectional
channel per declared workflow, on the data fabric under the workload's
mTLS identity (I-WA3):

- **Hints** (client to storage): what a program is going to do. They are counted
  and answered; no storage decision uses one yet. Never authoritative
  (I-WA1); a hint cannot extend a tenant's capabilities (I-WA14).
- **Telemetry feedback** (storage to client): caller-scoped signals about
  backpressure and the room that is left (I-WA5).

The advisory runtime is isolated from the data path, and advisory
failures never block a data-path operation (I-WA2, ADR-021).

## Networks and transport security

Every link that carries tenant data is authenticated and encrypted
(theorem Ax-C; I-K2), if the cluster runs with TLS, which the production
profile insists on. Connections use mTLS with certificates signed by the
cluster CA (I-Auth1, I-K13). Raft runs on the
data fabric over one multiplexed TLS listener per node (ADR-026,
ADR-041). The client protocol edge carries plaintext to an authorized
client by design (I-K2, I-PN3), over TLS.

Listener ports and their configuration are operational settings; see
[Settings](../reference/settings.md).

## Formal verification

The theorem's safety clauses are mechanized in Lean 4 and derived from
the lemmas; progress (P) is stated, not proved. Verified kernel
functions are proven against their compiled MIR. A proof is not
enforcement: a proven function is enforcement only where the shipped
path calls it. See [Formal Verification (Lean 4)](formal-verification.md)
for what is proven and how the figures are derived.
