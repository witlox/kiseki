# ADR-030: Dynamic Small-File Placement and Metadata Capacity Management

**Status**: Accepted
**Note (Phase 23e):** the `.redb` file names in §2 are the storage layout of
ADR-022 rev-1. ADR-022 rev-5 and rev-7 moved these stores to fjall and removed
redb. The placement decision (a metadata tier and a capacity-managed
small-object tier on system NVMe) does not depend on the engine.
**Date**: 2026-04-22
**Deciders**: Architect + domain expert
**Adversarial review**: 2026-04-22 (6 findings: 1C 2H 2M 1L, all resolved)
**Context**: ADR-024 (device management), ADR-029 (raw block allocator),
I-L9 (inline threshold), I-C5 (capacity thresholds), I-C8 (bitmap ground truth)

## Problem

At scale (10B+ files, 100PB+), the metadata tier (redb on system NVMe)
becomes a sizing bottleneck. The per-file metadata footprint (~280 bytes)
is unavoidable, but small-file content inlined into deltas causes the
metadata tier to scale with *data volume*, not just file count.

Current state:
- `inline_threshold_bytes` is specified (I-L9) but not implemented
- No dynamic adjustment mechanism exists
- No awareness of system disk capacity or media type
- No workload-driven shard placement across heterogeneous nodes

### Capacity example

10B files, 100PB total, 50-node cluster, RF=3, 256GB NVMe root disks:

| Component | Per file | Cluster total | Per node |
|-----------|---------|--------------|----------|
| Delta log (no inline) | ~200 B | ~2 TB | ~120 GB |
| Chunk metadata | ~80 B | ~0.8 TB | ~48 GB |
| **Subtotal (metadata only)** | **~280 B** | **~2.8 TB** | **~168 GB** |
| Small-file content (if inlined) | variable | 3-200 TB | **blows budget** |

Metadata alone consumes 168 GB/node at 50 nodes. Adding inline content
makes 256 GB root disks insufficient.

## Decision

### 1. System disk auto-detection and budget calculation

At server boot, detect each catalog-resolved mount's capacity and
media type. Compute a per-mount budget with configurable soft and
hard limits.

```
mount_path → statvfs() → total_bytes, fs_type
/sys/block/{dev}/queue/rotational → 0 = SSD/NVMe, 1 = HDD
/sys/block/{dev}/device/model → device identification
```

**Note (ADR-049 §D8.2 — LVM-aggregated mounts):** when the mount
is an LVM logical volume, `statvfs()` reports the *aggregated LV
size* across all PVs in the VG. An operator extending the VG
(`vgextend + lvextend + resize2fs`) grows the reported total
without any kiseki involvement; the budget recompute picks up the
new total on the next `InventoryReporter` tick (60 s default).
Media-type detection reads the *slowest* PV's rotational flag —
mixed-media VGs report the conservative class, so operators
should keep one media class per VG (NVMe-only on `kiseki_small`
/ `kiseki_meta`; never mix NVMe + HDD in a single fast-tier VG).

**Defaults** (configurable via env or config file):

| Parameter | Default | Description |
|-----------|---------|-------------|
| `KISEKI_META_SOFT_LIMIT_PCT` | 50% | Normal operating ceiling |
| `KISEKI_META_HARD_LIMIT_PCT` | 75% | Absolute maximum, triggers emergency |
| `KISEKI_META_INLINE_FLOOR` | 128 B | Hard lower bound for inline (metadata-like payloads only) |

**Warning**: If the system disk is rotational (HDD), emit a persistent
warning at boot and in health reports:

```
WARNING: system disk is rotational (HDD). Raft fsync latency will
be 5-10ms per commit. Production deployments require NVMe or SSD
for the metadata partition. See ADR-030.
```

**Reported to cluster** (via gRPC health reports, not Raft — see
SF-ADV-4 resolution):

```rust
struct NodeMetadataCapacity {
    total_bytes: u64,
    used_bytes: u64,
    soft_limit_bytes: u64,
    hard_limit_bytes: u64,
    media_type: MediaType,  // Nvme, Ssd, Hdd
    small_file_budget_bytes: u64,  // derived: soft_limit - reserved - metadata
}
```

### 2. Two-tier redb layout on system disk

Separate metadata (Raft log, chunk index) from small-file content:

```
KISEKI_DATA_DIR/
├── raft/log.redb            ← Raft log entries (bounded by snapshot policy)
├── keys/epochs.redb         ← Key epoch metadata (tiny, <10 MB)
├── chunks/meta.redb         ← Chunk extent index (scales with file count)
└── small/objects.redb       ← Small-file encrypted content (capacity-managed)
```

The first three are **structural metadata** — required regardless of
inline threshold. The fourth (`small/objects.redb`) is **data-tier
extension** — its size is controlled by the inline threshold.

This separation enables:
- Independent monitoring of each tier's growth
- Emergency response: disable inline (threshold → floor) without
  touching structural metadata
- Backup/restore of structural metadata without bulk data

**GC contract** (SF-ADV-6): When `truncate_log` or `compact_shard`
removes a delta that references an inline object, the corresponding
`small/objects.redb` entry is also deleted. The GC path must cover
both stores — orphan entries in `small/objects.redb` are a capacity
leak. (Amended 2026-12-30: for an object's bytes see "when a small object's bytes leave".)
The `chunk_id` key is shared between `small/objects.redb` and
the block device extent mapping, so deletion is keyed identically.

### 3. Per-shard dynamic inline threshold

The inline threshold determines whether a file's encrypted content is
stored in `small/objects.redb` (metadata tier) or as a chunk extent on
a raw block device (data tier).

**Threshold is per-shard**, not per-node, because all Raft replicas of
a shard must agree on whether content is inline or chunked (state
machine determinism).

**Computation**: The shard leader computes the threshold from the
minimum small-file budget across all nodes hosting that shard:

```
available = min(node.small_file_budget_bytes for node in shard.members)
projected_files = shard.file_count_estimate (from delta count heuristic)
raw_threshold = available / max(projected_files, 1)
shard_threshold = clamp(raw_threshold, INLINE_FLOOR, INLINE_CEILING)
```

Where `INLINE_CEILING` is a system-wide maximum (e.g., 64 KB) to
prevent pathological cases.

**Raft log throughput guard** (SF-ADV-1): The threshold is further
clamped by a per-shard Raft log throughput budget
(`KISEKI_RAFT_INLINE_MBPS`, default 10 MB/s). If the shard's inline
write rate (measured over a sliding 10-second window) would exceed
this budget at the current threshold, the effective threshold is
temporarily reduced to floor until the rate drops. This prevents
inline data from starving metadata-only Raft operations (large-file
chunk_ref deltas, maintenance commands, watermark advances) during
write storms.

```
effective_threshold = if shard.inline_write_rate_mbps > RAFT_INLINE_MBPS:
    INLINE_FLOOR
else:
    shard_threshold
```

**Threshold adjustment rules** (I-L9 compatibility):

- Threshold can **decrease** dynamically (safe — new files use chunks)
- Threshold changes are **prospective only** — existing inline data is
  not retroactively migrated
- *(Superseded 2026-12-29, see the amendment: it rises by itself.)* Threshold **increase** requires cluster admin decision and may trigger
  background migration of small chunked files back to inline (optional,
  maintenance-mode operation)
- Threshold is stored in `ShardConfig` and replicated via Raft

**Read latency note** (SF-ADV-3): After a threshold decrease, existing
inline files remain in `small/objects.redb` (fast, NVMe reads) while
new files of the same size go to block device extents (potentially
slower, especially on HDD). This bimodal latency for same-sized files
is expected behavior. Administrators can normalize it via the
maintenance-mode migration path (move old inline content to chunks),
but this is optional and not automatic.

**Emergency override** (SF-ADV-4): Capacity alerts use **out-of-band
gRPC health reports**, not Raft. Each node periodically reports its
`NodeMetadataCapacity` to the shard leader (or control plane) via the
data-path gRPC channel. If any member reports hard-limit breach, the
leader commits a threshold reduction via Raft. This works because:
- The full-disk node doesn't need to write Raft entries for the signal
- The leader commits the threshold change with 2/3 majority (the
  full-disk node's vote is not required)
- The full-disk node receives the committed threshold change via Raft
  replication (read-only, no disk write needed until next apply)

### 4. Small-file data path

**Inline content flows through Raft** (SF-ADV-2): Inline content is
carried as payload in the Raft log entry (`LogCommand::AppendDelta`
with `payload` field). The state machine's `apply()` method offloads
the payload to `small/objects.redb` on apply, keyed by `chunk_id`.
The in-memory state machine retains only the delta header (no payload).

This ensures:
- **Snapshot correctness**: `build_snapshot()` reads inline content
  from `small/objects.redb`, includes it in the serialized snapshot.
  `install_snapshot()` writes it back. Learners and restarted nodes
  receive all inline content via snapshot transfer.
- **State machine determinism**: all replicas apply the same log
  entries and write to their local `small/objects.redb` identically.
- **Memory efficiency**: inline payloads are not held in memory after
  apply — only the redb reference remains.

Below threshold (inline path):
```
client write → gateway encrypt → delta with payload →
  Raft client_write (payload in log entry) →
  replicated to voters →
  state machine apply() → offload payload to small/objects.redb →
  in-memory state: header only (no payload)
```

Above threshold (chunk path, unchanged):
```
client write → gateway encrypt → chunk alloc on DeviceBackend →
  extent write (O_DIRECT) → delta with chunk_ref (no payload) →
  Raft client_write → replicated (metadata only)
```

**Read path**: `ChunkOps::get()` checks `small/objects.redb` first
(keyed by chunk_id). If not found, reads from block device extent.
This is transparent to callers.

### 5. Workload-driven shard placement (heterogeneous clusters)

When the cluster has mixed node types (HDD + SSD), the control plane
can migrate shards to better-suited nodes using Raft membership changes.

**Placement levers** (ordered by preference, topology-dependent):

| Lever | When to use | Mechanism |
|-------|------------|-----------|
| Lower inline threshold | Always available | ShardConfig update via Raft |
| Split shard | Shard exceeds I-L6 ceiling | Standard shard split |
| Migrate to larger-NVMe node | Heterogeneous cluster, metadata pressure | Raft add_learner → promote → demote |
| Migrate to SSD node | Heterogeneous, small-file-heavy shard | Raft add_learner → promote → demote |

**Decision tree** (control plane policy):

```
IF shard.metadata_pressure > soft_limit:
  IF can_lower_threshold(shard):
    lower_threshold(shard)               # cheapest, always try first
  ELSE IF shard.exceeds_split_ceiling:
    split_shard(shard)                   # distributes load
  ELSE IF cluster.has_better_node(shard):
    migrate_shard(shard, better_node)    # needs heterogeneous cluster
  ELSE:
    alert("metadata tier at capacity, no placement options available")
```

In a homogeneous cluster, only the first two levers exist. The policy
prunes itself based on what's available.

**Shard migration via Raft**:

Migration is not a special operation — it's a Raft membership change:

1. `raft.add_learner(target_node)` — target receives log/snapshot
2. Wait for learner to catch up (snapshot transfer, then log replay)
3. `raft.change_membership(new_voter_set)` — promote target, demote source
4. Old node removed from voter set, its data eventually GC'd

Properties:
- **Zero downtime**: reads/writes continue during migration
- **Zero data loss**: old node stays in membership until new node is caught up
- **Reversible**: if migration fails, learner is removed, no state change

### 6. Placement change rate limiting

Placement changes (shard migration, learner add/remove) consume
snapshot transfer bandwidth. In HPC environments, workload profiles
shift at job boundaries (hours to days), not continuously.

**Exponential backoff per shard**:

| Observation window | After N-th change |
|--------------------|-------------------|
| 2 hours | 1st (initial observation, minimum floor) |
| 2 hours | 2nd (backoff resets never go below 2h) |
| 4 hours | 3rd |
| 8 hours | 4th |
| ... | doubles each time |
| 24 hours | cap (maximum interval) |

**Reset** (SF-ADV-5): The backoff resets to the **minimum floor of
2 hours**, not to a shorter interval. Even when the shard's workload
profile changes significantly (e.g., small-file ratio crosses a
threshold boundary), the shard cannot be migrated more than once per
2 hours. This prevents oscillating workloads from causing continuous
snapshot transfers. The 2-hour floor is chosen because:
- HPC job boundaries are typically hours apart
- A snapshot transfer of a large shard takes minutes, and the target
  node needs time to stabilize before being evaluated again
- The floor applies per-shard, so different shards can migrate
  concurrently within the cluster-wide rate limit

**Per-cluster rate limit**: at most `max(1, num_nodes / 10)` concurrent
shard migrations cluster-wide, to bound snapshot transfer bandwidth.

### 7. SSD nodes as read accelerators (Raft learners)

For read-heavy small-file workloads, SSD nodes can serve as non-voting
Raft learners:

- Learners receive the full Raft log (including small-file content)
- Learners do NOT participate in elections or commit quorum
- Learners serve read requests (state machine is up-to-date)
- Add/remove learners without disturbing the voter set

Use case: a shard has RF=3 on HDD voters (for capacity) plus 1-2 SSD
learners (for read IOPS). The SSD learners handle small-file reads,
HDD voters handle bulk writes.

**Correction after suboptimal placement**: Initial shard placement
does not need to be optimal. The control plane observes shard metrics
(small-file ratio, read IOPS, p99 latency) and corrects placement
via Raft membership changes. Adding an SSD learner, promoting it to
voter, and demoting an HDD voter is a zero-downtime, zero-data-loss
operation. The cost is one snapshot transfer per migrated shard —
bounded by the rate limiting in §6.

**Promotion path**: if workload shifts permanently, a learner can be
promoted to voter (and an HDD voter demoted) via standard membership
change.

## Consequences

### Positive

- Metadata tier sizing becomes self-managing
- Small files handled efficiently without manual tuning
- Mixed HDD/SSD clusters used optimally
- Placement corrections have zero downtime and zero data loss
- I-L9 compatibility preserved (prospective-only threshold changes)
- Snapshot transfer includes inline content (SF-ADV-2 resolved)

### Negative

- Per-shard threshold adds complexity to `ShardConfig`
- `ChunkOps::get()` now checks two stores (redb + block device)
- Snapshot transfer is the bottleneck for migration speed
- Threshold computation requires cluster-wide metadata aggregation
- Inline writes under high load may be temporarily demoted to chunk
  path (throughput guard), causing brief latency increase for small
  files

### Neutral

- Threshold floor (128 B) means truly tiny files are always inline
- Homogeneous clusters get simpler behavior (fewer levers)
- Migration mechanism is just Raft membership changes — no new protocol
- Bimodal read latency after threshold decrease is expected (SF-ADV-3)

## Adversarial findings (resolved)

| ID | Severity | Finding | Resolution |
|----|----------|---------|------------|
| SF-ADV-1 | High | Raft log throughput saturation from inline writes | Per-shard throughput budget (§3), temporarily lowers threshold to floor under load |
| SF-ADV-2 | Critical | Inline content missing from Raft snapshots | Inline content flows through Raft log; state machine offloads to redb on apply; snapshot reads from redb (§4) |
| SF-ADV-3 | Medium | Bimodal read latency after threshold decrease | Documented as expected; optional admin migration path to normalize (§3) |
| SF-ADV-4 | High | Emergency override fails if full-disk node can't write Raft entries | Capacity reporting via out-of-band gRPC, not Raft; leader commits with 2/3 majority (§3) |
| SF-ADV-5 | Low | Backoff reset allows frequent migrations from oscillating workloads | Minimum 2-hour floor that never resets below (§6) |
| SF-ADV-6 | Medium | No GC path for small/objects.redb | GC contract: truncate_log and compact_shard delete corresponding redb entries (§2) |

## Invariant impact

| Invariant | Impact |
|-----------|--------|
| I-L9 | Extended: threshold is now per-shard and dynamic, but still prospective-only. Increase requires admin action. |
| I-C5 | Unchanged: capacity thresholds on data devices unaffected. |
| I-C8 | Unchanged: bitmap remains ground truth for block device allocations. |
| I-K3 | Unchanged: inline content is still encrypted with system DEK, wrapped with tenant KEK. |

## New invariants

| ID | Invariant |
|----|-----------|
| I-SF1 | The inline threshold for a shard is the minimum affordable threshold across all nodes that host the shard (amended 2027-01-01, G72). Threshold stored in ShardConfig, replicated via Raft. |
| I-SF2 | System disk metadata usage must not exceed `hard_limit_pct` of system partition capacity. Exceeding soft limit triggers threshold reduction; exceeding hard limit forces threshold to floor and emits alert. Alert uses out-of-band gRPC, not Raft. |
| I-SF3 | Shard migration via Raft membership change must not proceed until the target node has fully caught up (learner state matches leader's committed index). |
| I-SF4 | Placement change rate per shard follows exponential backoff (2h floor, 24h cap). Backoff resets never go below 2h floor. Cluster-wide concurrent migrations bounded by `max(1, num_nodes / 10)`. |
| I-SF5 | Inline content is carried in Raft log entries and offloaded to `small/objects.redb` on state machine apply. Snapshots include inline content read from redb. No inline content is held in the in-memory state machine after apply. (Amended 2026-12-24: a snapshot does not carry the bytes of small objects stored by chunk id; the receiver fetches them from the other members, see `specs/invariants.md`.) |
| I-SF6 | GC (truncate_log, compact_shard) must delete corresponding entries from `small/objects.redb` when removing deltas that reference inline objects. Orphan redb entries are a capacity leak. |
| I-SF7 | Per-shard Raft inline throughput must not exceed `KISEKI_RAFT_INLINE_MBPS` (default 10 MB/s). When exceeded, effective inline threshold drops to floor until rate subsides. |

## Amendment (2026-05-31) — Admin-driven metadata device role; default 16 KB inline

**Status of amendment**: Accepted.
**Trigger**: `specs/escalations/2026-05-31-tiered-storage-three-tier-and-slab-ec.md`.

### What changes

Two things in this ADR's original framing turned out to be wrong for
the runtime to implement directly:

1. **§1 implies metadata + small/objects.redb live on the system
   partition, full stop.** That fails at scale (10 B-file deployments
   need 168 GB/node metadata at 50 nodes per ADR-024 amendment's
   capacity table; 256 GB boot disks insufficient).
2. **§3 specifies the per-shard formula but leaves "where the
   metadata partition is mounted" to ADR-024 §"system partition"**,
   which also says boot-disk RAID-1. There is no path from "fast NVMe
   present in cluster" to "fast NVMe holds metadata + small_store" in
   either ADR.

The fix: **admin-driven device role assignment**. Default for every
NVMe at boot is the chunk pool. The runtime warns loudly if no device
is currently assigned to the metadata role and metadata lives on the
boot disk. Admin promotes one (or more) device to the metadata role
via `kiseki-admin pool add-device <metadata-pool> <device>` (Phase 1
of the escalation rollout).

### Revised default sequence at boot

```
1. stat KISEKI_DATA_DIR → record total_bytes, used_bytes, fs_type, media_type
2. detect KISEKI_RAW_DEVICES devices → media_type per device
3. if any raw device's media_type ≥ Ssd AND no device currently
   in metadata-pool role:
      emit WARN: "metadata tier on boot disk; production deployments
      should `kiseki-admin pool add-device metadata-pool <nvme>`.
      See ADR-030."
      record cluster_warning so kiseki-admin status surfaces it
   else if metadata-pool role is filled:
      continue with KISEKI_DATA_DIR pointing at the metadata device
      mount
4. NodeMetadataCapacity computed from the active mount's stat output,
   not from raw-device sum
```

### Default inline_threshold

Original §3 defaulted to the per-shard formula's clamped output.
Updated default is a **static cluster-default of 16 KB**, overridable
per-pool via the ADR-024 amendment's per-pool `inline_threshold`
config. The dynamic per-shard formula (§3 still applies) refines this
default once Phase 4 lands; until then a clean static default
covers production usage. 16 KB:

- Captures the workload-shape "small" (xattrs, symlinks, small JSON,
  header objects, FS metadata) without paying the per-shard Raft
  throughput cap for medium files.
- Under `KISEKI_RAFT_INLINE_MBPS = 10 MB/s` cap gives ~640 inline
  files/s/shard, well above what small-file workloads typically need.
- Leaves the 16 KB → 64 KB band on the replicated chunk-path tier
  (ADR-024 amendment) — faster than EC for that size; storage saving
  doesn't pay there either.

### Operational warning escalation

The "metadata on boot disk" cluster_warning persists in
`kiseki-admin status` output until the admin promotes a device. The
warning escalates to `ERROR` (visible in health endpoints and
metrics) once `NodeMetadataCapacity.used_bytes > soft_limit_bytes`
on any node. If `used_bytes > hard_limit_bytes`, the runtime
refuses new inline writes (drops effective threshold to floor) per
the original §3 emergency override.

### What this does NOT change

- The per-shard formula and clamps (`INLINE_FLOOR = 128 B`,
  `INLINE_CEILING = 64 KB`) are unchanged.
- The throughput guard (`KISEKI_RAFT_INLINE_MBPS = 10 MB/s`) is
  unchanged.
- The two-tier redb layout under `KISEKI_DATA_DIR` (raft + keys +
  chunks/meta + small/objects) is unchanged — only the mount point
  is now admin-controlled.
- Inline content still flows through Raft per §4 — the data path
  doesn't change, only where the bytes land on disk.

### Invariant impact

Existing I-SF1 through I-SF7 are unchanged. New invariant in this
amendment:

| ID | Statement |
|---|---|
| I-SF8 | Production deployments MUST have at least one device assigned to the metadata-pool role. The runtime emits a persistent ERROR-level cluster warning when no such device exists. The warning escalates to write-refusal (inline path drops to floor) when `NodeMetadataCapacity.used_bytes > hard_limit_bytes` on any voter of any shard. |

## Amendment (2026-12-29): the disks decide, as §3 says

**Status of amendment**: Accepted (architect default). **Trigger**: Phase 30 of
`specs/implementation/enforcement-parity.md`: the proven functions of `I-SF2` had no caller, and `I-SF7`'s rate was
never measured, so a full system disk changed the threshold only by what its own leader saw.

- **Room.** `small_file_budget` is what is still free below the soft limit, not the soft limit. At the soft limit it is
  0, so the threshold is at the floor from there on. Between 0 and the soft limit it falls as room and files demand (§3).
- **Whose disks.** Those of the shard's members, whether they vote or not (amended 2027-01-01, G72; it was the voters). Each of them keeps what small objects the log has, so a full disk without a vote
  would get fuller with nothing to stop it. Every node says in its metrics how full its own is; the leader asks each once a
  minute (`KISEKI_INLINE_THRESHOLD_RECOMPUTE_S`), also those that joined later. This is the way beside Raft that `I-SF2` asks for. A
  node that does not answer within 5 s counts as it was for three rounds, and is then left out: it takes no writes either. The leader's log says
  which node is silent. The others are asked at the port of `KISEKI_METRICS_ADDR` of the asking node, or at `KISEKI_METRICS_PORT` where that differs.
- **Whose log.** An object goes by the threshold of the shard that its name is in, not by that of the namespace's first shard. Pools (ADR-024's
  amendment) do not overrule it: an object that an inline pool would take, but that shard's log would not, goes to the next pool.
- **Steps.** The computed threshold is rounded down to a power of two. The room changes with each write, and each new
  threshold is an entry in the log.
- **It rises by itself again.** §3 said that a rise is for an admin to decide. `I-SF1` says that the threshold *is* what the
  disks afford, and `I-SF7` that it is low "until" the rate falls; the spec wins. What §3 left to an admin beside that, moving small chunks
  back into the log, is not built.
- **The rate** is what a shard's log took in as small objects in the last 10 seconds, looked at every second. Over the limit they stay out of the
  log for 11 s. At the floor the rate falls whatever clients do, so that says nothing about what comes back: if it goes over the limit again
  within twice that time after they came back, they stay out twice as long, up to 10 minutes. It is decided also where no disk is known.
- **A shard without a majority** takes no change. Its leader waits for that 30 s, beside the other shards, and tries again.
- **The alert.** Over the hard limit the leader writes an error to its log, once, and
  `kiseki_shard_inline_threshold_reason{reason="hard_limit"}` says how many of the shards it leads are affected. The other
  reasons are `soft_limit`, `floor` (no room for so many files), `log_rate` and `normal`.

## Amendment (2026-12-30): when a small object's bytes leave

**Status of amendment**: Accepted (architect default), rev 2 after a design review, rev 3 while it was built, rev 4 after a review of the answers. **Trigger**: ADR-003 Rev 3. An epoch of the system key cannot be
retired while bytes that nobody uses are sealed under it, and small objects never left a node.

§2 let the bytes go with the delta that brought them. That is wrong for an object: its delta leaves the log when all
have applied it (`I-L4`), and the object lives on. It holds for a delta's own payload (names, attributes), and there it is
built. For an object nothing was. The bytes are kept by the id of the content, so two objects can share them, also objects of
two shards, and the log counts no reference to them (`I-C2`).

**The two kinds lie apart.** Payloads of deltas get a table of their own in the small-object store. They leave as before.

**An object's bytes are looked for, not counted.** Each node goes through its own table in rounds, beside what clients do. A
round begins an hour after the last one ended (`KISEKI_SMALL_GC_INTERVAL_S`):

1. *First look.* From **one** snapshot of its whole composition store the node makes a filter of the ids in use: of all rows, whichever
   shard they are of, and those of old versions. Read shard by shard, rows that a split moves meanwhile could be in neither
   part. Ids of the table that are not in the filter are marked as dying (`kiseki_chunk::dying`), a million at most; the others are for the next
   round, which then begins at once.
2. *Grace.* 300 s, as for chunks. Whatever stores the bytes again begins it anew: a write of a small object that goes into the log carries
   its bytes, and each member stores them when it applies the entry.
3. *Second look.* First the shards decide on every write from before the round ("A write that comes late", below). The node notes the time, `then`. After that it catches up with the leader of every shard, in the log and in the rows, also
   with the shards that these were split into, and makes the filter again, from a new snapshot. An id that is in it is not dying any more. From the same snapshot it notes, for each
   shard, the position up to which it had the rows. One such look is enough for the round, however long it has to wait after it: what makes an
   id needed again also stores its bytes. The exception is rows that came past the log, from another member's store: then the node looks again.
4. *Freed* is what was due **at `then`** and is still marked with a time from before it. That is asked again for each id under the lock that writes to the table
   take. A look can take longer than the grace: what a client wrote during it has a new time, and stays. Ids are freed a thousand at a
   time, and the lock is let go between, because the apply of every shard waits for it.

Rows are read one after the other from the snapshot, never all into memory.

**Nothing is freed**, and the round waits with its marks and asks again every minute, while
- a shard can still take a write from before the round ("A write that comes late", below), for instance because most of its voters are away;
- a shard's leader does not answer, a shard that one was split into is not here, the rows are behind the log, or a hydrator has halted;
- a read pin, or one that ended a moment ago and still lingers, holds a position from before the second look (`I-V4`): it can ask for what was
  deleted by then, also for what was written and deleted between the two looks. What a pin at a later position can ask for was named in the second look or has been
  stored since. So a tenant that makes one after the other stops nothing for longer than one pin lasts;
- there is a retention hold (`I-C2b`). Each thousand is freed inside `ReclaimFence::reclaim`, where a hold that has been acknowledged is seen, and not after one
  question for the round.

A round that has waited for a day is given up with its marks, and the next one begins.

**If it was wrong all the same.** A node that has a row of a small object and not its bytes takes that for a loss of its own: it asks the
other members, and if one had them it sets `I-SF5`'s mark for the shard, as after a snapshot, and looks for more. Until now it asked only if it had a mark already. Before `payload_repair` says that no member has the bytes, it
catches up and looks whether the row is still there.

**The filter** has a fixed size (32 MiB) and says "in use" too often, never too seldom. With 100 million small objects on a
node about three in ten that are unused stay for that round. Both looks of a round mix the ids in the same way and each round in another, so
they are not the same ones the next time.

**A write that comes late.** A node takes a write in, tells nobody, and is away for days. When it is back, its shard takes the write into the log
(`I-L2`: it may have been acknowledged). By then others may have freed what it names, since the catching up of a look counts what a majority has, and the majority never heard of
this one. If it overwrites a name, an acknowledged object would be replaced by one without bytes (`I-C2`). So whoever frees asks each shard first whether a write from before a
moment can still get in (`LogOps::is_decided_up_to`, the settled floor of ADR-047 R3-4), and looks at the rows only when none can:
- *chunks that lost their last row:* the moment is when their grace period had ended; what was asked for since then waits for the next time;
- *orphans:* the moment is when the search found them;
- *small objects:* the moment is the end of the first look. A write of one brings its bytes with it, but a copy or a new name does not.

A shard decides 10 s after the moment at the earliest, when most of its voters have answered. A late write that is refused by this was never acknowledged. Until all shards have decided nothing is freed, and
the same moment is asked about again. For deleted chunks it is the last full minute, so that all nodes ask about the same one: each costs an idle shard an entry of its log. A shard that has not decided for ten minutes
is named in the server's log. Writes that have no sequence (conditional ones, and names made over NFS or a mount) go straight into the shard's log; the decision is an entry of the same log that was
made after the moment, so what was in the log before it is applied before it.

*The clocks.* A write is stamped up to 60 s (half the grace period, if that is less) after it last asked for its chunks. A voter takes none that is more than 20 s ahead of its own clock (ADR-047 R3-3). So with the
default of 300 s the clock of the node that frees may be up to 220 s behind the others. A server takes no grace period below 60 s, which leaves 10 s. Nodes compare their clocks and report
the difference (`kiseki_clock_skew_seconds`); nothing stops a node that is further behind from freeing.

**Orphans among the chunks** (F-D7: the write died before its row). The scrub took the time since the start of its own pass for an
orphan's age, so none was ever old enough. The node remembers when it first found a chunk that nothing names, for as long as it
runs. After 24 h (`KISEKI_ORPHAN_TTL_S`, the same on every node) without a name in any pass it is freed as others are (`I-C2`): dying, grace, catching up, a look at all rows, the
fence.
- **Which chunks are looked at:** all of which the node has something, also only a fragment. A holder of an EC chunk that did not write it has
  no more than that, and a slab is always such a chunk.
- **What names a chunk** is a living chunk row of any tenant (a read pin makes it live, `I-V4`), or a slab's place in a composition row (`ChunkRefLocation::Cold`, ADR-048). A slab has
  no chunk row. The age that never came is all that kept slabs from being taken for orphans.
- **An upload that lasts.** A part of a multipart upload is acknowledged before it has a row, and only the gateway that has the upload knows
  it. That gateway asks the parts' holders every 6 h whether they have them, for as long as the upload is open. To say yes begins the 24 h
  anew at the holder, as it begins the grace anew. The holder looks at both times under its store's lock when it frees.
- **An upload that nobody goes on with** is given up after 7 days without a new part or a completion (`KISEKI_UPLOAD_IDLE_S`). The client
  that comes back after that is told that there is no such upload. Without this the parts of a client that crashed would stay for as long as the gateway runs. If the log can still take a
  try of its completion, that is decided first; until then the upload stays.
- **A part whose content was somebody's object** and is so no more is no orphan: it goes 300 s after the last row that named it, or after the gateway last asked. The completion then
  answers that the part is no longer stored, and the client sends it again. Nothing that was acknowledged as an object is lost.
- **Only where every row is seen.** A node hosts every shard today (D28g, stage 1). It frees orphans only if the shards it hosts are all that
  the control plane has, after catching up with it, and none if there are none. A server alone, without a Raft group, counts no
  references of chunks and frees no orphans. D28g's stage 2, where a node holds chunks of shards that it does not
  host, needs another rule for orphans first.
- What the sweep of deleted chunks has marked is left to it: a second mark would begin its grace anew.
- One pass over the rows serves all orphans that are due. While there is a hold there is none. A chunk that has a hold of its own stays, and the
  others go. For a read pin from before the pass it waits with its marks, as the round above does, for ten minutes at most.

*Design review (adversary, 2026-12-30): 1 critical, 2 high, 5 medium, 1 low, all answered above.* Critical: "still due" had no moment, so a look that takes
longer than the grace would have freed what was written during it. High: slabs would have been orphans; rows that a split moves could have
been missed. It also found that copies, renames, versions, a replayed log and rows that are not in the store yet are safe.

*Rev 3 (2026-12-30), found while building:* pins were held against the first look. An object that was written, pinned and deleted between the two looks
would have lost its bytes under the pin; they are held against the second look now. And rows can come past the log after the second look (from another member's store, after a
snapshot), with no bytes stored for them here: then the node looks again.

*Review of the code (adversary, 2026-12-30): 1 high, 3 medium, 1 low, all answered.* No execution was found that takes needed bytes from all members. A node
that lacks bytes itself (`I-SF5`'s mark) frees all the same: its rows are what counts, and a small store that is full sets that mark, so the one thing that could
empty it had waited for it. A member that answers without having the bytes no longer ends the asking: it may have lost them, and not know.

*Review of the search for orphans (adversary, 2026-12-30): 1 high, 4 medium, 5 low, all answered.* No execution was found that takes bytes which a row or an
acknowledged object needs. High: the search went through the whole copies only, so with EC, which is the default from six nodes on, it would have found
next to nothing. Medium: a part of an upload that was stored between the finding and the mark had the grace period and not a day; a tenant with one
read pin after the other could stop the search; content that a dead row names was nobody's to free; an upload whose client is gone was kept for ever.

*Rev 4 (2026-12-30), after a review of those answers (adversary): 1 high, 3 medium, 3 low.* The two sentences above that no execution was found that takes needed bytes were wrong. High: the write that
comes late, for orphans, and in the older sweep of deleted chunks as well. Medium: an idle upload was given up while its completion could still get in; a voter that is dead for good kept a new member from
ever counting as whole, so the dead one could not be replaced (now the same members are waited for until they have been silent for one hour, if another one says that it has all; a read still asks everyone).
Known limits: a small object's lost bytes are not reported if a chunk row of the same content lives (the row does not tell a small object from a big one); a member that answers and lags behind counts as
one that answered; a gateway with several 100,000 open parts and a dead holder may need longer than a day to ask for all.

*Review of rev 4 (adversary, 2026-12-30): 0 critical, 0 high, 3 medium, 7 low; no execution found that frees needed bytes while the clocks are within the bounds above.* Medium: the hour for a silent member was counted from the beginning of the repair, and
not of the silence, so that it could be over when a member was away for a minute; an error in one shard made the sweep ask about a new moment, so that a cluster with idle shards might rarely have freed anything; the bound for the clocks
was given as the grace period, and is 80 s less. All three are answered above. Known limits, also: a gateway that stands still for minutes between asking for its chunks and stamping the write is not covered; a client that repeats the completion of an upload in the
instant in which that is given up can be told that there is no such upload, although its object exists.

## Amendment (2027-01-01): votes leave slow disks

**Status of amendment**: Accepted, rev 5 after two design reviews and one of the code, and a run on a cluster in which three shards changed at a time (architect default; the owner approved on 2026-12-30 that moves begin by themselves, only where nodes have
different disks, with a switch, and not in maintenance). **Trigger**: `I-SF4`; §5 and §6 had no production code.

**What a move can do today.** Every node has every shard (ADR-026, stage 1), also its small objects. So to move a shard gives no disk
room, and §5's "migrate to a larger NVMe node" does nothing: what the disks afford is decided as in the amendment of 2026-12-29. What is
left is speed. An entry is committed when a majority of the voters has it on disk, and the leader writes it to its own disk before it goes on
with the next one. So reads that need a barrier, deletes, renames and the POSIX verbs wait for the disk of the leader and for the
second-fastest of three voters. The acknowledgement of a plain write does not wait for it (ADR-047).

**The goal** for a shard: a majority of its voters have their logs on a fast disk, and its leader is one of them. Not all of
them: the third vote would bring nothing, and few fast nodes would carry everything.

**The kind of a disk.** Each node finds the disks behind its data directory, where the logs are, by the number of the device, through partitions, volumes and arrays. If
one of them rotates, the node is *slow*; if none does, *fast*; if the kernel does not say, its kind is not known. Virtual disks often say that they rotate, so
`KISEKI_SYSTEM_DISK_KIND` (`fast`, `slow`) overrules it. It is not the class in the device catalog (ADR-049): that one chooses where the stores lie, and a node does not start if it changes.

**What the nodes know of each other.** Each asks every other one each minute, with the question that precedes splits (ADR-033 §3b). The answer says the kind, and
whether the node *takes part*: it knows its kind, `KISEKI_SHARDS_BY_ITSELF` is not `off` there, and it has run for 2 hours. An older version says neither. One that did not answer
the last time, or takes no part, gets no vote and loses none, and a shard in which it votes is left as it is.

**Who decides.** The leader of each shard for that shard, if no voter or learner of it drains or has lost its disk, and no removal of one is forced. It has what it needs in its own copies: the members of all shards,
the map, the switches, and what the nodes said. It takes one step at a time, and remembers none:

1. *More voters than the shard is to have:* a slow one that does not lead gives up its vote. How many it is to have is what the drain driver fills it up to: as many as it was made with, but at most
   three, or as many as its writes need if that is more. While that is not known, nothing is done. A majority of those that stay must hold the shard's base, as in a drain. Of several slow ones first goes one that does not hold the
   base, then the one that is furthest behind, and of such the one with
   the highest id. This ends a move, whoever began it, and also what an aborted or cancelled drain left.
2. *Too few fast voters*, and not more voters than there are to be: a fast learner becomes a voter. It has all that is committed (`I-SF3`) and holds the base. Of several it is the one with the
   fewest votes in all shards, and of these the one with the lowest id.
3. *Enough fast voters, and the leader is slow:* after it has led for ten minutes it hands over to the fast voter that leads the fewest shards
   of the namespace (`I-L12`). No data moves, so this is no change of the placement, and `I-SF4` does not count it.

So a shard has one voter more for a short time, never one less (`I-N3`).

**A voter that gives up its vote** is sealed first, as in a drain (ADR-047 R3-9), and a barrier runs, so no acknowledged write is lost with it. It differs from a drain in this:
- It stays a member, as a learner, and clients can use the node. Also if the leader is lost in the middle of the change: who finishes a change of the members that was half made keeps those
  that lose their vote. A drain or a lost disk then removes a learner, in the next step.
- If it does not answer, it is not fenced, and keeps its vote. To be asked twice changes nothing.
- Before it is sealed, each voter that stays has said that it is complete and not sealed itself. One that had given up its vote earlier is sealed until its leader has lifted that; with such a
  voter the shard could be left with too few that acknowledge.

**Which shards.** Those in the map of the control plane. So not the one that every node votes in, nor one that a merge has emptied, nor a new one before its split is made.

**No step is taken**
- while a split or merge is reserved for the shard, or a change of its members is half made;
- in maintenance, of the cluster or of the shard, and while the switch for splits and merges by themselves is off;
- unless every voter takes part, and for step 2 the learner;
- in a shard without a fast member: then the disks do not differ in a way that matters.

Steps 2 and 3 also not while a node drains, anywhere, and is not evicted yet, nor in a shard whose fast members cannot make a majority.

Step 1 ends what has begun, so a drain that does not concern the shard does not hold it up, nor does the wait below. But maintenance and the switch do: the owner's approval is for moves that they
stop, and four voters do no harm meanwhile. With a voter away the shard keeps four too: otherwise it could lose the vote of a node that is there and keep that of one that is not.

*Right before step 1 or 2* the leader asks each voter and the learner again. All must answer within 3 s and still take part. And after the audit record, which can take a while, it looks at everything above again. If that no longer
holds, nothing is done, and this is recorded as what came of it. What counts is that the node *may* still give up its vote or get one, not that it would be chosen again: who is furthest behind changes with each write. For
step 2 the learner must be level with the leader once more, within 10 s, for step 1 each voter that stays must be ready. If the first choice for step 1 is not ready the next one is taken. Last of all the leader looks once more at what it knows itself: the switch, maintenance, drains, lost disks, and whether it leads.
What was not tried because of this comes up again after a minute; what was tried and not confirmed, or cannot be put on record, rests for 10 minutes.
Step 3 goes by the last answers, which are a minute old at most: a wrong one costs a hand-over.

Splits and merges do not begin by themselves in a shard in which step 1 can be taken. An admin's split can; the new shard then has four voters, and step 1 takes one.

**No fast node is buried.** A node gets another vote only if it then has at most twice the average of the nodes that are not evicted, and is given another shard to lead only
if it then leads at most three times the average; one is always allowed. In a cluster with fewer than a third of fast nodes some shards stay as they are. Two leaders that choose at the same moment
can go over it by one.

**How often** (`I-SF4`, §6). When a shard has other voters than before, and as many as it is to have, it is left alone for 2 hours, then 4, up to 24. So a move counts once, when it has ended, and a drain counts too. Each node keeps this from
what it sees, so the next leader knows it. A shard that a node sees for the first time has to wait for 2 hours. After a start that is true of every shard, and the node takes no part for as long; of a longer wait it knows nothing any more. In
the cluster `max(1, nodes / 10)` shards change their voters at a time because of their disks. Drains have an order and a number of their own, and step 1 goes on beside them, so for a while it can be twice as many. All leaders put the shards that are due in the same order: first those in which step 1 can be taken, whatever they have to wait,
then those for step 2, each by id. What every node can see keeps a shard out of the order: what is listed above, a wait, or for step 2 that no fast node has room. But one whose change is half made keeps its place: it is one of those that change. So a voter that is down does not hold up the shards of others. One that
stands still for a minute goes behind the others. The leaders do not agree on the order, so for a moment there can be one more.

**Its own task.** A step can take seconds (the record, the seal, the barrier). It runs beside the drains and repairs of the other shards. Its own shard waits for it, so the answers and the record have 30 s, and the rest the limits that it has in a drain.

**A drain beside it.** A node that has given up its vote is sealed until it has one again and its leader has lifted that. A drain can give it one. So a drain waits with the removal of a voter while one that stays says that it is sealed; the leader lifts
such a seal within seconds. One that does not answer, or drains itself, does not hold it up. And it waits for 30 s at most: nobody lifts a seal that an older version has left, or one on a voter of an older version, and the drain would never end.
A forced removal waits in the same way, and does not take the way with losses because of a seal.

**On record** (`I-A7`). Before each change of the voters the leader writes to the audit log that a node gets or gives up its vote in the shard, and that the cluster itself asks for it. Without that record nothing is done. What came of it follows, unless the node ends in between or the log takes no more; who votes then says it.

**To see**: `kiseki_shard_votes_moved_total{change}` (`given`, `taken`) and `kiseki_shards_on_slow_disks{reason}`: shards that this node leads and that do not meet the goal, by what holds them back.

**Versions.** A seal that an older version leaves or finds is not lifted by it. So a move begins only among nodes that take part. If a cluster goes back to an older version after a move, a node that gave up its vote and
gets it back in a drain acknowledges nothing until a node of this version leads the shard. No write is lost.

**Beside other documents.** `I-N7` said that replacements of a cancelled drain stay where they are; a later move can take their vote, as `I-N7` now says. `I-L12` leaves it to an operator to
balance leaders; step 3 does not balance, it follows the disks. ADR-049 §D2.5 gives the logs a directory of their own by `KISEKI_RAFT_LOG_DIR`; no code reads it (*ist*), and if it is built, the kind is that of its disk.

**Not built:** to choose the voters of a new shard by disk (a move corrects it after 2 hours); §7's learners as read accelerators, as every node is one; a move because of the
load of a node. That it makes a cluster faster is concluded from how the log works, **not measured**.

## Amendment (2027-01-02): small objects when a shard is on its members only

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 12, 15, 17 and 18 of `specs/implementation/phase-32-order.md`). Until then: every node has the small objects of every shard, and the search for orphans runs only where every row is seen.

- **Reading.** A node without the shard asks a member for the bytes, and keeps none of them.
- **Orphans.** "Only where every row is seen" above is replaced. Once a day the leader of each shard makes for each node a filter of the chunks that its rows place there. What is in none of the
  filters is a candidate. It waits its 24 h, and then every shard is asked about it by name. A filter never permits anything, and if one is missing there are no candidates.
- **The bytes of a small object** go from a node as the amendment of 2026-12-30 says, by the rows of the shards that it has. When a replica leaves the node, they go with its rows, if no other row there names them.
- **Under a retention hold** a node that becomes a member also takes the small objects that no row names any more. Else each move would leave one copy less of what the hold keeps (`I-C2b`, `I-SF5`).
- **Votes leave slow disks** by a move of the seat (ADR-026), as there is no learner on a fast node any more. §7's learners as read accelerators stay unbuilt.
- **A move gives disk room now,** so seats also move for room (ADR-035, `I-SF4`).

## Spec references

- `specs/invariants.md` — I-L9, I-C5, I-C8, I-K3, I-SF8 (new)
- `specs/architecture/adr/024-device-management-and-capacity.md` — device classes, server disk layout, **2026-05-31 amendment: three-tier durability**
- `specs/architecture/adr/029-raw-block-device-allocator.md` — DeviceBackend trait, extent allocation
- `specs/architecture/adr/026-raft-topology.md` — Raft membership, multi-Raft pattern
- `specs/architecture/adr/045-tiered-namespaces-and-per-class-quotas.md` — namespace tier-policy
- `specs/architecture/adr/048-slab-ec-compactor.md` — slab-EC for the medium tier
- `specs/escalations/2026-05-31-tiered-storage-three-tier-and-slab-ec.md` — drives this amendment
- `specs/implementation/phase-7-9-assessment.md` — open design question on small files
