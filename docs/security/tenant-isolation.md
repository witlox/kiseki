# Tenant Isolation

Tenant isolation is a foundational invariant of Kiseki: no cross-tenant
data access, no delegation tokens, and no cross-tenant key sharing
(I-T1). It is clause (N) of
[The Correctness Theorem](../architecture/theorem.md). The theorem
states it precisely: to anyone without a tenant's key, the system is
independent of that tenant's plaintext, **modulo a declared
declassification** (D12). That declassification is:

- **(a)** the length of every plaintext, of chunks and of delta
  payloads, and for a tenant that has its data compressed (I-K14) also
  how long the compressed form is, to a multiple of 4096 bytes;
- **(b)** for tenants that opt in to cross-tenant dedup only, each
  chunk's ID, which lets anyone holding a candidate plaintext confirm
  that it is stored;
- **(c)** for every other tenant (the default), which of the tenant's
  own chunks are equal to each other;
- **structure**: which objects each tenant owns and references, every
  cleartext delta header, and so which tenant references which chunk.

"No cross-tenant data access" holds unqualified. "No cross-tenant
information flow" holds up to this declassification.

This page states the required design. Whether the shipped server meets
it is tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations),
in particular
[shipped surfaces that violate the theorem](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

---

## Isolation model

A tenant is a hierarchical isolation boundary with at least two levels,
organization and workload, and an optional project level between them
(see the glossary entry *Tenant*):

```
Organization (billing, admin, master key authority)
  |
  +-- Project (optional: resource grouping, key delegation)
  |     |
  |     +-- Workload (runtime isolation unit)
  |     +-- Workload
  |
  +-- Workload (directly under org, if no projects)
```

### Isolation guarantees

| Property | Guarantee | Source |
|----------|-----------|-----------|
| Data access | No cross-tenant data access; information flow up to D12 | I-T1, clause (N) |
| Key material | A tenant's keys are not accessible to other tenants or to shared system processes | I-T3, Ax-K |
| Resource consumption | Capacity is bounded by a quota per tenant (a ceiling of the cluster admin, and the tenant's own) and per bucket. Without one there is no limit, and none on operations per second is built yet | I-T2 |
| Audit visibility | A tenant's export contains its own events plus relevant system events | I-A2 |
| Metrics | Per-tenant metrics are anonymized for the cluster admin unless access to that tenant has been approved | I-A3, ADR-015 |
| Admin access | Zero-trust: the cluster admin cannot access tenant config, logs or data without tenant admin approval | I-T4 |
| Composition ownership | A composition belongs to exactly one tenant | I-X1 |

---

## Per-tenant keys

Each tenant has its own tenant KEK, held by the tenant KMS backend it
chose at onboarding (ADR-028). The tenant KEK wraps two kinds of
secret (ADR-003 Rev 2, ADR-044 rev 3):

- **Object secrets.** Each object's system DEK is derived from the
  system master key **and** the object secret. Without the tenant KEK,
  the secret cannot be unwrapped, so the DEK cannot be derived (I-K3,
  I-K4). The master key alone yields no DEK.
- **The tenant root.** The tenant's dedup key and chunk-secret scope key
  are derived from it.

### Key isolation

- **Neither layer alone reads data.** The cluster admin holds the system
  master key and can derive no tenant's DEK from it (I-T4, I-K4).
- **Shared content stays separately keyed.** When two tenants share a
  chunk through opt-in cross-tenant dedup, each attaches its own
  wrapping of the chunk's secret to its own reference. Neither needs the
  other's KEK (I-T1).
- **Default tenants share no chunks.** Under the default per-tenant
  dedup, chunk IDs are keyed per tenant, so two tenants never share a
  chunk.
- **Unwrapped key material is TTL-bounded.** Tenant key material held
  unwrapped in a shared process is cached only under the crypto-shred
  cache TTL (I-K15). That covers object secrets, DEKs derived from them,
  and the tenant root. Stream processors that cache tenant key material
  are in the tenant's trust domain (I-O3), and so is the node gateway for
  each tenant it serves, on condition that its key cache is locked in
  memory and excluded from core dumps (D26c; enforced best-effort since 2026-12-19 — see `model.md`, "Gateway memory").

### Key storage isolation

- **Internal provider (the default).** Tenant KEKs are stored in a
  separate Raft group from system master keys, so compromise of one
  group does not expose the other (I-K19). An operator with access to
  both has full access. Internal mode therefore does not give the full
  two-layer guarantee.
- **External provider.** Tenant key material is managed outside
  Kiseki's storage, under the tenant's own operational control.

See [Encryption Model](../architecture/encryption.md) for the full
derivation.

---

## Dedup policy and chunk IDs

**Per-tenant dedup is the default** (I-K10, I-X2). A chunk ID is a keyed
hash of the plaintext under the tenant's dedup key, so identical data
from different tenants produces different chunk IDs. Dedup still works
within the tenant.

Cross-tenant dedup is an explicit **tenant opt-in**. An opted-in tenant
uses a plain hash of the plaintext, so identical data from opted-in
tenants shares one chunk:

```
                 Default profile (BLAKE3)          FIPS profile
Default:         keyed BLAKE3(dedup key,          HMAC-SHA256(dedup key,
                    plaintext)                       plaintext)
Opted in:        BLAKE3(plaintext)                SHA-256(plaintext)
```

The hash profiles are ADR-044's; the dedup key is derived from the
tenant root.

### What the default provides

- **No cross-tenant co-occurrence leak.** An observer cannot tell
  whether two tenants store the same data by comparing chunk IDs.
- **No confirmation oracle.** A chunk ID cannot be checked against a
  guessed plaintext without the tenant's dedup key.
- **Storage cost.** Duplicate data across tenants is stored once per
  tenant.

### What opting in costs

An opted-in tenant saves storage on content other opted-in tenants also
hold. In exchange it accepts D12 (b): anyone who sees its chunk IDs and
holds a candidate plaintext can confirm that the plaintext is stored
(`A-K4`). After a crypto-shred, a shared chunk stays readable through
any other tenant that still references it.

Changing a tenant's policy in either direction changes every chunk ID,
so it requires re-ingestion or a background migration (`A-K3`).

---

## Attribution is visible; content is not

Shards are single-tenant, and a delta's cleartext header names its
shard (I-K3). Which tenant references which chunk is therefore visible
to the system. The cluster chunk state is keyed by
`(tenant_id, chunk_id)` and carries refcounts. D12 declassifies this
explicitly (ADR-017 Rev 2).

What stays hidden is content: names, attributes and chunk plaintext
(I-K3, clause (N)).

---

## Audit log scoping

The audit log is append-only, immutable and system-wide, with the same
durability guarantees as the data log (I-A1, clause (A)). Visibility is
strictly scoped.

### Tenant audit export (I-A2)

Each tenant receives a filtered projection of the audit log:

- all events originating from the tenant's own operations;
- relevant system events, enough for a coherent, complete audit trail.
  For example: a cluster admin modifying a pool that contains the
  tenant's data.

The export is delivered on the tenant's VLAN, and is enough for
independent compliance demonstration (e.g., HIPAA §164.312 audit
controls). The tenant admin consumes it. Clause (A) requires each
tenant's export to be complete for that tenant.

### Cluster admin audit view (I-A3)

The cluster admin sees:

- system-level events (node joins, pool changes, key rotations);
- tenant-anonymous or aggregated metrics;
- no tenant content.

The anonymity is presentation policy above (N), not confidentiality.
Which tenant references which chunk is declassified ([theorem](../architecture/theorem.md) D12), so the view
limits what it shows, not what the system can know.

Clause (A) requires that this view reveal nothing clause (N) forbids.

Cluster admin modifications to pools containing tenant data are
audit-logged to the affected tenant's audit shard, so the tenant can
review them (I-T4c).

### Advisory audit scoping (I-WA8)

Workflow advisory events (declare, end, phase-advance, a budget exceeded,
and others) are written to the tenant's audit shard.

- Semantic phase tags and workflow IDs are tenant-scoped.
- Cluster-admin views see opaque hashes only, consistent with I-A3.
- Hints are counted, not recorded one by one. The tenant's operation records
  (`kiseki-admin operation-records read`) have one line a second for each
  workflow and outcome, with their number: `advisory hint done … hints=100`.
  `unavailable` are the throttled ones, `invalid` those that were too large.

---

## Cache isolation (ADR-031)

The client-side cache holds plaintext. It is inside the tenant's own
client domain, which clause (N)'s first line excludes. It is covered by
the shred line, because I-CC12 wipes it within a bound.

### L1 (in-memory)

- The L1 cache operates within a single client process.
- The process is authenticated as a specific tenant via mTLS.
- L1 entries are decrypted plaintext chunks, keyed by chunk ID.
- Entries are zeroized before deallocation, eviction or wipe (I-CC2).

### L2 (on-disk)

- Each client process creates its own L2 cache pool on local NVMe. The
  pool is identified by a 128-bit CSPRNG pool ID.
- Ownership is proven by a file lock on the pool. There is no
  cross-process sharing, even between same-tenant processes.
- Orphaned pools, with no live lock holder, are wiped on startup and by
  a scrub service on node boot and periodically (I-CC8).
- On eviction or wipe, L2 file contents are overwritten with zeros
  before unlink (I-CC2).
- Every L2 entry carries a CRC32 trailer that is checked before serving.
  Any local cache error bypasses to canonical (I-CC7, I-CC13).

### Crypto-shred cache wipe (I-CC12)

When a crypto-shred is detected for a tenant, all cached plaintext for
that tenant is wiped from L1 and L2 with zeroize. Detection uses any of:

- a periodic key health check (default every 30 s);
- advisory channel notification;
- a KMS error on the next operation.

Maximum detection latency is
the larger of `key_health_interval` and `max_disconnect_seconds`. Corollary C2 holds
for caches only because of this wipe. See
[Client-Side Cache](../architecture/client-cache.md).

### Physical-level erasure

Zeroize-before-deallocation is logical-level erasure. Protection against
physical attacks on flash, such as reading NAND cells after logical
deletion, requires hardware encryption (OPAL/SED) on the compute node's
local NVMe (I-CC2). That is outside Kiseki's control and belongs in the
compute node's security policy.

---

## Network isolation

### Data fabric

All data-fabric traffic uses mTLS with per-tenant certificates signed by
the Cluster CA. Tenant identity comes from the client certificate (I-K13,
I-Auth1). Every link that carries tenant data is authenticated and
encrypted (theorem axiom Ax-C). See
[Security model — encryption in transit](model.md#encryption-in-transit).

### Management network

The cluster admin authenticates via the control plane on the
management/control network, which is separate from the data fabric
(I-Auth4). See
[Authentication — gRPC role-based authorization](authentication.md#grpc-role-based-authorization).

### Tenant VLAN

Tenant audit exports are delivered on the tenant's VLAN, which isolates
audit data at the network level (I-A2).

---

## Advisory isolation

The workflow advisory subsystem keeps tenants apart:

- **No existence oracles** (I-WA6). A client cannot learn whether a
  resource it is not authorized to observe exists. Unauthorized and
  absent targets return identical responses.
- **Restricted target fields** (I-WA11). Every field that names a target
  is a caller-owned opaque reference, verified to belong to the caller,
  or an enum-bucketed classification. No field carries a cluster-internal
  identifier.
- **Telemetry scoping** (I-WA5). A tenant is told what it holds itself of
  the memory for unstored writes, in four steps, and nothing that is
  computed from another tenant's use (ADR-021 §12). No aggregate over
  neighbours is served.
- **Covert-channel hardening** (I-WA15). Response timing, size and error
  codes do not vary with neighbour-workload state.
- **No capability extension** (I-WA14). A hint cannot cross a namespace,
  workload or tenant boundary.

### Pool handle isolation (I-WA19)

Affinity pools are referenced through opaque pool handles, never through
cluster-internal pool IDs:

- A handle is valid for one workflow's lifetime only, and is never
  reused across workflows.
- A handle never equals or reveals the cluster-internal pool identity.
- Several tenants can see the same opaque label attached to different
  internal pools. They cannot correlate across tenants, because their
  handles differ.

---

## Compliance support

The threat model includes full regulatory scope: HIPAA, GDPR and revFADP
(`A-E4`). The isolation model supports them as follows:

| Regime | Supporting guarantees |
|--------|-------------------|
| HIPAA | Per-tenant keys; tenant audit export for §164.312 (I-A2); crypto-shred (I-K5); compliance staleness floor (I-K9); compression prohibition (I-K14); the FIPS profile (`A-R1`: a HIPAA deployment runs it) |
| GDPR | Crypto-shred as the right-to-erasure mechanism (I-K5, C2); isolation by design (I-T1) |
| revFADP | Data residency enforced per site (`A-R3`); federation replicates ciphertext only |

Compliance tags attach at any level of the tenant hierarchy
(organization, project, workload) and inherit downward. Where tags
overlap, the strictest requirement wins per dimension (`A-T2`). Tags may:

- prohibit compression (I-K14);
- set a staleness floor that a view cannot relax (I-K9): 2 s for HIPAA. An
  organization's or a namespace's tag binds it today; a project's is refused;
- constrain placement for data residency (`A-R3`).
