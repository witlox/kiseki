# Security Model

Security is a foundational constraint of Kiseki's design. The design
specifies strong tenant isolation, mandatory encryption, and a
zero-trust boundary between infrastructure operators and tenants.

The guarantees are clauses (N) Isolation and (A) Accountability of
[The Correctness Theorem](../architecture/theorem.md). The theorem also
fixes the adversaries: the threat model of `A-E4` is a malicious
insider, a physical thief and a network observer, under full regulatory
scope. The cluster admin is untrusted with plaintext. Definition D12
states exactly what isolation declassifies.

This page states the required design. Whether the shipped server meets
it is tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations)
and `specs/implementation/enforcement-parity.md`.

> **Implementation note (unverified against code).**
> [Shipped surfaces that violate the theorem](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)
> records that S3 requests are not authenticated and that Raft runs
> without TLS. Until that escalation is resolved, do not expose the S3
> or Raft ports to untrusted networks.

---

## Zero-trust boundary

Kiseki separates two administrative domains (I-T4).

### Cluster admin (infrastructure operator)

- Manages nodes, global policy, system keys, pools and devices.
- **Cannot** access tenant config, logs or data without explicit tenant
  admin approval (I-T4).
- Sees operational metrics only in tenant-anonymous or aggregated form
  (I-A3, ADR-015).
- Modifications to pools containing tenant data are audit-logged to the
  affected tenant's audit shard (I-T4c).

### Tenant admin (data owner)

- Controls tenant keys, projects, workload authorization, compliance
  tags and user access.
- Grants or denies cluster admin access requests.
- Receives tenant-scoped audit exports sufficient for independent
  compliance demonstration (I-A2).
- Can crypto-shred, which makes the tenant's data unreadable (I-K5).
  The one exception is an opt-in cross-tenant chunk that another tenant
  still references.

### Access request flow

When a cluster admin needs access to tenant resources, for debugging,
migration or similar:

1. The cluster admin submits an access request through the control
   plane.
2. The tenant admin reviews it and approves or denies it.
3. If approved, access is time-bounded and scoped.
4. The access, and the approval that permits it, are recorded in the
   audit log (I-A7).

---

## Encryption at rest

Every chunk stored on disk is encrypted. There are no exceptions (I-K1).

- **Algorithm.** AES-256-GCM, authenticated encryption (I-K7).
- **Key derivation** (ADR-003 Rev 2). Each object's system DEK is
  derived with HKDF-SHA256 from two secret inputs: the system master key
  for the epoch, and the object's secret, which is stored only wrapped
  under the tenant KEK. Neither alone yields a DEK. DEKs are never
  stored.
- **Envelope.** Ciphertext plus authenticated metadata: object ID,
  algorithm identifiers, key epoch, nonce and tag. A delta payload's
  envelope also carries its wrapped object secret. A chunk's wrapped
  secret travels with each tenant's chunk reference instead.
- **Master keys.** Held by the system key manager, an internal service
  with its own HA and consensus that is at least as available as the
  log (I-K12, ADR-007). It never sees object IDs or object secrets.

See [Encryption Model](../architecture/encryption.md) for the full
derivation.

### What is encrypted

| Data | Encryption | Source |
|------|-----------|----------|
| Chunk data | AES-256-GCM under the chunk's system DEK | I-K1, ADR-003 |
| Inline small-file content | Sealed exactly like a chunk | ADR-003, ADR-030 |
| Delta payloads (names, attributes, inline data) | AES-256-GCM under a DEK that cannot be derived without the tenant KEK | I-K3 |
| Backups | Encrypted chunk data, log snapshots and control plane state, encrypted with the system key | ADR-016 |
| Federation replication | Ciphertext only; no key material in the stream | Glossary *Federation peer* |

### What is not encrypted

- **Delta headers.** Sequence, shard ID, `hashed_key`, operation type and
  timestamp are cleartext or system-encrypted (I-K3, I-L7). Compaction
  operates on headers only (I-O2). Headers carry no tenant content.
  Because shards are single-tenant and a header names its shard, they do
  attribute deltas to tenants. That attribution is declassified (D12,
  ADR-017 Rev 2).
- **Metrics.** Aggregated, with per-tenant metrics anonymized for the
  cluster admin (ADR-015).

---

## Encryption in transit

No plaintext payload is sent on the wire between Kiseki components:
gateway to log, gateway to chunk, the inter-node fabric, and
replication (I-K2). The theorem's crypto axiom goes further: every link
that carries tenant data is authenticated and encrypted (Ax-C).

| Hop | Required | Source |
|---|---|---|
| Raft replication between nodes | Authenticated and encrypted | I-K2, Ax-C |
| Data fabric (gRPC, chunk fabric) | mTLS against the Cluster CA | I-Auth1, I-K13 |
| S3 client to gateway | HTTPS; SigV4 request authentication | ADR-023 |
| NFS client to gateway | NFS-over-TLS by default. The two-flag plaintext fallback takes a deployment outside the theorem | I-PN7, Ax-C |
| Native client | mTLS with the tenant certificate | I-Auth1 |
| Storage node to tenant KMS | mTLS for every network-based provider | ADR-028 |
| Federation | Ciphertext only | Glossary *Federation peer* |

The client protocol edge is outside I-K2. An authorized client receives
plaintext by design (I-K2, I-PN3), and clause (N) exempts it because
that client acts with the tenant's authority (D10).

### Protocol gateway encryption

Protocol clients (NFS, S3) send plaintext over TLS to the gateway. The
gateway encrypts before writing to the log or to chunks, so plaintext
exists transiently in gateway memory and never at rest (domain model,
Protocol Gateway).

### Native client encryption

The server seals every write, for every surface, native included
(domain model §6, ADR-042 §10). For reads, the native gateway data
service has two modes:

- `crypto_boundary = ServerOnly`, the default: the server decrypts and
  returns plaintext over an encrypted binding (gRPC/h2 or TCP-framed over
  TLS; never over RDMA or a sealed link, I-NG29);
- `crypto_boundary = TrustedCompute`: a client that asks for it is given
  the sealed pieces of an object that it may read, and the key of each
  piece, and decrypts them. It is never given the tenant's key.

The second one is off until two admins turn it on for a bucket: the
tenant's admin accepts the weaker crypto-shred, and after that a cluster
admin turns it on. It is refused, and ends, where HIPAA applies to the
tenant or any of its buckets, and for a tenant with a key of its own.

What is given up is this: a client that keeps the key of a chunk can open
that chunk wherever it finds it stored. That stays so after its right was
withdrawn, after the mode was turned off, and after the tenant's keys were
shredded, until the chunk is sealed again under a new system key or is
gone. Where nodes have a [sealed link](../admin/configuration.md#sealed-link), whoever
recorded it can open a chunk in their recording as soon as they get its
key, whatever became of the chunk. Each read that answered with keys is in the operation records, as
`read-sealed`, also where reads are not recorded. After a shred these
records no longer say who it was. So export them before you shred the keys
of a tenant that had the mode on. See
[`kiseki-admin client-keys`](../api/cli.md#client-keys).

Plaintext therefore crosses only the authenticated, encrypted client
edge, as I-K2 allows.

---

## FIPS 140-2/3

A regulated deployment runs the FIPS profile (`A-R1`); the default
BLAKE3 profile carries no FIPS compliance claim. The backend is
`aws-lc-rs`, which offers a validated module for AES-256-GCM,
HKDF-SHA256, SHA-256 and HMAC-SHA256. BLAKE3, the default hash profile
for chunk IDs (ADR-044 rev 2), is not FIPS-approved. A FIPS deployment
therefore uses the SHA-256 profile. See
[Encryption Model — FIPS](../architecture/encryption.md#fips).

### Crypto-agility

The envelope carries algorithm identifiers, so a new algorithm can
coexist with the old one during a transition (`A-R2`, glossary
*Envelope*).

---

## Post-quantum posture

The quantum threat is not uniform across the stack. Shor's algorithm
breaks RSA and elliptic-curve cryptography, which covers key exchange
and signatures. Grover's algorithm weakens symmetric primitives only
quadratically, which leaves AES-256 and SHA-256 with adequate margin.
What separates the layers is **when** the exposure begins (`A-R2`):

| Layer | Primitive | Quantum exposure | Position |
|---|---|---|---|
| Key exchange (TLS 1.3) | X25519MLKEM768 hybrid | **Live now**: harvest now, decrypt later | Hardened |
| Signatures (certificates) | ECDSA P-256 | Only once quantum hardware exists | Deferred |
| Data at rest | AES-256-GCM | Quadratic only; 256-bit margin adequate | No action needed |
| Key derivation | HKDF-SHA256 | Quadratic only | No action needed |
| Content addressing | BLAKE3 / SHA-256, keyed or plain (32-byte) | Collision resistance adequate | No action needed |

### Key exchange is hardened

Every TLS connection negotiates the hybrid group `X25519MLKEM768` in
preference to classical ECDHE. This covers fabric mTLS, gRPC, S3 HTTPS
and NFS-over-TLS. The group concatenates ML-KEM-768 (FIPS 203) with
classical X25519, so the handshake is **no weaker than X25519 alone**
even if ML-KEM is broken. An adversary must break both.

This is urgent in a way the other layers are not. An adversary who
records fabric traffic today can decrypt it retroactively once a
quantum computer exists. For a storage system holding long-lived data,
that window is the live risk, not a future one.

The witness is the scenario "Fabric mTLS negotiates hybrid post-quantum
key exchange (A-R2)" in `specs/features/authentication.feature`. It
requires both peers to report the hybrid group, and requires the hybrid
group to be offered first.

### Signatures are deferred, deliberately

Certificates remain ECDSA P-256. This is a considered position. A
signature forged in the future does not retroactively compromise a
session that has already completed: authentication has no
harvest-now-decrypt-later analogue. Migrating certificates can wait for
the PKI ecosystem (CA support, chain sizes, hardware tokens) to settle.

---

## No plaintext past the gateway boundary (I-K1, I-K2, I-K4)

This is the fundamental security property:

1. No plaintext chunk is ever persisted to storage (I-K1).
2. No plaintext payload is sent on the wire between Kiseki components
   (I-K2).
3. The system can enforce access to ciphertext without being able to
   read plaintext without tenant key material (I-K4). With ADR-003
   Rev 2, the system master key alone derives no DEK.

### Where plaintext exists

Plaintext exists only in:

- **The tenant's client domain**: workload process memory, and the
  kernel's pages on the compute node. The client overwrites what it frees
  (I-CC2). What a mount keeps on a disk is sealed, and is no plaintext. Clause (N)'s first line excludes this domain, which belongs
  to the tenant. Its shred line still covers the cache, because I-CC12
  wipes it within a bound.
- **Gateway memory**: transiently, while the gateway encrypts or
  decrypts for a protocol client. The node gateway is in the trust domain
  of each tenant it serves, on condition that its key cache is locked in
  memory and excluded from core dumps (I-O3, D26c). Since 2026-12-19 the
  cached KEKs and tenant root live in `kiseki_crypto::LockedSecret32`
  (heap-pinned, `mlock`ed, `MADV_DONTDUMP`), and the server sets
  `RLIMIT_CORE` to 0 at boot. Locking is best-effort: when
  `RLIMIT_MEMLOCK` or `CAP_IPC_LOCK` forbids it, the server logs one
  warning and carries on, and the condition does not hold on that node
  (D26c-i).
- **Stream processor memory**: stream processors cache tenant key
  material and are in the tenant's trust domain (I-O3).

---

## Content-addressed chunk IDs

Chunk identity is derived from content. It serves both dedup and
integrity (I-K10, I-X2):

- **Default: per-tenant dedup.** The chunk ID is a keyed hash of the
  plaintext under the tenant's dedup key: keyed BLAKE3 by default,
  HMAC-SHA256 in the FIPS profile (ADR-044). Cross-tenant dedup is
  impossible. Chunk IDs leak nothing across tenants; within a tenant,
  equal chunks still have equal IDs (D12 (c)).
- **Opt-in: cross-tenant dedup.** The chunk ID is a plain hash of the
  plaintext, BLAKE3 or SHA-256. Identical data across opted-in tenants
  is stored once. In exchange, anyone who sees a chunk ID and holds a
  candidate plaintext can confirm that it is stored. That is a
  **declared** leak, D12 (b), accepted by `A-K4` for opted-in tenants
  only.

---

## Audit trail

Security-relevant events are recorded in an append-only, immutable audit
log with the same durability guarantees as the data log (I-A1, clause
(A)).

The set of events clause (A) requires is **closed**: `E_sec`, enumerated
in §4 (A) of [the theorem](../architecture/theorem.md). It covers:

- tenant data-plane operations (S3, NFS, FUSE, native) (I-NG7);
- lease acquire and release (I-NG23);
- key lifecycle: rotation, crypto-shred, post-shred cache wipe, provider
  configuration and migration (I-A7);
- tuning-parameter changes (I-A6);
- cluster-admin modifications to pools holding tenant data (I-T4c);
- device and node lifecycle transitions (I-D2, I-N6);
- advisory lifecycle, budget breaches and policy violations (I-WA8);
- policy changes and policy-enforcement denials (I-A7);
- cluster-admin access to tenant data, and the approval that permits it
  (I-A7);
- shard topology changes (I-A7).

An event outside `E_sec` is not required to be audited. Authentication
outcomes and KMS health are not classes of `E_sec`.

An event may be recovered from an individual record, from an aggregate
record that preserves the fact and the count of its class, or from the
log entry itself while that entry is retained. The fourth route is a gap
record. It is allowed only when a tenant's audit export has stalled past
its threshold and data GC proceeds anyway (I-A5). A tenant that chooses
backpressure mode never gets a gap; its writes are throttled instead.

### Audit scoping

- **Tenant audit export.** Filtered to the tenant's own events plus
  relevant system events, and delivered on the tenant's VLAN (I-A2).
  Sufficient for independent compliance demonstration (HIPAA §164.312
  audit controls). Clause (A) requires it to be complete for the tenant, from
  the time on up to which records were removed by their age (I-A8).
- **Cluster admin audit view.** System-level events only,
  tenant-anonymous or aggregated (I-A3). Clause (A) requires that it
  reveal nothing clause (N) forbids.

---

## Runtime integrity

No other program of the same user can attach to a server or a keyserver, or read its memory
(I-O7, ADR-018). Root can: whoever is root on a storage node can have its keys.

Each also watches itself for a debugger, for core dumps or reading that somebody allowed again,
and for a library from outside (`LD_PRELOAD`). When it sees one it goes on serving, and

- records it in the cluster's audit log, and a server also in that of each tenant whose key it
  has in memory;
- shows it in `kiseki_memory_exposed{sign}` and in its log.

Nothing is rotated by itself. `kiseki-admin keys rotate` gives a new system key; nothing rotates a
tenant's key today, except one that is at the tenant's own provider.

The master key cached on a storage node is the highest-value target
there. ADR-003 accepts this risk with mitigations: memory locking,
exclusion from core dumps, seccomp, and core dumps disabled.

---

## STRIDE threat analysis

This section analyses Kiseki's attack surfaces with the
[STRIDE](https://en.wikipedia.org/wiki/STRIDE_(security)) framework. The
"Mitigation" column gives the **specified** mitigation. Whether the
shipped server applies it is tracked in the escalations linked at the
top of this page.

### Spoofing (identity)

> **Warning — without a token nobody is told apart inside a tenant.** Every operation asks for
> rights that the tenant's admin sets
> ([`kiseki-admin rights`](../api/cli.md#rights)). A request shows who makes it with a token, or
> with a short-lived key (S3) or a certificate (NFS) that was made from one. With an
> ordinary access key or a tenant's certificate alone, whoever has any credential of a tenant (an access key, a
> certificate, or a network connection where a surface has no TLS) has what the
> lists give `anyone`. Without a list a bucket is open to nobody, except on a server of a
> single node and to the first tenant of a cluster for development. A certificate for NFS is one identity for the
> whole machine; with Kerberos each user of a machine is told apart, if they come with a ticket
> ([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-26-nobody-is-told-apart-inside-a-tenant.md)).

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Rogue node joins cluster | Raft peer connection | Peers authenticate against the Cluster CA. Theorem axiom Ax-F F1 assumes no Byzantine behaviour on consensus paths; peer authentication is what keeps a non-member off them | I-K2, Ax-C |
| Client impersonates tenant | Data fabric connection | mTLS with a per-tenant certificate; no anonymous access. On the native path, the payload `tenant_id` must equal the canonical SAN tenant | I-Auth1, I-NG1 |
| Forged S3 request | S3 gateway | Over TLS: SigV4 signature validation, and the access key maps to a tenant; or the tenant's certificate. Production does not start without TLS | ADR-023, ADR-058 |
| Forged workload credential | Second-stage auth | Credential validated against the tenant IdP's authorization | I-Auth2 |
| NFS UID spoofing | NFS gateway | The UID decides nothing. The identity is the one in the client's certificate, or none | ADR-059 |
| Replay of requests | S3 gateway, native gateway | SigV4 binds a request timestamp. Native handle tokens are bound to the certificate SAN; CXI attestation envelopes carry a nonce and a ±30 s replay window | ADR-023, I-NG17, I-NG25 |

**Residual risk**: `AUTH_SYS` is inherently spoofable, and the specs
define no stronger NFS credential.

### Tampering (data integrity)

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Modify chunk on disk | Block device | Per-extent CRC32 checked on read: a mismatch is hardware corruption and triggers EC repair. A GCM tag failure after the CRC passes is tampering | ADR-029, I-K7 |
| Modify chunk in transit | Fabric | TLS 1.3 on every link; GCM authentication catches a modified envelope on decrypt | I-K2, Ax-C, I-K7 |
| Modify Raft log entry | Raft replication | Committed entries are immutable; links are authenticated | I-L3, Ax-C |
| Tamper with envelope | Crypto layer | AES-256-GCM: modified ciphertext, tag or nonce fails decryption. AAD binding of the wrapped secret to the object ID prevents splicing | I-K7, I-K17 |
| Modify a file of the cache | Client NVMe | Each is sealed with AES-256-GCM and has a CRC32 inside; what does not open is removed and read from the server | I-CC7, I-CC13 |

### Repudiation (deniability)

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Admin denies action | Control plane | Tuning changes are recorded with parameter, old and new value, timestamp and admin identity. Cluster-admin access to tenant data is recorded with its approval | I-A6, I-A7 |
| Tenant denies access | Data path | Every change and every refusal on the tenant's data plane is in `E_sec`, and reads where they are switched on or the tenant is strict (specified, not built). The tenant audit export gives a coherent trail for compliance | I-NG7, I-A2 |
| Advisory abuse denied | Workflow advisory | Advisory lifecycle events are logged. Hints are counted for each workflow and second, in the tenant's operation records | I-WA8 |
| Device state change denied | Storage | Device transitions are recorded with timestamp, reason and admin identity | I-D2 |
| Crypto-shred denied | Key management | Crypto-shred and the post-shred cache wipe are key-lifecycle events in `E_sec` | I-A7, I-K5, I-CC12 |

### Information disclosure (confidentiality)

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Plaintext leak on wire | All RPCs | No plaintext payload between components; every tenant-data link authenticated and encrypted | I-K2, Ax-C |
| Plaintext on disk (server) | Chunk storage | Every chunk encrypted at rest; compaction never decrypts payloads | I-K1, I-O2 |
| Plaintext on disk (client) | Cache of a mount | Files are sealed with a key that is only in the memory of the mount; pools that nobody holds are removed | I-CC2, I-CC8 |
| Cross-tenant data leak | Multi-tenant | Isolation modulo D12. Per-tenant keys. Per-tenant keyed chunk IDs by default. No cluster admin access without approval | I-T1, I-T3, I-K10, I-T4 |
| Telemetry leaks tenant info | Advisory | Telemetry says what the tenant uses itself, and is computed from nothing else; all events have one size, one a second | I-WA5, I-WA15 |
| Existence oracle | Advisory | Unauthorized and absent targets return identical responses | I-WA6 |
| Key exposure in memory | Server, client | Keys never logged, printed, transmitted in the clear or stored in configuration. The server and the keyserver shut other programs of their user out and watch for a debugger; a client does neither | I-K8, I-O7 |
| Log messages leak data | Structured logging | No keys in logs; cluster-admin views are tenant-anonymous | I-K8, I-A3 |

### Denial of service (availability)

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Raft message flooding | Raft transport | Oversized Raft messages are rejected. Per-shard inline throughput is capped | ADV-S1, I-SF7 |
| Advisory hint flooding | Workflow advisory | Per-workload hint budgets; declare-rate and payload-size bounds. Exceeding a budget degrades only that workload. Advisory is isolated from the data path | I-WA7, I-WA16, I-WA17, I-WA2 |
| Disk exhaustion (metadata) | System disk | Soft limit lowers the inline threshold; hard limit forces it to the floor | I-SF1, I-SF2 |
| Disk exhaustion (data) | Device pools | Writes rejected at the Critical threshold; ENOSPC at Full | I-C5, ADR-024 |
| Cache exhaustion (client) | Client NVMe | Per-process and per-node cache limits | ADR-031 |
| Audit log backpressure | Audit | If a tenant's audit export stalls past its threshold (default 24 h), data GC proceeds with a recorded gap. Per tenant, backpressure mode throttles writes instead | I-A5 |
| Too many shards change voters at once | Log | A drain changes the voters of one shard at a time, or of one per ten staying nodes (a policy of each leader, without a coordinator). Votes that leave slow disks have a cap of the same size, and each shard is left alone for 2 to 24 hours after a change | I-SF4 |

### Elevation of privilege (authorization)

| Threat | Attack surface | Mitigation | Source |
|--------|---------------|------------|-----------|
| Cluster admin accesses tenant data | Control plane | Zero-trust boundary: explicit tenant admin approval, time-bounded, scoped, audited. The master key alone derives no DEK | I-T4, I-A7, I-K4 |
| Tenant escapes namespace | Data path | A composition belongs to exactly one tenant; cross-shard rename returns EXDEV | I-X1, I-L8 |
| Hint escalates priority | Advisory | A hint cannot make a rejected operation succeed, cross a namespace, workload or tenant boundary, or bypass a retention hold | I-WA14 |
| Client escalates cache policy | Client cache | Client selections bounded by admin-set ceilings; policy changes apply to new sessions only | ADR-031, I-CC10 |
| KMS provider escalation | Key management | No decision depends on the provider type. Provider migration requires 100% re-wrap before an atomic switch | I-K16, I-K20 |
| gRPC method escalation | Control plane | Role-based authorization from the certificate OU; tenant admins cannot call StorageAdminService | ADR-025 |

### Residual risks

These remain even when every mitigation above is in place:

1. **NFS `AUTH_SYS` UID spoofing.** Mitigation: restrict NFS to trusted
   networks.
2. **NVMe FTL data remanence on compute nodes.** Mitigation: deploy
   OPAL/SED on client-local NVMe (I-CC2).
3. **Chunk-ID confirmation for tenants opted in to cross-tenant
   dedup.** Mitigation: stay on the default per-tenant dedup.
4. **Declassified structure.** Plaintext lengths, and which tenant
   references which chunk, are visible by design (D12). For a tenant that
   has its data compressed (I-K14, off by default, never where HIPAA
   applies), the stored length depends on the content: whoever can put text
   of their own into the same object as a secret, and sees chunk lengths,
   can learn about the secret. Filling up to 4096 bytes makes that slower
   and does not prevent it.

---

## Formal verification

Clauses (N) and (A) are derived in Lean from their lemmas. The
derivation of (N) is symbolic and includes ADR-003 Rev 2's key
derivation. The lemmas are assumed. So are computational soundness of
the symbolic reading, nonce uniqueness, and the absence of timing
channels (theorem §8).

A proof of a lemma or of a code kernel is not enforcement: it says
nothing about whether the shipped path calls the proven function. See
[Formal Verification (Lean 4)](../architecture/formal-verification.md)
for what is proven and what is not.
