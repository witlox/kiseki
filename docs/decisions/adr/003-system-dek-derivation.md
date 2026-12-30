# ADR-003: System DEK Derivation (Not Storage)

**Status**: Accepted. Rev 2 accepted 2026-12-15.
**Date**: 2026-04-17
**Context**: B-ADV-3 (system DEK count at scale), escalation point 3

## Revision history

- **Rev 3** (2026-12-29, D26f): how old data is sealed again after a
  rotation, and how an epoch is retired. See "Retiring an epoch". Rev 2 is
  kept whole.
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

## Retiring an epoch (Rev 3, 2026-12-29)

A rotation seals what is new under the new epoch and leaves everything else
as it is (`I-K6`). So the old master key is still worth stealing. This is how
it stops being that. A cluster admin asks for it; nothing does it by itself
after a rotation. Of this, "A node never goes back" is built (2026-12-29); the
rest is not.

### What is sealed under an epoch

| What | Where | How it leaves the epoch |
|---|---|---|
| chunks: fragments and whole copies, also of devices that are away | the chunk store of each holder | sealed again |
| chunks of a write that is not complete (multipart) | the same; no row names them yet | with the upload's end; until then they stand in the way |
| slabs | an EC chunk that holds whole old envelopes, itself labelled epoch 0 | not at all: a cluster with a slab pool cannot retire an epoch |
| small objects | the small store of each member of the shard | sealed again |
| payloads of deltas | the shard's state, its Raft log, its snapshots, intents that wait, and the files of a shard that is retired | not sealed again: they leave with the log |
| segments of operation records | they are objects, of the cluster's own tenant | as chunks |
| exports that include data | outside of the cluster | not at all: who retires an epoch is told that they become unreadable |

Names, tags and rights are sealed under keys from the tenant's root, not under
an epoch. Tokens of sessions and pNFS handles are signed with a key of the
current epoch, and change with a rotation already.

### Sealing again gives the same bytes everywhere

The DEK and the nonce of a chunk follow from the master key, the chunk's id and
its secret. Whoever seals a chunk under one epoch gets the same ciphertext, the
same tag and the same fragments. So two nodes may do it at once, one may stop
in the middle, and the whole pass may start again: nothing has to be agreed.
A delta is different, since its id and secret are drawn. Two copies of a log
would differ, therefore deltas are never sealed again.

### A node never goes back

A node takes the current epoch from the keyserver member that answers it. That
one can lag, or have been restored. So:
- only the leader of the key group says what the current epoch is, and only
  after its majority has confirmed it. Without a majority a node that starts
  gets no key and stays not ready; one that runs goes on with what it holds;
- a node asks all members, and takes the newest answer whole;
- a node keeps on its disk the latest epoch that it has sealed under, and
  seals under none before it, whatever it is told;
- a number is not enough to know a key by. A key group that is restored from an
  older backup and rotated again makes another key under a number that was used
  before. So an answer says which key each epoch has, by 16 bytes that are
  derived one way from it, and the node keeps those of its latest epoch next to
  the number. If a key that the node holds, or its latest, is not the one that
  the group has, the node refuses the answer: one that runs goes on with what
  it holds, one that starts stays not ready;
- an answer whose current epoch is before the node's own is refused and logged.
  Any other that has the same keys comes from a state as new as the node's: an
  epoch that it leaves out, and that the node has, was destroyed, and only then
  is the key dropped;
- the key group refuses to make an earlier epoch current, or to create one;
- a node whose disk does not take the new epoch opens what others seal under
  it, and goes on sealing under the old one.

A node that never had the lost epoch cannot tell: a new one, one that was down
during that rotation, or one whose disk was full and that restarts. It takes the
second key of the number. To close that, the cluster would have to keep the
check of each epoch in the control plane's log; that is not built.

The repair after a bad restore is a newer backup. Nothing joins two histories
that have gone apart: what was sealed under a lost key is lost.

This holds for every rotation, with or without a retirement.

### The steps

1. **Asked for.** A cluster admin asks the keyserver to retire all epochs up
   to `e`; `e` is below the current one. It is an entry in the key group's log
   with an id, who asked and why, and is recorded for audit first (`I-A7`).
2. **Everybody seals later.** Each node confirms that its latest epoch is
   above `e` and that the writes which it had begun earlier have ended. Nothing
   goes on until all nodes that are not evicted have.
3. **Sealed again.** The leader of each shard walks the chunks that its rows
   and compositions name. A chunk is done when **one and the same set** (same
   tag, epoch above `e`) is on every slot of **every live row** of the chunk,
   in whichever shard. If not, the leader reads the chunk, opens it with the
   tenant's key, seals it under the current epoch, and writes to each holder
   what it lacks. The gateway of that node acts for the tenant, as for a read
   (`I-T4`, D26c). Sets of different epochs never make one chunk together, so
   "every holder has a later one" is not enough: after a second rotation some
   can have one and the others another.
4. **The old set goes** when the chunk is done, and each holder has made its
   part of the new set durable, data and record, and has read it back. That is
   more than a write asks for (`I-L5` lets a write be lost with all nodes that
   have it only in memory), because what is replaced was durable already. The
   rows of all shards are looked at after having caught up, as reclaiming does
   (`I-C2`). A whole copy needs no second set: a read takes all of it from one
   node, and the holder changes its record from the old bytes to the new ones
   after those are durable.
5. **The log lets go.** When a member's state holds no payload of `e` or below
   any more, it takes a snapshot and purges its Raft log. On a shard where
   nothing is written the last delta stays; the leader appends one without an
   effect. **Then** the member seals its small objects again. In the other
   order a restart would replay the log and put the old ones back.
6. **Counted.** A node says how many things of each kind it holds under `e` or
   below, and of which kinds. It counts what is on its disks, the raw log and
   devices that are away included, not what the walk did.
7. **Quiet.** From the first count in which all nodes have none, the key is
   kept and served for 7 days more (`KISEKI_KEYSERVER_RETIRED_KEEP_DAYS`, at
   least 1 under `production`). Nodes count again each day. A node that meets
   something sealed under `e` or below, wherever it comes from, takes it, as
   it takes everything, and says so; the 7 days then begin anew. So nobody has
   to refuse anything: a replica that refuses an entry of the log would stop
   the shard (`I-CS1`). A cluster admin can cancel at any time.
8. **Destroyed.** `rewrap_ready_for_atomic_switch` decides on the last count:
   all nodes have none, none failed, nobody has cancelled. The number of nodes
   is that of the members which the control plane has not evicted, and is not
   zero; one that does not answer has failed. The counts are entries of the
   control plane's log with the id of the retirement, so that a leader that was
   deposed cannot bring an old one. The keyserver checks the id, and measures
   the days in the time that its leader puts in the entries.

### Destroying the key

The key group keeps its whole log and never takes a snapshot, because a purge
without one would lose all epochs (`I-K21`). The entry that made an epoch has
its key in it. So taking it out of the state destroys nothing. It needs what
D26b decided for the keys of tenants (GH #362): each entry's key is sealed
under a key of its own that can be erased. **Until that is built, a retirement
ends with "nothing needs it any more"**, and says that the key is still on the
disks of the keyservers.

### What stands in the way, and what is told

A retirement that does not get on says what is left, by kind, node and tenant,
with numbers and not with names of objects:
- **a tenant whose key cannot be had** (Rev 2): its objects stay on the old
  epoch, and so does the epoch;
- **a tenant that was shredded:** nobody can open its chunks, so nobody can
  seal them again. A chunk that only shredded tenants refer to is counted apart
  and does not stand in the way;
- **a chunk under a hold that nothing refers to any more:** nobody has its
  secret. It stands in the way until the hold is taken away;
- **a chunk that cannot be read,** a holder that is away, an upload that is
  not complete;
- **a forced cutover,** which makes objects unreadable, is not built. Rev 2
  asks that it names them.

### What has to be right first

Found by the review of this design, in what ran then (the first two are
answered in ADR-030's amendment of 2026-12-30):
- small objects that are kept by their chunk's id are never deleted, so no
  count would reach none;
- the orphan scrub measures an orphan's age from the start of its own pass,
  and so never frees one;
- a node goes back to an earlier epoch if a keyserver that lags says so.

### Load

One chunk at a time for each shard, and not while the node is over its limit
of the system disk or a device is being emptied. While both sets are there a
chunk takes twice its room: a node which has less than a twentieth of its
devices free takes no new sets, and says so. What the pass costs is not
measured.

### Rev 2's owed item

Rev 2 asked that an existing `chunk_id` is sealed under the epoch recorded for
it, because two writers with different epochs could tear a chunk (GH #102).
A holder keeps sets of different epochs side by side since, and a read never
mixes them (`I-L5`). That does what the rule was for, and Rev 3 needs that the
rule does not hold. `I-C1` (a chunk is not changed) is about the content: its
envelope is replaced, its id and its plaintext are not.
