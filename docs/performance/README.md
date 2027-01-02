# Performance Benchmarks

What was measured, where and when, and how you measure it yourself. **All of these are old**: the newest run on real machines is of June
2026, and the software has changed much since. It had every node vote in every shard then, and has three voters for each shard now. Nobody has
measured the present version on a cluster. So measure on your own hardware before you plan with a number.

- [Theoretical ceiling](theoretical-ceiling.md): what limits a cluster, and the most that the hardware of the test clusters allows.
- [Targets](targets.md): what it should reach on them.
- [Tuning](../operate/tuning.md) and [Durability](../operate/durability.md): what you can set, and what that can lose.

## The newest measurements

Six storage nodes `c3-standard-22-lssd` with four local NVMe each, three clients `c3-standard-22`, Google Cloud europe-west1-b.
Erasure coding 4+2. Objects of 4 KiB are in the log and are not coded.

| What | Result | When, which version |
|---|---|---|
| writing objects of 4 KiB over the native API, 192 at a time | 22,275 a second, 99 % within 132 ms | 2026-06-10, `41b23b5` |
| reading them, 48 at a time | 296,808 a second, 99 % within about 0.24 ms | 2026-06-10, `41b23b5` |
| writing large files over NFSv4.2, 4 jobs | 11.7 MiB/s | 2026-05-29 |

Three storage nodes `c3-standard-44-lssd` with eight local NVMe each, two clients, three copies, the same place, 2026-05-15, release
`v2026.43.759`:

| What | Result |
|---|---|
| writing over NFSv4.2 from both clients | 1.71 GB/s together |
| the same over NFSv4.1 | 2.92 GB/s together, twice what the disks can take: part of it was probably still in memory |
| writing objects of 16 MB over S3, one client | 1.09 GB/s |
| reading objects of 1 MB over S3, one client, 8 at a time | 1.17 GB/s |

Large files on six nodes have never been measured as a whole. Two runs of the same version on different days differed by up to 20 %.

All runs, with their commands and what was learned, are in
[`specs/performance/`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md).

## Measure it yourself

### On one machine

`kiseki-profile` starts a server, or several, sends requests to it, and prints how many it did and how long they took:

```bash
cargo build --release -p kiseki-server -p kiseki-profile
export KISEKI_PROFILE_DATA_ROOT=/path/on/a/real/disk
target/release/kiseki-profile run --protocol native --shape put-heavy --concurrency 16 --object-size 4096
```

- `--protocol` is `s3`, `nfs3`, `nfs4`, `pnfs`, `fuse` or `native`, `--shape` is `put-heavy`, `get-heavy` or `mixed`.
- **Set `KISEKI_PROFILE_DATA_ROOT`.** Without it the data is in the temporary directory, which is in memory on many machines. An `fsync` costs
  nothing there, and the result says nothing.
- Several nodes on one machine share its disk. Such runs compare two versions at best: two runs of the same program have
  differed by a factor of two.
- `crates/kiseki-profile/run-all.sh` records where the time goes, not how fast it is: a server with a profiler is several times slower.

`make perf-gate` compares your working tree with the version in `perf-gate-baseline.toml` on three local nodes, and fails if it is slower.
It cannot see what the network between real machines costs.

### On Google Cloud

The test cluster is described in
[`infra/gcp/README.md`](https://github.com/witlox/kiseki/blob/main/infra/gcp/README.md), with its three sizes and the scripts that run there.
It costs 13 to 30 dollars an hour. Take it down afterwards.

### What to write down

The commit, the machines and disks, the number of nodes, the size of the objects, how many requests at a time, how long it ran, and whether TLS was
on. Without these a number cannot be compared with anything.
