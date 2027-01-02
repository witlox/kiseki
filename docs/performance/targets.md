# Performance Targets

What Kiseki should reach on the hardware of its [test clusters](README.md#on-google-cloud). **These are goals, calculated and not
measured.** What was measured is in [Benchmarks](README.md), and where the limits come from in
[Theoretical ceiling](theoretical-ceiling.md).

A result counts as good if it is within 20 % of the target. If it is above, the calculation is wrong: correct it.

## Large objects and files

The target is the smallest of what the network, the disks and the processors allow, divided by what is written for each byte:
three copies, or 1.5 times with erasure coding 4+2.

| Cluster | Writing, all clients together | Limited by | Reading, all clients together | Limited by |
|---|---|---|---|---|
| `default`: 6 nodes with 23 Gbit/s and 4 NVMe, of which 2 for chunks. 3 clients. 4+2 | 2.9 GB/s | disks | 8.6 GB/s | network of the clients |
| `transport`: 3 nodes with 100 Gbit/s and 16 NVMe, of which 10 for chunks. 3 clients. Three copies | 2.0 GB/s | disks | 12.3 GB/s | disks |

They hold for S3, NFS and a mount alike. The figures of the disks are Google's for any machine with so many, and not for these.

## Small objects

| What | Target | Last measured |
|---|---|---|
| writing 4 KiB over the native API on `default` | 100,000 a second | 22,275 (2026-06-10) |

Reading them already did better than any target needs: 296,808 a second in the same run.

Writes go through the log of a shard, which has three voters, so with more nodes and shards the cluster should do more. That has not been
measured.

## One node

For objects of 64 KiB, on a machine with 8 cores (Ryzen 7 6800H), from
[ADR-042 §14](../decisions/adr/042-native-gateway-data-service.md):

| | Reading | 99 % within | Writing | 99 % within |
|---|---|---|---|---|
| gRPC | 26,000 a second | 5 ms | 22,000 a second | 10 ms |
| TCP-framed | 100,000 a second | 2 ms | 60,000 a second | 4 ms |

They are for one node without copies. Do not multiply them by the number of nodes.

There is no target for RDMA or for reading into the memory of a GPU, as neither is built.
