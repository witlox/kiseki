# Keys

Everything that Kiseki stores is encrypted with AES-256-GCM. This page is for whoever runs a
cluster: which keys there are, and how to change, retire and destroy the system's key.

| To | Look at |
|---|---|
| <a id="system-key-manager"></a>set up the keyservers | [Keyservers](../install/keyservers.md) |
| <a id="crypto-shred"></a>delete a tenant by destroying its key | [Retention and deleting a tenant](retention-and-shred.md#crypto-shred) |
| <a id="what-hipaa-keeps"></a>know what is kept whatever is deleted | [What HIPAA keeps](retention-and-shred.md#what-hipaa-keeps) |
| <a id="external-kms-providers-adr-028"></a>let a tenant keep a key of its own in a Vault | [A tenant's own key](tenants-own-key.md) |
| know how the keys are derived | [Encryption model](../architecture/encryption.md) |

## Which keys there are

| Key | Where it is | What it does |
|---|---|---|
| System master key, one for each epoch | On the keyservers, and in the memory of each storage node | Half of what every data key is derived from. The newest seals, all that are held open |
| Tenant key (KEK) and tenant root | On the keyservers, or wrapped with the tenant's own Vault; in the memory of a node for 60 s after it was asked for | Wraps the other half, a secret of each object. Without it nobody reads the tenant's data |
| Data key | Nowhere. A node derives it each time | Encrypts one chunk or one entry of the log |
| S3 access key's secret | Nowhere. It is derived from the tenant's root and the key's id | Signs S3 requests |

- Only storage nodes get these keys, by their certificate. Clients do not, except the keys of
  single chunks in a bucket where two admins allowed
  [decrypting at the client](model.md#native-client-encryption).
- A node without a master key is not ready and refuses data. One that loses the keyservers later
  keeps its master keys, but loses each tenant's after `KISEKI_TENANT_KEY_TTL_SECS` (60 s by
  default, 5 to 300). **So without keyservers reads and writes stop after a minute.**
- **Who has the keyservers' disks has the keys** of every tenant that has none of its own. Protect them
  as you would the data.

## System key rotation

```bash
kiseki-admin keys rotate --reason "quarterly rotation" \
  --keyserver ks1:9400,ks2:9400,ks3:9400 \
  --ca ca.pem --cert admin.pem --key admin.key
```

You need a cluster admin's certificate (`OU=admin`, a common name, no SPIFFE URI). The command
prints the new epoch. Then see that every node follows:

```bash
for n in node1 node2 node3; do
  kiseki-admin --endpoint http://$n:9090 keys status
done
```

- A node asks for new epochs every `KISEKI_MASTER_KEY_POLL_SECS` (30 s by default, at most 300).
  From then on it seals under the new one. What was sealed before stays as it is and stays
  readable: to seal it again, [retire the old epochs](#retiring-old-epochs).
- **If the command fails** with anything but "not the key group's leader", "was not attempted" or a
  refusal, the key may have been rotated. Look in the [audit log](audit.md) before you ask again.
- Only the leader of the keyservers says which epoch is current, and only while it reaches a
  majority of them. So a storage node that starts while most keyservers are down stays not
  ready.
- A node never goes back to an earlier epoch. It keeps the latest one that it sealed under in
  `latest-key-epoch` in its data directory, without giving the key away. **Do not delete that
  file.** If the keyservers were restored from an older backup, nodes refuse their answer and log
  it, and one that restarts stays not ready: restore a newer backup.
- **Never rotate a key group that was restored from an older backup.** It makes another key under
  a number that was used before. Nodes that had the first one refuse the second; a node that never
  had it cannot tell, and seals under the second. Then the two sides cannot open each other's
  data, and what was sealed under the lost key cannot be read at all.
- A running node whose system disk is full when the key is rotated goes on sealing under the old one
  until the disk takes the new one. A node that starts for the first time after a rotation needs
  room on its disk to become ready.

### Retiring old epochs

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
  result. Bring it back, or [evict it](../operate/nodes.md#forcing-a-dead-node-out).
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
- **Upgrade all nodes and keyservers before you retire a key.** An older node stops following
  the control plane, and an older keyserver the key group.
- Files of a shard that a node does not have any more are deleted if they come from
  a split that was given up. Others count as `closed shards` and stay; the node's
  log names them.
- **Chunks in slabs** are not sealed again. While there are any under the old key,
  the retirement does not get through.
- Copies of disks that you made are not sealed again.
- `--cancel ID`, with the id that `--up-to` printed, stops it. The nodes' logs and
  the audit log have the id too, and so has the answer if you ask for the same
  again. What was sealed again stays so.
- A node of whose devices less than a twentieth is free takes no new parts. All
  chunks that it has a part of wait until it has room. The log names it.
- While nothing can be done of what is left, a node looks again after a pause that
  gets longer each time, up to an hour. So after you have removed the obstacle it
  can take that long before it goes on.

### Destroying the old keys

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

### Copies of a keyserver's data

Copy it while the keyserver is stopped, or take the log (`raft/keymanager`,
`raft/tenantkeys`) first and the key slots (`raft/keymanager.slots`,
`raft/tenantkeys.slots`) after it. Without its slot a key in the log cannot be opened,
and the keyserver does not start on such a copy.

### A keyserver's private key {#a-keyservers-private-key}

**What a keyserver has on its disk is sealed with the private key of its certificate**
(`KISEKI_KEY_PATH`), byte for byte the file. Without that file nobody opens the keys there, and
without the keys nobody reads any data.

- Renew the certificate of a keyserver **with the same private key**, and do not rewrite the key's file.
- Keep a copy of the private key with each copy of a keyserver's data, and protect the two as you would the data.
- To change the private key, do it for one keyserver at a time, in the way that the
  [next section](#when-a-keyserver-does-not-start-because-of-its-slots) says: empty its data directory, start it
  with the new key, and wait until it has its votes. **Never change all at once, nor that of a single keyserver.**

A storage node's private key seals a small store of its own in `keys/epochs` of its data
directory, which has no key that data is sealed with. If you start a node with another private key it stops with
`persistent key store`. Put the old key back, or move that directory away.

### When a keyserver does not start because of its slots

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

## Rotation of a tenant's key

```bash
kiseki-admin keys rotate-tenant <tenant-id> --reason "quarterly" \
  --keyserver ks-1:9400,ks-2:9400,ks-3:9400
kiseki-admin keys status --tenant <tenant-id> --keyserver ks-1:9400,ks-2:9400,ks-3:9400
```

Both are for the tenant's own admin (a certificate with the tenant's SAN and `OU=tenant-admin`). A cluster
admin is refused: the key is the tenant's matter. The tenant gets a new key, and what it stores from then on is sealed under that one. Nothing stops meanwhile, and uploads
that have begun go on. Each node takes the new key when it next asks for the tenant's keys: after
`KISEKI_TENANT_KEY_TTL_SECS` at the latest (60 s by default, 300 s at most). `keys status --tenant` shows
which epochs the keyserver has. A tenant that was shredded has
no key to rotate, and the cluster's own key, which seals the audit log, is not rotated.

**A tenant's key can be rotated 24 times in a day, and 1000 times in all.** The keys stay for good, so the
second limit does not come back; at 24 a day it takes more than 40 days to get there. The keyserver that leads
counts the day in its memory: when it starts again, or another one takes over, the count begins at nothing.

**What it protects is what is stored later.** To open what is on the disks takes a system key and the
tenant's key, each of the epoch it was sealed under. So whoever has read an earlier key of the tenant, and has
the system key too:

- cannot open what is stored after the rotation with them, except for content that the tenant had stored
  before as well: it is the same chunk, and the older object still opens it;
- **can still open all that was stored before.** It stays under the earlier keys, and these are kept.

To shut them out of the older contents, [rotate the system key, retire the old epochs](#system-key-rotation) and
destroy them as well. The nodes then seal the chunks again under a new system key, which the reader of the old
one has not. A copy of the disks from before stays readable to them.

**It does not change the tenant's root**, a secret beside the key. From it come the names of chunks, the sealing of
file names and attributes, S3 access keys, session tokens and NFS passes, which is why all of these go on
working. Whoever read the memory of a node or a keyserver has to be taken to have the root. Against them a
rotation is not enough: store the data again for a new tenant, and [shred](retention-and-shred.md#crypto-shred)
the old one.

Not built, and planned for later ([#718](https://github.com/witlox/kiseki/issues/718)): to seal the secrets of older
objects again under the new key, and to destroy a tenant's earlier keys one by one. A shred destroys all of them.

For a tenant with [its own key](tenants-own-key.md) this rotates the cluster's half. The key at the tenant's provider
is changed there, by the tenant.

## S3 access keys

A tenant's admin makes and revokes them with
[`kiseki-admin access-key`](../reference/cli.md#access-key); clients use them
[so](../clients/s3.md#authentication).

- The secret is shown once, when the key is made, and is stored nowhere. If it is lost, make a
  new key and revoke the old one.
- A revoked key stops on every node within 60 s.
- When the tenant is shredded its access keys stop working as soon as a node drops the tenant's
  root (`KISEKI_TENANT_KEY_TTL_SECS`), though `list` still shows them.
- Each change is in the tenant's audit trail before it is made.

## Records of what is done with keys {#audit-records-of-key-operations}

A keyserver commits a record to the storage cluster's audit log **before** it rotates a
key, shreds a tenant or takes a break-glass step, and the outcome after. Without the first
record the operation is refused (`UNAVAILABLE`). A tenant's objection to a break-glass shred is
the exception: it counts whether or not it can be recorded.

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
- One rotation of the system key runs at a time, and one of each tenant's key; a second is
  refused with `ALREADY_EXISTS`, whoever asks.
- Each caller has one shred step in progress at a time; a second is refused
  with `RESOURCE_EXHAUSTED` until the first is recorded. A tenant's
  objection is not held up by its other operations.
- An objection has no `requested` record. If its record cannot be
  committed, only the keyserver's log shows it.
- Update `KISEKI_KEYSERVER_AUDIT_ADDRS` when the cluster's voters change.
- Shreds and rotations of a tenant's key are in that tenant's trail, rotations of the system key in
  the system's. A tenant reads its own with [its receiver](audit.md#taking-the-records-out).

## How keys are protected in memory

- Keys are locked in memory, left out of core dumps and overwritten when they are dropped. Under
  the `production` profile a storage node that cannot lock them, or cannot turn core dumps off, does not start
  (`LimitMEMLOCK=infinity` in the unit).
- A storage node and a keyserver let no other program of their user attach to them or read their
  memory, except under the `dev` profile. **Root can.**
- Install the two programs with owner root and mode 0711, as the install pages do. Their user can
  run them then and not read them, and Linux lets no other program of that user look into them from
  the first moment on. Otherwise one that is there when they start can.
- Both look every second for a debugger, for a guard that was taken away, and for a library from
  outside (`LD_PRELOAD`). What they see is in the log, in `kiseki_memory_exposed{sign}` and in the
  audit log. Nothing is stopped and no key is changed by it.
- A debugger that holds the process stops this look as well. Then the sign is that the process stood
  still for five seconds or more (`stood_still`), which a stopped or starved server shows too.
  Less than that can go unseen.
- `gdb`, `strace` and `perf record -p` on a running server need root. `strace` leaves a record, and
  so does `gdb` if it holds the server for five seconds or more. If it was none of you, get a new system key (`keys rotate`, then `keys retire`). The
  keys of tenants may have been read as well, with their roots, and [a rotation does not change
  those](#rotation-of-a-tenants-key).

## How often, and what to watch

| Key | Suggestion |
|---|---|
| System master key | Every three months: `keys rotate`, then `keys retire`, then `keys destroy` |
| A tenant's key | Once a year: `keys rotate-tenant`. If one may have been read, see [what a rotation protects](#rotation-of-a-tenants-key) |
| A tenant's own key | The tenant's choice, at its Vault |
| Certificates | Before they expire: [certificates](../install/certificates.md) |

| Watch | What it says |
|---|---|
| `kiseki_master_key_epoch`, `kiseki_master_key_epochs_held` | Which epochs a node has. They should be alike on all nodes |
| `kiseki_memory_exposed{sign}` | Somebody may have looked into the memory of this process |
| `kiseki_own_key_failing_seconds` | A tenant's Vault does not answer this node |
| `kiseki-admin own-key show` | How each node fares with it |

Do not watch `kiseki_key_rotation_total` and `kiseki_crypto_shred_total`: nothing counts them.
