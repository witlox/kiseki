# Theoretical Ceiling

What limits how fast a cluster can be, and the most that the hardware of the [test clusters](README.md#on-google-cloud) allows.
**This is arithmetic, not a measurement.** What was measured is in [Benchmarks](README.md).

## What an operation costs

| | Small write (up to 16 KiB) | Large write | Small read | Large read |
|---|---|---|---|---|
| Content goes to | the log of the shard, on its three voters | three nodes, or six with a fragment each | – | – |
| Round trips between nodes before the answer | 1 | 1 for each piece of 64 MiB, one after the other, then 1 | 0, if the node has a copy | 1 for each piece |
| `fsync` before the answer, with the normal settings of a cluster | none (S3, native); the Raft log's and the metadata's (NFS, a mount) | the same | none | none |
| Processor, for each byte | hashed twice, sealed once | the same, and coded | opened once | opened once, and decoded if coded |
| One after the other | the log of the shard | the pieces of one object | – | the pieces of one object |

- **Which copies.** One node: one copy. Two nodes: two. Three to five nodes: three copies, and two have to be there. From six nodes on:
  erasure coding 4+2, and four of the six fragments have to be there.
- **A write over S3 or the native API** is answered once its content and its intent are on enough nodes. The shard's leader puts it into the
  log afterwards: up to 1000 intents in one round, two rounds at a time, every 50 ms.
- **A write over NFS or a mount** waits for the log too.

## What limits it

With N nodes, `B` the network of one node, `D` the speed at which one node writes chunks, all in bytes a second:

| Load | Limit | |
|---|---|---|
| Large writes | `N · B / (1 + a)` | network into the nodes. `a` is what the nodes send each other for each byte: 2 with three copies, about 1.25 with 4+2 on six nodes |
| Large writes | `N · D / r` | disks. `r` is 3, or 1.5 |
| One stream | `1 / (2 / hash + 1 / seal)` and the round trips | one core: no two pieces of an object are worked on at the same time |
| Small writes | `N · L / (3 · w · s)` | the disk of the Raft log, with `L` its speed, `s` the size with its header, and `w` what the database writes more than once |
| Small writes | shards × intents in a round × rounds a second | the log of a shard. A bucket starts with 3 shards for each node, 64 at most |

So **large writes grow with the number of nodes, and so do small ones as long as there are enough shards.** One client with one
stream gets no faster by more nodes.

## The test clusters

The figures of the disks are Google's for any machine with so many local NVMe (16 disks: 6,240 MiB/s reading and 3,120 writing; 4 disks: 1,400 writing;
looked up on 2026-12-17), not for these machines. The chunks get only a part of the disks, and the same part of the speed is assumed.

| | `default`: 6 nodes, 4+2 | `transport`: 3 nodes, three copies |
|---|---|---|
| Network of a node | 23 Gbit/s = 2.9 GB/s | 100 Gbit/s = 12.5 GB/s |
| Disks for chunks | 2 of 4: 700 MiB/s | 10 of 16: 1,950 MiB/s |
| Large writes by the network | 6 × 2.9 / 2.25 = 7.7 GB/s | 3 × 12.5 / 3 = 12.5 GB/s |
| **Large writes by the disks** | 6 × 700 MiB/s / 1.5 = **2.9 GB/s** | 3 × 1,950 MiB/s / 3 = **2.0 GB/s** |
| Small writes by the disk of the log | 60,000 to 120,000 a second | 30,000 to 60,000 a second |

Large writes are limited by the disks on both, and not by the network. A faster network would not help them.

The log is on the network disk from which the machine starts (50 GB `pd-ssd`, 264 MiB/s), with 4.5 KiB for a write of 4 KiB and `w` between 1
and 2. Put it on a local disk, and that limit is gone.

## The measurements against it

| Measured | Ceiling | |
|---|---|---|
| `default`, writing 4 KiB: 22,275 a second (2026-06-10) | 60,000 to 120,000 | It had six voters for each shard then, which halves the ceiling. A round of the log took 449 ms, most of it never explained |
| `transport`, writing over S3 with 256 streams: 2.05 GB/s (2026-05-03) | 2.0 GB/s | at the limit of the disks, though writes failed in that run for a reason that has been repaired |
| three nodes with 8 NVMe, writing over NFSv4.2: 1.71 GB/s (2026-05-15) | 1.47 GB/s | above it: part of it was probably still in memory when the run ended |

## What could be made faster

Each of these is a choice of the program, and not asked for by the [theorem](../architecture/theorem.md):

- The pieces of one object are written and read one after the other.
- A read of a coded chunk waits for all six fragments, and needs four.
- The content is hashed twice, for the id of a chunk and for its secret.
- Chunks are sealed, and then encrypted once more by TLS between the nodes.
- All shards of a node share one database for small objects and one for the metadata of files
  ([why that matters](../architecture/write-durability-stack.md#disks)).
