# Security Model

Kiseki is designed with security as a foundational constraint, not a
bolted-on feature. The system enforces strong tenant isolation,
mandatory encryption, and a zero-trust boundary between infrastructure
operators and tenants.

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
- **Key derivation**: HKDF-SHA256 derives per-chunk DEKs from a system
  master key and the chunk ID (ADR-003).
- **Envelope**: Each chunk carries an envelope containing ciphertext,
  system-layer wrapping metadata, tenant-layer wrapping metadata, and
  authenticated metadata (chunk ID, algorithm identifiers, key epoch).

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

All data-fabric communication uses mTLS. No plaintext data crosses the
network.

**Where plaintext stops existing depends on which path the client takes** —
this is the single most important thing to understand about the model, and
the two paths differ:

```mermaid
flowchart LR
    s3["S3 / NFS client"]
    gw["Protocol gateway<br/>encrypts here"]
    nc["Native client<br/>FUSE / FFI / Python<br/>encrypts here"]
    fab["Data fabric<br/>mTLS + hybrid PQ key exchange"]
    store["Chunk store<br/>AES-256-GCM envelopes"]

    s3 -->|"plaintext over TLS"| gw
    gw -->|"ciphertext"| fab
    nc -->|"ciphertext"| fab
    fab --> store

    classDef crypto fill:#4a2630,stroke:#e07a7a,color:#f3d9dd
    classDef data fill:#1d4a44,stroke:#2a9d8f,color:#d6efe9
    classDef fabric fill:#242a36,stroke:#6b7a90,color:#c8cad8
    class gw,nc crypto
    class store data
    class s3,fab fabric
```

*Rose marks where encryption happens. On the gateway path, plaintext exists
in gateway process memory; on the native path it never leaves the workload
process.*

The practical consequence: a tenant who cannot accept plaintext in the
gateway's address space must use the native client. TLS protects the
S3/NFS hop on the wire, but the gateway necessarily sees cleartext in
order to encrypt it.

- **Data path**: mTLS with per-tenant certificates signed by the
  Cluster CA (I-K2).
- **Raft consensus**: mTLS between Raft peers.
- **Key manager**: mTLS between storage nodes and the key manager.
- **Client to gateway**: TLS (clients send plaintext over TLS; the
  gateway encrypts before writing).
- **Native client**: Client-side encryption (plaintext never leaves
  the workload process).

### Protocol gateway encryption

Protocol gateway clients (NFS, S3) send plaintext over TLS to the
gateway. The gateway performs tenant-layer encryption before writing to
the storage layer. This means plaintext exists in gateway process memory
but never on the wire in cleartext and never at rest.

### Native client encryption

Native clients (FUSE, FFI, Python) perform tenant-layer encryption
themselves. Plaintext never leaves the workload process and never
traverses the data fabric.

---

## FIPS 140-2/3 compliance

Kiseki uses `aws-lc-rs` as its cryptographic backend, which provides
a FIPS 140-2/3 validated implementation of:

- AES-256-GCM (authenticated encryption)
- HKDF-SHA256 (key derivation)
- SHA-256 (content-addressed chunk IDs)
- HMAC-SHA256 (per-tenant chunk IDs for opted-out tenants)

The FIPS feature is controlled by the `kiseki-crypto/fips` feature
flag at compile time.

### Crypto-agility

Envelope metadata carries algorithm identifiers for crypto-agility.
If a new algorithm is needed (e.g., post-quantum), envelopes can carry
the new algorithm identifier alongside the existing one during a
transition period.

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

Fabric mTLS, gRPC, S3 HTTPS, and NFS-over-TLS all negotiate the hybrid
group `X25519MLKEM768` in preference to classical ECDHE. The group
concatenates ML-KEM-768 (FIPS 203) with classical X25519, so the
handshake is **no weaker than X25519 alone** even if ML-KEM is broken —
an adversary must break both.

This is urgent in a way the other layers are not. An adversary who
records fabric traffic today can decrypt it retroactively once a
quantum computer exists. For a storage system holding long-lived data,
that window is the live risk — not a future one.

The implementation comes from rustls's `aws-lc-rs` provider; kiseki
adds no post-quantum crate of its own. **It depends on the rustls
`prefer-post-quantum` cargo feature**, which is a *default* feature and
is therefore silently dropped by `default-features = false`. Dropping
it does not remove ML-KEM — it demotes `X25519MLKEM768` to last in
`DEFAULT_KX_GROUPS`. Because the rustls server picks the first group the
*client* offered that it also supports, and both ends of the fabric are
kiseki, losing the feature makes the entire cluster fall back to
classical X25519 with the ML-KEM code linked in but never exercised.

The feature is listed explicitly at all five rustls declaration sites
(workspace root plus `kiseki-acceptance`, `kiseki-server`,
`kiseki-client`, `kiseki-gateway`). It becomes unconditional upstream in
rustls 0.23.48. Regressions are caught by:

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

This is the fundamental security invariant. Kiseki guarantees:

1. No plaintext chunk is ever persisted to storage (I-K1).
2. No plaintext payload is ever sent on the wire between any components
   (I-K2).
3. The system can enforce access to ciphertext without being able to
   read plaintext without tenant key material (I-K4).

### Where plaintext exists

Plaintext exists only in:

- **Client process memory**: For native clients that perform client-side
  encryption.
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

- **Default**: `chunk_id = SHA-256(plaintext)`. Enables cross-tenant
  dedup.
- **Opted-out tenants**: `chunk_id = HMAC-SHA256(plaintext,
  tenant_key)`. Cross-tenant dedup is impossible. Zero co-occurrence
  leak (I-K10).

Tenants that opt out of cross-tenant dedup pay a storage overhead
(identical data stored separately per tenant) but gain the guarantee
that no metadata (chunk IDs, refcounts) leaks information about data
similarity across tenants.

---

## Audit trail

All security-relevant events are recorded in an append-only, immutable
audit log with the same durability guarantees as the data log (I-A1).

Audit events include:

- Data access (read/write by tenant, workload, client)
- Key lifecycle (rotation, crypto-shred, KMS health)
- Admin actions (pool changes, device management, tuning parameters)
- Policy changes (quotas, compliance tags, advisory policy)
- Authentication events (mTLS success/failure, cert revocation)

### Audit scoping

- **Tenant audit export**: Filtered to the tenant's own events plus
  relevant system events. Delivered on the tenant's VLAN (I-A2).
  Sufficient for independent compliance demonstration (HIPAA
  Section 164.312 audit controls).
- **Cluster admin audit view**: System-level events only.
  Tenant-anonymous or aggregated (I-A3).

---

## Runtime integrity

An optional runtime integrity monitor detects attempts to access Kiseki
process memory (I-O7):

- ptrace detection
- `/proc/pid/mem` access monitoring
- Debugger attachment detection
- Core dump attempt detection

On detection, the monitor alerts both cluster admin and tenant admin.
Optional auto-rotation of keys can be configured as a response.

---

## STRIDE Threat Analysis

Systematic analysis of Kiseki's attack surfaces using the
[STRIDE](https://en.wikipedia.org/wiki/STRIDE_(security)) framework.

### Spoofing (identity)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Rogue node joins cluster | Raft peer handshake | mTLS with Cluster CA — only certs signed by the cluster CA are accepted. Raft RPC server rejects plaintext when TLS is configured. | I-Auth1, I-K13 |
| Client impersonates tenant | Data fabric connection | mTLS required. OrgId extracted from cert OU or SPIFFE SAN. Fallback: UUID v5 from cert fingerprint (no anonymous access). | I-Auth1, I-Auth3 |
| Forged S3 request | S3 gateway | SigV4 signature validation with HMAC-SHA256 (constant-time comparison). `x-amz-date` required, `host` must be signed. | SigV4 auth |
| Forged JWT token | OIDC second-stage | `alg=none` rejected unconditionally. HS256 verified via HMAC. RS256/ES256 verified via JWKS with key ID matching. | I-Auth2 |
| NFS UID spoofing | NFS gateway | AUTH_SYS trusts client-asserted UID (known limitation). Mitigated by: network segmentation, Kerberos for production, per-export allowed method list. | NFS auth |
| Replay of captured request | S3 gateway | Timestamp validation (TODO: ±15min window). Captured Raft RPCs are harmless (Raft rejects stale term/log index). | SigV4 |

**Residual risk**: NFS AUTH_SYS is inherently spoofable. Production deployments MUST use Kerberos or restrict NFS to trusted networks.

### Tampering (data integrity)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Modify chunk on disk | Block device | CRC32C on every extent read. Mismatch → EC repair from parity. Periodic scrub with configurable sample rate. | I-C7, I-C8 |
| Modify chunk in transit | Fabric | TLS 1.3 (authenticated encryption). RDMA paths use pre-encrypted chunks. | I-K2, I-Auth1 |
| Modify Raft log entry | Raft replication | Raft consensus — committed entries are immutable (I-L3). Log entries validated by majority before commit. WAL journal for crash-safe bitmap. | I-L2, I-L3 |
| Tamper with envelope | Crypto layer | AES-256-GCM authenticated encryption. Tampered ciphertext, auth tag, or nonce → decryption failure. AAD binding to chunk_id prevents envelope splicing (I-K17). | I-K7, I-K17 |
| Modify L2 cache file | Client NVMe | CRC32 trailer on every L2 read. Mismatch → bypass to canonical + delete corrupt entry. | I-CC7, I-CC13 |
| Corrupt staging manifest | Client cache | Invalid JSON silently skipped during manifest load. No data served from unverifiable source. | I-CC7 |

### Repudiation (deniability)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Admin denies action | Control plane | All admin operations (maintenance, quota, compliance, key rotation) recorded in cluster audit shard with timestamp, identity, and parameters. | I-A1, I-A6 |
| Tenant denies access | Data path | All data access operations auditable. Tenant audit export provides filtered, coherent trail for compliance (HIPAA §164.312). | I-A2 |
| Advisory abuse denied | Workflow advisory | Advisory lifecycle events (declare, end, phase-advance, budget-exceeded) logged per-occurrence. High-volume events sampled with per-second-per-workflow counts. | I-WA8 |
| Device state change denied | Storage | Device state transitions (Healthy→Degraded→Evacuating→Failed→Removed) recorded with timestamp, reason, admin identity. | I-D2 |
| Crypto-shred denied | Key management | Shred event logged in tenant audit shard. Key health check provides detection confirmation. Cache wipe events counted. | I-K5, I-CC12 |

### Information disclosure (confidentiality)

| Threat | Attack surface | Mitigation | Invariant |
|--------|---------------|------------|-----------|
| Plaintext leak on wire | All RPCs | TLS mandatory on all data fabric connections. No plaintext payloads transmitted. | I-K1, I-K2 |
| Plaintext on disk (server) | Chunk storage | All chunks encrypted at rest with system DEK (AES-256-GCM). No plaintext persisted on storage nodes. Compaction operates on headers only — never decrypts payloads. | I-K1, I-O2 |
| Plaintext on disk (client) | L2 cache | Cached plaintext on compute-node NVMe (same trust domain as process memory). File permissions 0600. Zeroize on eviction/wipe. Crash scrubber for orphaned pools. FTL residual risk documented. | I-CC2, I-CC8 |
| Cross-tenant data leak | Multi-tenant | Full tenant isolation (I-T1). Per-tenant encryption keys. Cluster admin cannot access tenant data without approval (I-T4). HMAC-keyed chunk IDs for dedup-opted-out tenants prevent co-occurrence analysis. | I-T1, I-T3, I-K10 |
| Telemetry leaks tenant info | Advisory | Telemetry scoped to caller's authorization. k-anonymity (k≥5) over neighbour workloads. Response shape unchanged under low-k conditions. Timing and size bucketed to prevent covert channels. | I-WA5, I-WA6, I-WA15 |
| Error messages leak state | All APIs | `AuthError` returns generic failures. `KmsError` uses enum variants not freeform strings. Advisory requests for unauthorized targets return same shape as absent targets. | I-WA6 |
| Core dump exposes keys | Server/client | Key material wrapped in `Zeroizing<Vec<u8>>`. Runtime integrity monitor detects debugger/ptrace. | I-K8, I-O7 |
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

| STRIDE Category | Threats identified | Mitigated | Residual risk |
|----------------|-------------------|-----------|---------------|
| **Spoofing** | 6 | 5 | NFS AUTH_SYS UID spoofing (use Kerberos in prod) |
| **Tampering** | 6 | 6 | None — all paths have integrity verification |
| **Repudiation** | 5 | 5 | None — comprehensive audit trail |
| **Information disclosure** | 8 | 8 | Client L2 NVMe FTL residual (use OPAL/SED) |
| **Denial of service** | 8 | 8 | None — all paths have rate limiting/backpressure |
| **Elevation of privilege** | 6 | 6 | None — defense in depth at every boundary |
| **Total** | **39** | **37** | **2 documented residual risks** |

Both residual risks have documented mitigations:
1. NFS AUTH_SYS → deploy Kerberos or restrict to trusted networks
2. NVMe FTL data remanence → deploy OPAL/SED with per-boot key rotation

---

## Formally verified security boundaries

Security-critical decision kernels and memory boundaries are machine-checked
in **Lean 4** against compiled Rust MIR via
[Anneal](https://github.com/google/anneal) (`make verify-lean`):

- **Tenant & admin isolation** (`inplace_tenant_policy_kernel`): 128-bit
  `TenantId` matching (`I-T1`), `AccessRequest` state-machine & TTL expiry
  (`I-T4`), hierarchical quota admission (`I-T2`), and compliance compression
  & staleness floors (`I-K9`, `I-K14`).
- **Key lifecycle & audit scoping** (`inplace_key_epoch_dedup_kernel`,
  `inplace_audit_policy_kernel`): rotation epoch windows (`I-K6`),
  compliance-gated crypto-shredding (`I-K5`, `I-C2b`), `DedupPolicy` ceiling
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
