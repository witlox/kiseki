# Backup & Recovery

**Kiseki has no backup of a cluster's data today.** No command, button or
setting makes one, and nothing can be put back from one. If the data matters,
keep a copy of it outside the cluster: [this is how](#copying-data-out-over-s3).

- `kiseki-admin backup` and `kiseki-admin snapshot` end with an error that says so.
- The gRPC calls `CreateSnapshot`, `RestoreSnapshot` and `ListSnapshots` answer
  `UNIMPLEMENTED`.
- The `KISEKI_BACKUP_*` variables do nothing. If `KISEKI_BACKUP_BACKEND` is set,
  the server logs an error when it starts, and goes on.

Until 2027-01-01 these commands said that they had made a snapshot. It had no
data in it. **Do not count on a snapshot that an older version made.**

There is no second site either: nothing copies data from one cluster to another.

---

## What protects the data instead

Each piece of data is on several nodes of the cluster. How, depends on the
number of nodes the server is set up with (`KISEKI_RAFT_PEERS`):

| Nodes | Content (chunks) | May be lost without losing content |
|-------|------------------|------------------------------------|
| 1 | one copy | nothing |
| 2 | two copies | one node |
| 3 to 5 | three copies | two nodes |
| 6 and more | erasure coding, 4 parts and 2 to spare | two nodes |

That is for content that has all its copies or parts. A write is answered
earlier: after two copies, or four of the six parts. The rest follows. If a node is away, the
scrub that runs every 10 minutes stores what it misses when it is back.

The log of a shard, with the names of the files and the content of small ones,
is on each of the shard's voters. It goes on as long as most of them are there:
three nodes of which two are lost still have the content, but serve nothing.

**This does not protect against:**

- **Deleting and overwriting.** It happens to all copies. What an overwrite
  replaced can be brought back for a few minutes, with
  [`kiseki-admin unnamed`](../api/cli.md#unnamed).
- **Mistakes of a person or a program** that may write: encrypted, truncated or
  wrong content is stored as safely as any other.
- **The loss of the whole cluster or site**: fire, theft, a power surge.
- **The loss of more nodes than the table says**, at the same time.
- **The loss of the keys.** All content is encrypted. If all keyservers lose
  their data, or a tenant loses [its own key](key-management.md#external-kms-providers-adr-028),
  nobody can read it any more (I-K11). Back up the keyservers' data and that key
  apart from the cluster.
- **A fault of Kiseki** that damages data on all nodes.

---

## Copying data out over S3

Take a tool that speaks S3, and a place outside the cluster. `rclone` has been
tried with Kiseki ([S3 API](../guide/s3-api.md#multipart-upload)). Each tenant
copies its own data: nobody else can read it.

1. Make an access key with the certificate of the tenant's admin, and let it
   read the buckets ([`access-key`](../api/cli.md#access-key),
   [`rights`](../api/cli.md#rights)).
2. Tell `rclone` about it, here under the name `kiseki`: type `s3`, provider
   `Other`, endpoint `https://node1:9000`, and the key. If the nodes' certificates
   come from a CA of your own, add `--ca-cert ca.pem` to each command.
3. Copy each bucket, and compare:

   ```bash
   rclone copy  --use-server-modtime --update kiseki:my-bucket /backup/my-bucket
   rclone check --size-only kiseki:my-bucket /backup/my-bucket
   ```

To put data back, copy it the other way.

What to know:

- A list of buckets over S3 has those that were made over S3. The files of the
  NFS export are in the bucket `default`.
- **Use `copy`, not `sync`**: `sync` deletes in the copy what was deleted in
  Kiseki.
- The copy is not of one moment: what is written meanwhile may be in it or not.
  Stop the writers, or turn on [maintenance](cluster-management.md#maintenance-mode),
  if files belong together.
- It has the names and the content. It does not have rights, owners, policies,
  tags, quotas or keys: note these elsewhere. User metadata (`x-amz-meta-*`) is not stored in Kiseki in
  the first place.
- **The copy is not encrypted** unless you do that, with `rclone crypt` for
  example.
- Try to read the copy now and then.

---

## Copying the disks of a stopped node

This is for one node, before an upgrade for instance. **Nobody has tested to
bring a cluster back from it**, and it does not replace a copy of the data.

1. Stop `kiseki-server` on the node, so that nothing writes.
2. Copy `$KISEKI_DATA_DIR`, and each path that is in
   `$KISEKI_DATA_DIR/kiseki-tier-paths.json`: some stores may be on other disks
   (ADR-049). Each store is a directory; copy it as a whole (`rsync -a`, `tar`).
3. The chunks are in `chunks/data.dev` in the data directory, or on the devices
   in `KISEKI_RAW_DEVICES`. Copy those as images.
4. Start the node again.

If you ever put such a copy back, delete the file `starts` in it before the
first start ([why](../operations/durability.md)). What is in it is older than what the
other nodes have, so a [lost disk](cluster-management.md#a-node-that-lost-its-disk)
is better handled with an empty one.

---

## Recovery procedures

### One node is lost

1. Shards that it led get another leader.
2. The other nodes store again what was on it, if they are told that it does not
   come back: [drain it](cluster-management.md#removing-a-node).

`kiseki-admin shards` shows the leaders, and
`kiseki-storage --endpoint http://<node>:9100 repairs list` the repairs of the node
that is asked.

### Several nodes are lost, and most voters are left

Shards go on. Drain the lost nodes one after the other. If a drain waits for
ever because another node is away too, two cluster admins can
[force the dead node out](cluster-management.md#forcing-a-dead-node-out). Writes
that only the missing nodes had are lost by that.

### Multiple node failure, quorum lost

A shard that has lost most of its voters stops. Bring nodes back with their
disks: that is the only way. No command makes a shard go on with a minority of
its voters.

### A tenant's own key is lost

Nothing can be done (I-K11). Kiseki has no copy of it.

---

## Specified, not built

[ADR-016](../decisions/adr/016-backup-and-dr.md) wants a second site that gets
all data while it is written, and, beside it, snapshots on an S3 store: the encrypted
chunks, the logs, and the state of the control plane. The crate
`kiseki-backup` can write, list and read archives on a disk or an S3 store. No
server uses it, because nothing collects what would have to be in them and
nothing puts it back.
