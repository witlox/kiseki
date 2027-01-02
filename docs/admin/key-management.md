# Key Management

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

> **Key hierarchy.** Chunks and delta payloads are sealed under ADR-003 Rev 2 (GH #332,
> 2026-12-16; [Encryption](../architecture/encryption.md)): a DEK derives from the system
> master key *and* an object secret stored only wrapped under the tenant KEK, and dedup is per
> tenant. The key-hierarchy and key-manager sections below were re-checked against the code on
> 2026-12-16; the rotation and re-encryption sections were not.

Kiseki uses a two-layer encryption model where system-level encryption
protects data at rest and tenant-level key wrapping controls access.
This page covers operational aspects of key management: rotation,
re-encryption, crypto-shred, and external KMS integration. Each section
says what ships today and marks the rest **specified, not built**.
The confidentiality guarantees the design is meant to meet are stated in
[the theorem](../architecture/theorem.md).

---

## Encryption model

Kiseki implements Model (C) from ADR-002: single data encryption pass
at the system layer, with tenant access via key wrapping. No double
encryption.

```
Plaintext chunk
  |
  v
System DEK (AES-256-GCM)  -->  Ciphertext (stored on disk)
  |
  v
System KEK (wraps DEK derivation material)
  |
  v
Tenant KEK (wraps system DEK derivation parameters per tenant)
```

### System keys

- **System DEK**: Per-object symmetric key derived locally on each
  storage node via HKDF-SHA256 (ADR-003 Rev 2). Never stored, never
  transmitted. Two stages:
  `sys_key = HKDF(master_key[epoch], object_id, "kiseki-object-sys-v2")`,
  then `DEK = HKDF(sys_key ‖ object_secret, object_id,
  "kiseki-object-dek-v2")`. A chunk's object id is its chunk id and its
  secret a keyed hash of its plaintext; a delta payload's are random.
  The master key alone derives no DEK.
- **Object secret**: Stored only wrapped under the tenant KEK: on each
  chunk reference (`ChunkRef.wrapped_secret`, 68 bytes) and in each
  sealed delta payload. A reference without one is refused.
- **System master key**: Per-epoch master key, held by the
  `kiseki-keyserver` Raft group (see
  [System key manager](#system-key-manager)). Each storage node holds
  every epoch the keyserver retains, in memory: the current one seals,
  every held one opens (#358, I-K6). See [System key rotation](#system-key-rotation).
- **System KEK**: Wraps system master keys. **Ships:** each node's
  persisted key entries are AES-GCM-wrapped under a per-node identity
  key (SPIFFE, then mTLS, then a file fallback). A cluster-admin-managed
  system KEK is the ADR-007 design.

### Tenant keys

- **Tenant KEK**: Key wrapping key managed by the tenant's chosen KMS
  backend. Wraps every object secret and the tenant root. Destroying the
  tenant KEK = crypto-shred (data becomes unreadable). **Ships:** the
  Internal mode (ADR-028) only. Each tenant's KEK epochs and its root,
  wrapped under the newest KEK, live in the keyserver's tenant key group
  and are created on a tenant's first write (`EnsureTenantKeys`). They
  are delivered to storage-node (`fabric`) certificates only. A storage
  node caches them for `KISEKI_TENANT_KEY_TTL_SECS` (default 60, clamped
  to 5-300 s, I-K15), and cached plaintext never outlives that entry.
  Without tenant keys a node refuses the tenant's reads and writes. One
  server process holds every tenant's keys it serves; I-O3 allows that on
  condition that the cache is locked in memory and kept out of core dumps
  (D26c).
- **Tenant root**: Per tenant, never leaves the keyserver unwrapped
  except into a storage node's cache. The tenant's dedup key and chunk
  secret scope derive from it, so chunk ids are tenant-scoped.
- **No Tenant DEK**: Model (C) does not double-encrypt. The tenant
  layer is key-wrapping, not data-encryption.

### Invariants

- I-K1: No plaintext chunk is ever persisted to storage.
- I-K2: No plaintext payload is ever sent on the wire.
- I-K7: Authenticated encryption (AES-256-GCM) everywhere.
- I-K8: Keys are never logged, printed, transmitted in the clear, or
  stored in configuration files.

---

## System key manager

### What ships

`kiseki-keyserver` runs two Raft groups on one multiplexed Raft port:
the system key group (master key epochs) and the tenant key group
(Internal-mode KEKs and roots). Storage nodes reach it over mTLS with
their `fabric` certificate (`KISEKI_KEYSERVER_ADDRS`, see
[Environment](../api/environment.md)). A node without its master key
is not ready and refuses data; one that loses the keyserver later keeps
its master key in memory, but loses each tenant once that tenant's
keys expire from its cache.

Separately, every `kiseki-server` still runs a key manager in-process
(`runtime.rs`). It does not seal or open data:

- With `KISEKI_DATA_DIR` set: a fjall store at
  `$KISEKI_DATA_DIR/keys/epochs/`, entries wrapped under the node's
  identity key (boot log: `key manager: persistent (fjall) ready`).
- Without it: an ephemeral store in a process-scoped temp directory
  (`key manager: in-memory (ephemeral) ready`) — lost on restart.

The store is **per node and not Raft-replicated**, and no command shows it
(`kiseki-admin keys status` shows the keyserver's epochs that the node
holds). The server's own comment describes it
as "bootstrapped with a fixed key; production requires the Raft-backed
OpenRaftKeyStore" (`runtime.rs`); whether that key is a constant has not
been traced. Recorded as #5 in
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).

The key manager is also exposed as the `KeyManagerService` gRPC service
on the data port.

### Specified, not built (ADR-007, I-K12)

A dedicated HA system key manager on 3-5 nodes, separate from storage
nodes, backed by its own Raft group and at least as available as the
log, because its unavailability blocks all chunk writes:

```
system key manager:
  Stores: master_key per epoch (Raft-replicated)
  Serves: master_key to authenticated kiseki-server processes (mTLS)
  Never sees: individual chunk_ids or per-chunk operations

kiseki-server:
  Caches: master_key (mlock'd, MADV_DONTDUMP)
  Derives: DEK = HKDF(HKDF(master_key, id) ‖ object_secret, id) -- locally
  Never sends: chunk_ids to the key manager
```

This design prevents the key manager from building an index of all
chunk IDs, which would leak per-tenant access patterns. A Raft-backed
key store exists in the crate (`kiseki-keymanager/src/raft_store.rs`)
but the server does not use it.

---

## Key rotation

### System key rotation

**What ships (re-checked 2026-12-16, #358):**

- The keyserver's `RotateSystemKey` cuts a new epoch in its Raft group
  and keeps the old ones. A cluster admin (a certificate with `OU=admin`)
  calls it, with a reason (2026-12-26):

  ```bash
  kiseki-admin keys rotate --reason "quarterly rotation" \
    --keyserver ks1:9400,ks2:9400,ks3:9400 \
    --ca ca.pem --cert admin.pem --key admin.key
  ```

  A certificate with a SPIFFE URI (a node's, a keyserver's, a tenant's) is
  refused whatever its OU, and so is one without a common name.
  One rotation runs at a time.
- Each rotation is recorded in the storage cluster's audit log before it
  runs; see [Audit records](#audit-records-of-key-operations).
- Each storage node asks the keyserver for its epochs every
  `KISEKI_MASTER_KEY_POLL_SECS` (default 30). A new current epoch seals
  from then on, and every retained epoch keeps opening, live and after
  a restart. Native tokens rotate with a grace window
  (`KISEKI_MASTER_KEY_ROTATION_GRACE_MS`), and pNFS layouts are recalled
  and re-minted under the new MAC key. An epoch the keyserver no longer
  retains is dropped (explicit cutover). If the keyserver is unreachable,
  the node keeps the keys it holds.
- Only the leader of the keyservers says which epoch is current, and only
  while it reaches a majority of them. So a storage node that starts while
  most keyservers are down stays not ready. One that runs keeps its master
  keys, but loses the tenants' keys after `KISEKI_TENANT_KEY_TTL_SECS`.
- A node never goes back to an earlier epoch. It keeps the latest one that it
  sealed under in `latest-key-epoch` in its data directory, with a value that
  tells which key that was and does not give the key away. If the keyservers
  were restored from a backup that is older, nodes refuse their answer and log
  it, and one that restarts stays not ready: restore a newer backup. **Do not
  rotate a key group that was restored from an older backup.** It makes another
  key under a number that was used before. Nodes that had the first one refuse
  the second. A node that never had it (a new or wiped one, one that was down
  during the first rotation, one with a full disk that restarts) cannot tell,
  and seals under the second: the two sides cannot open each other's data. Do
  not delete the file: what was sealed under the lost epoch cannot be read
  without its key.
- A running node whose own disk is full when the key is rotated opens what is
  sealed under the new epoch, and goes on sealing under the old one until the
  disk takes the new one. A node that starts for the first time after the
  upgrade, or after a rotation, needs room on its disk to become ready.
- Upgrade the keyservers before the storage nodes: an older keyserver answers
  without being the leader, and does not say which keys it has.
- `kiseki-admin keys status`, and the metrics `kiseki_master_key_epoch` and
  `kiseki_master_key_epochs_held`, show what a node holds.
- A rotation leaves old data under its old epoch. A cluster admin can have the
  chunks sealed again, and then destroy the old key, see below.

**Specified** — system key rotation creates a new epoch with a new
master key:

1. Cluster admin initiates rotation via `RotateSystemKey()`.
2. The key manager generates a new master key and assigns a new epoch.
3. Storage nodes are notified and fetch the new master key.
4. New writes use the new epoch. Old data retains its epoch.
5. Two epochs coexist during the rotation window (I-K6).

Old master keys are retained until all data encrypted under them has
been re-encrypted or deleted.

#### Retiring old epochs

```bash
kiseki-admin keys retire --up-to 3 --reason "quarterly rotation" \
  --keyserver ks1:9400,ks2:9400,ks3:9400 \
  --ca ca.pem --cert admin.pem --key admin.key
```

The storage nodes hear of it with their next poll of the keyserver. The leader
of each shard then seals the chunks of the shard's objects again, under the
current epoch, on every node that has a part of them. Clients go on reading and
writing.

- **It needs every node.** While one node that has not been evicted is away, or
  has not got the current key yet, nothing is sealed again: it could not read the
  result. Bring it back, or [evict it](cluster-management.md#forcing-a-dead-node-out).
- An old part is removed when the new ones are on the disks of all holders, the
  grace period of the chunks is over (`KISEKI_CHUNK_RECLAIM_GRACE_S`) and no write
  from before can come any more. Until then a chunk takes twice its room.
- `kiseki_chunks_sealed_again_total` says how far it is, and
  `kiseki_chunks_under_retiring_keys` what had to be left, or at least 1 while a
  node is not through. The log of
  that node says why: `retiring old system keys`.
- **Small objects and the shards' logs** follow on each node for its own copy.
  What a log has under the old key leaves it when every node of the shard has
  taken it over and no read pin needs it. Then the node seals its small objects
  again. `kiseki_logs_with_retiring_keys` and
  `kiseki_small_objects_under_retiring_keys` say what is left there, and
  `kiseki_small_objects_sealed_again_total` what was done. A small object that
  was deleted counts until its bytes are freed.
- What belongs to a **crypto-shredded tenant** stays as it is and holds nothing up:
  nobody can read it, with or without the old key.
- A node whose system disk has less than a twentieth free does not begin with its
  logs, since that takes a snapshot of each. The log says so.
- A server alone keeps its log for ever, so `kiseki_logs_with_retiring_keys`
  stays at 1 there.
- **How far it is:** `kiseki-admin keys status`, sent to any storage node, says who
  asked for it, what each node still has under the old keys, and since when nobody
  has anything. Each node counts what is on its disks, at least once an hour, also
  on a device that is away and parts of uploads that are not complete. `not known`
  stands for a node that has not told for two days, or could not count everything;
  its log says why.
- The nodes must have nothing for `KISEKI_KEYSERVER_RETIRED_KEEP_DAYS` (7 days, at
  least 3 under `production`) in a row. One that finds something begins the days
  anew, and so do two days without a word. A restart of a node does not, nor does one
  that cannot be reached for less than two days. While the nodes say nothing, the
  days stand still.
- **Upgrade all nodes and keyservers before you retire a key.** A node of an older
  version cannot follow the control plane's log beyond the first count, and an
  older keyserver not the key group's.
- Files of a shard that a node does not have any more are deleted if they come from
  a split that was given up. Others count as `closed shards` and stay; the node's
  log names them.
- **Chunks in slabs** are not sealed again. While there are any under the old key,
  the retirement does not get through.
- An export or a backup that has data in it is not sealed again.
- `--cancel ID`, with the id that `--up-to` printed, stops it. The nodes' logs and
  the audit log have the id too, and so has the answer if you ask for the same
  again. What was sealed again stays so.
- A node of whose devices less than a twentieth is free takes no new parts. All
  chunks that it has a part of wait until it has room. The log names it.
- While nothing can be done of what is left, a node looks again after a pause that
  gets longer each time, up to an hour. So after you have removed the obstacle it
  can take that long before it goes on.
- Upgrade all keyservers before the first `keys retire`: an older one does not
  know this entry of their log.

#### Destroying the old keys

It does not happen by itself. Once `keys status` says "That is enough":

```bash
kiseki-admin keys destroy --retirement ID --reason "quarterly rotation" \
  --keyserver ks1:9400,ks2:9400,ks3:9400 \
  --ca ca.pem --cert admin.pem --key admin.key
```

**This cannot be undone.** Whatever is still sealed under these epochs can never be
read again. So the leader of the keyservers does not rely on what the control plane
told it, and looks itself. It destroys the keys only if:

- it knows the storage nodes: `KISEKI_KEYSERVER_AUDIT_ADDRS` has the management
  address of at least one, which names the others. And each node has all keyservers in
  `KISEKI_KEYSERVER_ADDRS`, so that the leader sees who asks. If a refusal says that nobody
  knows where a node is, add that node's address;
- **every node answers, and says itself** that it has had nothing under these epochs
  for its last count, which is at most four days old. A node that has just started
  counts first, which takes a minute or more;
- no other node has asked a keyserver for keys within the last hour. An evicted node
  that still runs does: stop it;
- the keyserver has run for ten minutes. Before that it does not know who asks.

A refusal changes nothing and says what is in the way; then ask again. If the answer
got lost, ask again too: the same command is answered once more.

What it does and does not do:

- Each keyserver overwrites the keys on its disk. One that is away does so when it is
  back, before it serves anything.
- A storage node forgets the keys with its next poll.
- **Destroy the backups of the keyservers' data that are older, too.** They still have
  the keys. So has a keyserver that you took out of the group.
- On a file system that does not write in place (btrfs, ZFS, overlays) the old block
  stays on the medium until it is used again. The keyserver warns of it at each start.
  Use ext4 or XFS. What an SSD keeps beneath the file system is not covered either.
- **Upgrade all keyservers first.** An older one erases nothing.

#### Copies of a keyserver's data

Copy it while the keyserver is stopped, or take the log (`raft/keymanager`,
`raft/tenantkeys`) first and the key slots (`raft/keymanager.slots`,
`raft/tenantkeys.slots`) after it. Without its slot a key in the log cannot be opened,
and the keyserver does not start on such a copy.

#### When a keyserver does not start because of its slots

It refuses the data of a version from before the slots, and a disk that has lost one.
It changes nothing then, so an older version can still be started on its data.

With three or more keyservers, one at a time, and only while most of the others run:

1. Empty the data directory of that one and start it. The others take it in again.
2. **Wait until it logs `this member has a vote in both key groups`.** Before that it
   does not count. If you empty a second one of three too early, **both key groups are
   closed for good**, and with them all data.
3. Only then do the next one.

**Never do this with a single keyserver**, or with all of them at once: nobody else has
the keys, and without them nobody can read any data. A single one that has lost a slot
needs a backup.

A keyserver ends when one of its key groups stops, for example because the disk is full
or fails. Make room and start it again.

### Tenant key rotation

Tenant key rotation creates a new epoch for the tenant's KEK:

1. The tenant admin asks for it.
2. The tenant KMS generates or rotates the key (provider-specific).
3. New envelope wrappings use the new epoch.
4. Old wrapped material remains valid until background re-wrapping
   completes.

Tenant key rotation is **specified, not built**. A tenant with
[a key of its own](#external-kms-providers-adr-028) can change that one.

### Background re-encryption (specified, not wired)

A background monitor detects envelopes wrapped under old epochs and
schedules re-wrapping. The rewrap worker:

1. Reads envelopes with old-epoch tenant wrapping.
2. Unwraps with old KEK.
3. Re-wraps with current KEK.
4. Writes the updated envelope.

For providers that support server-side rewrap (e.g., Vault Transit),
the rewrap operation never exposes plaintext derivation material to the
storage node.

---

### Audit records of key operations

The keyserver commits a record to the storage cluster's audit log
**before** it rotates the system key, shreds a tenant or takes a break-glass
step, and the outcome after (I-A7). If the first record cannot be
committed, the operation is refused with `UNAVAILABLE`. A tenant's
objection to a break-glass shred is the exception: it takes effect whether
or not it can be recorded, and its record follows.

- Set `KISEKI_KEYSERVER_AUDIT_ADDRS` to the management address of every
  storage node that votes in the cluster's Raft groups: `KISEKI_MGMT_ADDR`
  where one is set, otherwise the data port. Only the audit group's leader
  accepts a record, and the keyserver tries the addresses in turn. Under
  the production profile the keyserver does not start without it.
- A shred is refused while the storage cluster's audit group has no
  quorum. Handing out keys needs no record, so storage nodes can still
  start.
- If the outcome cannot be recorded, the keyserver logs an error and the
  audit log shows the request with no outcome. A keyserver that stops
  between the two records leaves the same trace, without the log line, so
  a request with no outcome says nothing about whether the operation ran.
- An operation carries on after its caller disconnects or times out. Look
  in the audit log before repeating it.
- One rotation runs at a time; a second is refused with `ALREADY_EXISTS`,
  whoever asks.
- Each caller has one shred step in progress at a time; a second is refused
  with `RESOURCE_EXHAUSTED` until the first is recorded. A tenant's
  objection is not held up by its other operations.
- An objection has no `requested` record. If its record cannot be
  committed, only the keyserver's log shows it.
- Update `KISEKI_KEYSERVER_AUDIT_ADDRS` when the cluster's voters change.
- **Upgrade the storage nodes before the keyservers.** An older storage
  node refuses a keyserver's records, and every rotation and shred with
  them.
- **No shred until every keyserver and `kiseki-admin` is upgraded** to a version
  that checks retention holds (2026-12-29). An older keyserver shreds without
  asking and ignores `--without-hold-check`, and an older member of the key
  group cannot apply a proposal with it.
- A tenant's shreds are in that tenant's trail. System key rotations are
  in the system trail.

### S3 access keys

A tenant's admin makes and revokes S3 access keys with
[`kiseki-admin access-key`](../api/cli.md#access-key)
([ADR-058](../decisions/adr/058-s3-access-keys.md)). Over TLS S3 takes
such a key or a tenant's certificate
([S3 API](../guide/s3-api.md#authentication)). The control plane keeps a key's id and tenant, never its secret, which is
derived from the tenant's root key and the id. So after a shred of the
tenant its access keys stop working as soon as a node drops the root key from
memory (`KISEKI_TENANT_KEY_TTL_SECS`, 60 s by default and 300 s at most), though `list` still shows them, and a
lost secret can't be shown again: make a new key and
revoke the old one. Each change is recorded in the tenant's audit trail before
it is made.

## Crypto-shred

Crypto-shred is the specified authoritative deletion mechanism in
Kiseki: destroying the tenant KEK renders all tenant data unreadable.

> **Warning — crypto-shred is not built end to end.** For an Internal-mode
> tenant the keyserver is the KMS: the tenant's admin destroys its keys with
> `kiseki-admin keys shred`, a cluster admin with `kiseki-admin keys
> break-glass` (D26a).
> The keyservers overwrite the destroyed key on their disks, each when it hears of the
> shred (ADR-003, "Destroying the key"). Older backups of their data still have it.
> A tenant with [a key of its own](#external-kms-providers-adr-028) destroys that one, too. Treat cache wipe and
> gateway decrypt-cache invalidation as unverified
> ([`2026-12-13-comments-that-claim-wiring-that-does-not-exist.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-comments-that-claim-wiring-that-does-not-exist.md) §1).

Retention holds block GC (I-C2b, ADR-051): a node does not free a chunk
that is under a hold.

### Process (specified)

1. Tenant admin initiates via `CryptoShred(tenant)`.
2. The tenant KMS destroys the KEK (provider-specific: Vault key
   deletion, AWS KMS key scheduling).
3. All cached key material for the tenant is invalidated across the
   cluster.
4. Native clients detect the shred via key health checks (default every
   30 seconds) and wipe their caches (I-CC12).

### What happens after crypto-shred (specified)

- **Data is semantically deleted**: No component can decrypt the tenant's
  data because the KEK is destroyed.
- **Ciphertext remains on disk**: Physical GC runs separately when chunk
  refcount = 0 AND no retention hold is active (I-C2b). Where HIPAA applies it
  stays for good, as nothing is removed any more once the key is gone.
- **Audit trail preserved**: the keyserver records each shred in the
  storage cluster's replicated audit log, in the tenant's trail.

### Ordering requirement (specified)

If retention holds are needed, they must be set before crypto-shred ([HIPAA](#what-hipaa-keeps) needs none):

```
Set retention hold -> Crypto-shred -> Hold expires -> GC eligible
```

This prevents a race between crypto-shred and GC (I-C2b).

### Detection latency

Crypto-shred detection is bounded by:
the larger of `key_health_interval` and `max_disconnect_seconds`. A
connected client learns of it within the interval (30 s); one that is cut
off drops its cache when it has had no answer for the latter (300 s).

Default key health check interval: 30 seconds. Configurable per tenant
within [5s, 300s], default 60s (I-K15).

### Operator CLI: `kiseki-admin keys shred`

```
kiseki-admin keys shred <tenant-id> [--yes] [--without-hold-check --reason TEXT]
```

It calls the keyserver's `ShredTenantKeys` with the tenant admin's own
certificate (the tenant SAN plus `OU=tenant-admin`; a workload certificate
of the tenant is refused, D26a-ii), and asks for the tenant id again unless
`--yes`. It cannot be undone.

**What has to be retained keeps the keys** (ADR-010). Before it destroys them
the keyserver asks the storage cluster about the tenant's namespaces. A HIPAA,
GDPR or revFADP tag, of the namespace or of the tenant, says that the data has
to be retained. HIPAA makes a hold [by itself](#what-hipaa-keeps), so where it is the only tag
the shred goes through, and its record in the tenant's audit trail says that this hold answered.
If a namespace with one of the other two is under no retention hold, the shred is
refused, and the message names one of them.

- A cluster admin sets the hold: `kiseki-admin retention-hold set <hold-id>
  bucket <bucket>|tenant <tenant-id> --reason TEXT`. With it the shred goes
  through, and the hold keeps the unreadable data on disk until `retention-hold
  release <hold-id>`.
- `--without-hold-check --reason TEXT` shreds all the same. Both are in the
  tenant's audit trail.
- The keyserver asks the nodes in `KISEKI_KEYSERVER_AUDIT_ADDRS`, with its
  certificate for the audit log. If none answers, if the cluster has no
  namespace of the tenant, or if no node is set (test and dev profiles), the
  shred is refused unless it is told to go without the check. The answer of a
  node that runs on its own counts only if it is the only one that is set. The
  keyserver's log says which node said what.
- A GDPR or revFADP tag makes no hold, because neither law names a time: set it by hand.

A cluster admin uses the break-glass RPCs `ProposeTenantShred` /
`ApproveTenantShred` / `ExecuteTenantShred` on `TenantKeyStoreService`
(D26a). They are reachable
through `kiseki-admin keys break-glass propose|approve|respond|execute`,
each run with the caller's own mTLS certificate (see
[CLI](../api/cli.md)). The check above applies to them too. Going without it is
part of the proposal, and who approves or acknowledges it has to say
`--without-hold-check` as well. `propose` says at once if the shred would be
refused as things are. A request can be run for 30 days after its window. Kiseki does not delete the key of a tenant that
has [its own](#external-kms-providers-adr-028): do that at the provider
(`vault delete transit/keys/<name>`).

### What HIPAA keeps

Where HIPAA applies, by a tag of the bucket or of the tenant, what is deleted or replaced stays on the disks
for six years (ADR-010). No client can read it any more. The tenant's admin sees it with
[`kiseki-admin unnamed list`](../api/cli.md#unnamed), and can store it under a name again if it has no more than 256 MiB.

- **Nobody can end that early**: not the tenant, not its admin, not a cluster admin. A tag cannot be taken away either.
- **The space does not come back for six years.** Every version of a file that is written over stays in full, and counts for
  the [quota](../api/cli.md#quota). Put the tag on a bucket of documents and not on a scratch directory or one with checkpoints.
- The space comes back after six years by itself, from the node that leads the shard, and only while its
  clock agrees with those of more than half of the other nodes.
- The six years begin at the time that the clocks of the nodes say together, which is the one in the middle. A node
  that has just started and has not heard the others yet refuses to delete or replace anything there, for about a second.
- What was deleted before the tag came is gone. What was replaced before, and was still there, stays.
- All nodes must have a version that knows this rule before the tag is used: what is deleted through an older one is not kept.

---

## A tenant's own key at its provider (ADR-028) {#external-kms-providers-adr-028}

A tenant can keep a key of its own in a HashiCorp Vault, in the Transit engine.
Without that key nobody reads the tenant's data from the disks of the cluster, the
keyservers' included. [What it does not protect from](#what-it-does-not-protect-from)
is below. OpenBao has the same interface.
It was tested with Vault 1.19; `tests/vault/run.sh` tests another version.
KMIP, PKCS#11 and the key services of clouds are not built.

Each tenant starts with keys that the cluster makes. To have a key of its own a
tenant has to say so **before its first key is made**, that is before anything
is stored for it. There is no way from the one to the other for a tenant that has
data, and no way back.

### What the tenant sets up in its Vault

1. **Let in the storage nodes, and nobody else.** Nodes log in with their own
   certificates. The same authority signs the certificates of keyservers, admins
   and tenants' clients, so the role has to name the nodes:
   `allowed_uri_sans="spiffe://cluster/fabric/*"`. Without it a stolen disk of a
   keyserver has everything that is needed to open the data.

   ```bash
   vault auth enable cert
   vault secrets enable transit
   vault write -f transit/keys/kiseki type=aes256-gcm96
   vault policy write kiseki - <<'POLICY'
   path "transit/encrypt/kiseki" { capabilities = ["update"] }
   path "transit/decrypt/kiseki" { capabilities = ["update"] }
   POLICY
   vault write auth/cert/certs/kiseki certificate=@cluster-ca.pem \
     allowed_uri_sans="spiffe://cluster/fabric/*" token_policies=kiseki token_ttl=10m
   ```

   `update` is enough. With `create` a mistyped name makes a new key.
2. **Give it the cluster's revocation list**, and each new one
   (`vault write auth/cert/crls/kiseki crl=@crl.pem`). Without it a node that
   was evicted is still let in. One that has logged in goes on with its token for
   up to 10 minutes, also when you withdraw the role. To end that at once, take the
   tokens of the nodes back; the others log in again by themselves:
   `vault lease revoke -prefix auth/cert/login`.
3. The key has to be of a type that takes associated data, such as
   `aes256-gcm96` or `chacha20-poly1305`. Others are refused.
4. **Keep a backup of the key.** There is no other copy. If it is lost, the data
   is lost.

### What the operator sets

`KISEKI_KMS_HOSTS` on every storage node: the hosts that nodes may ask, as
`vault.example.org` or `vault.example.org:8200`. A port other than 443 has to be
named. Without it no tenant can have a key of its own. Set it on all nodes
alike: one without it believes a keyserver for a moment after its start.

**Upgrade all keyservers and storage nodes before the first `mark`.** An older
keyserver cannot read that entry of its log, and stops, and so does the control
plane of an older node.

### To put it into force

```bash
# A cluster admin, before the tenant stores anything. The tenant's admin can, too.
kiseki-admin own-key mark <tenant-id>
# The tenant's admin.
kiseki-admin own-key use --address https://vault.example.org:8200 \
  --vault-key kiseki --authority vault-ca.pem
kiseki-admin own-key show
```

Between the two nothing can be stored for the tenant; a client is told to try
again. **Do not have anything stored for it before `use` has ended well**: until
then the nodes cannot tell a dishonest keyserver from an honest one. `use` has one
node try the key and another one open what the first wrapped, records in the
control plane what tells the share, waits until no node works with keys that it got
before (about two minutes the first time, and `KISEKI_TENANT_KEY_TTL_SECS` has to be
the same on all nodes), and only then puts it into force. Name the
keyservers (`--keyserver`) and **all storage nodes** (`--control`), since the one
that leads the control plane has to be among them: see the
[CLI](../api/cli.md#own-key). Only the tenant's admin can say which key it is, or
take the mark back, and the latter only until a node has wrapped a share.

`use` again changes the address, the version or the key. Nothing that is stored is sealed
again. Keep the old key until `show` says that every node has opened the new one.
A node opens it when it next needs the tenant's keys, so one that nobody asks for
the tenant's data says nothing new; a read there makes it ask.

### When the provider does not answer

- Nodes go on with the keys that they have until `KISEKI_TENANT_KEY_TTL_SECS` is
  over (60 s by default, for such a tenant at least 15 s). After that requests of
  that tenant fail and can be tried again. Other tenants do not notice.
- After five failures in a row a node leaves the provider alone for 30 s and then asks
  once. So service can come back up to half a minute after the provider does.
- A mount shows what it has for up to 300 s.
- A provider that takes connections and does not answer costs a request up to 5 s,
  until the node leaves it alone.
- A node that cannot open a tenant's keys frees no small object and no orphan, of
  any tenant, and no system key can be retired. `kiseki_own_key_failing_seconds`
  says for how long it has been so, and the node's log names the tenant.
- A node that starts waits up to 30 s for all providers together.
- With `KISEKI_KMS_HOSTS` a node that is cut off from the control plane for more than
  a minute gets no tenant's keys, until it is back.

### When the tenant destroys its key

Within the same time no node reads or stores anything of that tenant any more. A
client is told to try again, not that the data is gone, because a node cannot tell
a deleted key from a withdrawn right or a mistake.

- **A shred in Kiseki has to follow**: `kiseki-admin keys shred`, or as
  break-glass. Until then the cleaning up that is named above stands still.
- No retention hold stops a tenant at its own provider, and Kiseki has no record
  of it. `keys shred` does ask for holds.
- After a shred in Kiseki destroy the key at the provider, too: older backups of the
  keyservers' data still have their half.

### What it does not protect from

- A storage node has the keys in memory while it serves the tenant. Who takes
  them out of there can open what they get of that tenant's data, also later. What
  the node has opened with them, such as the secrets of S3 keys, can stay in its
  memory for a while after the key is gone.
- A node that was taken over and leads the control plane can keep any tenant from
  its data, by recording a share for it that nobody has.
- Who has the cluster's certificate authority can make itself a node. The tenant
  sees each use of its key in its Vault's audit log, and there only.
- What goes over the connection passes through the buffers of the HTTP library,
  which are not overwritten.

### Internal keys

Without the above Kiseki keeps a tenant's keys in a Raft group of its own, apart
from the system's (I-K19). Who has both groups has everything: the two run in the
same keyservers.

---

## OIDC integration

Tenant identity providers can be integrated for second-stage
authentication (I-Auth2). This is optional and orthogonal to the KMS
provider choice.

When configured, workload-level identity is validated against the
tenant admin's authorization via OIDC/JWT tokens, providing "authorized
by my tenant admin" on top of the mTLS-based "belongs to this cluster"
identity.

Keycloak is included in the development Docker Compose stack for OIDC
testing.

---

## Operational checklist

### Key rotation schedule

| Key type | Recommended interval | Enforcement |
|----------|---------------------|-------------|
| System master key | Quarterly | `kiseki-admin keys rotate`, by a cluster admin; then `keys retire` for the chunks of old data |
| Tenant KEK | Per tenant policy | Nothing rotates it by itself. A tenant with [its own key](#external-kms-providers-adr-028) rotates that at its provider |
| TLS certificates | Annual | Cluster CA renewal. Revocation via `KISEKI_CRL_PATH` is checked by the storage node's and the keyserver's TLS listeners (#339) |

### Monitoring key health

```bash
# The system key epochs one node holds; the current one seals
kiseki-admin --endpoint http://node1:9090 keys status

# Per node: after a rotation each follows at its own next check
for n in node1 node2 node3; do
  kiseki-admin --endpoint http://$n:9090 --json keys status
done
```

There is no `kiseki-server keymanager …` subcommand. For a tenant with a key of
its own `kiseki-admin own-key show` says how each node fares with the provider. `kiseki_key_rotation_total` and
`kiseki_crypto_shred_total` are registered but never incremented; do
not monitor them.

### Key material security

What ships:

- `SystemMasterKey` and `TenantKek` material is `mlock`ed and marked
  `MADV_DONTDUMP` when created (`kiseki-crypto/src/keys.rs`,
  `mem_protect.rs`; `MADV_DONTDUMP` is Linux-only).
- Keys are zeroized on drop.
- The server and the keyserver write no core file, and let no other program of their user attach
  to them or read their memory (not under the `dev` profile). Only root can.
- Both look every second for a debugger, for a guard that was taken away, and for a library from
  outside (`LD_PRELOAD`). A debugger that holds the process stops this look as well. Then the sign is
  that the process stood still for five seconds or more (`stood_still`), which a stopped or starved
  server shows too. What they see is in the log, in `kiseki_memory_exposed{sign}` and in the audit log
  (I-O7, [ADR-018](../decisions/adr/018-runtime-integrity-monitor.md)). If it was none of you,
  get a new system key with `kiseki-admin keys rotate --reason TEXT`. The keys of tenants may have
  been read as well, and nothing rotates those today, except one that is at the tenant's provider.
- `gdb`, `strace` and `perf record -p` on a running server need root. `strace` leaves a record, and
  so does `gdb` if it holds the server for five seconds or more.
- Install `kiseki-server` and `kiseki-keyserver` with owner root and mode 0711. Their user can run
  them then and not read them, and Linux lets no other program of that user look into them from the
  first moment on. Otherwise one that is there when they start can.

Not built:

- seccomp filtering of key-handling threads: no code exists.
