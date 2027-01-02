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
  - **As built** (2027-01-02): `RotateTenantKey` makes a new KEK, and new
    object secrets are wrapped under it. Nothing is re-wrapped. The earlier
    KEKs stay in the tenant key group until the tenant is shredded, so a
    captured KEK still unwraps the secrets of its epoch. Only the
    tenant's own admin may ask for it, with a reason, and 24 times a day at
    most; a cluster admin may not (`I-T4`).
    It is recorded in the tenant's trail first (`I-A7`). A node wraps under
    the new KEK once the keys it holds have run out (`I-K15`).
  - **Owed** (GH #718, a future feature): the re-wrap. It changes the references of objects, kept
    versions, snapshots and unfinished uploads through the log of their
    shard. The group then needs a slot for each epoch, to erase one KEK
    and keep the others: today one slot covers all KEKs of a tenant.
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
after a rotation. Built are "A node never goes back" (2026-12-29) and steps 1
to 7 (2026-12-30), with the limits under "The walk", "What a member does
with its own copy" and "The counts", and step 8 (2027-01-01, "Destroying the key").

### What is sealed under an epoch

| What | Where | How it leaves the epoch |
|---|---|---|
| chunks: fragments and whole copies, also of devices that are away | the chunk store of each holder | sealed again |
| chunks of a write that is not complete (multipart) | the same; no row names them yet | with the upload's end; until then they stand in the way |
| slabs | an EC chunk that holds whole old envelopes, itself labelled epoch 0 | not at all: a cluster with a slab pool cannot retire an epoch, and says what stands in the way |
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
2. **Everybody has the key.** Before the first chunk is sealed again under an
   epoch `n`, the leader of the shard asks each node that the control plane has
   not evicted, over the fabric, whether it holds the key of `n` and seals under
   it. A node that does not answer, or that the leader cannot reach, has said
   no. Without all of them nothing is sealed again: a node that lacks the key
   could not read a chunk any more once enough holders have the new set, also
   if the old one is still there. `n` is the leader's current epoch. "Later than
   `e`" is not enough, since after a second rotation some could have one later
   key and the leader another. The leader asks again every minute, and after its
   own epoch has changed.
3. **Sealed again.** The leader of each shard walks the chunks that its rows
   and compositions name. A chunk is done when no slot of its live rows, in
   whichever shard, has a set of `e` or below. Its old sets may go only when
   **one and the same set** (same tag, epoch above `e`) is on every slot of
   **every live row** (step 4). As long as it has an old one:
   - the leader reads the chunk, opens it with the tenant's key, and seals it
     under `n`. The gateway of that node acts for the tenant, as for a read
     (`I-T4`, D26c). It opens what it is about to send, as a reader would:
     decoded from the fragments, once from as many of the last ones as a read
     needs and once from the first ones. A mistake here would be copied to all;
   - it sends each slot its part **to be kept durably**. The holder writes it to
     new space, also if it has that set already, since it cannot know what became
     of an earlier write. It syncs the data and the record, reads the part back
     and compares it with the digest that came with it. It says yes only if no
     sync of its devices has failed since before that write: a failed sync is
     reported once, to whoever asks first. It keeps in memory where the part is.
     This is more than a write asks for (`I-L5` lets a write be lost with all
     nodes that have it only in memory), because what is replaced was durable
     already.
4. **The old set goes** later than that. The leader notes the moment at which
   the last holder said yes. It waits for the grace period of the chunks, and
   until every shard has decided on what is older than that moment, as reclaiming
   does (`I-C2`): a write that was sealed under the old key, or that relied on an
   old part which a holder still had, is in a log by then, or never will be. Then
   it reads the rows of all shards again. If they name no slot that has not said
   yes, it tells each holder to drop. The holder drops of this index the sets of
   `e` and below, those of devices that are away included, if the new part is
   still where it was when it said yes; after a restart, or if somebody has
   written the part again since, it says no, and the chunk comes round again.
   A slot of which nobody has asked keeps what it has.
   - *Sets of different epochs never make one chunk together,* so "every holder
     has a later one" is not enough: after a second rotation some can have one
     and the others another.
   - *Repair and relocation* copy the set of which most is there. Of two that
     are as complete they take the one of the later epoch, so that a node which
     comes in between gets the new one.
   - *A whole copy* has no second set, and waits for nothing: a read takes all of
     it from one node, so an old one beside a new one does no harm. Its holder
     writes and checks the new bytes as in step 3, and then changes its record
     from the old ones to the new ones, with the references and holds that it has
     at that moment. It does so only from an earlier epoch to a later one, and
     not on a device that has begun to be emptied meanwhile. An old copy that comes late is replaced in the next round.
   - *A retention hold* does not stop this. It keeps the content of a chunk, and
     that stays: the new set is on every slot. The drop goes through the reclaim
     fence all the same, as something that no hold can cover, and waits while the
     fence does not know the state of the cluster.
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
   least 3 under `production`). Nodes count again each hour. A node that meets
   something sealed under `e` or below, wherever it comes from, takes it, as
   it takes everything, and says so; the 7 days then begin anew. While a node
   does not know, they stand still ("The counts"). So nobody has
   to refuse anything: a replica that refuses an entry of the log would stop
   the shard (`I-CS1`). A cluster admin can cancel at any time.
8. **Destroyed.** `rewrap_ready_for_atomic_switch` decides on the last count:
   all nodes have none, none failed, nobody has cancelled. The number of nodes
   is that of the members which the control plane has not evicted, and is not
   zero; one that does not answer has failed. The counts are entries of the
   control plane's log with the id of the retirement, so that a leader that was
   deposed cannot bring an old one. The keyserver checks the id, and measures
   the days in the time that its leader puts in the entries.

### Destroying the key (2027-01-01)

**Status**: accepted, rev 4 after two reviews of the design and one of the code. Step 8, and what D26b decided for the keys of tenants (GH #362).

The key group keeps its whole log and never takes a snapshot, because a purge
without one would lose all epochs (`I-K21`). The entry that made an epoch has
its key in it, and the one that made a tenant has the tenant's. So taking a key out of the
state destroys nothing. Deleting the entry does not either: the store is made of
files that are written once, and the old bytes stay until it compacts them.

**What is promised** (D26b, G41a). When a shred or the destruction of an epoch is answered, the leader of
the key group has the key neither in its log nor in its state. The other live members lose it as soon as they hear that the entry is committed, with the next
heartbeat. One that was away loses it when it has read the log that far, and it serves no key before that. Not covered: what the medium keeps
beneath the file system, copies of the disk, backups of the keyserver, a keyserver that was taken out of the group, and memory that was freed on the way (see below).

**A slot for each secret's owner.** An owner is a tenant, or an epoch of the system key. On each
member each owner has a slot: a file of its own of 4 KiB, next to the log and
not in it, with 32 random bytes. The secret parts of an entry (a key, a wrapped root, and the wrapped share of a tenant's own key)
are sealed under a key that is derived from the member's
own at-rest key and the slot's bytes (`HKDF-SHA256`, with the owner in `info`); the rest of the entry as before. So neither the slot nor
the log is worth anything without the other, nor both without the member's identity. The check value of a share stays outside: it is one-way, and members compare it.
- *Made* before the first entry of the owner is stored: written to a new file, synced, renamed, and the directory synced. Its
  name is derived from the owner under the at-rest key, so a disk does not tell which tenants there are.
- *Erased* in place: the same block of the same file is written with zeros and a mark, and synced. The file
  stays, and says for ever that this owner's secrets are gone. An owner without a slot gets an erased one, so that an entry that comes late finds it.
- *What decides* lies in the first 512 bytes: the bytes, the mark, and a checksum over both. A disk writes those whole or not at all.
- File systems that do not write in place (btrfs, ZFS, overlays and others) keep the old block for a while. A keyserver that finds its data on one
  says so at each start. It is not refused: that is the medium.

**A slot that is missing, or whose checksum is wrong,** is not an erased one, and not an error at once: all members erase the same slot within one heartbeat, and a power cut then must not
end the group. So before a member joins its group at a start, it reads its whole log once. What the entries destroy, up to where it knew it committed, it erases again: the entry that destroys is among those, if it was erasing. After that no
entry in the log, also none behind that place, may have a slot that is missing or damaged, or the member does not start, and says that its disk has to be replaced. Else a broken disk would look like a shred, and the
member would send that on. While it runs, such a slot is an error and never an erased one, also when something new is to be sealed for that owner. The only member of a group cannot be taken in again by others: with a damaged slot its keys are lost, as with its disk.
Both groups of a keyserver are in one process: if the slots of one are damaged, the other does not run there either.

**It is local to each member.** Members send each other whole entries over mTLS, as before; each seals them for itself. So
the format between them does not change. An entry whose slot is erased is read with its secret parts empty, and sent so to a member that lacks it. That one cannot miss the shred: who has erased has the entry that says so, and who lacks that is not elected.
An entry for an owner whose slot is erased already is stored without its secret parts: the log can hold a rotation that came after the shred.

**An entry without its secret** is applied like any other. The state has the same tenants and epochs on every member, with the same numbers in the same order, and the same one is current. But the
key is *gone*, a value of its own and not zeros: nothing can be sealed or opened with it, and who asks is told that it was destroyed. A key that has not exactly 32 bytes is gone too; until now a short one was filled up with zeros.
Whether the leader was given a whole key or share is checked before it makes the entry, and not when it is applied.

**When.** A member destroys while it applies the entry that says so: a shred (each of its three ways), or the new one for epochs. That entry is committed then and will
not be taken back. First the key leaves the state, then the slot is erased, then the answer goes out. If the slot cannot be written the keyserver ends, as it does from now on whenever one of its groups stops with an error (until now it went on serving from the last state). When it starts again it reads the
entry again, and erases again. To erase twice does no harm. Only a disk that fails is such an error, never what an entry says: all members would stop at the same one, again at each start.

**In memory.** The log's store keeps the last entries that it has read or written, opened. For these two groups it keeps none. Keys in the state are in locked memory and overwritten when they are dropped. The groups make no snapshot and take none, also not at their start. Buffers on the
way (the network, the decoder) are freed and not overwritten, so a keyserver turns core dumps off when it starts, as a node does. A restart clears them for certain.

**Logs from before** are refused, and nothing is changed then, so that the older version can still start. The data directory of one member after the other is emptied, and the others take it in again. The next one's turn comes when the one before has a
vote again in both groups, which it logs: two emptied members of three are the end of the groups. A member that is alone in its group is told never to do that: nobody else has its keys. There are no installations.

**Who destroys an epoch.** A cluster admin, by a second command (`kiseki-admin keys destroy --retirement ID --reason TEXT`), once the retirement is *through*. It does not happen by itself, since it
cannot be undone. The leader of the key group makes the entry only if all of this holds. It looks before the audit record, so that a hopeless request fails early, and looks again after it:
1. The retirement is the one that goes on, and its quiet days are over (step 7). That is the word of the control plane's leader.
2. **Each storage node says so itself.** The leader asks the storage nodes that it is configured with (`KISEKI_KEYSERVER_AUDIT_ADDRS`), and each node that one of them names, at every address that any of them gives for it, until no answer names a new one. A node answers with its number, with the nodes that it
   is configured with and the control plane's voters, less those that are evicted, and with its own last count for this retirement that said yes or no, and how long ago that began. Of each node that *any* of them names there must be an answer from each of its addresses, and each must say *nothing*, from the last four days.
   No two nodes may answer with the same fabric id in their certificates. So a node that lies can name too many and hold it up. It cannot speak for another one: the honest ones name that one where it is.
   A node that is named without an address counts as one that did not answer, and the refusal names it: the admin adds it to the configured ones. A node that runs on its own, or has not caught up with the control plane, gives no answer. One that has just started has no count yet.
3. **No other node asks for keys.** A node asks all keyservers for the epochs, at least every five minutes. Each keyserver remembers for an hour with which fabric ids it was asked. If one asked that did not answer in 2, the command is refused, with that id: the node was
   evicted and still runs, or it belongs to a cluster that the control plane does not know. So a node that has a certificate of its own for the keyservers needs the same fabric id in it. A caller without one counts as unknown. And a keyserver that has run for less than ten minutes does not know yet.
4. `rewrap_ready_for_atomic_switch` decides, with the nodes named in 2 as the total, those of which 2 does not hold as failed, and another retirement or none as cancelled.

So one stolen certificate of a node can hold a destruction up and cannot bring it about, and nor can an admin alone. The leader needs only its own list of who asked, since a node asks all keyservers each time. A node that is configured with some of them only is known to those.

**The entry** names the retirement and since when the cluster has been quiet, as the leader judged it, and takes out all epochs up to its last one. Each member refuses it when it applies it if another retirement goes on or none, or if **the group does not hold that the cluster is quiet**: a node that has found something since is in the log before it, and then it destroys nothing. Nor does it if the quiet days have begun anew since. The state is the same on
all, so they all decide alike. It erases the slots of all epochs up to that one, also of one that the log has and the state never took, notes up to which epoch keys are destroyed, and ends the retirement. The same command again is answered with that. Another retirement has to go further than what is destroyed.
It is on record first (`I-A7`), and after that with what came of it.

**The nodes** are told of the epochs that are kept, and a destroyed one is not among them any more, nor is its check value: a node drops a key that is not in the list. Only the group's leader says it, and since now only it gives out keys: a member that lags could hand out one that is destroyed. Something sealed under it that turns up after all cannot be opened by anybody: a read says so, as of a chunk that is lost.
A node that is cut off keeps the key in memory until it hears it or ends.

**Versions.** An older keyserver does not know the new entry, and its member would stop. It also erases nothing. So a shred or a destruction counts as erased only when all keyservers are upgraded. The leader cannot tell; the command's help and the docs say it.

**Copies of a keyserver's files** that are made while it runs take the log first and the slots after it. Else an entry has no slot.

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

### The walk (2026-12-30)

- *Who:* on each node a worker goes through its composition rows, a thousand at
  a time, each time from a new view of the store, and takes those whose shard
  the node leads. A chunk that rows of two shards name is looked at twice, and
  sealed again once. A server alone, whose log keeps no rows of chunks, seals
  its own whole copies.
  It first waits until the rows of each of these shards have all that was
  acknowledged. A shard whose rows lag, or whose hydrator has halted, is left out
  for now: an object that is missing here would be missed. If the *log* of a
  shard that the node has cannot say how far it is (it has no leader), nothing
  is done in that round, for no shard: whether an old set may go is a question
  to the rows of all of them.
- *Which:* those chunks of which a holder has something under an epoch that is
  retired. What has nothing old is done, whatever else it lacks; that is for the
  repair, which then finds no old part either. A chunk whose row came after the
  round had read the rows is looked up in the log. So what clients write
  meanwhile, under the new key, is not taken for something that is left. A
  tenant's key is asked for before the chunk is read.
- *When:* a round begins with the request, when the node begins to lead another
  shard, and after a pause: the grace period of the chunks, but 1 to 60 s, while
  something is left, else an hour. Since a pass asks all holders of all chunks,
  the pause is twice as long after each pass that could do nothing of what is
  left, up to an hour. A round that had to end goes on behind the
  last thousand objects that it was through with, also if the node leads other
  shards by then. Otherwise one node that is away now and then would keep it
  from the last objects for ever. When all objects were looked at, it begins
  again: after the short pause if there was something to do, if a shard came later or was left
  out, or if one has taken the keys of another. Only a pass that found nothing to
  do is the last one, since objects can change their place while it goes on.
- *Load:* four chunks at a time for each node. While both sets are there a chunk
  takes twice its room. So the round stops and lets old sets go once the new
  ones take a twentieth of what the leader's own devices have free, or are
  2^20.
- *A holder that takes no parts:* that is one of whose devices less than a
  twentieth is free. It says so when all nodes are asked for the epoch, once a
  minute, and then no other holder is asked to keep a part of a chunk that this
  one lacks the new part of. Each of them would have it twice, nothing could go,
  and in the end all would be full. If it has the new part already it needs no
  room, and the old one can go.
- *A holder that fails:* the next time it is asked first, and the others only
  after its yes, until it has said yes 32 times in a row. So no more than the four
  chunks that were on their way are with the others twice for it, however long it
  fails. After three failures in a row it is not asked for a minute, and its
  chunks stay for a later pass.
- *A whole copy that is missing* on one node is not sent there, and nothing waits
  for it. The repair copies one that is new.
- A holder does not have the store's lock while the disk works: whoever frees
  something waits for that lock, and every reader for them. What the pass costs
  is not measured.
- *An end to each wait:* a holder has 10 s to keep a part; one that takes longer
  goes on, and says yes at once when it is asked again. The shards have an hour
  beyond the grace period to decide. After that the round is over and says why.
- *Taken back:* a round stops at the next chunk. What it had sealed again and
  not dropped yet stays on the disks twice until epochs are retired again.
- *Said:* `kiseki_chunks_sealed_again_total`, and
  `kiseki_chunks_under_retiring_keys`: what this node has left so far in the pass
  that goes on, chunks in slabs among it, and at least 1 until a pass was the
  last. The log says why. It is what the walk saw and not a
  count of the disks (step 6). Not in it are parts of uploads that are not
  complete and what only a read pin keeps, since no composition names them, and
  an old part on a device that is away.

### What a member does with its own copy (2026-12-30)

Step 5, by a worker on each node, for every shard that the node is a member of,
whether it leads it or not.

- *It begins* when all nodes seal under one later epoch (step 2). Small objects
  are sent from member to member, and one without the key could not read them.
  A shard is through only if it has decided on every write from before 30 s
  after that moment, as in step 4. If a node does not agree meanwhile, the 30 s
  begin anew. A gateway seals a client's bytes before their
  write has a sequence, and mostly gets one, or gives the write up, within 20 s.
  One that takes longer can still bring an old one, and so can an append without
  a sequence; the next look finds it.
- *What is old* is read from the sealed bytes, which name their epoch: a payload
  of the state, one that the state keeps in the small store, a small object that
  an entry of the raw log brings, and a write that waits in the node's intent
  store. The notes of splits and merges are not sealed.
- *Order for each shard:* first the state has none, then a snapshot is taken,
  then the raw log is purged up to the last entry that brings one, never past
  the snapshot. Nothing is forced out of the state. Payloads leave it when every
  consumer has them and no read pin keeps them, as always (`I-L4`, `I-V4`).
  A snapshot holds the shard up while it is made, and a shard whose snapshot
  cannot be written ends on that node. So a node begins one after the other,
  waits for each for a minute at most, and begins none for this while less than a
  twentieth of the system disk is free. What needs no snapshot goes on then: a
  purge gives room back.
- *The entry without an effect* is a delta of its own kind. The leader appends
  it only if the last entry of the state is an old one, so once for each such
  entry. It goes by no key, and hydrators step over it.
- *One that comes and goes between two looks* leaves nothing in the state, but
  the snapshot from between has it. So the raw log says what came since: if
  there was one after the moment at which the state was clean, that moment
  counts no more, and a later snapshot is needed.
- *The raw log is read once* from its beginning, 4 MiB at a time and past the
  cache; after that only what is new, and again what was not applied yet: another
  leader can put others in the place of those.
- *Small objects* follow when the logs of **all** shards of the node are
  through, since they are kept by their content and any of the logs could bring
  them back. The secret is that of an object which names them, the bytes are the
  same on every member, and the old ones are replaced only if they are still
  what was read. Some that no object names any more are left, and counted,
  until they are freed (`I-SF6`). Those that only shredded tenants name are
  counted apart.
- *Small objects that are not here yet.* A member that came back with a snapshot
  gets them from the others later, maybe under the old key. Until it has them
  all, and has looked at them, it does not say that it has none left.
- *A key of a tenant that cannot be had* is asked for once a minute, not with each
  object, in the walk too. Otherwise the others would wait for its time-outs.
- *What it reads:* the small objects 64 MiB a second at most, a million old ones
  at a time, and on behind them if they cannot be sealed. A node that found none
  left reads them again after a day, or once something can have brought one: a
  shard that came, a log that had one again, objects from other members. To seal
  one again reads it twice more and writes it, and that has no limit of its own.
  For each million it goes through the rows of the node until it has found all of
  them, so those that cannot be sealed now cost a look at all rows each time.
- *When:* again after the short pause of the walk while something is left, twice
  as long after each pass that found the same, up to an hour, and never sooner
  than the last pass took; each hour when nothing was left; and at once for a shard that comes to the node.
- *Said:* `kiseki_logs_with_retiring_keys`,
  `kiseki_small_objects_under_retiring_keys` (both at least 1 until the node has
  looked) and `kiseki_small_objects_sealed_again_total`.
- *Limits.* A server alone keeps its log for ever, so its log never lets go, and
  it says so. The files of a shard that this node is no member of any more are
  not this worker's; step 6 counts them. A payload that a failed deletion, or a
  crash before it, has left in the small store is not looked for: no state names it, so nobody needs the
  key for it. What a purge or a replacement has taken
  out of the tables is still in the files of the store until it compacts them.
  That is under the old key, which step 8 destroys.

### The counts (2026-12-30)

Steps 6 and 7.

- *What a node counts:* what its disks have under `e` or below, whoever put it
  there and whether anything names it.
  - *Chunks:* each set and each whole copy that the chunk store has a record of.
    The records name the epoch, so no data is read. Those on a device that is
    away count, and so do parts of uploads, what only a pin or a hold keeps, and
    what is dying. So the count needs no list of such cases. The parts of a chunk
    that only crypto-shredded tenants have a row of are counted apart. To know
    whose they are takes a look at all rows, so the node asks only when nothing
    else is known to be left and the number of parts is the same as at the last count: before that
    they are still being sealed again. A chunk that no row names counts.
  - *Slabs:* apart, since they stay for good.
  - *Small objects:* read from their bytes, as the worker of step 5 does it. Bytes
    that cannot be read as a sealed object say nothing about their key, so they
    count.
  - *Logs:* what each shard that the node has says of itself (step 5), with the
    payloads that its state keeps in the small store.
  - *Files of shards that the node has no more:* a Raft log, a snapshot or an
    intent store of a shard that is not open here. They count as they are, unread.
- *Such files go.* They come from splits that were given up. No client's write is
  ever in one, since a shard is given up only before its parent was cut, and
  its id is never used again. A node looks for them with each count, and removes
  those of the shards that the control plane has recorded as given up, on the
  thread that opens and closes shards, after what that has to do before. Until
  the next look finds them gone the node's count is not complete. It removes no others: files of a
  shard that nobody can explain are counted and named in the log, and stay.
- *When:* a node's count is worth something only from the moment at which all
  nodes seal under a later epoch and its shards have decided on all that is older
  (step 2 and 5). Before that it says that its count has failed. So it does while it does
  not know something: a log that has not decided, small objects that are on their
  way, a snapshot of which the member cannot tell what is in it, as after each
  start. After that it
  counts at the end of each pass of the worker of step 5 that found something
  else, and at least once an hour. What that worker did not read again, since
  nothing can have changed, is as old as its last look: the count began then. The
  chunk store's records are gone through apart from the threads that answer
  clients, and a node rests for twenty times as long as a count took.
- *It is an entry of the control plane's log:* the id of the retirement, the node,
  when the count began, how many of each kind, and whether something could not be
  counted, and when the leader took it. The control plane keeps the last one of each node:
  - *Something* always replaces what is there. Nobody may miss it, whatever the clocks say.
  - *Nothing* is refused if one that began later is there, since entries can come late.
    One of another retirement, or of more than an hour from now, is no such one: it would hide
    all that come after it.
  - *Not known* leaves an earlier nothing of the same retirement in place for as long as that holds
    anyway (two days). It is worth as much as no word at all, and a node that is
    away sends none either. In a cluster of a hundred nodes there is nearly always
    one that has just started, or that could not reach another one.

  A node enters a count if it differs from its last, or began
  six hours later. Ids have no order and need none: whoever decides takes only the counts
  of the retirement that the key group has now.
- *Who decides:* the leader of the control plane, at least once an hour, asks
  `rewrap_ready_for_atomic_switch`. The total is the number of nodes that are not
  evicted, and zero is never ready. A node is done if its last count has nothing
  and began in the last two days. It has failed if there is no such count, if
  something could not be counted, or if it began more than an hour from now by the
  leader's clock. The retirement is cancelled if the key group has
  another one, or none.
- *What a node may enter:* a count of its own only; the certificate says who it
  is, as with a split. If a count began more than an hour ahead of the
  leader's clock, one of the two is wrong, and nobody knows how old it is. It is taken as one
  that began now and is not complete: what the node found is there all the same.
- *Quiet:* the leader tells the key group what came out, with the id, when that has
  changed and once an hour: *yes* if all nodes have nothing, *no* if one of them has
  something. If neither is known, it says nothing.
  The key group's leader puts its own time into the entry. The first yes begins
  the quiet days. Only a no ends them, or a gap of more than two days between
  two entries, since nobody knows what was there meanwhile. A yes stands for the
  time since the last one, and for two hours at most. So the days stand still while nobody
  knows, and a leader whose clock is ahead cannot make them pass. One whose clock is behind adds
  nothing. A no is no entry if there was no yes before it: the log of this group is
  kept for ever. The group keeps the first and the last yes and how much time they cover, and
  not whether that is long enough: each member may have another setting, and all
  must come to the same state. Whoever is asked compares them with its
  `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` (7; at least 3 under `production`: a node's count may be two days old, and
  repair can take an old part from one node to another between their counts, so all
  that count at the end must have begun after the quiet days did). So
  "through" is an answer about now, and a later no takes it back. Step 8 will ask
  once more before it begins.
- *Whom the key group believes:* any storage node's certificate. It cannot know which node leads
  the control plane. A stolen one can hold up a retirement for good, and it can say yes while the real
  leader is silent, as in a cluster that is shut down (`D26c`: a node is trusted with all that it
  serves). So each word is in the keyserver's log with the node's name, and **step 8
  must not rest on this word alone**: before a key goes, the nodes are asked themselves.
- *Not with deduplication across tenants:* what only shredded tenants have does not stand in the way. If tenants
  shared chunks, a living one could store the same content later and get the old bytes, which
  nobody can open by then. The server always keeps them apart (`TenantIsolated`). Whoever lets a
  tenant opt in has to make the check for an existing chunk pass over sets of retired epochs first.
- *Decided after the review (2026-12-30).* In the first version whatever was not a yes ended the quiet days.
  Then each start of a node, and each minute in which one could not reach another, would have
  begun them anew, and a large cluster would never have come to the end.
- *A server alone* has no control plane that keeps entries, and its log lets go
  of nothing. It says so, and its retirement does not end.
- *Told:* `kiseki-admin keys status` says which epochs are being retired, by whom
  and why, since when it is quiet, how much of the time is over, when the keyservers said so, and what is left, for each node by kind. If no
  node is known to have something (`rewrap_progress_is_done`), it says which ones
  have not told, since then nothing is to do but to look after those.

### Rev 2's owed item

Rev 2 asked that an existing `chunk_id` is sealed under the epoch recorded for
it, because two writers with different epochs could tear a chunk (GH #102).
A holder keeps sets of different epochs side by side since, and a read never
mixes them (`I-L5`). That does what the rule was for, and Rev 3 needs that the
rule does not hold. `I-C1` (a chunk is not changed) is about the content: its
envelope is replaced, its id and its plaintext are not.
