# ADR-022: Storage Backend — fjall

**Status**: Accepted (rev-7 amendment 2026-12-13).
**Date**: 2026-04-20 (rev-1 — redb), 2026-05-06 (rev-2 — fjall on
composition, rev-3 — fjall on the Raft log, rev-4 — fjall on chunk
+ fragment meta), **rev-5 — fjall on the small-object store (date
unrecorded here; see rev-7 §"The rev-5 hole")**, 2026-12-13 (rev-6 —
one fjall database per shard on the single-node log path), 2026-12-13
(rev-7 — fjall on the view + tuning stores; redb removed from the
workspace).

> **The title AND filename changed at rev-7.** The title read "fjall on
> Hot Paths, redb on Low-Frequency Stores" until the last two redb
> consumers moved. The file was `022-storage-backend-redb.md`; it is now
> `022-storage-backend.md` — **engine-neutral on purpose**, so the next
> backend migration needs no third rename, and so a reader grepping for
> `redb` no longer lands on a filename implying it is current.
>
> A first draft of this amendment kept the old filename, arguing that
> "~15 documents reference it". **That figure was wrong — the real count
> was 4**, two of which were this file and its mirror. The two external
> references (`docs/SUMMARY.md`, `docs/decisions/index.md`) were rewritten
> with the rename. Recorded because the number was repeated from a report
> instead of counted — the same defect rev-7 documents elsewhere.
**Deciders**: Architect + implementer.

## Context

The system needs persistent storage for:
1. **Raft log entries** — append-heavy, sequential reads for replay
2. **State machine snapshots** — periodic full-state serialization
3. **Chunk metadata index** — key-value mapping (chunk_id → placement, refcount)
4. **View watermark checkpoints** — small, frequently updated

The spec references "RocksDB or equivalent" (build-phases.md Phase 3)
but does not commit to a specific engine. RocksDB is C++ and brings
~200MB build dependency via cmake/clang/librocksdb.

## Decision

> **Superseded by the amendments below.** Since rev-7, fjall backs every
> structured store and redb is not used. The rev-1 decision is kept as the
> record; read the rev-2 to rev-7 amendments for the current decision.

Use **redb** v2 for all structured persistent storage.

### What redb handles

| Data | redb Table | Key | Value |
|------|-----------|-----|-------|
| Raft log entries | `raft_log` | `u64` (log index) | bincode-serialized entry |
| Raft vote/term | `raft_meta` | `&str` ("vote", "term") | `u64` |
| State machine snapshot | `sm_snapshot` | `"latest"` | bincode-serialized state |
| Chunk metadata | `chunk_meta` | `[u8; 32]` (chunk_id) | bincode ChunkMeta |
| Device allocation | `device_alloc` | `(DeviceId, u64)` (device + offset) | `[u8; 32]` (chunk_id) — reverse index |
| View watermarks | `view_wm` | `[u8; 16]` (view_id) | `u64` (sequence) |

### What redb does NOT handle

**Chunk ciphertext data** is written directly to raw block devices
(or file-backed fallback for VMs/CI) via the `DeviceBackend` trait
in `kiseki-block` (ADR-029). redb stores metadata only; chunk
ciphertext never passes through redb.
```
$KISEKI_DATA_DIR/
  devices/
    /dev/nvme0n1          # raw block device (default, ADR-029)
    /dev/nvme1n1          # raw block device
    /tmp/kiseki-dev0.img  # file-backed fallback (VMs/CI)
  raft/
    db.redb               # redb database file (metadata only)
```

redb tracks chunk placement: `chunk_meta` table maps
`chunk_id → (device_id, offset, size, fragment_index)`.
The `device_alloc` table provides a reverse index
`(device_id, offset) → chunk_id` for bitmap rebuild and scrub.
Bitmap allocation updates are journaled in redb before application
to the on-device bitmap (ADR-029).

**Why pool files, not per-chunk files**:
- At 100TB / 64KB avg = 1.6B chunks → filesystem inode exhaustion
- Pool files support O_DIRECT and RDMA pre-registration (single mmap region)
- Chunks are 4KB-aligned within the pool file for NVMe block alignment
- Pool file is sparse: only allocated regions consume disk space

### EC fragment placement (CRUSH-like)

Fragments placed across devices via deterministic hashing:
```
fn place_fragment(chunk_id, frag_idx, pool_devices) -> DeviceId {
    // Ensure no two fragments on same device
    let mut candidates = pool_devices.clone();
    for prior in 0..frag_idx {
        candidates.remove(placed[prior]);
    }
    candidates[hash(chunk_id, frag_idx) % candidates.len()]
}
```
Deterministic — can recalculate placement without storing it.
Reverse index `(device_id, chunk_id) → fragment_index` in redb
enables efficient repair on device failure.

### Raft snapshots

- **Trigger**: Every 10,000 log entries
- **Format**: `bincode::serialize(&state_machine_inner)`
- **Storage**: redb `sm_snapshot` table, key = `"latest"`
- **Restore**: Deserialize snapshot → replay log entries after snapshot index
- **Log cleanup**: Truncate entries before snapshot index after snapshot

## Rationale

| Criterion | redb | RocksDB | fjall | Custom files |
|-----------|------|---------|-------|-------------|
| Pure Rust | Yes | No (C++) | Yes | Yes |
| Build deps | None | cmake, clang, librocksdb | None | None |
| Binary size | ~50KB | ~5MB | ~100KB | 0 |
| ACID | Yes (COW) | Yes (WAL) | Yes (WAL) | Manual (fsync) |
| Crash recovery | Automatic | Automatic | Automatic | Manual replay |
| Compaction | None needed (B-tree) | Required (LSM) | Required (LSM) | None |
| Maturity | 1.0, used by Firefox | Very mature | Newer | N/A |
| Write amplification | Low (COW) | High (LSM) | High (LSM) | Low |

redb wins on simplicity, zero deps, and sufficient performance for
Raft log append + metadata lookup.

## Consequences

- No LSM-tree compaction complexity (rev-1: when redb is the only backend; rev-2 carries an LSM on the composition path)
- No C++ build toolchain required
- Chunk blobs as files: simple, inspectable, compatible with RDMA
- redb's COW B-tree has higher write amplification than LSM for
  high-frequency point writes — see rev-2 amendment below

## Rev-2 amendment (2026-05-06) — fjall on the composition hot path

The escape clause "if redb proves insufficient … migrate to fjall"
fired. The composition store is the highest-throughput metadata
write path in Kiseki — every PUT lands one composition row + one
name-binding row, and the gateway exercises it at every write
amplification level (S3 PUT, NFSv4 CREATE, FUSE write-through).

### Trigger

The 2026-05-05 perf spike pinned redb's per-write commit cost as
the bottleneck on the persistent composition path. Even after the
ADR-040 rev-3 write-behind queue moved the txn off the gateway hot
path, the drainer thread itself bottlenecked at ~18 k op/s PUT in
the `kiseki-profile` `in-process-persistent` driver — the floor
that bounds every wire protocol the production gateway runs.

### Decision

Replace `PersistentRedbStorage` (and the rev-3 write-behind queue
layered on top of it) with `FjallStorage` on the
`kiseki-composition` `CompositionStorage` trait. Wire format
unchanged — postcard-encoded `Composition` values, 16-byte
`(ns_id, name)` keys for the name index — moved to a shared
`persistent::encoding` module so a future swap doesn't reserialize
rows.

The fjall keyspace ships **four columns** (one LSM-tree each):
`comps`, `names`, `names_rev`, `meta`. Atomic batches commit
across all four (cross-keyspace atomicity is fjall's contract),
preserving I-CP1.

Durability model maps 1:1 onto the existing knobs:

| redb (rev-1)                            | fjall (rev-2)                                          |
|----------------------------------------- |--------------------------------------------------------|
| `Durability::Immediate` (per-write fsync)| `PersistMode::SyncAll` (per-write fsync)               |
| `with_eventual_durability(true)`         | `PersistMode::Buffer` + periodic flush task            |
| `RedbFlusher` for `fsync_pending` hook   | `FjallFlusher` for `fsync_pending` hook                |
| Write-behind drainer (rev-3 queue)       | Native LSM memtable + WAL append (no extra queue)      |

The write-behind queue is **deleted** — fjall's memtable is what
the queue was emulating. POSIX `fsync(2)` semantics preserved via
the same `gateway.fsync_pending()` hook chain documented in
`docs/operations/durability.md`.

### Measurement (2026-05-06, single-host, 16-way concurrency, 64 KiB objects)

| shape       | redb baseline (rev-1+rev-3) | fjall (rev-2)        | factor |
|-------------|----------------------------|----------------------|--------|
| put-heavy   | ~18 000 op/s, p99 ~ 5 ms   | 36 324 op/s, p99 1.1 ms | **2.0×** |
| get-heavy   | ~150 000 op/s              | 194 262 op/s, p99 0.5 ms | 1.3×   |
| mixed 70/30 | ~28 000 op/s               | 47 933 op/s, p99 1.1 ms | 1.7×   |

The 2× PUT lift is exactly the bottleneck the rev-3 write-behind
queue was failing to remove. p99 latency improved alongside
throughput because the LSM doesn't pay redb's freed-pages
processing on every commit.

### Scope of the rev-2 swap (what stayed on redb)

Only the `kiseki-composition` persistent path moved in rev-2.
rev-3 below extends the swap to the Raft log path.

- **View store** (`kiseki-view`'s `PersistentRedbStorage`):
  stayed on redb. Watermark checkpoints are low-frequency;
  migration would cost more than it returns.
- **Small object store** (`kiseki-chunk`'s `SmallObjectStore`)
  and **tuning store** (`kiseki-server`'s `RedbTuningStore`):
  low-frequency; stay on redb.

### Rollback path (pre-production stance)

No on-disk migration tool ships — the project is pre-1.0 and
operators wipe + re-replicate from Raft if they need to roll
back. `git revert` on the rev-2 commits is the supported path
(redb implementation is in git history, ~1 354 LOC for
`PersistentRedbStorage` + 636 LOC for the write-behind queue).

## Rev-3 amendment (2026-05-06) — fjall on the Raft log path

Following rev-2's win on the composition path, the same swap
landed on the Raft log:

- `RedbLogStore` (the generic key-value persistence wrapper used
  by `PersistentShardStore`, `PersistentKeyStore`,
  `PersistentAuditStore`) → `FjallLogStore`. Same public surface
  (`open`/`append`/`get`/`range`/`truncate_*`/`set_meta`/
  `get_meta`/`last_index`/`len`).
- `RedbRaftLogStore` (the openraft `RaftLogStorage` +
  `RaftLogReader` impl) → `FjallRaftLogStore`. Thin wrapper, same
  trait shape; consumers (cluster_control, log shards, audit,
  keymanager) updated in-place.

### Trigger

Same theory as rev-2: redb's per-write COW B-tree commit cost
dominates CPU at the rates the multi-shard Raft transport drives.
Each Raft append calls `begin_write` + `insert` + `commit` with
`Durability::Immediate` — one fsync, one freed-pages pass, one
B-tree mutation per entry. fjall replaces this with one
`PersistMode::SyncAll` per `WriteBatch::commit` (one fsync, one
WAL append, one memtable insert) and amortizes the LSM compaction
off the hot path.

### Schema

Two fjall keyspaces inside one database, matching the
two-redb-table layout 1:1:

- `raft_log`  — `u64.to_be_bytes()` (log index) → JSON-encoded entry
- `raft_meta` — UTF-8 key (`vote`, `committed`, `last_purged`, …)
                 → JSON-encoded value

Big-endian u64 keys give the LSM range iterator the same monotonic
traversal redb's native `u64` ordering provided.

### Path layout change

fjall is a directory keyspace, not a single file. Paths drop the
`.redb` extension:

| rev-1 / rev-2                               | rev-3                              |
|---------------------------------------------|------------------------------------|
| `<data_dir>/raft/log.redb`                   | `<data_dir>/raft/log/`             |
| `<data_dir>/raft/cluster_control.redb`       | `<data_dir>/raft/cluster_control/` |
| `<data_dir>/raft/keymanager.redb`            | `<data_dir>/raft/keymanager/`      |
| `<data_dir>/raft/audit.redb`                 | `<data_dir>/raft/audit/`           |
| `<data_dir>/raft/shard-{uuid}.redb`          | `<data_dir>/raft/shard-{uuid}/`    |
| `<data_dir>/keys/epochs.redb`                | `<data_dir>/keys/epochs/`          |

The runtime's canonical-path test (`runtime::tests::
store_layout_paths_are_distinct_and_under_data_dir`) was updated
to assert the new layout. The persistence.feature `Background`
step uses the new path shape.

### Measurement (single-host, single-thread, release)

Append-throughput microbench
(`crates/kiseki-raft/tests/raft_log_microbench.rs`) on
`FjallLogStore::append` with `PersistMode::SyncAll`:

| entry size | throughput     |
|------------|----------------|
| 64 B       | 237 932 op/s   |
| 512 B      | 101 199 op/s   |
| 4 KiB      |  27 248 op/s   |

For comparison, redb's per-fsync `WriteTransaction::commit` lands
in the ~5–15 k op/s range for small entries on the same hardware
(measured during rev-2 spike); the microbench above shows fjall
clearing 10× the throughput at 512 B (the typical Raft entry
size for client writes).

### Scope of the rev-3 swap (what stayed on redb)

- **View store** (`kiseki-view`'s `PersistentRedbStorage`):
  watermark checkpoints, low-frequency.
- **Small object store** (`kiseki-chunk`'s `SmallObjectStore`):
  ADR-030 inline-data path, low-frequency.
- **Tuning store** (`kiseki-server`'s `RedbTuningStore`):
  ADR-025 cluster tuning params, low-frequency.

These are kept on redb because the cost of migration would not
return any measurable performance lift; their bottleneck (if any)
is upstream contention, not commit cost.

### Rollback path (rev-3)

`git revert` of the rev-3 commits. The redb implementation
(`RedbLogStore`, `RedbRaftLogStore` — together ~625 LOC) is in
git history. As with rev-2, no on-disk migration tool ships —
operators wipe + re-replicate from Raft if a rollback is needed.

## References

- redb: https://github.com/cberner/redb
- fjall: https://github.com/fjall-rs/fjall
- RFC 1813 §3: NFS3 procedure semantics
- build-phases.md Phase 3: "SSTable" storage (now redb B-tree)
- ADR-029: Raw Block Device Allocator (chunk data I/O)
- ADR-040: Persistent metadata stores (composition + view)
- `docs/operations/durability.md`: per-knob loss windows
- 2026-05-05 perf-spike findings: project memory
  `project_2026_05_05_perf_findings.md`

## Rev-4 amendment (2026-05-06) — fjall on the chunk + fragment meta path

The `PersistentChunkStore::save_meta` / `save_frag_meta` JSON-rewrite-
the-world pattern was the next floor under composition + Raft log.
Every chunk mutation rewrote the entire metadata table to JSON, atomic-
renamed it, and called `device.sync()`. O(N) per write in store size,
which capped the in-process-persistent PUT bench at ~36 k op/s — the
ceiling stayed flat past concurrency 4 because workers all queued for
the next save_meta turn.

### Decision

Move chunk + fragment meta off JSON to fjall (ADR-022 rev-4). Same
backend the composition store and the Raft log use (rev-2 / rev-3).
Pools (~10 entries, admin-rate mutations) stay out of fjall — moved
to a `DashMap` for sharded concurrent reads on the per-PUT
durability-strategy lookup, persisted to a small `pools.json` file
on the rare admin mutation.

### What changed

- `PersistentChunkStore::save_meta` + `save_frag_meta` deleted.
  Each mutating op (`write_chunk`, `increment_refcount`,
  `decrement_refcount`, `set_retention_hold`, `release_retention_hold`,
  `gc`, `write_fragment`, `delete_fragment`, `delete_chunk_force`)
  now writes ONE record through `FjallMetaStore` — O(1) per op.
- New module `kiseki-chunk::persistent` mirrors the
  `kiseki-composition::persistent` layout: `encoding` (wire format,
  schema-versioned postcard records, single source of truth) +
  `fjall_meta` (`FjallMetaStore` impl + `FjallMetaFlusher` off-thread
  fsync handle).
- Two fjall keyspaces inside one database: `chunks` (32-byte
  `chunk_id` keys → `ChunkRecord`) + `fragments` (36-byte
  `chunk_id || fragment_index_be` keys → `FragmentRecord`).
- `delete_chunk_force` uses one fjall WriteBatch across both
  keyspaces — strictly stronger atomicity than the prior
  sequential JSON pair where a crash between the two rewrites left
  hung state.
- `pools: Mutex<HashMap>` → `pools: DashMap`. The per-PUT
  `pools.get(pool)` durability-strategy lookup no longer serialises
  every fabric writer through one global lock.

### Path layout change

| pre-rev-4                                  | rev-4                          |
|--------------------------------------------|--------------------------------|
| `<data_dir>/chunks/data.dev`                | `<data_dir>/chunks/data.dev` (unchanged) |
| `<data_dir>/chunks/meta.json`               | `<data_dir>/chunks/meta/`      |
| `<data_dir>/chunks/meta.json.frag`          | (folded into the same fjall keyspace) |
| (none — pools were memory-only)             | `<data_dir>/chunks/pools.json` |

The runtime canonical-paths layout test
(`runtime::tests::store_layout_paths_are_distinct_and_under_data_dir`)
counts 5 paths now (up from 4) — `chunks/meta` + `chunks/data.dev`
collapse into the same first-level subdir.

### Measurement (single-host, in-process-persistent floor, 64 KiB)

Scaling sweep — the previous plateau at concurrency ≥ 4 is gone:

| concurrency | rev-3 (JSON save_meta) | rev-4 (fjall) | factor |
|-------------|------------------------|---------------|--------|
| 1           |  16 728 op/s           |  23 095 op/s   | 1.4×   |
| 2           |  31 892 op/s           |  44 262 op/s   | 1.4×   |
| 4           |  36 893 op/s           |  81 082 op/s   | 2.2×   |
| 8           |  35 408 op/s           | **125 299 op/s** | **3.5×** |
| 16          |  35 655 op/s           |  98 747 op/s   | 2.8×   |
| 32          |  35 242 op/s           |  98 788 op/s   | 2.8×   |
| 64          |   —                    |  99 201 op/s   |        |

Per-shape (c=16, 15s):

| shape       | rev-3        | rev-4               | factor | p99 rev-3 | p99 rev-4 |
|-------------|--------------|---------------------|--------|-----------|-----------|
| put-heavy   |  35 215 op/s | **95 203 op/s**     | **2.7×** | 1.0 ms | 0.6 ms |
| get-heavy   | 193 940 op/s | 192 229 op/s        | 1.0×   | 0.5 ms | 0.5 ms |
| mixed 70/30 |  47 196 op/s | **104 468 op/s**    | **2.2×** | 1.0 ms | 0.6 ms |

GET unchanged (reads never went through `save_meta`). Writes lifted
2–3× as expected once the O(N) JSON rewrite was gone. p99 latency
also dropped on the write paths because workers no longer queue for
the JSON-serialise + write+rename critical section.

### Scope of the rev-4 swap (what stayed on redb)

- **View store** (`kiseki-view`'s `PersistentRedbStorage`):
  watermark checkpoints, low-frequency.
- **Small object store** (`kiseki-chunk`'s `SmallObjectStore`):
  ADR-030 inline-data path, low-frequency.
- **Tuning store** (`kiseki-server`'s `RedbTuningStore`):
  ADR-025 cluster tuning params, low-frequency.

These stay on redb because the cost of migration would not return
any measurable performance lift; their bottleneck (if any) is
upstream contention, not commit cost.

### Rollback path (rev-4)

`git revert` of the rev-4 commits. The pre-rev-4 implementation
(JSON save_meta + save_frag_meta + Mutex<HashMap> pools, ~280 LOC
in `persistent_store.rs`) is in git history. As with rev-2 / rev-3,
no on-disk migration tool ships — operators wipe + re-replicate
from peers if a rollback is needed (the deployment target is 10–100+
nodes with R-3 / EC-4+2; per-node loss windows are recoverable from
the cluster).

## Rev-6 amendment (2026-12-13) — one fjall database per shard on the single-node log path

(Rev-5 — the `SmallObjectStore` fjall swap — is cited by ADR-049 §5 and by
`crates/kiseki-chunk/src/small_object_store.rs` but has no section in this
document. That gap is noted, not closed here.)

### Trigger

Rev-3 moved `<data_dir>/raft/log/` to fjall and documented the `raft_log`
keyspace as keyed by "`u64` (log index)". On the **single-node** path that key
is not a log index — `crates/kiseki-log/src/persistent_store.rs` persists each
delta at its **shard-local sequence** (`self.store.append(seq.0, …)`), and
`MemShardStore` numbers sequences per shard from 1. One database held every
shard, so shard B's delta 1 overwrote shard A's delta 1.

The consequence was worse than a lost delta. `reload()` reconstructed shards
only from the deltas it found, so the clobbered shard **ceased to exist** on
restart. Silent total loss of a shard on any multi-shard single-node
persistent deployment. Confirmed by test, not by reading:
`two_shards_colliding_on_sequence_one_both_survive_reopen` and
`shard_with_no_deltas_survives_restart` both fail on the pre-amendment code.

This is a breach of **I-L1** (total order within a shard) and **I-L2**
(durability before ack): a write acked, persisted, and then silently
discarded. Per the layer-precedence rule in `.claude/roles/architect.md`,
the spec is ground truth and this was a code defect, not a design choice.

### Decision

One fjall database per shard on the single-node path, extending rev-3's table:

| rev-3                        | rev-6                                        |
|------------------------------|----------------------------------------------|
| `<data_dir>/raft/log/`       | `<data_dir>/raft/log/shard-{uuid}/`          |

The `shard-{uuid}` spelling deliberately matches what the clustered path has
always used (`crates/kiseki-log/src/raft/openraft_store.rs:217`), and the
`raft/log/` root is retained rather than flattening into
`<data_dir>/raft/shard-{uuid}/` so the two paths stay distinguishable on disk
and the root remains available for layout detection.

**The record format, `FjallLogStore::append`'s signature, and
`RECORD_SCHEMA_VERSION` are all unchanged.** The key stays an 8-byte
big-endian sequence; it is now unambiguous because the database it lives in
belongs to exactly one shard. No schema bump, therefore no migration
machinery — which matters because `RECORD_SCHEMA_VERSION`
(`crates/kiseki-raft/src/fjall_log_store.rs:58`) is a single global constant
shared by the `raft_log` and `raft_meta` keyspaces of **every** store built on
`FjallLogStore`, so bumping it for this change would have invalidated
unrelated records.

### On-disk layout marker — the compatibility contract

Detection must not depend on another project's filenames. Rev-6 therefore
writes a marker **we own** at the root of the log directory, and that marker
decides first.

**File:** `<data_dir>/raft/log/kiseki-log-layout` — beside the
`shard-<uuid>/` database directories, not inside them.

**Contents:** exactly one line, two whitespace-separated tokens,
newline-terminated — 25 bytes at version 1:

```
kiseki-raft-log-layout 1
```

The first token identifies the file as this store's; the second is the layout
version as a decimal integer. **Version `1` means:** one fjall database per
shard at `<data_dir>/raft/log/shard-<uuid>/`, shard records in each
database's `raft_meta` keyspace under key `shard`, deltas in `raft_log` keyed
by that shard's own sequence numbers.

**Parse rule — exactly two tokens.** Wrong magic, missing version,
non-numeric version, a third token, or an empty file are all refused rather
than guessed at, because the store is about to write into that directory.

**Version rule.** A marker naming a version greater than the binary's
`LOG_LAYOUT_VERSION` is refused; a version at or below it is accepted. This
mirrors `RECORD_SCHEMA_VERSION`'s existing asymmetry
(`crates/kiseki-raft/src/fjall_log_store.rs:74`): an older binary against a
newer data directory gets a clear surface, never a partial read.

**Decision table** (`check_layout`, `crates/kiseki-log/src/persistent_store.rs:244`,
also carried as a doc-comment table on the function so code and contract
cannot drift apart silently):

| State of the log root | Outcome |
|---|---|
| marker present, version ≤ current | proceed |
| marker present, version > current | refuse — too new |
| marker present, unparseable | refuse — unrecognised |
| no marker, fjall database markers at root (`version` file or `keyspaces/`) | refuse — pre-per-shard single-database layout |
| no marker, anything else (absent, empty, or already `shard-<uuid>/` dirs) | proceed; marker is written |

**Precedence is explicit and tested.** Our marker is read first and decides
alone; fjall's `version`/`keyspaces` names are consulted only when no marker
of ours exists. Before the marker existed, detection keyed on those names
directly — so a fjall rename would have silently reclassified a populated
data directory as empty and discarded every shard on it. That was a defect
waiting on a dependency bump, not a caveat to document.

The last row matters as much as the refusals: a directory already in the
per-shard layout whose marker is missing **heals** — it opens, restores its
shards, and regains the marker. A false refusal there would be an outage, not
a safeguard.

**Durability:** written with `sync_all`, one fsync per store open. The marker
is what distinguishes our layout from an old single database on the next
boot, so losing it to a crash would reintroduce the ambiguity it removes.

**No migration tool ships.** Pre-1.0 per ADR-004, an operator holding a real
pre-per-shard `<data_dir>/raft/log` must wipe it and re-replicate from peers.
The refusal says so explicitly; it does not do it for them.

### Shard metadata is now read back

`create_shard` already wrote a `ShardMeta` record via `set_meta`. Nothing ever
read it: `reload()` carried "MVP: shard metadata not iterated. Shards are
re-created via bootstrap on startup." The write side existed; the read side
did not, which is why shard existence depended on delta survival.

Shard records now live in each shard's own `raft_meta` keyspace under the
unqualified key `shard` — the database is already per-shard and the directory
name carries the id. `update_shard_range`, `set_shard_state` and
`set_shard_config` persist too; a restart that restored a stale range or state
would be a silent divergence rather than a loud one.

Restore order in `reload()` is load-bearing and must not be reordered: create
the shard, replay its deltas under the default full key range, **then** apply
range, config and state. State goes last because a `Maintenance` or `Retiring`
shard rejects the very appends the replay performs; range goes after replay
because a range narrowed by an earlier split would otherwise reject the
shard's own history.

### `KISEKI_LOG_SEQUENCE_PRECHECK` — an assertion, not a safety net

Default **off**. When enabled, verifies the shard's log holds no record at the
sequence about to be written and **refuses** the append with
`AlreadyExists`, naming the shard, the sequence and the knob; the existing
record is never overwritten.

It is off by default because after this amendment a collision is structurally
impossible, so the check is an assertion whose value is catching a regression
in the per-shard keying — and that is what the tests above are for. Enabled,
it costs one keyspace read per append on the hot single-node metadata path.

It exempts `SequenceNumber::BUFFERED` (`u64::MAX`, the split-cutover
sentinel), because two buffered writes to one shard legitimately share it.
Without that exemption the knob would convert a latent bug into a
false-positive outage on the split path — see the first follow-up below.

**This knob does not belong in `docs/operations/durability.md`'s table**,
which records per-knob *loss windows*. This one has none: it trades CPU for
detection and, when it fires, converts a write into a hard error. It is
documented alongside that table as a separate line, not a row in it.

### Cost: four OS threads per fjall database

Measured on this change (single host): **exactly 4.0 OS threads per fjall
database** (18 baseline → 146 at 32 shards → 530 at 128 shards), 146–430 ms to
open a database, ~8 ms per shard to reopen (1.05 s at 128 shards), 28 MB
VmRSS at 128 databases.

This is accepted because it **introduces no new scaling class**: the clustered
multi-shard path — the one that actually reaches high shard counts — has
always opened one database per shard. This amendment makes the single-node
path consistent with the layout the cluster already ships, and makes
`crates/kiseki-raft/src/fsync_coalescer.rs:43` ("the coalescer is per
`FjallLogStore` (per-shard)") true, which it was not before. The data path is
unchanged: one database, one append, one fsync.

The 4× thread multiplier is the figure to watch; it is pre-existing, now paid
consistently on both paths, and it is what will bite first at high shard
counts.

### Follow-ups found while making this change, not fixed here

Both pre-existing and unchanged by this amendment; both established by reading
rather than by test, and recorded so that status is not lost:

1. **`SequenceNumber::BUFFERED` is persisted as a real delta at index
   `u64::MAX`.** `append_delta` persists unconditionally after
   `mem.append_delta` returns, and on the split-cutover path that return value
   is the sentinel rather than a sequence. `reload()`'s `range(1, u64::MAX)`
   is inclusive, so a buffered write replays as a genuine delta after a
   restart.
2. **`truncate_log`, `compact_shard` and `gc_boundary` delegate to the
   in-memory store only** and never touch the persistent log, so GC'd and
   compacted deltas return on restart.

---

## rev-7 amendment (2026-12-13) — fjall on the view + tuning stores; redb removed

### What changed

The last two redb consumers moved to fjall, and the dependency is gone
from the workspace.

| Store | Pre-rev-7 | Post-rev-7 |
|---|---|---|
| Persistent views | `metadata/views.redb` (a redb **file**) | `metadata/views/` (a fjall **directory**) |
| Tuning parameters (ADR-025) | `tuning/tuning.redb` (a redb **file**) | `tuning/` (the fjall database itself) |

Verified absent, not assumed: `redb::` in `crates/*/src` → 0; any `use
redb` / `extern crate redb` → 0; a `redb =` key in any `Cargo.toml` → 0;
`^name = "redb"` in `Cargo.lock` → 0; `cargo tree --workspace -i redb` →
"did not match any packages".

**Record encoding is unchanged.** Views stay `[1B version][postcard]`,
tuning stays bare postcard; only the container moved. The view store
keeps its **own** `VIEW_RECORD_SCHEMA_VERSION`, explicitly *not* the
shared `kiseki_raft::fjall_log_store::RECORD_SCHEMA_VERSION` — two
independent formats that happen to both be at 1 today.

### The trigger was not performance

rev-2, rev-3 and rev-4 were throughput fixes with measured lifts. **This
one is dependency hygiene.** There is no performance argument for it: two
call sites, a view create/discard or a watermark advance apiece, and no
measurable lift available. The cost it removes is carrying a second
embedded storage engine — its CVEs, its lock discipline, its idioms, and
a second mental model for anyone reading the persistence layer.

### It deliberately overtakes rev-2/3/4, and does not refute them

Those revisions each recorded that the view and tuning stores "stay on
redb because the cost of migration would not return any measurable
performance lift" (`:183`, `:392`). **That rationale is still true on its
own terms** — there is no lift, and rev-7 does not claim one. It is
overtaken by a *different* cost that those revisions did not weigh: the
engine itself. Stated plainly here rather than by quietly rewriting those
sections, because the reasoning was sound for the question it asked.

Note the precedent: **rev-5 already overtook the small-object row in the
same sections without recording that it had.** That is the failure mode
this section exists to avoid repeating.

### The rev-5 hole

**rev-5 has no section in this ADR, and had no date-line entry until
rev-7 added one.** It is cited in ~37 places — including ADR-049's
integration table and phase-5 plan row, and three BDD step *regexes* that
embed the string — so the gap is load-bearing, not cosmetic.

What rev-5 was is recorded only in the code it changed
(`crates/kiseki-chunk/src/small_object_store.rs:2,8,31-32,45,68`): fjall
on the small-object store, with the path moving from
`<data_dir>/small/objects.redb` (a redb file) to `<resolved SmallObject
mount>/kiseki/small-object/` (a fjall directory). The date is not
recoverable from this document. **The code is the source of truth for
rev-5; this ADR is not.** Anyone writing the missing section should take
it from there and from git history, not from this paragraph.

### Durability: loud refusal, per store, typed

Per ADR-004, both stores **refuse to open** while the pre-rev-7 redb file
is present, with a typed error that names the file, cites ADR-004, and
states the remediation:

- view — `path.is_file()` (the old path passed directly) **or**
  `path.with_file_name("views.redb")` exists → `LegacyRedbLayout`
- tuning — `<dir>/tuning.redb` exists → `TuningStoreError::LegacyRedbLayout`

**Why refusal and not an auto-wipe.** For tuning the quiet failure is not
a data-loss message but a **config rollback**: `load()` returns `None`
and the server reverts all eight ADR-025 parameters to defaults while the
operator's values sit unread on disk. That is precisely what
`TuningStore`'s "loaded values rehydrate on boot" contract promises not
to do, and an auto-wipe would make it permanent. For views, deletion is
cheap but not free — the bootstrap protocol view is re-installed from
deterministic ids, but client-created descriptors must be re-created — so
the choice belongs to the operator.

**Why no layout marker, unlike rev-6.** rev-6 needed
`PersistentShardStore::reject_legacy_layout` and a marker file because
old and new layouts were *both fjall directories*, indistinguishable
without a marker we own. Here the legacy artefact is a **file** at a
**different path**, and `views.redb` / `tuning.redb` are names *this
project chose* in `runtime.rs` — not redb internals. The check already
keys on something we own, so it reuses rev-6's shape (refuse, cite
ADR-004, name the remediation) without the marker.

### Rollback

`git revert`. The redb implementations (~210 LOC view, ~90 LOC tuning)
are in git history. **There is no migration tool** — an operator with a
pre-rev-7 data directory either reverts or deletes the two files and
accepts the losses named above.

### Statements elsewhere in this ADR that rev-7 makes historical

These are rev-1 prose and should be read as history, not current state:

- `:22` "Use **redb** v2 for all structured persistent storage"
- the `:25-33` "What redb handles" table, including `view_wm`,
  `sm_snapshot`, `chunk_meta` and `device_alloc`
- `:108` "No LSM-tree compaction complexity" — **every** store is an LSM
  now; the trade this bullet declined was taken, incrementally, across
  rev-2 through rev-7

### Corrections this revision records

- **`deny.toml`'s `thiserror@1` skip was never about redb.** `redb
  4.1.0`'s only dependency was `libc`. The skip is still required;
  `thiserror@1` arrives via `protobuf` ← `prometheus`. Attribution
  corrected in `deny.toml` with the two verifying commands in the
  comment, so the next reader does not re-derive it.
- **`ViewStorage`'s trait doc was false in the implementation it
  documented.** It claimed last-applied-seq was "persisted in the same
  redb transaction as the view writes" — the redb impl committed `put`
  and `set_last_applied_seq` in **separate** transactions. Harmless
  today, because no production caller uses either method; it would have
  been a silent I-CP1 hole the moment a view hydrator was wired. Comment
  replaced with the truth.
- **`kiseki-block`'s I-C8 comment claimed a redb journal that never
  existed** — `journal.rs` is and always was a JSON WAL at
  `journal.json`.
- **`runtime.rs` carried a live test asserting redb paths** —
  `canonical_store_paths()` hard-coded `small/objects.redb` and asserted
  `extension() == Some("redb")`. It drifted at **rev-5**, not rev-7,
  because the list restates `run_main` rather than referencing it, so it
  only ever checked properties of its own array. Now 7 paths, with the
  assertion inverted ("every fjall path has no extension; only the chunk
  device has `.dev`") and the drift named in the doc comment.

### Follow-up this revision does not do

**ADR-040 needs a matching amendment.** Its layout diagrams (`:197`,
`:209`) and backup procedure (`:416`, `:498`) still name `views.redb` and
`views.redb.staging`. ADR-040's diagram is a **current-state spec, not
history**, so unlike the rev-1 prose above it is now simply wrong. Not
amended here — the earlier ADR wins on its own subject, and changing it
is its own decision.

Further redb path-rot outside this ADR's scope, listed so it is not
rediscovered: `docs/admin/configuration.md`, `docs/admin/deployment.md`,
`docs/admin/backup-recovery.md`, `docs/operations/troubleshooting.md`
(these are **commands an operator would run** that now return "No such
file"), `docs/api/environment.md`, and in the spec layer
`specs/architecture/module-graph.md:123` and
`specs/architecture/enforcement-map.md:366-367`.
