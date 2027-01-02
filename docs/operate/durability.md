# Durability

What is safe when a write is confirmed, what a power loss can cost, and which settings change that.

## In short

- A confirmed write is **on several nodes**, but for up to a tenth of a second perhaps only in their memory and not on their disks.
- So the loss of one node, by whatever, loses no confirmed write in a cluster.
- **A power loss of all nodes at once can lose the writes of the last 100 ms or so.** So can a power loss of a cluster of one node.
- Put the nodes on different power supplies, or on one that bridges a failure.

| What happens | A cluster of 3 and more nodes | One node |
|---|---|---|
| The program ends or is killed | nothing is lost | nothing is lost |
| One machine loses power | nothing is lost; the node gets what it lacks from the others | up to about 100 ms of writes |
| All machines lose power at once | up to about 100 ms of writes, those that were on no disk yet | as above |
| A disk for data fails | nothing is lost; it is [made again](disks.md#take-a-disk-out) from other nodes | **what was on it is lost** |
| One node is lost with its disks | nothing is lost | **everything is lost** |
| Two nodes of three are lost for good | the third still has the files, but [serves nothing](backup.md#most-voters-of-a-shard-are-lost) | |

## When a write is confirmed

| | On |
|---|---|
| Content, in a cluster of 3 to 5 nodes | 2 of 3 copies; the third follows |
| Content, from 6 nodes on | 4 of 6 pieces; the others follow |
| The record that a file has this content now | a majority of the shard's voters, and never fewer than `KISEKI_MIN_ACKS` (2) |

The cluster looks every 10 minutes for copies and pieces that are missing, and makes them again. Until all pieces of a new file are there, less can fail than the [table of nodes](../install/planning.md#how-many-storage-nodes) says.

## What a program should do

A file that matters needs `fsync(2)`, as on every Linux file system. `close(2)` is no promise.

| Client | What makes the node sync its disks before it answers |
|---|---|
| Mount (FUSE) | `fsync(2)` |
| NFS | `COMMIT`, which `fsync(2)` sends, and writes that ask to be stable (`O_SYNC`) |
| S3 | nothing: an object is as safe as the [table](#when-a-write-is-confirmed) says |

It is the node that was asked that syncs **its** disks. The copies and pieces on other nodes follow within their own interval. So after an `fsync` in a cluster from 6 nodes on, a power loss of all nodes in the same tenth of a second can still cost pieces.

## The settings

Each store on a node is either synced at each write, or at an interval. A longer interval means that a power loss costs more, and a shorter one means more work for the disk.

| Store | Variable | Default | Lost in a power loss of this node alone |
|---|---|---|---|
| Content on the data disks | `KISEKI_CHUNK_FLUSH_INTERVAL_MS` | every 100 ms. It cannot be turned off; `0` counts as 1 | made again from other nodes |
| Small files | `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` | every 100 ms; `0`: at each write | comes again from the shard's log |
| Records of confirmed writes (cluster) | `KISEKI_INTENT_FLUSH_INTERVAL_MS` | every 100 ms; `0`: at each write | the other voters have them |
| Names and metadata | `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` | at each write | comes again from the shard's log |
| Log of a cluster of one node | `KISEKI_RAFT_FLUSH_INTERVAL_MS` | at each write | **lost** |

- **Keep the defaults** unless you have measured that one of them is in the way.
- In a cluster `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS=100` takes work from the disk, at the cost that the table says.
- On **one node that holds data that matters** set the second and third to `0`, and leave the last two unset. The data disks still have their interval: call `fsync`.
- `KISEKI_RAFT_FLUSH_INTERVAL_MS` does nothing in a cluster.

## A node that comes back from a power loss

It may have lost records that it had confirmed. It knows that from the machine's start, and does not vouch for the writes of its shards until the leader has heard from every voter. That takes a few seconds, and nobody has to do anything.

While that lasts **and** another voter is away, a shard goes on taking writes, but refuses deletes and reads that have to see the latest write (NFS, mounts). The leader logs `the settled floor does not move`. Bring the missing voter back. After 2 million writes in that state the shard refuses new ones too.

A node that was stopped with `systemctl stop` before its machine went off is not in this state. So stop it before you reboot.

## A node that does not come back

[Drain it](nodes.md#take-a-node-out) soon, while all others are up. Then no confirmed write is lost. If a second voter is lost before that, the shard can be stuck until one of the two is back with its disk, or until two administrators [force the dead node out](nodes.md#forcing-a-dead-node-out), **which can lose confirmed writes**.

## The file `starts`

It is in the data directory and counts the starts of the node, so that it never gives two writes the same position. If you ever put back an older copy of a data directory, **delete this file before the first start**; the node makes a new one. Otherwise leave it alone. Without need do not put back a copy at all: [an empty disk](nodes.md#a-node-that-lost-its-disk) is better.

## Where stores are

None of this helps if a store is on a disk that goes away. Look at `kiseki-tier-paths.json` on every node: [Disks](disks.md#where-metadata-and-small-files-are). And **without `KISEKI_DATA_DIR` everything is in memory**.

More: [Write Durability](../architecture/write-durability.md), [the theorem](../architecture/theorem.md), which says what is assumed about failures.
