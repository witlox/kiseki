# Capacity Planning

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki separates metadata and data onto different storage tiers. Proper
sizing of both tiers is critical for stable operation at scale.

---

## Storage tiers

Each storage node has two distinct storage tiers:

### System disk (metadata tier)

The system partition hosts the following stores. Each is a fjall
database — a directory, not a file (ADR-022 rev-7):

- **Raft log** (`raft/`): One database per shard
  (`raft/log/shard-<uuid>/` single-node, `raft/shard-<uuid>/`
  clustered, plus `raft/cluster_control/`). Bounded by snapshot
  interval. Grows with write rate, compacted periodically.
- **Key epochs** (`keys/epochs/`): Tiny (<10 MB). One entry per
  key epoch.
- **Chunk metadata** (`chunks/meta/`): Scales linearly with file
  count. Approximately 80 bytes per file.
- **Inline content** (`small/objects/`): Variable. Controlled by
  the dynamic inline threshold (ADR-030).
- **Composition + view metadata** (`metadata/compositions/`,
  `metadata/views/`) and **tuning parameters** (`tuning/`): small
  relative to the above.

These are the paths under `KISEKI_DATA_DIR`. The ADR-049 tier resolver
may open the inline small-object, intent, composition and
chunk-metadata stores on another writable NVMe/SSD mount instead
(`<mount>/kiseki/<tier>`); the chosen paths are recorded in
`$KISEKI_DATA_DIR/kiseki-tier-paths.json`. Size **those** mounts too,
and make sure they are persistent and redundant — ADR-049 rev 7, which
would require that, is specified, not built
([escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md)).

**Requirements**:

- NVMe or SSD strongly recommended. HDD system disks trigger a boot
  warning because Raft fsync latency will be 5-10ms per commit.
- RAID-1 on 2x SSD for redundancy (the system disk is not protected
  by Kiseki's EC; it uses traditional RAID).
- Size based on expected file count and inline content.

### Data devices (data tier)

Data devices are JBOD-managed by Kiseki. They store chunk ciphertext
as extents on raw block devices (ADR-029).

**Requirements**:

- NVMe, SSD, or HDD depending on the pool's device class.
- Multiple devices per node for EC placement (I-D4: no two EC fragments
  on the same device).
- JBOD (no RAID): Kiseki manages durability via EC or replication.

---

## Metadata capacity sizing

### Per-file metadata footprint

| Component | Per file | Notes |
|-----------|----------|-------|
| Delta log entry | ~200 bytes | Raft log entry with header fields |
| Chunk metadata | ~80 bytes | Extent index entry in `chunks/meta/` |
| **Subtotal (no inline)** | **~280 bytes** | Fixed per file |
| Inline content | 0 to 64 KB | Only if file is below inline threshold |

### Capacity examples

**10 billion files, 50-node cluster, RF=3, no inline:**

| Component | Cluster total | Per node |
|-----------|--------------|----------|
| Delta log (metadata only) | ~2 TB | ~120 GB |
| Chunk metadata index | ~0.8 TB | ~48 GB |
| **Total metadata** | **~2.8 TB** | **~168 GB** |

At 168 GB per node, 256 GB NVMe system disks are tight. Larger system
disks (512 GB or 1 TB) provide comfortable headroom.

**10 billion files, 50-node cluster, RF=3, with inline (4 KB threshold):**

| Component | Cluster total | Per node |
|-----------|--------------|----------|
| Metadata (as above) | ~2.8 TB | ~168 GB |
| Inline content (10% of files < 4 KB, avg 2 KB) | ~2 TB | ~120 GB |
| **Total** | **~4.8 TB** | **~288 GB** |

This exceeds 256 GB system disks. The dynamic inline threshold
(ADR-030) prevents this by automatically reducing the threshold when
system disk usage approaches the soft limit.

### Capacity monitoring

What a node does (I-SF1, I-SF2). Check usage yourself with
`kiseki-admin metadata-capacity` and `df`:

| Usage level | Response |
|-------------|----------|
| Below `KISEKI_META_SOFT_LIMIT_PCT` (50%) | Normal operation |
| At the soft limit | Threshold at the floor (128 B) for every shard, since every node has every shard |
| Above `KISEKI_META_HARD_LIMIT_PCT` (75%) | As above, whatever else is computed, and an error in the log of the shard's leader |

Each node says in its metrics how full its system disk is, and the leaders
ask once a minute (`KISEKI_INLINE_THRESHOLD_RECOMPUTE_S`), at the port of
their own `KISEKI_METRICS_ADDR`. Set `KISEKI_METRICS_PORT` if the other nodes
use a different one, and let the nodes reach each other's: a leader warns once in its log of
each node that does not answer, and decides without it. So a node with a
full disk can say so without writing anything (I-SF2). To be alerted, watch
`kiseki_shard_inline_threshold_reason{reason="hard_limit"}`: how many shards
that this node leads are at the floor for that reason. The other reasons are
`soft_limit`, `floor` (no room for so many files), `log_rate` and `normal`.

---

## Dynamic inline threshold (ADR-030)

The inline threshold is computed per-shard as the minimum affordable
threshold across all nodes that have the shard, whether they vote or not:

```
available = min(node.small_file_budget_bytes for node in shard.members)
projected_files = shard.file_count_estimate
raw_threshold = available / max(projected_files, 1)
shard_threshold = clamp(raw_threshold, INLINE_FLOOR, INLINE_CEILING)
```

An object goes by the threshold of the shard that its name is in. Where there
are pools, it goes into the log only if the pool's own threshold allows it as
well.

The budget of a node is what is still free below its soft limit. The result
is rounded down to a power of two.

Where:

| Parameter | Value |
|-----------|-------|
| `INLINE_FLOOR` | 128 bytes (hard lower bound) |
| `INLINE_CEILING` | 64 KB (system-wide maximum) |
| `KISEKI_META_SOFT_LIMIT_PCT` | 50% (default) |
| `KISEKI_META_HARD_LIMIT_PCT` | 75% (default) |

### Threshold behavior

- **Decrease**: Automatic and safe. New files use the chunk path.
  Existing inline data is not retroactively migrated (I-L9).
- **Increase**: Automatic too, when there is room again. Small files that
  went to chunks in the meantime stay there.
- **Emergency**: If any member is over its hard limit, the leader
  commits the floor via Raft (a majority; the full-disk
  node's vote is not required).

### Raft throughput guard (I-SF7)

The effective inline threshold is further clamped by a per-shard Raft
log throughput budget (`KISEKI_RAFT_INLINE_MBPS`, default 10 MB/s).
If the shard's log took in more than that of small files, on average over the
last 10 seconds, the threshold drops to the floor for 11 seconds. If the rate
is over the limit again soon after that, it stays there twice as long, up to
10 minutes. This prevents
inline data from starving metadata-only Raft operations during write
storms.

---

## Pool capacity thresholds

Data-tier capacity is managed per pool. Thresholds vary by device class
to account for SSD/NVMe GC pressure at high fill levels (ADR-024). This
table is the specification (I-C5); what the write path was checked to
enforce is narrower — a write is rejected with `PoolFull` when the pool
has fewer free bytes than the write (see
[Cluster Management](../admin/cluster-management.md#pool-capacity-thresholds)).
"Background rebalance" is not built, and none of the states below stops a
write before the pool is full.

| State | NVMe/SSD | HDD | Behavior |
|-------|----------|-----|----------|
| Healthy | 0-75% | 0-85% | Normal client and internal writes, background rebalance |
| Warning | 75-85% | 85-92% | Log warning, emit telemetry; client and internal writes accepted |
| Critical | 85-92% | 92-97% | Reject new client placements (`accepts_client_placements = false`), advisory backpressure; internal slab compaction and EC repair writes still accepted (`accepts_internal_writes = true`, ADR-048) |
| ReadOnly | 92-97% | 97-99% | Reject both client and internal writes; in-flight operations drain only |
| Full | 97-100% | 99-100% | ENOSPC to clients |

### Why NVMe/SSD thresholds are lower

NVMe and SSD devices experience write amplification from garbage
collection at high fill levels. Above ~80% fill, GC pressure increases
sharply, causing:

- Increased write latency (10-100x during GC storms).
- Reduced effective write bandwidth.
- Accelerated wear.

Enterprise storage arrays (VAST, Pure) operate at 95%+ because they
have global wear leveling across all flash in the system. JBOD devices
do not have this capability, so Kiseki's thresholds are more
conservative.

---

## Growth estimation

### File count growth

`kiseki_shard_delta_count` is registered but never set, so it cannot
be used to track delta (file) accumulation. Track the metadata tier
directly instead:

```bash
kiseki-admin metadata-capacity            # per-node metadata devices + cluster_max_files estimate
du -sh /var/lib/kiseki/raft /var/lib/kiseki/chunks/meta /var/lib/kiseki/small/objects
```

Use the growth rate of those sizes to project when the metadata tier
will reach capacity. The `cluster_max_files` estimate sums across nodes
with no replication divisor, so under RF=N it overstates capacity
roughly N× (reported in §2 of
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md),
not re-verified here).

### Data volume growth

Monitor the populated device and tier metrics (`kiseki_pool_capacity_*`
is registered but exports no series):

```bash
curl -s http://node1:9090/metrics | grep -E \
  'kiseki_storage_device_(used|total)_bytes|kiseki_storage_tier_.*_bytes|kiseki_pool_device_capacity_bytes'
kiseki-admin capacity
```

### Projection formula

```
days_until_full = (capacity_total - capacity_used) / daily_write_rate
```

For metadata:

```
metadata_per_file = 280 bytes (no inline) or 280 + avg_inline_size (with inline)
days_until_full = (system_disk_capacity * soft_limit_pct - current_used) /
                  (new_files_per_day * metadata_per_file * replication_factor)
```

---

## Sizing recommendations

### Deployment requirements

Each figure is marked with its basis: **measured**, **derived** (from a
spec or ADR rule) or **design assumption**. None has been validated on a
production-scale cluster.

**Network**

| Item | Figure | Basis |
|---|---|---|
| Data fabric, minimum | 25 GbE per storage node | measured: the smallest NIC the GCP perf runs used (2 × 25 Gb per storage node saturated near 10 GB/s across clients) |
| Data fabric, recommended | 100 GbE or faster, with RDMA (CXI, InfiniBand, RoCE) where available | design assumption: ADR-026 sizes Raft overhead against a 200 Gbps Slingshot fabric |
| Management network | optional, recommended | ADR-026; the owner's D38a decision. Today every gRPC service shares the data listener; the plane split is D38b |

**Cluster size by durability scheme**

Erasure coding places each fragment on a distinct node (ADR-005). A drain
may not leave any shard below its replica or fragment count (I-N4), so
taking one node out for maintenance needs one node beyond the scheme's
width.

| Durability scheme | Minimum nodes | Minimum to drain one node | Storage overhead | Basis |
|---|---|---|---|---|
| Replication-3 | 3 | 4 | 3× | Raft majority; I-N3, I-N4 |
| EC 4+2 | **6** | **7** | 1.5× | derived: ADR-005, I-N4 |
| EC 8+3 | **11** | **12** | 1.375× | derived: ADR-005, I-N4 |

- **Production minimum:** 7 nodes for EC 4+2, or 12 for EC 8+3.
- **Production target:** 10–100+ nodes (see `durability.md`).

**Where adding nodes stops adding write throughput.** A namespace starts
with `max(min(3 × nodes, shard_cap), 3)` shards, with `shard_cap`
defaulting to 64 (`kiseki-control/src/shard_topology.rs`).
- Write throughput scales with shard count, so **from about 22 nodes one
  namespace's default write throughput stops growing.**
- This is per namespace: a cluster with several namespaces keeps scaling.
- It moves with `shard_cap`: a cap of 128 plateaus near 43 nodes.
- It is a tuning point, not a sizing rule.
- It describes the specified three-replica design. The built system
  places every shard on every node, so its write throughput does not
  grow with node count at all yet. See
  `specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`.

### Small deployment (development/testing)

| Component | Recommendation |
|-----------|---------------|
| Nodes | 3 (minimum for Raft; Replication-3 only) |
| System disk | 256 GB NVMe each (RAID-1 on 2x SSD) |
| Data devices | 2x 1 TB NVMe per node |
| Key manager | In-process on every storage node (the only shipped option) |
| File count | Up to 100 million |

### Medium deployment (departmental HPC)

| Component | Recommendation |
|-----------|---------------|
| Nodes | 7-10 (7 is the EC 4+2 minimum that can still drain a node) |
| System disk | 512 GB NVMe each (RAID-1) |
| Data devices | 4-8 NVMe per node (2-8 TB each) |
| Key manager | 3 dedicated nodes (specified, not built — in-process today) |
| File count | Up to 1 billion |

### Large deployment (institutional HPC/AI)

| Component | Recommendation |
|-----------|---------------|
| Nodes | 50-200 |
| System disk | 1 TB NVMe each (RAID-1) |
| Data devices | 8-24 devices per node, mixed tiers (NVMe + SSD + HDD) |
| Key manager | 5 dedicated nodes (specified, not built — in-process today) |
| File count | Up to 10 billion |
| Total capacity | 100 PB+ |

### Rules of thumb

- **System disk**: Size at 2x the expected metadata footprint for
  comfortable headroom. Include inline content estimates.
- **Data devices**: At least `ec_data_chunks + ec_parity_chunks`
  devices per pool (for EC placement across distinct devices, I-D4).
- **Network**: at least 25 GbE on the data fabric, 100 GbE or faster
  recommended. Use CXI or InfiniBand where storage bandwidth is critical;
  TCP is acceptable for cold-tier pools. See "Deployment requirements"
  above.
- **Memory**: At least 64 GB per storage node for Raft state, chunk
  metadata caching, and stream processor buffers.

---

## Capacity alerts

### Configuring alerts

Use Prometheus alerting rules (see
[Monitoring](../admin/monitoring.md)) to detect capacity issues before
they become critical:

```yaml
- alert: KisekiSystemDiskWarning
  expr: >
    node_filesystem_avail_bytes{mountpoint="/var/lib/kiseki"} /
    node_filesystem_size_bytes{mountpoint="/var/lib/kiseki"} < 0.50
  for: 10m
  labels:
    severity: warning
  annotations:
    summary: "System disk above 50% on {{ $labels.instance }}"

- alert: KisekiSystemDiskCritical
  expr: >
    node_filesystem_avail_bytes{mountpoint="/var/lib/kiseki"} /
    node_filesystem_size_bytes{mountpoint="/var/lib/kiseki"} < 0.25
  for: 5m
  labels:
    severity: critical
  annotations:
    summary: "System disk above 75% on {{ $labels.instance }}"
```

### When to add capacity

- **System disk above 50% (soft limit)**: Plan for capacity expansion.
  Small files are no longer stored inline by any shard: every node keeps those of all shards.
- **System disk above 75% (hard limit)**: Urgent. Small files are not what
  fills it. Add nodes or upgrade system disks.
- **Pool above Warning threshold**: Monitor growth. Plan for device
  additions.
- **Pool above Critical threshold**: Writes go on until it is full, and are
  refused then. Add devices or nodes immediately, or delete data.
