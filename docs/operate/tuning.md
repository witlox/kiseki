# Tuning

The defaults are meant to fit. This page says where a cluster is usually slow, how you see that, and what you can do. What has been measured is in
[Performance](../performance/README.md).

## Find out where the time goes

| Question | Look at |
|---|---|
| Is the disk of the logs slow? Every write waits for it | `iostat -x 1` on the disk of `KISEKI_DATA_DIR`; `kiseki_shards_on_slow_disks` |
| Does one node do all the work? | `kiseki-admin shards`: which node leads which shard |
| Do nodes lag behind? | `kiseki_log_member_behind_deltas`, `kiseki_log_intent_backlog` ([Monitoring](monitoring.md)) |
| Is the network full? | the counters of the network cards |
| Which step of a request takes long? | [Traces](monitoring.md#traces) |

## What helps

**A fast disk for the data directory**, apart from the disks for data. It decides how long a write takes. Put metadata on [another one](../install/planning.md#disks-of-a-storage-node).

**More shards for a bucket that is written to a lot.** All writes to a shard go through one node. The cluster splits a busy shard after 10 minutes; if you know of the load beforehand, [make the bucket with several](shards.md#a-bucket-that-begins-with-several-shards). Not for a bucket that is used as a file system.

**Spread clients over the nodes.** A mount and an S3 client talk to the node that they are given.

**Names that differ early.** One name that is written all the time keeps one shard busy, however many there are.

**Large files over several connections:** multipart uploads over S3.

**Direct reads over NFS.** An NFSv4.1 client reads from the nodes that have the file, if it can reach port 2052 on all of them, and with TLS only if each node's [certificate has its address](../install/certificates.md#3-the-machines). `KISEKI_DISABLE_PNFS_LAYOUT` has to be unset. Writes always go through the node that is mounted.

**A cache on the client** for data that is read many times and does not fit into its memory: [Client Cache](../clients/client-cache.md).

**Small files** go with their names on the fast disk. The cluster decides by itself up to which size a file counts as small; it cannot be set by hand. It becomes smaller when the disks fill up, and when small files bring more than `KISEKI_RAFT_INLINE_MBPS` into a shard's log.

**Memory for writes** if many files are written at the same time over NFS or mounts: [`KISEKI_WRITE_MEMORY_MB`](../reference/settings.md#memory-for-unstored-writes).

## What costs durability

Every `KISEKI_…_FLUSH_INTERVAL_MS`: read [Durability](durability.md) before you touch one.

## What can be changed while a node runs

One thing: how fast a disk is emptied by [`device evacuate`](disks.md#take-a-disk-out).

```bash
kiseki-admin tuning show --control node1.example.com:9100 --ca ca.pem --cert admin-alice.pem --key admin-alice.key
kiseki-admin tuning set rebalance_rate_mb_s=200 --control node1.example.com:9100 --ca ca.pem --cert admin-alice.pem --key admin-alice.key
```

0 to 500 MB a second, 50 by default; at 0 nothing is moved. It is for the one node that is asked, and stays after a restart. `tuning show` lists more parameters. The server refuses to change them, because nothing reads them.

Everything else is a [variable](../reference/settings.md), which takes a restart. Those under [Inner limits](../reference/settings.md#inner-limits) are for measurements.

## What does not exist

- RDMA (InfiniBand, RoCE, Slingshot): the code is there, and no shipped program uses it. All traffic is TCP.
- Another erasure code for the whole cluster than 4+2, or a way to store old data anew with another one.
