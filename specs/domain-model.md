# Domain Model — Kiseki

**Status**: Layer 1 complete. Updated for ADR-027 (Rust-only) and ADR-028 (External KMS).
**Last updated**: 2026-04-22.

What must be true of this model — the theorem every invariant serves — is
stated in `specs/theorem.md`, which is read next.

---

## Bounded contexts

Eight bounded contexts confirmed through interrogation. Each has a
distinct responsibility, failure domain, and scaling concern.

```
┌─────────────────────────────────────────────────────────────────┐
│                        Control Plane                            │
│  Tenancy · IAM · Policy · Placement · Discovery · Compliance    │
│  Federation (async cross-site) · Flavor management              │
│  Cluster admin operations · Tenant admin operations             │
└──────────┬──────────────────────────────────┬───────────────────┘
           │ policy/placement                 │ key policy
           ▼                                  ▼
┌────────────────────┐              ┌────────────────────┐
│        Log         │              │  Key Management    │
│  Delta ordering    │              │  System key mgr    │
│  Raft per shard    │              │  Tenant KMS (5 providers, ADR-028)  │
│  Replication       │              │  Rotation/escrow   │
│  Durability        │              │  Crypto-shred      │
└────────┬───────────┘              └────────┬───────────┘
         │ deltas                            │ keys
         ▼                                   │
┌────────────────────┐                       │
│   Composition      │                       │
│  Chunk assembly    │                       │
│  Tenant-scoped     │                       │
│  Namespace mgmt    │                       │
└────────┬───────────┘                       │
         │ chunk refs                        │
         ▼                                   │
┌────────────────────┐                       │
│  Chunk Storage     │◄──────────────────────┘
│  Encrypted chunks  │  encrypt/decrypt ops
│  Placement (pools) │
│  Replication / EC  │
│  GC + refcount     │
│  Retention holds   │
└────────────────────┘
         ▲ read chunks    ▲ read chunks
         │                │
┌────────┴───────┐  ┌─────┴──────────┐
│ View Material. │  │ Native Client  │
│ Stream proc.   │  │ FUSE + native  │
│ Incremental    │  │ Pattern detect │
│ view maint.    │  │ Transport sel. │
└────────┬───────┘  │ Client encrypt │
         │ views    └────────────────┘
         ▼
┌────────────────────┐
│ Protocol Gateway   │
│ NFS / S3 translate │
│ View reads         │
│ Gateway encrypt    │
│ Wire protocol      │
└────────────────────┘
```

---

## Context descriptions

### 1. Log

**Responsibility**: Accept deltas, assign them a total order within a
shard, replicate via Raft, persist durably, support range reads for
view materialization and replay.

**Key entities**: Delta, Shard, Raft group.

**Owns**: Delta ordering, shard lifecycle (create, split, merge),
replication, durability guarantee.

**Key invariants**:
- Within a shard, deltas have a total order (I-L1)
- A write is acked once its chunks and its delta (as an intent with a
  perspective sequence) are durable on a quorum (`min_acks`, a majority of
  the shard's voters) of replicas; Raft then incorporates the intent into
  the log (I-L2, ADR-047)
- A delta is immutable once committed (I-L3)

**Failure domain**: Per-shard. Leader loss → transient latency (election).
Quorum loss → shard unavailable. Log corruption → catastrophic for the
shard's compositions (recovery design TBD).

**Consumes from**: Control Plane (shard placement policy).
**Produces for**: Composition (deltas), View Materialization (delta stream).

---

### 2. Chunk Storage

**Responsibility**: Store and retrieve opaque encrypted chunks. Manage
placement across affinity pools. Handle replication/EC. Run GC based on
refcounts. Enforce retention holds.

**Key entities**: Chunk, Affinity pool, Envelope.

**Owns**: Chunk persistence, placement, replication, GC, retention hold
enforcement.

**Key invariants**:
- Chunks are immutable; new versions are new chunks (I-C1)
- A chunk is not GC'd while any composition references it (I-C2)
- A chunk is not GC'd while a retention hold is active (I-C2b)
- No plaintext chunk is ever persisted to storage (I-K1)

**Failure domain**: Per-chunk or per-device. Chunk loss recoverable
via replication/EC. Device loss affects chunks placed on that device.

**Consumes from**: Key Management (the system master key, from which the
sealing side derives each DEK together with the object secret),
Control Plane (placement policy, retention holds).
**Produces for**: View Materialization (chunk reads), Native Client
(chunk reads), Protocol Gateway (chunk reads via views).

---

### 3. Composition

**Responsibility**: Maintain tenant-scoped metadata structures that
describe how chunks assemble into data units. Manage namespaces.
Record mutations as deltas in the log.

**Key entities**: Composition, Namespace.

**Owns**: Composition lifecycle, namespace management, chunk-reference
bookkeeping (refcounts).

**Key invariants**:
- A composition belongs to exactly one tenant (I-X1)
- A composition's chunks respect the tenant's dedup policy (I-X2)
- A composition's current state is fully reconstructible from its
  shard's truth: the shard base plus the retained deltas (I-X3)

**Failure domain**: Coupled to Log — if a shard fails, its compositions
are affected.

**Consumes from**: Log (delta persistence), Chunk Storage (chunk
references), Control Plane (tenant/namespace policy).
**Produces for**: View Materialization (composition state via log).

---

### 4. View Materialization

**Responsibility**: Consume deltas from shards. Maintain materialized
views per view descriptor. Handle view lifecycle: create, update, tier,
discard, rebuild from log.

**Key entities**: View, View descriptor, Stream processor.

**Owns**: View state, materialization lag, view lifecycle.

**Key invariants**:
- A view is derivable from its source shard(s) alone: each shard's base
  plus its retained deltas, with no external state (I-V1)
- A view's observed state is a consistent prefix of its source log(s)
  up to some watermark (I-V2)
- Reads from a view see a snapshot at a specific log position (I-V3)

**Failure domain**: Per-view. A fallen-behind view serves stale data.
A lost view can be rebuilt from the log.

**Consumes from**: Log (delta stream), Chunk Storage (chunk reads for
materialization), Control Plane (view descriptor policy).
**Produces for**: Protocol Gateway (view reads), Native Client (view reads).

---

### 5. Protocol Gateway

**Responsibility**: Translate wire protocol requests (NFS, S3) into
operations against views and the log. Serve reads from views. Route
writes as deltas to the log (via composition). Perform tenant-layer
encryption for protocol-path clients.

**Key entities**: Protocol gateway instance, Protocol plugin, Transport
plugin.

**Owns**: Protocol semantics enforcement, wire-level access, session
state (e.g., NFSv4.1 state).

**Trust boundary**: NFS/S3 clients send plaintext over TLS to the
gateway. The gateway encrypts before writing to log/chunks. Plaintext
exists in gateway memory, ephemerally.

**Failure domain**: Per-gateway. Crash disconnects the affected tenant's
clients on that protocol. Restart + client reconnect recovers.

**Consumes from**: View Materialization (view reads), Log (delta writes),
Key Management (tenant KEK for wrapping), Control Plane (gateway placement).
**Produces for**: External clients (NFS/S3 responses).

---

### 6. Native Client

**Responsibility**: Client-side library running in workload processes.
Expose POSIX (FUSE) and native API. Detect access patterns, select best
transport (libfabric/CXI → verbs → TCP), and cache. The client is a tenant
client at the client edge (`I-K2`): the server seals every write, because
the chunk ID and object secret need the tenant scope key. Reads are
decrypted by the server by default (ServerOnly) and reach the client over
an encrypted binding. In a bucket in TrustedCompute mode a client may ask
for the sealed pieces and their DEKs, and decrypt them itself (ADR-042
§10.1, I-NG29).

**Key entities**: Native client instance, FUSE mount, Transport selector.

**Owns**: Client-side caching, transport negotiation, access pattern
detection, and TrustedCompute decryption of reads.

**Trust boundary**: Runs on tenant compute, inside the tenant's client
domain (`theorem.md` D11). Plaintext it receives or caches is the
tenant's, and is wiped on crypto-shred (I-CC12). Under TrustedCompute it
is also given the DEKs of the chunks that it reads (I-K5 and I-NG6c accept
that a shred cannot revoke one that a client keeps).

**Failure domain**: Per-client-process. Crash loses in-flight uncommitted
writes (same as any client). No cluster-wide impact.

**Consumes from**: View Materialization (view reads), Log (delta writes),
Protocol Gateway (reads; under TrustedCompute sealed ones with their
DEKs).
**Produces for**: Workload (POSIX/native API).

---

### 7. Key Management

**Responsibility**: Custody, rotation, escrow, and issuance of all key
material. Two layers: system keys (cluster admin) and tenant key wrapping
(tenant admin via tenant KMS). Orchestrate crypto-shred. Manage key
epochs.

**Key entities**: System DEK, System master key, Tenant KEK, Object
secret, Tenant root, Key epoch, Envelope, System key manager, Tenant KMS.

**Owns**: Key lifecycle (create, rotate, escrow, destroy), wrapping
operations, epoch tracking, crypto-shred orchestration, audit trail
for key events.

**Two-layer encryption model (C, ADR-003 Rev 2)**:
- System layer: the system master key (one per epoch) is one input to
  every DEK. A DEK seals each object once (AES-256-GCM). Always on.
- Tenant layer: the tenant KEK wraps each object's **object secret** and
  the tenant root. The DEK is derived from the master key **and** the
  object secret and is never stored, so neither layer alone yields it.
  No double encryption — one data encryption pass; wrapping controls access.

**Key rotation**: Epoch-based (C). New data uses current epoch keys.
Background re-encryption migrates old data. Full re-encryption available
as admin action for key-compromise incidents.

**Key invariants**:
- No plaintext chunk is ever persisted (I-K1)
- No plaintext payload is ever on the wire (I-K2)
- The system can enforce access without reading plaintext (I-K4)
- Crypto-shred renders data unreadable within bounded time (I-K5)
- Key rotation does not lose access to old data until explicit cutover (I-K6)
- Authenticated encryption everywhere (I-K7)
- Keys are never logged, printed, transmitted in the clear, or in config files (I-K8)
- System key material is durable to the quorum standard of the truth (I-K21)

**Failure domain**: KMS unavailability blocks new encrypt/decrypt
operations. Cached keys may sustain a bounded window. Tenant key loss
without escrow = data loss. This context's availability is as critical
as the Log's.

**Consumes from**: Control Plane (tenant/key policy, compliance regime).
**Produces for**: Protocol Gateway (the system master key for local
derivation; unwrap of object secrets under the tenant KEK). No client gets
a key from it: under TrustedCompute the gateway gives a client the DEKs of
what it reads (ADR-042 §10.1).

---

### 8. Control Plane

**Responsibility**: Declarative API for tenancy, IAM, policy, placement,
discovery, compliance tagging, and federation. Manages cluster-level
configuration and tenant-level configuration (with appropriate access
controls).

**Key entities**: Organization, Project (optional), Workload, Cluster
admin, Tenant admin, Flavor, Compliance regime tag, Retention hold,
Federation peer.

**Owns**: Tenant hierarchy, IAM, quota enforcement, placement decisions,
flavor matching, VLAN configuration, compliance tag inheritance,
cross-site federation (async replication orchestration, data residency
enforcement).

**Key invariants**:
- Tenants cannot read each other's compositions without explicit
  cross-tenant authorization (I-T1)
- A tenant's resource consumption is bounded by quotas (I-T2)
- A tenant's keys are not accessible to other tenants or shared
  processes (I-T3)
- Cluster admin cannot access tenant config/logs/data without tenant
  admin approval

**Failure domain**: Control plane unavailability prevents new tenant
creation, policy changes, and placement decisions. Existing data path
continues (log, chunks, views keep working with last-known config).

**Consumes from**: Key Management (key policy status).
**Produces for**: All other contexts (policy, placement, tenant config).

---

## Cross-cutting concerns

### Workflow Advisory and Client Telemetry

**Not a bounded context.** A cross-cutting concern threaded through Native
Client, Protocol Gateway, Composition, Chunk Storage, View Materialization,
Log, and Control Plane. Carries two distinct flows over a single advisory
channel per declared workflow:

- **Hints** (client → storage, inbound): advisory information about the
  client's intended or current behavior. Never authoritative. May be
  ignored, throttled, or rejected without affecting the correctness of
  the operations they describe.
- **Telemetry feedback** (storage → client, outbound): signals about the
  state of resources the client is currently using (backpressure,
  saturation, materialization lag, locality class, prefetch effectiveness,
  QoS headroom). Scoped strictly to the caller's own authorization scope.

**Correlation identity** (attached to every data-path operation when a
workflow is active):

```
(org_id, project_id?, workload_id, client_id, workflow_id, phase_id)
```

`client_id` is pinned to a native-client process. `workflow_id` is opaque,
tenant-scoped, and unique within its workload. `phase_id` is monotonic
within a workflow.

**Tenant-hierarchy scoping**: hint budgets, profile allow-lists, and
telemetry-exposure policy inherit org → project → workload, with each
level narrowing (never broadening) its parent. The workflow itself lives
strictly within one workload; a workflow never crosses workloads.

**Trust boundary**: the advisory channel runs on the data fabric under the
same mTLS tenant certificate as the rest of the data path (I-Auth1).
Hints are attributed to the authenticated workload; no impersonation,
no cross-tenant hint targeting.

**Touchpoints per context**:

| Context | Inbound hint it acts on | Outbound telemetry it emits |
|---|---|---|
| Native Client | (originates hints) | (consumes telemetry for local steering) |
| Protocol Gateway | priority class, access pattern, deadline | request-level backpressure, QoS headroom |
| Composition | write-absorb preallocation (collective checkpoint), retention intent | caller-scoped refcount/version activity |
| Chunk Storage | affinity preference, prefetch range, dedup intent, retention intent | placement locality class (caller-owned chunks only), pool backpressure, repair-degraded warning |
| View Materialization | prefetch range, access pattern, phase marker | materialization lag (caller's views only), staleness against compliance floor, pin headroom |
| Log | (none direct — phase marker informs shard-side heuristics only advisorily) | shard-level saturation (caller-scoped) |
| Key Management | (none — advisory path never carries key material) | (none — key state never exposed via telemetry) |
| Control Plane | profile allow-lists, budget definitions, compliance interactions | (none to clients; exposes admin-side aggregates per ADR-015) |

**Key structural invariant** (enforced architecturally): the advisory path
is **side-by-side, not in-band**, with the correctness-critical data path.
A failure, outage, or overload of the advisory subsystem never blocks,
delays, or corrupts a data-path operation. See I-WA1 / I-WA2 in invariants.

---

## Cross-context relationships (summary)

| Producer | Consumer | What flows |
|---|---|---|
| Control Plane | All contexts | Policy, placement, tenant config, compliance tags |
| Log | Composition, View Materialization | Deltas (ordered, durable) |
| Composition | Chunk Storage | Chunk references (refcounts) |
| Key Management | Protocol Gateway | System master key (local DEK derivation); object-secret unwrap under the tenant KEK |
| Protocol Gateway | Native Client | What it reads; under TrustedCompute, if it asks so, sealed and with the DEKs (ADR-042 §10.1) |
| View Materialization | Protocol Gateway, Native Client | Materialized view state |
| Chunk Storage | View Materialization, Native Client | Chunk data (encrypted) |
| Native Client | Advisory Channel → all contexts | Workflow advisory hints (advisory only) |
| Chunk / View / Composition / Log / Gateway | Advisory Channel → Native Client | Caller-scoped telemetry feedback |
| Control Plane | Advisory Channel (all contexts) | Profile allow-lists, hint budgets, compliance-gated advisory policy |

---

## Resolved design decisions (Session 2)

- **Shards are single-tenant.** Raft replication never mixes tenants'
  deltas. Cross-tenant dedup operates at the chunk layer (orthogonal
  to shard isolation).
- **Multiple compositions per shard.** Shard scoped to a namespace or
  namespace partition. All compositions in that namespace share the
  shard's total ordering. Shard splits on configurable thresholds.
- **View descriptor changes: pull-based.** Stream processors watch
  descriptor version in the control plane; pick up changes on next
  materialization cycle.
- **Federation: tenant config + discovery replicated async; KMS
  connectivity is live cross-site.** All federated sites for a tenant
  connect to the same tenant KMS instance. Key material is never
  replicated — one source of truth. Async data replication carries
  ciphertext only.
- **Quota enforcement: per-org and per-workload.** Per-project optional
  (mirrors tenant hierarchy). Org sets ceiling; workload gets
  allocation within it.
- **Object versioning in scope.** Log-as-truth naturally supports
  history. Exposed via S3 versioned buckets and POSIX snapshots.
  Behavioral spec to follow.

- **Cross-tenant data access: out of scope.** Tenants are fully
  isolated. No delegation tokens, no cross-tenant key sharing.
- **Native client discovery: must work without control plane access.**
  Client runs on SAN fabric compute nodes. Bootstrap and discovery
  must work over the data fabric. Client protocol spec defines the
  mechanism (architect's decision).
- **Audit trail: internal authoritative log + tenant-scoped export.**
  Internal log is append-only, immutable, system-wide. Tenant export
  is on tenant VLAN, includes tenant's events + relevant system
  events (filtered) for a coherent complete audit trail. Cluster admin
  sees system-level events only (tenant-anonymous/aggregated per
  zero-trust boundary).

## Open questions for continued interrogation

- [ ] KMS availability across federated sites: bounded cache TTL for
      tenant keys at remote sites? Behavior when cache expires and
      KMS is unreachable?
- [ ] Shard split/merge: who configures thresholds (cluster admin,
      tenant admin, both)?
- [ ] Object versioning: retention/expiration policies for versions?
      Interaction with crypto-shred (shred current + all versions?)
- [ ] Native client bootstrap: what mechanism discovers shards/views/
      gateways from the data fabric? (Architect's decision, but
      constraint is: no control plane access assumed.)
- [ ] Audit event filtering: what system events are "relevant" for
      tenant export? Needs explicit enumeration during behavioral spec.
