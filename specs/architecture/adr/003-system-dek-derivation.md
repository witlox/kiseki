# ADR-003: System DEK Derivation (Not Storage)

**Status**: Accepted. Rev 2 accepted 2026-12-15.
**Date**: 2026-04-17
**Context**: B-ADV-3 (system DEK count at scale), escalation point 3

## Revision history

- **Rev 2** (2026-12-15): the derivation takes a **tenant-protected secret**
  as a second input.
  - **Why:** Rev 1 derived every DEK from the system master key and the
    chunk ID alone, and said the tenant KEK wraps "the HKDF derivation
    parameters (epoch + chunk_id)". Neither parameter is secret.
  - **What that broke:** any holder of the master key could derive any
    DEK without tenant key material, and a crypto-shred removed no input
    the derivation needed.
  - **What it contradicted:**
    - `I-K3`, "wrapped with tenant KEK";
    - `I-K4`, "without being able to read plaintext without tenant key
      material";
    - `I-K5`, crypto-shred "renders previously-accessible data
      unreadable";
    - both lines of (N) in `specs/theorem.md`.
  - **Precedence:** specs are ground truth, so this ADR is corrected and
    no new ADR is written. See
    `specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`.
  - **What is kept:**
    - Rev 1's motivations: no per-chunk key storage, and no per-chunk
      RPC to the key manager (ADV-ARCH-01);
    - ADR-044's convergent encryption.
- **Rev 1** (2026-04-17): local HKDF derivation from the master key and the
  chunk ID.

## Decision

System DEKs are **derived locally on storage nodes** via HKDF, not stored
individually and not derived via RPC to the key manager. The derivation has
**two secret inputs**, one per layer of ADR-002:
- the system master key, held by Kiseki;
- a per-object secret that only a principal acting for a referencing
  tenant can recover, because it is stored only wrapped under that
  tenant's KEK.

Neither input alone yields a DEK. The derivation has two stages, so the
system layer can be computed without the tenant layer (ADR-042 §10):

```
sys_key    = HKDF-SHA256(ikm = system_master_key[epoch], salt = object_id,
                         info = "kiseki-object-sys-v2")
system_dek = HKDF-SHA256(ikm = sys_key || object_secret, salt = object_id,
                         info = "kiseki-object-dek-v2")
```

`sys_key` is system key material. It reveals nothing about a DEK without
the object secret.

### Objects and their IDs

- **A chunk** is anything stored under a `chunk_id`. Its `object_id` is
  the `chunk_id` (`I-K10`). That includes inline content below the
  ADR-030 threshold, which the small-object store keys by `chunk_id`
  (fjall since ADR-022 rev-5). Inline
  content is sealed exactly like a chunk, so two writers of the same
  inline content produce the same ciphertext (ADR-044) and the store's
  overwrite cannot tear it.
- **A delta payload** (`I-K3`: names, attributes) is not content-addressed.
  Its `object_id` is a 128-bit identifier drawn from the CSPRNG at seal
  time and carried in the envelope header.
  - It cannot be a log sequence number, because that is unknown when the
    payload is sealed.
  - It cannot name a shard, because ADR-034 splits and merges must not
    change it.

### The object secret

**Chunks.** The secret is convergent: a keyed hash of the chunk's
plaintext, domain-separated from the chunk ID. Content-addressed dedup
needs every writer of the same content to reach the same DEK (ADR-044),
and a writer holds the plaintext, but not another tenant's KEK.

```
chunk_secret = keyed_H(scope_key, plaintext)
  per-tenant dedup (default, I-K10):
    scope_key = KDF(tenant_root, "kiseki 2026-12-15 chunk-secret v1")
  cross-tenant dedup (opt-in):
    scope_key = KDF(<32 zero bytes>, "kiseki 2026-12-15 chunk-secret v1")
```

- `keyed_H` and `KDF` follow ADR-044's hash profile:
  - **BLAKE3 by default:** `blake3::keyed_hash`, with
    `blake3::derive_key(context, key_material)` as the KDF;
  - **FIPS profile:** HMAC-SHA256, with HKDF-SHA256 as the KDF.
  - Either way the scope key is a full 32-byte KDF output, never a
    literal string.
- `tenant_root` is the tenant's root secret (ADR-044 rev 3). It is tenant
  key material; see Consequences.
- Under the opt-in cross-tenant policy, anyone holding a candidate
  plaintext can compute the secret. That is exactly the declassification
  `theorem.md` D12 (b) and `A-K4` accept for those chunks: confirming a
  candidate plaintext. Without the plaintext, the secret cannot be derived
  from the chunk ID, from the master key, or from both.

**Delta payloads.** The secret is 32 bytes drawn from the CSPRNG at seal
time (`I-K7`).

### Where the secret lives: only ever wrapped

The object secret exists in the clear only inside a component acting for
a referencing tenant, which holds that tenant's KEK. Everywhere else it is
`wrap(tenant_KEK, object_secret)`, with the `object_id` as AAD (`I-K17`).
That is ADR-002's "tenant wrapping metadata".

- **A delta payload's secret** is wrapped in that delta's own envelope.
  A delta belongs to one tenant, so the wrapping attributes nothing new.
- **A chunk's secret** is not kept in the chunk envelope. A per-tenant
  wrapping there would show which tenants reference the chunk, which
  ADR-017 forbids.
  - The writer attaches the wrapped secret to the chunk reference in its
    delta.
  - Every downstream copy carries it as an **opaque blob**, never
    unwrapped: Raft replication, the hydrator, ADR-040's
    composition store (fjall since ADR-022 rev-2), snapshots and views. None of them holds a tenant
    KEK, and none needs one to copy it.
  - A reader that resolves the composition to a chunk ID holds the
    wrapped secret too, so no extra lookup or RPC is needed.
- **A dedup hit by another tenant** attaches that tenant's own wrapping
  of the same secret to its own chunk reference. Its writer computes the
  secret from the plaintext it holds, and needs no other tenant's KEK
  (`I-T1`).
- **Log GC is safe.** Once deltas below the GC boundary are pruned, the
  composition base (`theorem.md` D4) is the only record of a chunk
  reference, and it still holds the wrapped secret.

### Key distribution model (revised per ADV-ARCH-01)

The system key manager (kiseki-keyserver) stores and replicates master keys.
Storage nodes (kiseki-server) fetch the current master key at startup and
on epoch rotation. DEK derivation happens **locally on the storage node** —
the key manager never sees individual chunk_ids.

```
kiseki-keyserver:
  Stores: master_key per epoch
  Serves: master_key to authenticated kiseki-server processes
  Never sees: individual chunk_ids or per-chunk operations

kiseki-server:
  Caches: master_key (mlock'd, refreshed on rotation)
  Derives: sys_key = HKDF(master_key, object_id); DEK = HKDF(sys_key || object_secret) — locally,
           after unwrapping object_secret under the tenant KEK it acts for
  Never sends: chunk_ids to the key manager
```

This prevents the key manager from building an index of all chunk_ids
(ADV-ARCH-01: HKDF leak), which would reconstruct the per-tenant
refcount data we explicitly decided not to store (ADR-017).

## Rationale

- At petabyte scale with ~1MB average chunks: billions of chunks
- Storing billions of 32-byte DEKs = tens of GB in the key manager
- HKDF derivation is deterministic: same (master_key, object_id,
  object_secret) → same DEK
- The key manager stores only master keys (one per epoch) — trivial storage
- HKDF is fast (~microseconds) and FIPS-approved
- Local derivation eliminates per-chunk RPC to key manager (performance)
- Key rotation: new epoch = new master key. Old master keys retained during
  migration window. Derivation still works for old-epoch chunks.
- Key manager never sees chunk-level operations (ADV-ARCH-01 fix)

## Consequences

- System key manager is simpler (stores epochs, not individual DEKs)
- Master key is cached in kiseki-server memory — this is the highest-value
  target on a storage node (ADV-ARCH-04, accepted risk with mitigations:
  mlock, MADV_DONTDUMP, seccomp, core dumps disabled)
- **Master key compromise alone exposes no DEK** (Rev 2). It exposes the
  system layer only (`sys_key`).
  - Combined with one tenant's KEK, it exposes that tenant's objects
    (ADR-002, ADR-028 §Security).
  - For opt-in cross-tenant chunks it also lets the attacker confirm a
    candidate plaintext, which is already declassified (D12 (b)).
- Chunk ID is used as salt — chunk ID must not change after creation
- **The tenant KEK protects a secret input to the derivation** (Rev 2).
  Unwrapping it and deriving with the master key gives the DEK. Rev 1's
  wrapped `(epoch, chunk_id)` was public, so the wrap protected nothing.
- **Crypto-shred** (`I-K5`, ADR-011): destroying `K_t` makes every
  wrapping under `K_t` unopenable: `t`'s delta payloads, and every chunk
  secret wrapped for `t`.
  - An object that only `t` references becomes unreadable to everyone,
    Kiseki included. That covers every delta payload, and every chunk of
    a tenant on the default per-tenant dedup.
  - An opt-in cross-tenant chunk that another tenant also references
    stays readable through that tenant's own wrapping. Its content is
    that tenant's data too, and D12 (b) declassifies the equality.
- **Tenant key material in shared processes.** Three things are tenant key
  material and are held only under ADR-011's TTL and invalidation
  broadcast, like a cached KEK (`I-K15`):
  - an unwrapped object secret, or a DEK derived from one;
  - the unwrapped tenant root;
  - a scope key or dedup key derived from the root.
  - **Limit:** the root is stable across KEK rotation by design, so that
    dedup continues (ADR-044 rev 3). KEK rotation therefore does not
    recover from a captured root. A captured root lets its holder confirm
    candidate plaintexts of that tenant until the chunks are gone, which
    is more than D12 (c) declassifies.
  - **Recovery** is a new root. That ends dedup continuity with the
    tenant's existing chunks. The capture itself is a key compromise
    (F-K3 class), outside (N)'s premise `K_t ∉ keys(P)`.
- **Master-key rotation** (`I-K6`).
  - New writes seal under the new epoch's `sys_key`.
  - Rev 1 could re-encrypt old objects from the master key alone. Under
    Rev 2, re-encrypting an object needs its secret, so it runs in a
    component acting for a referencing tenant. That is consistent with
    `I-T4`: the cluster admin cannot read data without the tenant.
  - Objects whose tenant KMS is unreachable stay on the old epoch. The
    old master key is retained until the last of them is migrated:
    `I-K6`'s "until explicit cutover". A cutover forced before that
    makes those objects unreadable, and the admin action must report
    which ones.
  - **Owed, also in Rev 1:** during the rotation window, two writers on
    different epochs can seal the same new `chunk_id` under different
    DEKs, which brings back the GH #102 tear. A re-seal of an existing
    `chunk_id` must use the epoch already recorded for it. This belongs
    with ADR-044's GA cutover notes.
- **Tenant KEK rotation** re-wraps 32-byte object secrets and the tenant
  root, never data (`I-K20`). Under remote-only providers (ADR-028) each
  re-wrap is a provider call. That is the same order of cost as Rev 1's
  per-chunk re-wrap of `(epoch, chunk_id)`.
- **Cost.** A chunk write computes one keyed hash of the plaintext in
  addition to the chunk ID. ADR-044 rev 2 measured that hash at about
  1 % of a 4 KiB PUT under BLAKE3, and 21 % under SHA-256. The FIPS
  profile computes two SHA-256 passes, so its cost is roughly double.
  None of this is measured for Rev 2.
  - Reads compute no extra hash. They unwrap the secret, which the
    tenant-KEK path already does.
- **ADR-044's nonce** is unchanged: `HKDF(master, chunk_id)`. Its
  GCM-safety argument still holds, because the DEK is still unique per
  content.
