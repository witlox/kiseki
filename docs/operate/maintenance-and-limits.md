# Maintenance and Limits

How to stop writes for a while, and how to limit what a tenant uses. The connection of `kiseki-admin` comes from the environment, as in [Nodes](nodes.md).

## Maintenance mode

In maintenance the cluster takes no new data on any node, and goes on answering reads.

```bash
kiseki-admin maintenance on
kiseki-admin maintenance show
kiseki-admin maintenance off
```

`on` and `off` take a cluster administrator's certificate; `show` works for the on-call roles too. It is in the audit log before it takes effect, and **lasts until you turn it off**, also across restarts. Set an alert on `kiseki_cluster_maintenance`, which is 1 meanwhile.

**It waits.** `on` comes back when every node goes by it and has stored what it took before. After two and a half minutes it says what is left and ends with an error. The maintenance stays set then, and `show` tells when it is in force. Data that an NFS client has written and not committed is stored after one to two minutes. A
node that does not answer takes no new writes either, but what it took before may not be stored.

| Clients of | See |
|---|---|
| S3 | 503: try again |
| NFS | `DELAY`: the client waits until it is over |
| a mount (FUSE) | it tries for 30 seconds, and then an I/O error |
| the native API | `UNAVAILABLE` |

No bucket can be made, and the rights of a file cannot be changed; those of a bucket or a tenant can.

| Waits | Goes on |
|---|---|
| splits and merges, yours too | a split or merge that has begun |
| freeing of deleted data, so **the disks do not get emptier** | repair of lost copies |
| sealing data again after a rotation | draining and forcing out nodes, evacuating disks |
| the end of unfinished uploads | the audit log, and keys |

- **It is not a state in which you can copy the disks**: logs and snapshots are still written. Stop the nodes for that.
- A cluster of one node has no maintenance mode: stop its clients.

### One shard only

```bash
kiseki-admin maintenance on  --shard <shard-id>
kiseki-admin maintenance off --shard <shard-id>
```

The other shards go on. It is refused while the shard is being split or merged. The cluster and a single shard are set apart from each other: `off` says what is still in maintenance.

## Quotas

Limits for a tenant and for each of its buckets: how many bytes, and for a tenant also how many operations a second. Without one there is none.

```bash
# The cluster's administrator: a ceiling for a tenant
kiseki-admin quota set tenant <tenant-id> capacity=50T data-ops=20000 metadata-ops=10000
kiseki-admin quota show --cluster

# The tenant's administrator: less than that, and limits for buckets
kiseki-admin quota set capacity=40T
kiseki-admin quota set bucket trials capacity=10T
kiseki-admin quota show
```

- The lower one holds. What counts is the length of the content as the client wrote it, not copies.
- What does not fit is refused, and nothing is changed: S3 answers 507, a mount "Disk quota exceeded". A limit below what is there removes nothing.
- Too many operations are refused at once, and clients ask again later. A limit of a few a second makes mounts very slow.

All rules are under [`quota`](../reference/cli.md#quota). Before the first one is set, all nodes **and all mounts** have to have
a [version that knows quotas](upgrades.md#what-needs-all-nodes-upgraded-first).

## Limits for workflow hints

Clients can tell the cluster what they are about to read ([ADR-020](../decisions/adr/020-workflow-advisory.md)). How much of that a tenant may do is set with [`advisory`](../reference/cli.md#advisory). A hint never decides whether a read or a write is allowed or right, so nothing of a tenant's data depends on these limits.

## Limits that are always there

| Limit | Value | To change it |
|---|---|---|
| Largest file written over NFS or a mount | 4 GiB less one byte, and no more than half of `KISEKI_WRITE_MEMORY_MB` (by default a twelfth of a node's memory) | [Memory for unstored writes](../reference/settings.md#memory-for-unstored-writes) |
| Shards of a bucket, a tenant, the cluster | 64, 128, 192 for buckets that are made with several; 256 for splits | no |
| Organizations with a name | 4096 | no |
| Connections to the gRPC ports | **none** | Limit them in the firewall |
