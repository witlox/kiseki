# Capacity planning — metadata + small-tier budget

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

> Sizing reference for production deployments. Derived from
> ADR-024 (2026-05-31 amendment) + ADR-030 + ADR-048.

This is the planning artifact for "how much fast NVMe does each node
need for the metadata + small-tier role". **The numbers are derived from
specs, not measured live** — use them as planning input, not as a perf
guarantee. Re-read 2026-12-13: the derivations are internally consistent
and correctly flagged as derived, and the admin commands in "Reading the
metric" were corrected. Re-read 2026-12-15: the derivations rest on a
replication assumption the shipped code does not meet — see the banner.

> ## ⚠ The tables below assume RF = 3 voter placement, which is not built (2026-12-15)
>
> Every `cluster_max_files` table on this page divides by RF = 3 and
> multiplies by node count. That is the placement I-N3 specifies, and it
> **is not what ships.** As shipped, every node is a voter in every shard
> (RF = N): `crates/kiseki-log/src/raft_shard_store.rs:1062`
> (`cluster_size = self.peers.len()`) and `raft/openraft_store.rs:333-337`
> (every peer becomes a member). Deltas, compositions and inline payloads
> all live in shard Raft groups, so **every node holds roughly every
> file's metadata**, and metadata capacity does not grow with node count.
> See
> [`specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md);
> whether RF = N is deliberate is an open architect question.
>
> **Shipped bound (RF = N), derived, not measured:**
>
> ```
> cluster_max_files ≈ min over nodes(per_node_metadata_budget) / per_file_footprint
> ```
>
> independent of N. With the code's footprint constant
> (`PER_FILE_METADATA_FOOTPRINT_BYTES = 512`,
> `crates/kiseki-common/src/metadata.rs:38`): 375 GB → **~730 M files**
> (not the 12.5 B the RF = 3 table gives at N = 50); with 8 KB average
> inline payloads (~8.5 KB per file) 375 GB → **~44 M files**. The
> production inline-threshold path already takes the minimum over voters
> (`crates/kiseki-server/src/runtime.rs:1635-1646`).
>
> The admin estimate (`kiseki-admin metadata-capacity`,
> `crates/kiseki-server/src/web/admin_extra.rs:1731`) **sums** soft limits
> across nodes with no replication divisor, so under RF = N it overstates
> by N×. That defect is recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) §2.

## Per-file metadata footprint

| component | per file | source |
|---|---:|---|
| Delta log header (chunk-path) | ~200 B | ADR-030 §1 |
| Chunk metadata record | ~80 B | ADR-024 §"data model changes" |
| **Subtotal (no inline content)** | **~280 B** | sum |
| fjall LSM overhead | ~100-200 B | empirical, post-ADR-022 rev-2 |
| **Planning footprint** | **~500 B per file** | rounded for safety |

This is **per file, regardless of file size**. A 10 KB file pays the
same metadata overhead as a 1 GB file.

## Cluster_max_files (no inline) — RF = 3 design target, not shipped

`cluster_max_files = (per_node_metadata_budget × node_count) / RF / 500B`
(as shipped, RF = N: see the banner — the bound does not scale with N)

| metadata NVMe per node | N=10 nodes (RF=3) | N=25 (RF=3) | N=50 (RF=3) | N=100 (RF=3) |
|---:|---:|---:|---:|---:|
| 50 GB | 333 M | 833 M | 1.7 B | 3.3 B |
| 100 GB | 667 M | 1.7 B | 3.3 B | 6.7 B |
| 200 GB | 1.3 B | 3.3 B | 6.7 B | 13.3 B |
| 375 GB (1× c3-lssd) | 2.5 B | 6.3 B | 12.5 B | 25 B |
| 750 GB (2× c3-lssd) | 5 B | 12.5 B | 25 B | 50 B |
| 1.5 TB (4× c3-lssd) | 10 B | 25 B | 50 B | 100 B |

**Practical lower bound** (RF = 3 placement): 1 c3-standard-22-lssd
local SSD (375 GB) dedicated to metadata supports ~12.5 B files on a
50-node cluster. **As shipped (RF = N) the same device supports ~730 M
files at any node count** — see the banner.

## Cluster_max_files (with inline content) — RF = 3 design target, not shipped

When inline content is also stored on the metadata NVMe (the small-tier
mode), per-file footprint grows by the inline payload size:

`per_file_with_inline = 500 B (metadata) + avg_inline_payload_size`

For 16 KB inline threshold and average inlined payload of 8 KB:
`per_file = 8 KB + 500 B ≈ 8.5 KB`

| metadata NVMe per node | N=50 nodes (RF=3), 16 KB threshold — shipped RF = N bound is ~1/17 of each cell |
|---:|---:|
| 50 GB | ~100 M files (per-file = 8.5 KB) |
| 100 GB | ~200 M files |
| 200 GB | ~400 M files |
| 375 GB | ~735 M files |
| 750 GB | ~1.5 B files |
| 1.5 TB | ~3 B files |

**Inline budget shrinks the file count by ~17×** (vs. 500 B per file
without inline) when inline payloads average 8 KB. If the workload is
dominated by sub-1 KB metadata-like files (xattrs, symlinks, small
JSON), the inline budget impact is minimal.

## Sizing recommendations by workload

### Small-cluster IOPS (≤1 B files)

- 1× NVMe per node (any size ≥100 GB) in metadata role
- inline_threshold = 16 KB (default)
- Replication ceiling = 4 MB (medium tier on R-3)
- Cold tier EC-4+2 for objects > 4 MB

### Large-scale object store (10-100 B files)

- 1× NVMe per node, ≥500 GB
- inline_threshold = 4 KB (smaller, metadata-only)
- Replication ceiling = 1 MB (most objects in medium tier on R-3)
- Cold tier EC-4+2 with slab-EC compactor (ADR-048) enabled
- Slab byte budget = 64 MB (default)
- Steady-state storage overhead: ~1.5× via slab compaction

### Bulk/archival (≤1 B files, mostly large)

- 1× NVMe per node, ≥250 GB (lighter metadata footprint)
- inline_threshold = 4 KB (rare, mostly chunk-tier)
- Replication ceiling = 256 KB (most writes go straight to EC)
- Cold tier EC-8+3 for higher storage efficiency on large objects

### Mixed cluster (heterogeneous nodes)

- Each node carves whatever NVMe it has into metadata role
- ~~The cluster's effective `cluster_max_files` = sum across nodes~~ —
  only under RF = 3 placement (and then divided by 3). **As shipped
  (RF = N) it is bounded by the smallest node's budget**, because every
  node holds every shard; see the banner at the top.
- ADR-045's tier-affinity routes hot-tier workloads to NVMe-heavy
  nodes; cold-tier to bulk-storage nodes

## Boot-disk fallback (emergency mode)

If no NVMe is assigned to the metadata role at boot, the runtime falls
back to `KISEKI_DATA_DIR` on the system disk (per the warning emitted
by ADR-030 amendment).

**Limits — corrected 2026-12-15 against the code.** The thresholds are
percentages of the metadata device (here, the system partition), set by
`KISEKI_META_SOFT_LIMIT_PCT` (default **50**) and
`KISEKI_META_HARD_LIMIT_PCT` (default **75**)
(`crates/kiseki-server/src/config.rs:302-311`). The earlier "70 % of
total bytes / 50 % metadata" pair does not match either default.

What happens at the hard limit is **not** "stops accepting inline
writes": when local usage reaches the hard limit, the shard leader forces
the inline threshold down to the shard's configured inline floor
(`force_floor`, `crates/kiseki-server/src/runtime.rs:1634`, `:1692-1697`;
ADR-030 gives the floor default as 128 B). Payloads above the floor then
go to the chunk path. Whether an ERROR-level cluster warning is also
emitted was not re-checked.

For a 256 GB c3 boot disk, ~80 GB of inline + metadata budget at
~8.5 KB per file is ~9.4 M files. Under shipped RF = N that is the
**cluster-wide** bound regardless of node count (every node holds every
file); the earlier label "cluster-wide at RF=3 on 50 nodes" does not
follow from the arithmetic.

The fallback is for "running a perf benchmark on a non-production
cluster" or "single-node dev mode". Production runs MUST have a
dedicated metadata NVMe and see no fallback warning.

### The warning about a shared disk

Metadata and small files belong on a disk of their own. If one of them is on the same disk as the
root directory or `KISEKI_DATA_DIR`, the node starts all the same, in every profile, and says so as
long as it lasts:

- at every start in the log, as a warning that begins with `!!! SHARED DISK !!!`;
- in `kiseki-admin status` and on the admin page, with the node and what is shared;
- in the gauge `kiseki_node_shared_disk{store="…"}`, which is 1 for `small_object`, `intent_store`,
  `composition_meta` or `chunk_meta` if it is on that disk.

The node compares disks and not paths: two partitions, or volumes on one disk, count as shared. A
filesystem over several disks (btrfs) is known by the first one only, and where the kernel does not
name a disk, as in some containers, only stores on the same filesystem are found. Disks that a
hypervisor or a storage network makes out of one are not seen as one.

To end it, give the node another mount, name it in `KISEKI_DEVICE_TAGS` if the placement policy
does not find it by itself, and move what is there (`docs/operations/adr-049-migration-runbook.md`).

## Reading the metric

> ⚠️ **Command names corrected 2026-12-13 against
> `crates/kiseki-server/src/bin/kiseki_admin.rs`.** The sample session
> that stood here invoked `kiseki-admin status` and
> `kiseki-admin pool add-device`; **neither surfaces these numbers and
> the second is not a subcommand.** `status` renders exactly six fields
> — Nodes / Raft / Requests / Written / Read / Connections
> (`format_cluster_status`, `:448-479`). The sample output below was
> illustrative, not a transcript; it is marked as such rather than
> deleted, because the *fields* it names do exist server-side
> (`cluster_max_files_estimate` at
> `crates/kiseki-server/src/web/admin_extra.rs:1731,1740`).

**The commands that exist** (`kiseki-admin help`, `:888-935`):

```bash
kiseki-admin metadata-capacity   # alias: meta-capacity
                                 # → GET /admin/storage/cluster-capacity
                                 #   metadata-role device capacity +
                                 #   cluster_max_files (ADR-030)
kiseki-admin capacity            # alias: df — storage capacity, usage, dedup
kiseki-admin device list [--pool N]
kiseki-admin device add <id> --pool N [--capacity S] [--class C]
```

**Illustrative shape of the capacity view** (not a captured transcript —
run `kiseki-admin metadata-capacity --json` for the real field names):

```
  nodes: 6
  metadata_pool: nvme-meta  (assigned: 6/6 nodes, 1.5 TB each)
  cluster_max_files_estimate: 50 B
  cluster_used_files: 2.4 B (4.8%)

Per-node metadata budget:
  node-1: total=1.5 TB used=120 GB (8%)  inline_threshold=16 KB
  node-2: total=1.5 TB used=125 GB (8.3%) inline_threshold=16 KB
```

For nodes without a metadata-role device, the boot-disk fallback warning
(ADR-030) directs the operator to dedicate fast storage with
`kiseki-admin device add <device-id> --pool <metadata-pool>` — **not**
`pool add-device`, which does not exist.

## References

- ADR-024 (2026-05-31 amendment): three-tier durability by size band
- ADR-030 (2026-05-31 amendment): admin-driven metadata role, 16 KB
  default inline threshold
- ADR-048: slab-EC compactor (steady-state storage overhead)
- Escalation 2026-05-31: motivating perf measurement + plan
