# Encryption Model

Kiseki uses a two-layer encryption architecture (ADR-002, model C) that
separates data encryption from access control. One encryption pass
protects data; key wrapping controls who can read it.

The confidentiality property this serves is clause (N) of
[The Correctness Theorem](theorem.md): to anyone without a tenant's key,
nothing observable depends on that tenant's plaintext, beyond the
declared declassification of D12. Crypto-shred is corollary C2 of the
same clause.

This page states the required design. Whether the shipped system meets
it is tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations)
and `specs/implementation/enforcement-parity.md`.

---

## Two-layer architecture

```
┌──────────────────────────────────────────────────────┐
│               Tenant layer (access)                  │
│                                                      │
│  Tenant KEK (controlled by the tenant admin)         │
│  wraps each object secret and the tenant root        │
│                                                      │
│  Destroying the tenant KEK = crypto-shred            │
├──────────────────────────────────────────────────────┤
│               System layer (data)                    │
│                                                      │
│  System master key, one per key epoch                │
│  System DEK = derived from the master key AND the    │
│  object secret; never stored                         │
│  DEK encrypts each object once (AES-256-GCM)         │
│  Always on: no unencrypted chunks                    │
└──────────────────────────────────────────────────────┘
```

**System layer.** Every object is a chunk or a delta payload. Each is
encrypted once, with AES-256-GCM, under its own system DEK. The DEK is
derived on the storage node and never stored (ADR-003). Its derivation
takes two secret inputs:

- the **system master key** for the current epoch, held by Kiseki and
  managed by the cluster admin through the system key manager;
- the object's **object secret**, which exists in the clear only inside
  a component acting for the tenant.

Neither input alone yields a DEK (ADR-002, ADR-003 Rev 2, I-K3, I-K4).
There is no system KEK: nothing wraps system DEKs, because they are
derived.

**Tenant layer.** The tenant KEK wraps each object secret and the tenant
root. It encrypts no data, so there is no double encryption (ADR-002).
The tenant admin controls the tenant KEK through the tenant KMS
(ADR-028).

---

## Key derivation

DEKs are derived locally on the storage node in two stages (ADR-003
Rev 2), with no per-object RPC to the key manager:

```
sys_key    = HKDF-SHA256(ikm  = system_master_key[epoch],
                         salt = object_id)
system_dek = HKDF-SHA256(ikm  = sys_key ‖ object_secret,
                         salt = object_id)
```

`sys_key` is system key material. It reveals nothing about a DEK without
the object secret. The system key manager stores only master keys, one
per epoch. It never sees object IDs or object secrets (I-K12, ADR-007).

### Object IDs and object secrets

| Object | `object_id` | Object secret |
|---|---|---|
| Chunk, including inline content below the ADR-030 threshold | The chunk ID (I-K10) | A convergent keyed hash of the chunk's plaintext, domain-separated from the chunk ID. Every writer of the same content reaches the same secret, which dedup needs (ADR-044) |
| Delta payload (names, attributes, inline data) | A random 128-bit ID drawn at seal time | 32 random bytes drawn at seal time (I-K7) |

For a chunk, the secret's key is scoped by the tenant's dedup policy.
Under the default per-tenant policy it is derived from the tenant root.
Under the opt-in cross-tenant policy it is a fixed public scope, so
anyone holding a candidate plaintext can compute the secret. That is
exactly the confirmation D12 (b) declassifies for opted-in tenants
(ADR-003 Rev 2, `A-K4`).

The **tenant root** is 32 random bytes generated at tenant creation and
stored only wrapped under the tenant KEK. The tenant's dedup key and its
chunk-secret scope key are both derived from it. It is stable across key
rotation (ADR-044 rev 3).

### Where the object secret lives

The object secret is stored only as `wrap(tenant_KEK, object_secret)`,
with the `object_id` bound as AAD (I-K17):

- **Delta payload.** The wrapped secret is carried in the delta's own
  envelope.
- **Chunk.** The wrapped secret travels with each tenant's chunk
  reference in that tenant's delta. It is not in the chunk envelope.
  Replication, the composition base, snapshots and views copy it as an
  opaque blob and never unwrap it.
- **Dedup hit.** When a second tenant writes content that is already
  stored, it attaches its own wrapping of the same secret to its own
  reference. It needs no other tenant's KEK (I-T1).

---

## Envelope structure

An envelope is the sealed form of one object: ciphertext plus
authenticated metadata (see the glossary entry *Envelope*).

```
┌──────────────────────────────────────────────┐
│  Envelope                                    │
│                                              │
│  ┌────────────────────────────────────┐      │
│  │  Ciphertext (AES-256-GCM)          │      │
│  └────────────────────────────────────┘      │
│                                              │
│  auth tag (GCM)                              │
│  nonce                                       │
│  object ID                                   │
│  key epoch                                   │
│  algorithm identifiers                       │
│  wrapped object secret  (delta payload only) │
└──────────────────────────────────────────────┘
```

- Authenticated encryption is required everywhere. Unauthenticated
  encryption is never acceptable (I-K7).
- The envelope carries algorithm identifiers, so a new algorithm can
  coexist with the old one during a migration (crypto-agility, `A-R2`).
- A chunk envelope carries no tenant wrapping. The chunk's wrapped
  secret is held per reference, as described above.
- A chunk's GCM nonce is derived deterministically from the master key
  and the chunk ID, so identical content yields an identical envelope.
  This is safe because each chunk DEK encrypts exactly one plaintext
  (ADR-044).

---

## Chunk ID derivation

| Dedup policy | Chunk ID | Cross-tenant dedup |
|---|---|---|
| Per-tenant (**default**) | Keyed hash of the plaintext under the tenant's dedup key | No |
| Cross-tenant (tenant opt-in) | Plain hash of the plaintext | Yes |

This is I-K10 and I-X2. ADR-044 defines two hash profiles. By default
the keyed hash is keyed BLAKE3 and the plain hash is BLAKE3. The FIPS
profile uses HMAC-SHA256 and SHA-256 instead. Both produce 32-byte IDs.

Under the default policy, a chunk ID reveals nothing across tenants.
Within one tenant, equal chunks still have equal IDs, which D12 (c)
declassifies. A tenant that opts in to cross-tenant dedup accepts that
its chunk IDs let anyone holding a candidate plaintext confirm that it
is stored (D12 (b), `A-K4`). Changing a tenant's policy changes every
chunk ID, so it requires re-ingestion or a background migration
(`A-K3`).

---

## Delta encryption

A log delta has a structurally separated header and payload (I-L7,
I-K3):

- **System-visible header**, cleartext or system-encrypted: sequence
  number, shard ID, `hashed_key`, operation type, timestamp.
- **Tenant-encrypted payload**: the mutation itself (names, attributes,
  inline data). Its DEK cannot be derived without the tenant KEK.

Compaction operates on headers only and never decrypts a payload (I-O2,
I-O5).

Shards are single-tenant and a header names its shard. Which tenant
references which chunk is therefore visible to the system. D12
declassifies this explicitly (ADR-017 Rev 2). What stays hidden is
content: names, attributes and chunk plaintext.

---

## Key rotation

Key rotation is epoch-based (I-K6):

1. The admin triggers rotation, at system or tenant level.
2. A new epoch is created with fresh key material.
3. New data is sealed under the current epoch.
4. Old data keeps its epoch until background re-encryption migrates it.
   Two epochs coexist during the rotation window.
5. Full re-encryption is available as an explicit admin action for
   key-compromise incidents.

Under ADR-003 Rev 2, the two kinds of rotation differ:

- **Master-key rotation.** Re-encrypting an object needs its object
  secret, so it runs in a component acting for a tenant that references
  the object (consistent with I-T4). If an object's tenant KMS is
  unreachable, the object stays on the old epoch, and the old master
  key is kept until the last such object has migrated. A cutover forced
  earlier makes those objects unreadable, and the admin action must
  report which ones.
- **Tenant KEK rotation.** This re-wraps the 32-byte object secrets and
  the tenant root, never data. It is background and audited. The
  provider switch is atomic after 100% re-wrap (I-K20).

The tenant root is stable across KEK rotation, so dedup continues.
Rotation therefore does not recover from a captured tenant root.
Recovery from that is a new root, which ends dedup with the tenant's
existing chunks (ADR-003 Rev 2, Consequences).

---

## Crypto-shred

Destroying the tenant KEK renders the tenant's data unreadable (I-K5,
corollary C2):

```
1. Set a retention hold, if compliance requires one (I-C2b)
2. Destroy the tenant KEK at the tenant KMS
3. Every object secret wrapped under that KEK becomes unopenable,
   so no DEK for those objects can be derived
4. Chunk ciphertext stays on disk, system-encrypted, until GC
5. Physical GC runs separately, when refcount = 0 and no retention
   hold is active
```

- An object that only this tenant references becomes unreadable to
  everyone, Kiseki included. That covers every delta payload and every
  chunk of a tenant on the default per-tenant dedup.
- **Exception:** an opt-in cross-tenant chunk that another tenant still
  references stays readable through that tenant's own wrapping. Its
  content is that tenant's data too (D12 (b)).
- **Ordering contract (I-C2b):** set the hold, then crypto-shred, then
  let the hold expire; only then is the chunk GC-eligible. This prevents
  a race with GC.
- **Propagation (ADR-011, I-K15).** Cached tenant key material expires
  within the tenant's cache TTL: between 5 s and 300 s, default 60 s.
  The shred also broadcasts an active invalidation. The same TTL governs
  unwrapped object secrets, DEKs derived from them, and the unwrapped
  tenant root (ADR-003 Rev 2).
- **Client caches (I-CC12).** A periodic key health check detects
  `KEK_DESTROYED`, by default every 30 s, and wipes the tenant's cached
  plaintext. Maximum detection latency is
  the larger of `key_health_interval` and `max_disconnect_seconds`: a
  client that is cut off learns of nothing until the latter. Clause (N)'s
  shred line holds after the larger of the I-K15 and I-CC12 bounds.

Losing a tenant KMS without backups is indistinguishable from a
crypto-shred (corollary C3). Kiseki provides no system-side escrow
(I-K11).

---

## Tenant KMS providers (ADR-028)

A tenant's keys come from one of two places, chosen before its first key is made:

| Keys | What it takes to open the tenant's data |
|---|---|
| The cluster's (default) | The system's master key and the tenant key group, which are two Raft groups of the keyservers (I-K19) |
| And one of the tenant's own, in a HashiCorp Vault | Those, and the tenant's key: each key that a node works with is derived from the group's half and a share that only that key opens |

- **Opaque to callers.** What is done with the derived keys is the same code for
  both (I-K16).
- **Bound to the tenant.** The share is wrapped with the tenant's id as associated
  data, so that it opens for no other (I-K17).
- **Validated before use.** One node wraps and opens the share, another one opens
  it, and then the tenant's admin puts the key into force (I-K18).
- KMIP, PKCS#11 and the key services of clouds are not built. How to set it up:
  [Key management](../admin/key-management.md#external-kms-providers-adr-028).
- **Internal provider trade-off.** Internal mode does not give the full
  two-layer guarantee of ADR-002. An operator with access to both the
  system key manager and the tenant key store has full access (I-K19).
  Tenants that cannot accept that keep a key of their own.

---

## FIPS

Assumption `A-R1` makes FIPS a deployment-profile requirement: a
regulated deployment (HIPAA safe harbor and similar) runs the FIPS
profile, and the default BLAKE3 profile carries no FIPS compliance
claim. Both profiles satisfy the theorem's Ax-C. The
cryptographic backend is `aws-lc-rs`, which offers a validated module
for:

- AES-256-GCM authenticated encryption;
- HKDF-SHA256 key derivation;
- SHA-256 and HMAC-SHA256 (the FIPS hash profile for chunk IDs and
  chunk secrets).

BLAKE3, the default hash profile (ADR-044 rev 2), is not a
FIPS-approved primitive. A FIPS deployment uses the SHA-256 profile. The
system encryption layer stays on the FIPS module whichever tenant KMS
provider is chosen (ADR-028, Security Considerations).

> **Implementation note (unverified against code).** FIPS mode is a
> build option that is off by default.

---

## Formal verification

Clause (N) is derived in Lean from its lemmas, symbolically. The
derivation includes ADR-003 Rev 2's key derivation: a model in which a
DEK is derived from the master key alone breaks (N). The lemmas
themselves are assumed, and so are computational soundness of the
symbolic reading and nonce uniqueness (theorem §8). See
[Formal Verification (Lean 4)](formal-verification.md) for what is
proven and what is not.
