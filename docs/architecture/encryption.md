# Encryption Model

Kiseki uses a two-layer encryption architecture (ADR-002, model C) that
separates data encryption from access control. One encryption pass
protects data; key wrapping controls who can read it.

The confidentiality property this serves is clause (N) of
[The Correctness Theorem](theorem.md): to anyone without a tenant's key,
nothing observable depends on that tenant's plaintext, beyond the
declared declassification of D12. Crypto-shred is corollary C2 of the
same clause.

What an operator and a tenant's admin do with the keys is in
[Keys](../secure/keys.md) and [A tenant's own key](../secure/tenants-own-key.md); what is protected against whom
in the [security model](../secure/model.md).

---

## Two-layer architecture

```
┌──────────────────────────────────────────────────────┐
│               Tenant layer (access)                  │
│                                                      │
│  Tenant KEK (destroyed by the tenant's admin)        │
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
The cluster's keyservers keep it. With [a key of its own](../secure/tenants-own-key.md) the
tenant holds one half of it (ADR-028).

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

For a chunk, the secret's key is derived from the tenant root. The design also has an opt-in
policy under which tenants share equal chunks (ADR-003 Rev 2, `A-K4`). **It is not built**: every
tenant has the per-tenant policy, and no command changes that.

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

A chunk's ID is a keyed hash of its plaintext under the tenant's dedup key (I-K10, I-X2): keyed BLAKE3 by default,
HMAC-SHA256 under the FIPS hash profile (ADR-044). Both have 32 bytes.

So an ID reveals nothing across tenants. Within one tenant, equal chunks have equal IDs, which the theorem
declassifies (D12 (c)).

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

**The system master key** can be rotated (I-K6). A rotation makes a new epoch, and new data is sealed
under it. Old data keeps its epoch, and stays readable. Nothing is sealed again by itself: a cluster admin
retires old epochs, the storage nodes seal anew what is under them, and only then can the old
keys be destroyed ([how](../secure/keys.md#retiring-old-epochs)). To seal a chunk again takes its object secret, so a node
does it while it has the tenant's key. Where the tenant's provider does not answer, the chunk stays on its old epoch, and the
old key stays too.

**A tenant's key** can be rotated as well. The secrets of new objects are wrapped under the new epoch's key. Those of
older objects stay under the earlier keys, which the keyservers keep until the tenant is shredded, and the tenant's root
does not change: [what this protects and what not](../secure/keys.md#rotation-of-a-tenants-key). The design also re-wraps the
older secrets; that is not built.

---

## Crypto-shred

Destroying the tenant KEK renders the tenant's data unreadable (I-K5,
corollary C2):

1. If compliance requires it, a hold is set on the tenant's buckets.
2. The tenant's key is destroyed on the keyservers.
3. No object secret that was wrapped under it can be opened, so no DEK of these objects can be derived.

- Every delta payload and every chunk of the tenant becomes unreadable to everyone, Kiseki included.
- **Order (I-C2b).** A shred is refused while the tenant has data that must be retained and is under no hold.
- **How fast (ADR-011, I-K15).** A node keeps a tenant's keys, and what was opened with them, for 60 s by default and
  300 s at most. Nobody tells the nodes of a shred: they notice when they ask for the key again.
- **Client caches (I-CC12).** A mount asks every 30 s whether the key still exists, and wipes what it has when it does not. One that is
  cut off wipes it after 300 s without an answer. Clause (N)'s shred line holds after the larger of these bounds.
- **The space is not given back.** The ciphertext stays on the disks ([what a shred does not reach](../secure/retention-and-shred.md#crypto-shred)).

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
  [A tenant's own key](../secure/tenants-own-key.md).
- **Internal provider trade-off.** Internal mode does not give the full
  two-layer guarantee of ADR-002. An operator with access to both the
  system key manager and the tenant key store has full access (I-K19).
  Tenants that cannot accept that keep a key of their own.

---

## FIPS

**The released programs are not FIPS builds**, and no FIPS build is tested. `kiseki-crypto` has a feature `fips` that takes the
validated module of `aws-lc-rs`. Nothing turns it on. Even then the default hash for chunk IDs, BLAKE3, is not an approved
primitive; the profile with SHA-256 would be needed (ADR-044 rev 2, assumption `A-R1`).

---

## Formal verification

Clause (N) is derived in Lean from its lemmas, symbolically. The
derivation includes ADR-003 Rev 2's key derivation: a model in which a
DEK is derived from the master key alone breaks (N). The lemmas
themselves are assumed, and so are computational soundness of the
symbolic reading and nonce uniqueness (theorem §8). See
[Formal Verification (Lean 4)](formal-verification.md) for what is
proven and what is not.
