# Performance Tuning

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki is designed for HPC and AI workloads running at 200+ Gbps per
NIC. This guide covers tuning levers for maximizing throughput and
minimizing latency.

> **Read [`durability.md`](durability.md) before enabling any
> `KISEKI_*_FLUSH_INTERVAL_MS` knob below.** Group-commit flags
> shift latency from per-write fsync to a periodic background flush.
> Several are on by default (100 ms). Multi-node replication shrinks
> the loss window — an acknowledged write is lost only if every
> replica loses power inside the same window — but does not remove it,
> and a single-node deployment loses the window on any power loss.

---

## Transport selection

The transport layer abstracts the network fabric. Kiseki automatically
selects the best available transport, but manual override is possible.

### Transport hierarchy (fastest to slowest)

| Transport | Typical bandwidth | Latency | Feature flag | Notes |
|-----------|------------------|---------|--------------|-------|
| CXI (HPE Slingshot) | 200 Gbps | <1 us | `kiseki-transport/cxi` | Requires libfabric with CXI provider. CSCS/Alps native. |
| InfiniBand verbs | 100-400 Gbps | 1-2 us | `kiseki-transport/verbs` | Requires RDMA-capable NICs and verbs libraries. |
| RoCE v2 | 25-100 Gbps | 2-5 us | `kiseki-transport/verbs` | RDMA over Converged Ethernet. Requires lossless fabric (PFC/ECN). |
| TCP | 10-100 Gbps | 50-200 us | (always available) | Fallback. Kernel TCP; the FUSE client's native path has TLS if it is given a certificate. |

### Enabling high-performance transports

```bash
# Build with CXI support (requires libfabric development headers)
cargo build --release --features kiseki-transport/cxi

# Build with RDMA verbs support (requires rdma-core)
cargo build --release --features kiseki-transport/verbs
```

**What the FUSE client does today:** `kiseki-client mount` with a
`kiseki://host:9103` endpoint (or `--seeds`) dials the native
TCP-framed protocol, with TLS if it is given a certificate
([FUSE mount](../guide/fuse-mount.md#tls)); an `http(s)://host:9000` endpoint
uses the S3 listener. Automatic selection of CXI or verbs by the client
was not verified for this page. There is no transport override
variable — `KISEKI_TRANSPORT` is not read.

```bash
# Native TCP-framed (the only networked transport a mount accepts)
kiseki-client mount --endpoint kiseki://node1:9103 --mountpoint /mnt/kiseki
```

A mount over the S3 listener (`http(s)://`) is refused (ADR-047 F-3, I-V3).

### Transport tuning

- **Connection pooling**: The transport layer maintains a pool of
  connections per peer.
- **Keepalive**: `KISEKI_TRANSPORT_KEEPALIVE_MS` is **not read**; there
  is no keepalive knob.
- **Zero-copy**: CXI and verbs transports use zero-copy DMA where
  possible.

---

## NFSv4.1 / pNFS

Kiseki implements NFSv4.1 with the Flex Files Layout type (RFC 8435):
the gateway is the metadata server (MDS) and an in-process DS listener
on each node (`KISEKI_DS_ADDR`, default `0.0.0.0:2052`) serves as the
data server (DS); there is no separate `kiseki-pnfs-ds` binary. On a Linux NFSv4.1 client
that fully understands Flex Files, reads go directly to a DS, bypassing
the MDS metadata stream. Writes go through the MDS: LAYOUTGET for writing
answers `NFS4ERR_LAYOUTUNAVAILABLE`, and a DS refuses WRITE and COMMIT
(ADR-038 rev 4). A layout lists every node as a mirror, and a client sends
each write to every mirror, so writing through layouts was never parallel.

A DS answers a READ only while the object in the layout is the one its
name leads to. After an overwrite it answers `NFS4ERR_STALE`, and the
client has to ask the MDS again.

### `KISEKI_DISABLE_PNFS_LAYOUT` (deprecated — leave unset)

Historical 2026-05-07 workaround for a per-OPEN DS session tax that
capped NFSv4.1 reads at ~0.5 MB/s on 3-node compose. Resolved by:

- `d7d90a5` (2026-05-10) — DS session persistence + seqid + NONE_EXT
  fix; 8 MiB sequential read recovered to ~800 MB/s.

The env var is still honored by `nfs4_server.rs` for A/B testing the
MDS-only fallback path, but should not be set in production. The GCP
boot script (`infra/gcp/scripts/setup-raw-storage.sh`) carried
`KISEKI_DISABLE_PNFS_LAYOUT=true` until commit `07e8a96` (2026-05-15)
— anyone running a perf cluster from an older commit should pull
the line manually before measuring pNFS, or layouts will never be
delegated.

| Aspect | Value |
|---|---|
| Default | unset (LAYOUTGET issues Flex Files layouts; FATTR4_FS_LAYOUT_TYPES advertises `LAYOUT4_FLEX_FILES`) |
| Set to `true` / `1` / any non-empty non-`0` value | empty `layouttype4<>`; LAYOUTGET returns `NFS4ERR_LAYOUTUNAVAILABLE`; kernel client falls back to MDS metadata-stream READ/WRITE |
| Recommended | leave unset; only set for A/B testing the MDS-only path |
| Type | perf-correctness knob — **not** a durability knob |

NFSv3 is unaffected by this flag — it ignores `FATTR4_FS_LAYOUT_TYPES` entirely.

### Mount options (NFSv4.1 pNFS clients)

Linux NFS clients auto-detect Flex Files layout capability when
mounting with `vers=4.1`. **Do not pass `-o pnfs`** — that option
was removed from `nfs(5)` in kernel 5.x and modern kernels reject
the mount with `EINVAL`.

```bash
# Correct
mount -t nfs4 -o vers=4.1,rsize=1048576,wsize=1048576 \
  $MDS_HOST:/ /mnt/kiseki

# Wrong — modern kernels reject the option
mount -t nfs4 -o vers=4.2,pnfs,rsize=1048576,wsize=1048576 \
  $MDS_HOST:/ /mnt/kiseki
```

Confirm layout delegation is actually happening by reading
`/proc/self/mountstats` after a real I/O op:

```bash
grep -A5 'kiseki' /proc/self/mountstats | grep -iE 'layout|flexfiles'
```

If no `LAYOUTGET` appears, either (a) the MDS isn't advertising
layouts (check `KISEKI_DISABLE_PNFS_LAYOUT` above), or (b) the
firewall is blocking the DS port (2052 — see
[`docs/admin/deployment.md`](../admin/deployment.md#network); the
single-node `docker-compose.yml` does not publish 2052 at all).

---

## NUMA pinning

For multi-socket servers, NUMA-aware placement is critical for avoiding
cross-socket memory traffic.

### Recommendations

- **Pin kiseki-server** to the NUMA node closest to the NIC:
  ```bash
  numactl --cpunodebind=0 --membind=0 kiseki-server
  ```
- **Pin NVMe interrupts** to the same NUMA node:
  ```bash
  echo 0 > /proc/irq/<irq>/smp_affinity_list
  ```
- **Pin data devices** to the NUMA node closest to their PCIe root
  complex.

### systemd integration

```ini
[Service]
# Pin to NUMA node 0
ExecStart=/usr/bin/numactl --cpunodebind=0 --membind=0 /usr/local/bin/kiseki-server
```

### Verification

```bash
# Check NUMA topology
numactl --hardware

# Check NIC NUMA node
cat /sys/class/net/eth0/device/numa_node

# Check NVMe NUMA node
cat /sys/block/nvme0n1/device/numa_node
```

---

## Erasure coding parameters

EC parameters control the trade-off between storage overhead, repair
bandwidth, and read performance.

### Common configurations

| Config | Data | Parity | Overhead | Fault tolerance | Use case |
|--------|------|--------|----------|-----------------|----------|
| 4+2 | 4 | 2 | 50% | 2 device failures | Default for NVMe. Good balance. |
| 8+3 | 8 | 3 | 37.5% | 3 device failures | Large HDD pools. Lower overhead. |
| 4+1 | 4 | 1 | 25% | 1 device failure | Low-criticality data. Minimum overhead. |
| 2+2 | 2 | 2 | 100% | 2 device failures | Small pools (<6 devices). High redundancy. |

### Performance implications

- **Read amplification**: Reading a chunk requires reading
  `data_chunks` fragments. More data chunks = more read I/O.
- **Write amplification**: Writing a chunk requires writing
  `data_chunks + parity_chunks` fragments.
- **Repair bandwidth**: Repairing a lost fragment requires reading
  `data_chunks` fragments and writing 1. Higher `data_chunks` = more
  repair bandwidth.
- **Minimum pool size**: The pool must have at least
  `data_chunks + parity_chunks` devices.

EC parameters are immutable per pool after creation (I-C6). Choose
carefully. Changing requires creating a new pool and migrating data.

---

## Inline threshold (ADR-030)

The inline threshold determines whether small files are stored in the
metadata tier (NVMe, fjall) or the data tier (block device extents).

### Tuning the threshold

The threshold follows the room on the system disks of the shard's
voters by itself (I-SF1, I-SF2); see
[Capacity](capacity.md#dynamic-inline-threshold-adr-030).

The `inline_threshold_bytes` tuning parameter can be set
(`kiseki-storage --endpoint http://node1:9100 tuning set inline_threshold_bytes=8192`),
but tuning parameters are **stored and logged only — no subsystem
consumes them yet**, and they are not replicated (see
[Configuration](../admin/configuration.md#tuning-parameters-runtime)). Setting
it has no effect on placement today.

### Trade-offs

| Threshold | Metadata tier impact | Data tier impact | Latency |
|-----------|---------------------|------------------|---------|
| 128 B (floor) | Minimal metadata growth | All files in chunks | Higher for tiny files |
| 4 KB (default) | Moderate growth | Small files inline | Lower for small files |
| 64 KB (ceiling) | Large growth | More inline data | Lowest for small files |

### Monitoring

```bash
# Check system disk usage
df -h /var/lib/kiseki

# Check per-store sizes (each store is a fjall database — a directory)
du -sh /var/lib/kiseki/small/objects
du -sh /var/lib/kiseki/raft
```

The Raft inline throughput guard (I-SF7) automatically reduces the
threshold to the floor if inline write rate exceeds
`KISEKI_RAFT_INLINE_MBPS` (default 10 MB/s per shard). This prevents
inline data from starving metadata-only Raft operations during write
storms.

---

## Hydrator apply batching (#231)

The composition hydrator applies each poll window of replicated
deltas in ONE atomic fjall commit followed by ONE fsync (the
`last_applied_seq` durability barrier — never removed, only
amortized). The barrier costs a constant ~5-7 ms per batch on NVMe
regardless of batch size, so bigger windows amortize it across more
deltas during backlog catch-up.

| Parameter | Default | Recommendation |
|-----------|---------|----------------|
| `KISEKI_HYDRATOR_BATCH` | 4000 (clamped to 1..20000) | Deltas per poll window = per atomic commit + fsync. Raise toward the 20 000 cap for faster deep-backlog catch-up on fast disks; lower only if single-commit latency spikes matter more than drain rate. Measured ~1.7-1.9× per-delta drain-cost reduction going 1000 → 4000 (the ~5-7 ms fjall fsync per batch is size-constant and amortizes; absolute µs/delta varies run-to-run — e.g. 23.9→12.75 and 9.99→5.84 on the same NVMe). |
| `KISEKI_HYDRATOR_POLL_MS` | 100 | Idle poll cadence. The loop drains while busy (#212), so this only bounds hydration lag when caught up. |

---

## Cache tuning (ADR-031)

### L1 cache (in-memory)

The L1 cache holds decrypted plaintext chunks in process memory.

| Parameter | Default | Recommendation |
|-----------|---------|----------------|
| `KISEKI_CACHE_L1_MAX` | 256 MiB (268435456) | Set to 10-25% of available process memory. AI training with large datasets: increase. Memory-constrained compute: decrease. |

### L2 cache (local NVMe)

The L2 cache uses local NVMe on compute nodes.

| Parameter | Default | Recommendation |
|-----------|---------|----------------|
| `KISEKI_CACHE_L2_MAX` | 50 GB (53687091200) | Set based on available NVMe capacity. Training datasets: size to fit the working set. Inference: size to fit model weights. |

### Metadata TTL

`KISEKI_CACHE_META_TTL_MS` is **specified, not read** by the shipped
client; the metadata TTL is the compiled-in default. The intended
guidance (ADR-031): increase for read-heavy workloads, decrease for
fresher data, 0 for POSIX close-to-open consistency.

### Cache mode selection

| Workload | Recommended mode | Rationale |
|----------|-----------------|-----------|
| AI training (epoch reuse) | `pinned` | Dataset is re-read every epoch. Pin to avoid refetching. |
| AI inference | `organic` | Model weights are hot, prompts rotate. LRU works well. |
| HPC checkpoint/restart | `bypass` | Checkpoints are write-heavy. Caching checkpoints wastes NVMe. |
| Climate/weather staging | `pinned` | Boundary conditions staged once, read many times. |
| Interactive analysis | `organic` | Mixed access patterns. LRU adapts. |

### Staging for training workloads

Pre-stage datasets before training begins to avoid cold-start latency:

```bash
# Slurm prolog script
kiseki-client stage --dataset /datasets/imagenet [--timeout <seconds>]
kiseki-client stage --status
```

Handing a staged L2 pool to a later process via
`KISEKI_CACHE_POOL_ID` is **specified, not built**: the variable is not
read, and each `kiseki-client mount` process opens its own new L2 pool.
Whether a mount reuses data staged by a separate `stage` invocation
was not verified for this page.

---

## Raft tuning

> **These parameters are stored, not applied.** `kiseki-storage tuning
> set KEY=VALUE` range-checks and stores the value on the addressed node
> and logs it; no subsystem consumes tuning parameters yet, and they are
> not replicated. The commands below record intent only. See
> [Configuration](../admin/configuration.md#tuning-parameters-runtime).

### Snapshot interval

```bash
kiseki-storage --endpoint http://node1:9100 tuning set raft_snapshot_interval=10000
```

- **Lower values** (1000-5000): More frequent snapshots. Faster
  catch-up for new nodes. More I/O.
- **Higher values** (50000-100000): Less snapshot overhead. Slower
  catch-up.

### Compaction rate

```bash
kiseki-storage --endpoint http://node1:9100 tuning set compaction_rate_mb_s=200
```

Higher compaction rate reduces Raft log size faster but consumes more
I/O bandwidth.

### View materialization poll interval

```bash
kiseki-storage --endpoint http://node1:9100 tuning set stream_proc_poll_ms=50
```

Lower poll interval reduces view staleness but increases CPU usage.

---

## Benchmark harness

Kiseki includes a transport benchmark for measuring raw fabric
throughput:

```bash
# Run transport benchmarks (if available)
tests/hw/run_transport_bench.sh
```

### What it measures

- **Bandwidth**: Sequential read/write throughput per transport.
- **Latency**: Round-trip latency (p50, p99, p999) per transport.
- **IOPS**: Random read/write IOPS per transport.
- **Concurrency**: Throughput scaling with connection count.

### Interpreting results

| Metric | Good (CXI) | Good (TCP) | Action if below |
|--------|-----------|------------|-----------------|
| Bandwidth | >150 Gbps | >50 Gbps | Check NIC config, MTU, NUMA pinning |
| Latency p99 | <10 us | <500 us | Check CPU frequency, interrupt coalescing |
| IOPS (4K random) | >1M | >100K | Check NVMe config, queue depth |

---

## System tuning checklist

### Kernel parameters

```bash
# Increase maximum open files
echo "fs.file-max = 1048576" >> /etc/sysctl.conf

# Increase socket buffer sizes for high-bandwidth transports
echo "net.core.rmem_max = 67108864" >> /etc/sysctl.conf
echo "net.core.wmem_max = 67108864" >> /etc/sysctl.conf
echo "net.ipv4.tcp_rmem = 4096 87380 67108864" >> /etc/sysctl.conf
echo "net.ipv4.tcp_wmem = 4096 65536 67108864" >> /etc/sysctl.conf

# Disable transparent hugepages (can cause latency spikes)
echo never > /sys/kernel/mm/transparent_hugepage/enabled
```

### NVMe tuning

```bash
# Set I/O scheduler to none (best for NVMe)
echo none > /sys/block/nvme0n1/queue/scheduler

# Increase queue depth
echo 1024 > /sys/block/nvme0n1/queue/nr_requests
```

### Process limits

```ini
# /etc/security/limits.d/kiseki.conf
kiseki  soft  nofile  1048576
kiseki  hard  nofile  1048576
kiseki  soft  memlock unlimited
kiseki  hard  memlock unlimited
```
