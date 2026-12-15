# Security Model

Kiseki is designed with security as a foundational constraint, not a
bolted-on feature. The design specifies strong tenant isolation,
mandatory encryption, and a zero-trust boundary between infrastructure
operators and tenants. The guarantees are clauses (I), (N) and (A) of
[The Correctness Theorem](../architecture/theorem.md), which also
defines the adversaries (A-E1..A-E4) and exactly what isolation
declassifies.

This page keeps three things apart: what is **specified**, what is
**proven** (about a function or a model), and what the shipped server
**enforces**. Several specified protections are not enforced today; they
are marked where they occur and collected in
[the escalation for shipped surfaces](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

> **Do not expose the S3 port or the Raft port to untrusted networks.**
> S3 requests are not authenticated (escalation #1) and Raft runs over
> plaintext, unauthenticated TCP (#3).

---

## Zero-trust boundary

Kiseki enforces a strict separation between two administrative domains:

### Cluster admin (infrastructure operator)

- Manages nodes, global policy, system keys, pools, devices.
- **Cannot** access tenant config, logs, or data without explicit
  tenant admin approval (I-T4).
- Sees operational metrics in tenant-anonymous or aggregated form.
- Modifications to pools containing tenant data are audit-logged to
  the affected tenant's audit shard (I-T4c).

### Tenant admin (data owner)

- Controls tenant keys, projects, workload authorization, compliance
  tags, user access.
- Grants or denies cluster admin access requests.
- Receives tenant-scoped audit exports sufficient for independent
  compliance demonstration.
- Can crypto-shred to render all tenant data unreadable.

### Access request flow

When a cluster admin needs access to tenant resources (for debugging,
migration, etc.):

1. Cluster admin submits an access request via the control plane.
2. The request is recorded in the audit log.
3. Tenant admin reviews and approves or denies.
4. If approved, access is time-bounded and scoped.
5. All access is audit-logged to the tenant's shard.

---

## Encryption at rest

Every chunk stored on disk is encrypted. There are no exceptions.

- **Algorithm**: AES-256-GCM (authenticated encryption with associated
  data).
- **Key derivation**: HKDF-SHA256 derives the per-chunk DEK and nonce
  from the system master key for the epoch and the chunk ID (ADR-003,
  ADR-044 convergent encryption).
- **Envelope**: Each chunk carries an envelope with the ciphertext, the
  GCM tag and nonce, the system epoch, an optional tenant epoch and
  tenant-wrapped material, and the chunk ID. The on-disk Rust envelope
  carries no algorithm identifier (see
  [Known gap](#known-gap-envelope-algorithm-identifier)).
- **Master key**: the shipped server keeps system keys in a per-node
  `PersistentKeyStore`, bootstrapped — per the code's own comment — "with
  a fixed key"; the Raft-backed key store ADR-007 specifies exists in
  code but is not wired (escalation #5).

### What is encrypted

| Data | Encryption | Location |
|------|-----------|----------|
| Chunk data on disk | System DEK (AES-256-GCM) | Data devices |
| Inline small-file content | System DEK | Small-object store (fjall, `small/objects/`) |
| Delta payloads (filenames, attributes) | System DEK, wrapped with tenant KEK | Raft log (fjall) |
| Delta headers (sequence, shard, operation type, timestamp) | Cleartext or system-encrypted | Raft log (fjall) |
| Backup data | System-encrypted | External backup target |
| Federation replication | Ciphertext-only | Replication stream |

### What is NOT encrypted

- Delta headers: Compaction operates on headers only (I-O2). Headers
  contain no tenant-attributable content.
- Prometheus metrics: Aggregated counters and histograms. No
  tenant-attributable data in metric labels.
- Health/liveness probes: `200 OK` response.

---

## Encryption in transit

**Specified** (I-K2, I-K13, I-Auth1): every hop between components uses
mTLS against the Cluster CA, and no plaintext payload crosses the
network. In the specified design, where plaintext stops existing depends
on the client's path: protocol clients (S3, NFS) send plaintext over TLS
and the gateway encrypts, while native clients encrypt in the workload
process (`domain-model.md` §6).

**Enforced** today is narrower:

| Hop | Specified | Shipped |
|---|---|---|
| Raft (log shards; key-manager and audit groups exist as code but are not wired) | mTLS between peers | **Plaintext, unauthenticated TCP**: the Raft network is built with `TcpNetworkFactory::new` and `RaftRpcListener::new(addr, None)`; any host that reaches the port can speak Raft (escalation #3). See [Raft: transport and security](../architecture/raft.md#transport-and-security) |
| Data fabric (gRPC, chunk fabric) | mTLS | mTLS only when `KISEKI_CA_PATH`, `KISEKI_CERT_PATH` and `KISEKI_KEY_PATH` are all set; otherwise plaintext. The chunk-fabric listener falls back to plaintext if its TLS build fails |
| S3 client to gateway | TLS + SigV4 | TLS when configured; **requests are not authenticated** — every handler acts as the bootstrap tenant (escalation #1) |
| NFS client to gateway | TLS by default (I-PN7) | The server refuses to start without a TLS bundle unless both plaintext opt-ins are set (`[security].allow_plaintext_nfs` and `KISEKI_INSECURE_NFS`). AUTH_NONE / AUTH_SYS only; Kerberos (RPCSEC_GSS) is not implemented |
| Native client (`kiseki-client mount`, FUSE) | Client-side encryption; ciphertext on the wire | **Plaintext over plaintext TCP**: the mount uses `NativeRemoteGateway::connect_plaintext`, and the server encrypts. Client-side encryption is not built (escalation §2) |
| Storage node to key manager | mTLS | No network hop: each node holds its own key store (escalation #5) |
| Revocation | Revoked certificates rejected | `KISEKI_CRL_PATH` is parsed and ignored (escalation #7) |

The consequence for a tenant today: plaintext exists in the gateway's
address space on **every** path, including FUSE; a network observer on
the cluster network (A-E4) sees the FUSE client's plaintext; and any host
that reaches a Raft port can read and inject Raft messages.

### Protocol gateway encryption

Protocol gateway clients (NFS, S3) send plaintext to the gateway — over
TLS where TLS is configured. The gateway performs encryption before
writing to the storage layer, so plaintext exists in gateway process
memory and never at rest.

### Native client encryption

Specified: native clients (FUSE, FFI, Python) perform tenant-layer
encryption themselves, so plaintext never leaves the workload process.
**Not built.** The shipped FUSE client sends plaintext to a server-side
gateway, which encrypts.

---

## FIPS 140-2/3 compliance

Kiseki uses `aws-lc-rs` as its cryptographic backend, which offers a
FIPS 140-2/3 validated module for:

- AES-256-GCM (authenticated encryption)
- HKDF-SHA256 (key derivation)
- SHA-256 (content-addressed chunk IDs when `KISEKI_CHUNK_HASH=sha256`)
- HMAC-SHA256 (per-tenant chunk IDs for opted-out tenants in SHA-256 mode)

**FIPS is opt-in and off by default.** The `kiseki-crypto/fips` cargo
feature (`default = []`) enables `aws-lc-rs/fips`; nothing in the
workspace turns it on, and CI only `cargo check`s it. The default chunk
ID hash is BLAKE3, which is not a FIPS-approved algorithm, so a FIPS
deployment must also set `KISEKI_CHUNK_HASH=sha256`.

### Crypto-agility

Specified (A-R2): envelope metadata carries algorithm identifiers, so a
new algorithm can coexist with the old during a transition. This holds
for the protobuf envelope only; the on-disk envelope does not carry one
(see [Known gap](#known-gap-envelope-algorithm-identifier)).

---

## Post-quantum posture

The quantum threat is not uniform across the stack, and kiseki does not
treat it as such. Shor's algorithm breaks RSA and elliptic-curve
cryptography — key exchange and signatures. Grover's algorithm weakens
symmetric primitives only quadratically, which leaves AES-256 and
SHA-256 with adequate margin.

What separates the layers is **when** the exposure begins:

| Layer | Primitive | Quantum exposure | Status |
|---|---|---|---|
| Key exchange (TLS 1.3) | X25519MLKEM768 hybrid | **Already live** — harvest-now-decrypt-later | **Hardened** |
| Signatures (certificates) | ECDSA P-256 | Only once hardware exists | Deferred (A-R2) |
| Data at rest | AES-256-GCM | Quadratic only; 256-bit margin adequate | No action needed |
| Key derivation | HKDF-SHA256 | Quadratic only | No action needed |
| Content addressing | BLAKE3 / SHA-256 (32-byte) | Collision resistance adequate | No action needed |

### Key exchange is hardened

Every connection that uses TLS — fabric mTLS, gRPC, S3 HTTPS, and
NFS-over-TLS — negotiates the hybrid group `X25519MLKEM768` in
preference to classical ECDHE. Connections that do not use TLS get no
protection from this: Raft and the FUSE client's native transport are
plaintext (see [Encryption in transit](#encryption-in-transit)), so
their traffic is exposed to a recorder today, quantum computer or not. The group
concatenates ML-KEM-768 (FIPS 203) with classical X25519, so the
handshake is **no weaker than X25519 alone** even if ML-KEM is broken —
an adversary must break both.

This is urgent in a way the other layers are not. An adversary who
records fabric traffic today can decrypt it retroactively once a
quantum computer exists. For a storage system holding long-lived data,
that window is the live risk — not a future one.

The implementation comes from rustls's `aws-lc-rs` provider; kiseki
adds no post-quantum crate of its own. The workspace pins rustls
0.23.48, which prefers `X25519MLKEM768` unconditionally. The rustls
`prefer-post-quantum` cargo feature is still listed explicitly at all
five rustls declaration sites (workspace root plus `kiseki-acceptance`,
`kiseki-server`, `kiseki-client`, `kiseki-gateway`) as a guard: on
rustls versions before 0.23.48 it is a *default* feature, silently
dropped by `default-features = false`, and dropping it demotes the
hybrid group to last in `DEFAULT_KX_GROUPS`. Because the rustls server
picks the first group the *client* offered that it also supports, and
both ends of the fabric are kiseki, that would make every internal
handshake settle on classical X25519. The explicit feature keeps the
guarantee if the version floor is ever lowered. Regressions are caught by:

- `crates/kiseki-transport/tests/rfc8446_contract.rs::s4_2_8_*` — pins
  the codepoint (`0x11ec`), the offered group order, and the group
  negotiated by a live handshake
- `specs/features/authentication.feature` — `@unit @smoke` scenario
  "Fabric mTLS negotiates hybrid post-quantum key exchange (A-R2)",
  which drives a real handshake through the production `TlsConfig`
  builders and asserts both peers independently report the hybrid group

### Signatures are deferred, deliberately

Certificates remain ECDSA P-256 and tokens remain HMAC-SHA256. There is
no ML-DSA (FIPS 204) or SLH-DSA (FIPS 205) anywhere in the tree.

This is a considered position, not an oversight. A signature forged in
2040 does not retroactively compromise a session that completed in
2026 — there is no harvest-now-decrypt-later analogue for
authentication. Migrating certificates can therefore wait for the PKI
ecosystem (CA support, chain sizes, hardware tokens) to settle. rustls
accepts ML-DSA certificates by default from 0.23.44 onward, so the
transport layer will be ready ahead of the PKI.

### Known gap: envelope algorithm identifier

Assumption A-R2 requires the envelope format to carry algorithm
identifiers from day one so a future algorithm swap is a data-format
migration rather than a rewrite. This holds on the wire —
`kiseki.v1.Envelope` has an `EncryptionAlgorithm algorithm` field — but
**the Rust `Envelope` struct that is postcard-serialized to disk does
not carry the field**. A future at-rest algorithm change would have to
lean on the 1-byte `CHUNK_RECORD_SCHEMA_VERSION` prefix instead.

This is not urgent — AES-256-GCM needs no quantum-driven replacement —
but it is a divergence between the specs and the implementation, and it
should be closed before any at-rest algorithm change is attempted.

---

## No plaintext past gateway boundary (I-K1, I-K2)

This is the fundamental security invariant. Kiseki specifies:

1. No plaintext chunk is ever persisted to storage (I-K1).
2. No plaintext payload is sent on the wire between Kiseki components —
   gateway to log, gateway to chunk, the inter-node fabric, and
   replication (I-K2). The client protocol edge is outside I-K2: an
   authorized client receives plaintext by design (I-PN3). The shipped
   Raft transport carries no TLS of its own, so I-K2 on that link rests
   entirely on whether a payload was encrypted before it was proposed
   (I-K3, not re-verified for this page). And although the FUSE edge is
   outside I-K2, the shipped FUSE client sends plaintext over
   unencrypted TCP, which clause (N) of the theorem does not permit
   against a network observer (see
   [Encryption in transit](#encryption-in-transit)).
3. The system can enforce access to ciphertext without being able to
   read plaintext without tenant key material (I-K4).

### Where plaintext exists

Plaintext exists only in:

- **Client process memory**: For every client. (Client-side encryption,
  which would make this the *only* place for native clients, is not
  built.)
- **On the wire from the FUSE client**: the shipped native transport is
  plaintext TCP.
- **Gateway process memory**: Transiently, while the gateway encrypts
  protocol-path data.
- **Stream processor memory**: Stream processors cache tenant key
  material and are in the tenant trust domain (I-O3).
- **Client cache (L1)**: In-memory cache of decrypted chunks
  (zeroized on eviction or deallocation, I-CC2).
- **Client cache (L2)**: On-disk cache of decrypted chunks on local
  NVMe (zeroized before unlink, I-CC2).

---

## Content-addressed chunk IDs

Chunk identity is derived from content, serving both dedup and integrity:

- **Default**: `chunk_id = BLAKE3(plaintext)` (`SHA-256(plaintext)` with
  `KISEKI_CHUNK_HASH=sha256`). Enables cross-tenant dedup.
- **Opted-out tenants**: a keyed hash — `blake3::keyed_hash` under a
  tenant-derived key by default, `HMAC-SHA256(plaintext, tenant_key)` in
  SHA-256 mode. Cross-tenant dedup is impossible. Zero co-occurrence
  leak (I-K10).

Tenants that opt out of cross-tenant dedup pay a storage overhead
(identical data stored separately per tenant) but gain the guarantee
that no metadata (chunk IDs, refcounts) leaks information about data
similarity across tenants. For tenants on default dedup, equality of
chunk IDs across tenants is a **declared** leak: the theorem's
declassification set D12 includes it, so isolation (clause I) holds
modulo it rather than absolutely.

---

## Audit trail

Specified (I-A1, theorem clause A): security-relevant events are
recorded in an append-only, immutable audit log with the same durability
guarantees as the data log.

> **Not enforced.** The shipped server constructs the audit log in
> memory (`kiseki_audit::AuditLog::new()`, logged at boot as "audit log:
> in-memory"); every event is lost on restart (escalation #4). The
> Raft-backed audit store exists in code and is not wired. Which of the
> specified event classes the code emits is tracked separately; five of
> ADR-057's six emission claims had no enforcement point when checked
> ([escalation 2026-12-13](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-adr-057-enforcement-points-verified.md)).

The set of events clause (A) requires is **closed** — `E_sec`, enumerated
in §4 (A) of [the theorem](../architecture/theorem.md). It covers:

- Tenant data-plane operations (S3, NFS, FUSE, native)
- Lease acquire and release
- Key lifecycle — rotation, crypto-shred, post-shred cache wipe, provider
  configuration and migration
- Tuning-parameter changes; cluster-admin modifications to pools holding
  tenant data; device and node lifecycle transitions
- Advisory lifecycle, budget breaches and policy violations; policy
  changes and enforcement denials
- Cluster-admin access to tenant data and the approval that permits it
- Shard topology changes

Authentication outcomes (mTLS success or failure, revocation) and KMS
health are **not** in `E_sec`; the code may log them, but the theorem
does not require them to be audited.

### Audit scoping

- **Tenant audit export**: Filtered to the tenant's own events plus
  relevant system events. Delivered on the tenant's VLAN (I-A2).
  Sufficient for independent compliance demonstration (HIPAA
  Section 164.312 audit controls).
- **Cluster admin audit view**: System-level events only.
  Tenant-anonymous or aggregated (I-A3).

---

## Runtime integrity

Specified (I-O7): an optional runtime integrity monitor detects attempts
to access Kiseki process memory — ptrace, `/proc/pid/mem` access,
debugger attachment, core dump attempts — alerts both cluster admin and
tenant admin, and can optionally trigger key rotation.

> **Not wired.** `check_integrity`, `disable_core_dumps` and
> `lock_memory_pages` exist in `integrity.rs` and have no caller outside
> it and the acceptance steps (escalation #9). The shipped server
> neither monitors, disables core dumps, nor locks key pages.

---

## STRIDE Threat Analysis

Systematic analysis of Kiseki's attack surfaces using the
[STRIDE](https://en.wikipedia.org/wiki/STRIDE_(security)) framework.
The "Mitigation" column describes the **specified** mitigation; rows
whose mitigation the shipped server does not enforce say so inline, and
the [summary](#summary) counts both.

### Spoofing (identity)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Rogue node joins cluster | Raft peer handshake | mTLS with Cluster CA — only certs signed by the cluster CA are accepted. **Not enforced:** the Raft listener is built with no TLS config, so any host that reaches the port can speak Raft (escalation #3). Theorem axiom Ax-F F1 assumes no Byzantine behaviour on consensus paths; nothing in the shipped transport backs that assumption. | I-Auth1, I-K13 |
| Client impersonates tenant | Data fabric connection | mTLS required. OrgId extracted from cert OU or SPIFFE SAN. Fallback: UUID v5 from cert fingerprint (no anonymous access). | I-Auth1, I-Auth3 |
| Forged S3 request | S3 gateway | SigV4 signature validation with HMAC-SHA256 (constant-time comparison). `x-amz-date` required, `host` must be signed. **Not enforced:** the router gets an empty key store, the SigV4-verifying `resolve_tenant` is dead code, and every handler acts as the bootstrap tenant (escalation #1). | SigV4 auth |
| Forged JWT token | OIDC second-stage | `alg=none` rejected unconditionally. HS256 verified via HMAC. RS256/ES256 verified via JWKS with key ID matching. | I-Auth2 |
| NFS UID spoofing | NFS gateway | AUTH_SYS trusts client-asserted UID (known limitation). Mitigated by network segmentation and a per-export allowed method list. Kerberos (RPCSEC_GSS) is **not implemented**. | NFS auth |
| Replay or injection of requests | S3 gateway, Raft | S3: timestamp validation (TODO: ±15min window) — moot while S3 requests are unauthenticated. Raft rejects a *replayed* RPC with a stale term or log index, but an unauthenticated Raft port also accepts *fresh* RPCs from any host (escalation #3). | SigV4 |

**Residual risk**: NFS AUTH_SYS is inherently spoofable and Kerberos is not built, so NFS must be restricted to trusted networks.

### Tampering (data integrity)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Modify chunk on disk | Block device | CRC32C on every extent read. Mismatch → EC repair from parity. Periodic scrub with configurable sample rate. | I-C7, I-C8 |
| Modify chunk in transit | Fabric | TLS 1.3 (authenticated encryption) where TLS is configured; plaintext otherwise. RDMA paths use pre-encrypted chunks. GCM authentication catches a modified envelope on decrypt. | I-K2, I-Auth1 |
| Modify Raft log entry | Raft replication | Raft consensus — committed entries are immutable (I-L3). Log entries validated by majority before commit. **Not enforced against a network attacker:** Raft traffic is plaintext and unauthenticated, so entries can be modified in flight or injected by a non-member (escalation #3). | I-L2, I-L3 |
| Tamper with envelope | Crypto layer | AES-256-GCM authenticated encryption. Tampered ciphertext, auth tag, or nonce → decryption failure. AAD binding to chunk_id prevents envelope splicing (I-K17). | I-K7, I-K17 |
| Modify L2 cache file | Client NVMe | CRC32 trailer on every L2 read. Mismatch → bypass to canonical + delete corrupt entry. | I-CC7, I-CC13 |
| Corrupt staging manifest | Client cache | Invalid JSON silently skipped during manifest load. No data served from unverifiable source. | I-CC7 |

### Repudiation (deniability)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Admin denies action | Control plane | All admin operations (maintenance, quota, compliance, key rotation) recorded in cluster audit shard with timestamp, identity, and parameters. **Not enforced:** the audit log is in memory and lost on restart (escalation #4). | I-A1, I-A6 |
| Tenant denies access | Data path | All data access operations auditable. Tenant audit export provides filtered, coherent trail for compliance (HIPAA §164.312). **Not enforced:** as above. | I-A2 |
| Advisory abuse denied | Workflow advisory | Advisory lifecycle events (declare, end, phase-advance, budget-exceeded) logged per-occurrence. High-volume events sampled with per-second-per-workflow counts. | I-WA8 |
| Device state change denied | Storage | Device state transitions (Healthy→Degraded→Evacuating→Failed→Removed) recorded with timestamp, reason, admin identity. | I-D2 |
| Crypto-shred denied | Key management | Shred event logged in tenant audit shard. Key health check provides detection confirmation. Cache wipe events counted. **Not enforced:** crypto-shred itself has no production caller (escalation #6), and the client's key-health wipe is not wired. | I-K5, I-CC12 |

### Information disclosure (confidentiality)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Plaintext leak on wire | All RPCs | TLS on all data fabric connections; no plaintext payloads between components. **Not enforced:** TLS is off unless its three env vars are set; Raft has no TLS; the FUSE client sends plaintext over plaintext TCP (see [Encryption in transit](#encryption-in-transit)). | I-K2 |
| Plaintext on disk (server) | Chunk storage | All chunks encrypted at rest with system DEK (AES-256-GCM). No plaintext persisted on storage nodes. Compaction operates on headers only — never decrypts payloads. | I-K1, I-O2 |
| Plaintext on disk (client) | L2 cache | Cached plaintext on compute-node NVMe (same trust domain as process memory). File permissions 0600. Zeroize on eviction/wipe. Crash scrubber for orphaned pools — **not wired** (`scrub.rs` has no caller). FTL residual risk documented. | I-CC2, I-CC8 |
| Cross-tenant data leak | Multi-tenant | Tenant isolation (I-T1) modulo the theorem's declassification set D12, which for default-dedup tenants includes cross-tenant chunk-ID equality and lengths. Per-tenant encryption keys. Cluster admin cannot access tenant data without approval (I-T4). Keyed chunk IDs for dedup-opted-out tenants prevent co-occurrence analysis. | I-T1, I-T3, I-K10 |
| Telemetry leaks tenant info | Advisory | Telemetry scoped to caller's authorization. k-anonymity (k≥5) over neighbour workloads. Response shape unchanged under low-k conditions. Timing and size bucketed to prevent covert channels. | I-WA5, I-WA6, I-WA15 |
| Error messages leak state | All APIs | `AuthError` returns generic failures. `KmsError` uses enum variants not freeform strings. Advisory requests for unauthorized targets return same shape as absent targets. | I-WA6 |
| Core dump exposes keys | Server/client | Key material wrapped in `Zeroizing<Vec<u8>>`. Runtime integrity monitor detects debugger/ptrace and disables core dumps — **not wired** (escalation #9). | I-K8, I-O7 |
| Log messages leak data | Structured logging | Structured tracing with typed fields. No plaintext in log events. Tenant-scoped identifiers hashed in cluster-admin views. | I-A3, I-K8 |

### Denial of service (availability)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Raft leader flooding | Raft consensus | MAX_RAFT_RPC_SIZE (128MB) rejects oversized messages. Per-shard throughput guard (I-SF7) limits inline write rate. | ADV-S1, I-SF7 |
| Advisory hint flooding | Workflow advisory | Per-workload hint budget (hints/sec, concurrent workflows). Budget exceeded → local degradation only. Advisory isolated from data path (I-WA2). | I-WA7, I-WA16, I-WA17 |
| Connection pool exhaustion | Transport | `max_per_endpoint` connection cap. Circuit breaker trips after threshold failures. FabricSelector falls back to TCP. | Transport health |
| Disk exhaustion (metadata) | System NVMe | ADR-030 dynamic inline threshold. Soft limit → threshold reduction. Hard limit → threshold floor + alert via out-of-band gRPC. | I-SF1, I-SF2 |
| Disk exhaustion (data) | Device pools | Per-pool 5-state capacity thresholds (Healthy/Warning/Critical/ReadOnly/Full). Client placements rejected at Critical while reserving internal compaction/repair headroom; all writes blocked at ReadOnly; ENOSPC at Full. | I-C5 |
| Cache exhaustion (client) | Client NVMe | Per-process `max_cache_bytes`. Per-node `max_node_cache_bytes` (80% of filesystem). Disk-pressure backstop at 90%. | ADR-031 §8 |
| Audit log backpressure | Audit | Safety valve: if audit export stalls >24h, data GC proceeds with documented gap. Per-tenant configurable backpressure mode. | I-A5 |
| Shard split storm | Log | Exponential backoff per shard (2h floor, 24h cap). Cluster-wide concurrent migrations bounded by `max(1, num_nodes/10)`. | I-SF4 |

### Elevation of privilege (authorization)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Cluster admin accesses tenant data | Control plane | Zero-trust boundary. Access requires explicit tenant admin approval, time-bounded, scope-limited, audit-logged. | I-T4, I-T4c |
| Tenant escapes namespace | Data path | Namespace isolation per tenant. Cross-shard operations return EXDEV (I-L8). Compositions belong to exactly one tenant (I-X1). | I-T1, I-X1, I-L8 |
| Hint escalates priority | Advisory | Hints cannot extend capability. Cannot cause operation success that would otherwise be rejected. Cannot cross namespace/tenant boundary. Cannot bypass retention hold. | I-WA14 |
| Client escalates cache policy | Client cache | Client selections bounded by admin-set ceilings. Policy narrowing only (child ≤ parent). `cache_enabled=false` at any level → disabled for all children. | I-CC10, I-WA7 |
| KMS provider escalation | Key management | Provider abstraction opaque to callers (I-K16). No access-control decision depends on provider type. Provider migration requires 100% re-wrap before atomic switch. | I-K16, I-K20 |
| gRPC method escalation | Control plane | Per-method authorization. 9 admin-only methods gated by `require_admin()`. Unknown role → rejected. | gRPC authz |

### Summary

"Specified" counts threats with a designed mitigation. "Not enforced"
counts rows above whose mitigation the shipped server does not apply.
Rows not marked were not all re-verified against the code for this page;
absence of a marking is not evidence of enforcement.

| STRIDE Category | Threats | Specified mitigation | Not enforced in shipped code | Residual risk even when enforced |
|---|---|---|---|---|
| **Spoofing** | 6 | 5 | 3 — rogue Raft peer (#3), forged S3 request (#1), request injection on Raft | NFS AUTH_SYS UID spoofing; Kerberos not built |
| **Tampering** | 6 | 6 | 1 — Raft entries in flight (#3); fabric only when TLS is configured | — |
| **Repudiation** | 5 | 5 | 3 — admin and tenant audit trails are in memory (#4); crypto-shred has no caller (#6) | — |
| **Information disclosure** | 8 | 8 | 3 — plaintext on Raft and FUSE wires; orphan cache scrub; integrity monitor (#9) | Client L2 NVMe FTL remanence; D12 declassification for default-dedup tenants |
| **Denial of service** | 8 | 8 | not assessed for this page | — |
| **Elevation of privilege** | 6 | 6 | not assessed for this page | — |
| **Total** | **39** | **38** | **at least 10** | |

Mitigations for the residual risks:
1. NFS AUTH_SYS → restrict NFS to trusted networks (Kerberos is not built)
2. NVMe FTL data remanence → deploy OPAL/SED with per-boot key rotation
3. Chunk-ID declassification → opt the tenant out of cross-tenant dedup

---

## Formally verified security boundaries

Security-critical decision kernels and memory boundaries are machine-checked
in **Lean 4** against compiled Rust MIR via
[Anneal](https://github.com/google/anneal) (`make verify-lean`). A proof
here establishes that a function meets its contract; it is enforcement
only where the shipped path calls the function, and several do not
(marked below). The theorem these serve is not mechanized
([theorem §8](../architecture/theorem.md)).

- **Tenant & admin isolation** (`inplace_tenant_policy_kernel`): 128-bit
  `TenantId` matching (`I-T1`), `AccessRequest` state-machine & TTL expiry
  (`I-T4`), hierarchical quota admission (`I-T2` — **no write path calls
  it**), and compliance compression & staleness floors (`I-K9`, `I-K14`).
- **Key lifecycle & audit scoping** (`inplace_key_epoch_dedup_kernel`,
  `inplace_audit_policy_kernel`): rotation epoch windows (`I-K6`),
  compliance-gated crypto-shredding (`I-K5` — crypto-shred has no
  production caller; `I-C2b` — retention holds do not block GC,
  escalation 2026-12-11 B2), `DedupPolicy` ceiling
  admission (`I-K10`), coherent tenant audit export (`I-A2`), and
  cluster-admin tenant anonymization (`I-A3`).
- **SPIFFE SAN & gateway security** (`inplace_spiffe_san_kernel`,
  `inplace_pnfs_security_kernel`, `inplace_native_gateway_kernel`): RFC 3986
  percent-decode smuggling rejection & unique tenant SAN enforcement
  (`I-Auth3`, `I-NG4`), dual-opt-in NFS plaintext gate & `fh4` MAC/expiry
  validation (`I-PN1`, `I-PN7`), trusted-compute dual opt-in (`I-NG15`), and
  CXI pre-decode DoS bounds.
- **Advisory covert-channel & oracle defenses**
  (`inplace_advisory_telemetry_budget_kernel`,
  `inplace_advisory_workflow_policy_kernel`): `k >= 5` telemetry anonymity
  (`I-WA5`), uniform `SCOPE_NOT_FOUND` anti-oracle (`I-WA6`), and payload
  size & retry-delay bucketing (`I-WA15`).
- **FUSE zeroization & C-FFI memory safety** (`inplace_fuse_safety_kernel`,
  `inplace_client_ffi_kernel`): `ZeroOnCancel` drop zeroization (`I-FUSE-5`),
  null/slice pointer guards (ADR-043's FFI boundary contract — no invariant ID; the `I-B2`/`I-B4` labels formerly used here were never defined), and `CallerMemory` disjointness
  frame laws ([ADR-043](../decisions/adr/043-system-library-ffi.md)).

See [Formal Verification (Lean 4)](../architecture/formal-verification.md)
for the complete theorem inventory.
