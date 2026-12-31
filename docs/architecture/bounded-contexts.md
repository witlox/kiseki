# Bounded Contexts

Eight bounded contexts form the core domain model
([`specs/domain-model.md`](https://github.com/witlox/kiseki/blob/main/specs/domain-model.md)).
Each has a distinct responsibility, failure domain and scaling concern.
This page gives each context's purpose, its crate, its key entities and
the invariants that govern it.

Invariant rows are paraphrases.
[`specs/invariants.md`](https://github.com/witlox/kiseki/blob/main/specs/invariants.md)
is authoritative, and the lemma index of
[The Correctness Theorem](theorem.md) assigns each invariant its role:
lemma, corollary or obligation. The rows state what is required. Known
gaps between these rules and the shipped code are tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations).

Workflow Advisory is cross-cutting, not a context; it is described in
the last section.

---

## 1. Log

**Crate**: `kiseki-log`

**Purpose**: Accept deltas, give them a total order within a shard,
replicate them with Raft, persist them durably, and serve range reads
for view materialization and replay. Hold the shard's intent set
between acknowledgement and incorporation (ADR-047).

**Key entities**: Delta, Shard, Raft group, Shard base, GC boundary.

**Key invariants**:

| ID | Rule |
|---|---|
| I-L1 | Within a shard, deltas have a total order |
| I-L2 | A write is acknowledged once its chunks and its delta's intent are durable on a quorum (`min_acks`), with an ingress-assigned perspective sequence. Raft ordering and reader visibility may complete after the ack (ADR-047). POSIX surfaces apply synchronously |
| I-L3 | A delta is immutable once committed |
| I-L4 | Delta GC requires every consumer (views and the audit log) to have advanced past the delta (except on a member unreachable for longer than a configured wait, 24 h by default), **and** the shard base below the boundary to be quorum-durable and obtainable by any replica that joins the shard |
| I-L5 | A composition is not visible until all referenced chunks are durable on `min_acks` peers. "Durable" admits page cache on replicated peers (theorem Ax-F F4) |
| I-L6 | Shards have a hard ceiling (delta count, byte size or throughput) that forces a split |
| I-L7 | A delta has a system-visible header and a tenant-encrypted payload, structurally separated |
| I-L8 | Cross-shard rename returns EXDEV; there is no 2PC across shards |
| I-L9 | A delta's inlined payload is immutable; threshold changes apply prospectively |
| I-L16 | Each acknowledged write enters its shard's log at most once; intents are incorporated in perspective-sequence order; a shard retires only with an empty intent set |

**Failure domain**: Per shard. Leader loss causes transient latency
while a leader is elected. Quorum loss makes the shard unavailable, but
not unsafe (theorem Ax-F F2).

---

## 2. Chunk Storage

**Crates**: `kiseki-chunk`, with `kiseki-block` for device I/O (ADR-029)
and `kiseki-chunk-cluster` for the cross-node fragment fabric

**Purpose**: Store and retrieve opaque encrypted chunks. Place them
across affinity pools. Apply erasure coding or replication. Run GC on
refcounts and retention holds.

**Key entities**: Chunk, Fragment, Affinity pool, Envelope, Cluster
chunk state.

**Key invariants**:

| ID | Rule |
|---|---|
| I-C1 | Chunks are immutable; a new version is a new chunk |
| I-C2 | A chunk is not GC'd while any composition references it (refcount > 0) |
| I-C2b | A chunk is not GC'd while a retention hold is active, whatever its refcount (ADR-010, ADR-051) |
| I-C3 | Chunks are placed by the affinity policy of the referencing composition's view descriptor |
| I-C4 | Durability strategy is per affinity pool: EC by default, N-copy replication available |
| I-C5 | New placements are rejected at the Critical threshold (SSD 85%, HDD 92%) and redirected only within the same device class; ENOSPC at Full (ADR-024 defines the ReadOnly state between them) |
| I-C6 | EC parameters are immutable per pool; `SetPoolDurability` applies to new chunks only |
| I-C7 | All chunk data writes are aligned to the device's physical block size (ADR-029) |
| I-C8 | The allocation bitmap is ground truth; the free list is a derived cache rebuilt on startup |
| I-K1 | No plaintext chunk is ever persisted |

The bytes of a chunk never ride Raft. The **cluster chunk state**
(refcount and placement per `(tenant_id, chunk_id)`) is Raft-replicated
metadata. It carries tenant attribution, which the theorem declassifies
(D12; ADR-017 Rev 2), and no content.

**Failure domain**: Per chunk or per device. A lost fragment is
recovered from EC parity or replicas (I-D1), within theorem Ax-F F3.

---

## 3. Composition

**Crate**: `kiseki-composition`

**Purpose**: Maintain the tenant-scoped metadata that describes how
chunks assemble into data units (files, objects). Manage namespaces.
Record mutations as deltas in the log. Keep chunk-reference bookkeeping
(refcounts).

**Key entities**: Composition, Namespace, Composition store (the
current construction of the shard base, ADR-040).

**Key invariants**:

| ID | Rule |
|---|---|
| I-X1 | A composition belongs to exactly one tenant |
| I-X2 | A composition's chunks respect the tenant's dedup policy: per-tenant HMAC by default, global hash only on opt-in |
| I-X3 | A composition's current state is reconstructible from its shard's truth (shard base plus retained deltas); its mutation *history* only above the GC boundary |

Each chunk reference in a composition carries the referencing tenant's
wrapped object secret for that chunk (ADR-003 Rev 2). Every copy of the
reference (Raft, composition store, snapshots, views) carries it as an
opaque blob.

**Failure domain**: Coupled to the Log. If a shard fails, its
compositions are affected.

---

## 4. View Materialization

**Crate**: `kiseki-view`

**Purpose**: Consume deltas from shards and maintain a materialized
view per view descriptor. Handle the view lifecycle (create, discard,
rebuild) and MVCC read pins.

**Key entities**: View, View descriptor, Stream processor.

**Key invariants**:

| ID | Rule |
|---|---|
| I-V1 | A view is derivable from its source shards alone: each shard's base plus its retained deltas, with no external state |
| I-V2 | A view's observed state is a consistent prefix of its source logs up to a watermark |
| I-V3 | Cross-view consistency follows the reading protocol's declared consistency model |
| I-V4 | MVCC read pins have a bounded lifetime; expiry revokes the snapshot guarantee |
| I-V5 | An S3, object or native read that presents a perspective sequence is answered from a prefix covering the client's own writes up to it, or answered unavailable |

**Failure domain**: Per view. A view that falls behind serves stale
data within its bound. A lost view is rebuilt from the shard's truth
(theorem C1). A consumer may never advance past a gap (theorem C4).

---

## 5. Protocol Gateway

**Crate**: `kiseki-gateway`

**Purpose**: Translate wire-protocol requests (NFS, S3, and the native
data service of ADR-042) into operations against views and the log.
Serve reads from views. Route writes as deltas to the log through
composition. Perform the tenant-layer encryption for protocol-path
clients.

**Key entities**: Protocol gateway instance, Protocol plugin, Transport
plugin.

**Trust boundary**: NFS and S3 clients send plaintext to the gateway
over TLS. The gateway encrypts before writing to the log or to chunk
storage; plaintext exists in gateway memory only ephemerally (I-K2
exempts this client edge).

**Failure domain**: Per gateway. A crash disconnects the affected
clients on that protocol; restart and reconnect recover.

---

## 6. Native Client

**Crate**: `kiseki-client`

**Purpose**: Client library in the workload process. Expose POSIX
(FUSE) and the native API, detect access patterns, select the transport
(CXI, then verbs, then TCP), and cache. See
[Client-Side Cache](client-cache.md).

**Key entities**: Native client instance, FUSE mount, Transport
selector.

**Trust boundary**: Runs on tenant compute, inside the tenant's client
domain (theorem D11). It seals nothing: the server seals every write.
For reads, ADR-042 §10 makes server-side decryption (`ServerOnly`) the
default, served over an encrypted binding (I-NG29), and offers
`TrustedCompute`, where the client derives the DEK itself, as an opt-in.

**Failure domain**: Per client process. A crash loses in-flight
unacknowledged writes; there is no cluster-wide impact.

---

## 7. Key Management

**Crates**: `kiseki-keymanager`, `kiseki-crypto`

**Purpose**: Custody, rotation, escrow and issuance of all key
material, in two layers: system keys (cluster admin) and tenant key
wrapping (tenant admin, through the tenant's KMS). Orchestrate
crypto-shred. Track key epochs.

**Key entities**: System master key, System DEK, Tenant KEK, Object
secret, Tenant root, Key epoch, Envelope, System key manager, Tenant KMS.

**Key hierarchy** (ADR-003 Rev 2):

- The **system master key**, one per epoch, lives in the system key
  manager, its own Raft group (ADR-007, I-K12).
- The **tenant KEK** wraps each object secret and the tenant root.
- A **system DEK** is derived, never stored:
  `sys_key = HKDF(system_master_key[epoch], object_id)`, then
  `DEK = HKDF(sys_key ‖ object_secret, object_id)`.
- The **object secret** of a chunk is a convergent keyed hash of its
  plaintext; for a delta payload it is random. It is stored only
  wrapped under the tenant KEK: in the delta's envelope for a payload,
  and with each tenant's chunk reference for a chunk.

Neither the master key nor the tenant KEK alone yields a DEK.

**Tenant KMS providers** (ADR-028): a `TenantKmsProvider` abstraction
with five backends: Kiseki-Internal, HashiCorp Vault, KMIP 2.1, AWS KMS
and PKCS#11. The Internal provider keeps tenant KEKs in a Raft group
separate from the system master keys (I-K19).

**Key invariants**:

| ID | Rule |
|---|---|
| I-K1 | No plaintext chunk is ever persisted |
| I-K2 | No plaintext payload crosses the wire **between Kiseki components**; the client protocol edge is exempt |
| I-K3 | Delta payloads are encrypted with a system DEK that cannot be derived without the tenant KEK |
| I-K4 | The system can enforce access to ciphertext without being able to read plaintext |
| I-K5 | Crypto-shred (destroying the tenant KEK) renders previously accessible data unreadable |
| I-K6 | Key rotation does not lose access to old data until explicit cutover |
| I-K7 | Authenticated encryption everywhere |
| I-K8 | Keys are never logged, printed, transmitted in the clear, or stored in config files |
| I-K10 | Chunk IDs are a per-tenant HMAC by default; the plain hash only for tenants that opt in to cross-tenant dedup |
| I-K16 | The provider abstraction is opaque to callers |
| I-K17 | Wrap and unwrap bind the wrapped object's ID as AAD |

Crypto-shred makes the tenant's objects unreadable to everyone, Kiseki
included. The one exception is a chunk shared through opt-in
cross-tenant dedup that another tenant still references (theorem C2,
D12 (b)). Losing the tenant KMS is indistinguishable from crypto-shred
(theorem C3, I-K11).

**Failure domain**: KMS unavailability blocks new encrypt and decrypt
operations. This context must be as available as the Log (I-K12).

---

## 8. Control Plane

**Crate**: `kiseki-control`

**Purpose**: Declarative API for tenancy, IAM, policy, placement,
discovery, compliance tagging and federation. Manages cluster-level and
tenant-level configuration. Its state, including the namespace shard map
(I-L15), is a Raft log of its own (theorem D5b).

**Key entities**: Organization, Project, Workload, Cluster admin, Tenant
admin, Flavor, Compliance regime tag, Retention hold, Federation peer.

**Key invariants**:

| ID | Rule |
|---|---|
| I-T1 | No cross-tenant data access. Plaintext lengths, and plaintext equality for opted-in tenants, are declassified (theorem D12) |
| I-T2 | Tenant resource consumption is bounded by quotas: capacity per tenant and per bucket (built), operations per second per tenant (not built) |
| I-T3 | Tenant keys are not accessible to other tenants or to shared processes |
| I-T4 | The cluster admin cannot access tenant data without tenant-admin approval |
| I-T4c | Cluster-admin changes to pools holding tenant data are audit-logged to the affected tenant |
| I-L15 | The namespace shard map lives in a Raft-replicated control-plane store, never in process memory only |

Which tenant references which chunk is visible to the system: shards
are single-tenant, and a delta's cleartext header names its shard
(theorem D12, ADR-017 Rev 2). Content stays hidden.

**Failure domain**: Control plane unavailability prevents tenant
creation and policy changes. The data path continues on last-known
configuration.

---

## Workflow Advisory (cross-cutting)

**Crate**: `kiseki-advisory`

**Purpose**: Carry workflow hints from clients to storage, and
caller-scoped telemetry from storage back to clients. Route advisory
signals to the context best able to act on them (ADR-020).

**Key entities**: Workflow, Phase, Hint, Advisory channel, Hint budget.

**Key invariants**:

| ID | Rule |
|---|---|
| I-WA1 | Hints are advisory only; no correctness decision depends on a hint |
| I-WA2 | The advisory subsystem is isolated from the data path; its failures do not block, delay or reorder data-path operations |
| I-WA3 | A workflow belongs to exactly one workload; authorization is per operation |
| I-WA5 | Telemetry feedback is scoped to the caller's authorization |
| I-WA6 | Advisory requests are not existence or content oracles |
| I-WA7 | Hint budgets are enforced per workload within parent ceilings |
| I-WA14 | Hints do not extend tenant capabilities |

**Runtime isolation**: The advisory runtime runs on a dedicated runtime
with its own listener. Data-path crates do not depend on
`kiseki-advisory`; shared advisory types live in `kiseki-common`
(ADR-021 §1).

---

## Cross-context relationships

| Producer | Consumer | What flows |
|---|---|---|
| Control Plane | All contexts | Policy, placement, tenant config, compliance tags |
| Log | Composition, View | Deltas (ordered, durable) |
| Composition | Chunk Storage | Chunk references (refcounts) |
| Key Management | Storage nodes (Gateway, Chunk Storage) | System master key, for local DEK derivation (ADR-003) |
| Key Management | Native Client in `TrustedCompute` mode | Per-chunk `sys_key` (ADR-042 §10) |
| Tenant KMS (via Key Management) | Gateway, Native Client | Tenant KEK operations: wrap and unwrap of object secrets |
| View Materialization | Gateway, Native Client | Materialized view state |
| Chunk Storage | View, Native Client | Chunk data (encrypted) |
| Native Client | Advisory channel | Hints (advisory only) |
| Chunk / View / Composition / Log / Gateway | Advisory channel | Caller-scoped telemetry |

---

## Formal verification

The theorem's safety clauses are mechanized in Lean 4, and decision
kernels in these crates are proven against their compiled MIR. A proven
kernel is enforcement only where the shipped path calls it. See
[Formal Verification (Lean 4)](formal-verification.md).
