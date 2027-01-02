# ADR-031: Client-Side Cache

**Status**: Accepted
**Date**: 2026-04-23
**Deciders**: Architect + domain expert
**Adversarial review**: 2026-04-23 (14 findings: 2C 4H 4M 4L, all resolved)

## Context

ADR-013 (POSIX semantics scope), ADR-019 (gateway deployment model),
ADR-020 (workflow advisory), ADR-030 (dynamic small-file placement),
`control-plane.feature` (policy distribution precedent),
`native-client.feature` (client architecture).

CSCS workload mix: LLM pretraining (epoch reuse of tokenized datasets),
LLM inference (model weight cold-start), climate/weather simulation
(bounded input staging with hard deadlines), HPC checkpoint/restart.
Common pattern: compute nodes repeatedly pull the same encrypted chunks
across the fabric.

Existing client architecture: `kiseki-client` crate with feature flags
(`fuse`, `ffi`, `python`, pure-Rust default). Performs tenant-layer
encryption — plaintext never leaves the workload process. The existing
`ClientCache` is an in-memory `HashMap<ChunkId, Vec<u8>>` with TTL and
max-entries eviction.

## Problem

1. Repeat reads of the same chunks cross the fabric unnecessarily.
   Training datasets are read epoch after epoch. Inference weights are
   loaded identically by multiple model replicas. Climate boundary
   conditions are staged identically to every simulation rank.

2. In-memory cache (current `ClientCache`) is bounded by process memory,
   which is primarily needed for computation. Compute-node NVMe is
   available and underutilized.

3. No mechanism for pre-staging datasets. Jobs start with cold cache
   and pay first-access latency on every rank simultaneously, creating
   a thundering-herd pattern on the storage fabric.

4. No cache mode differentiation. Training (pin everything), inference
   (pin weights, LRU prompts), and HPC checkpoint (don't cache) have
   fundamentally different cache needs.

## Decision

### 1. Cache architecture

The client-side cache is a library-level module in `kiseki-client`,
shared across all linkage modes (FUSE, FFI, Python, native Rust). It
operates on **decrypted plaintext chunks** keyed by `ChunkId`.

```
canonical (fabric) → decrypt → cache store (NVMe) → serve to caller
                                    ↑
                          cache hit path (no fabric, no decrypt)
```

**Two-tier storage**:

| Tier | Backing | Purpose | Eviction |
|------|---------|---------|----------|
| Hot (L1) | In-memory `HashMap` | Sub-microsecond hits for active working set | LRU, bounded by `max_memory_bytes` |
| Warm (L2) | Local NVMe file or directory | Large capacity for datasets and weights | Per-mode policy (see §2) |

L2 layout on NVMe (CC-ADV-4 resolved: per-process subdirectories):
```
$KISEKI_CACHE_DIR/
├── <tenant_id_hex>/
│   ├── <pool_id>/                 ← per-process pool (128-bit CSPRNG)
│   │   ├── chunks/
│   │   │   ├── <prefix>/
│   │   │   │   └── <chunk_id_hex> ← plaintext + CRC32 trailer
│   │   │   └── ...
│   │   ├── meta/
│   │   │   └── file_chunks.db
│   │   ├── staging/
│   │   │   └── <dataset_id>.manifest
│   │   └── pool.lock              ← flock, proves process is alive
│   └── <pool_id>/                 ← another concurrent process
│       └── ...
└── ...
```

Each client process creates its own `pool_id` directory (128-bit
CSPRNG, same generation as `client_id` per I-WA4). The `pool.lock`
file holds an `flock` for the process lifetime. Multiple concurrent
same-tenant processes on the same node have fully independent pools
with no contention.

**L2 integrity** (CC-ADV-3 resolved): Each L2 chunk file stores the
plaintext data followed by a 4-byte CRC32 trailer, computed at insert
time. On L2 read, the CRC32 is verified before serving. Full SHA-256
content-address verification occurs only at fetch time (when the chunk
is first retrieved from canonical). CRC32 catches bit-flips and
filesystem corruption at ~1 GB/s throughput cost. CRC mismatch
triggers bypass to canonical and L2 entry deletion (I-CC7).

**Security model** (plaintext cache):

The L2 cache holds decrypted plaintext on local NVMe. This is
acceptable because:
- The compute node already holds decrypted data in process memory
  (computation requires plaintext)
- L2 NVMe is local to the compute node, same trust domain as process
  memory
- L2 is ephemeral — wiped on process exit and on long disconnect
- `zeroize` on eviction/wipe: overwrite chunk data before deallocation
  (I-CC2)
- File permissions: `0600`, owned by process UID
- Crash recovery: startup scavenger + periodic scrubber clean orphaned
  pools (CC-ADV-1 resolved, see §9)

**Residual risk** (CC-ADV-10 acknowledged): Software zeroize on NVMe/SSD
provides logical-level erasure only. The Flash Translation Layer may
retain physical copies of overwritten data until internal garbage
collection. For deployments requiring physical erasure guarantees, use
NVMe drives with hardware encryption (OPAL/SED) and rotate the drive
encryption key on node reboot. This is an operational hardening measure,
not a baseline requirement.

### 2. Cache modes

Three modes, selectable per client instance at session establishment:

#### Pinned mode

For workloads that declare their dataset upfront: training runs (epoch
reuse), inference (model weights), climate (boundary conditions).

- Chunks are **retained against eviction** until explicit release
- Populated via the staging API (§6) or on first access
- L2 is the primary tier; L1 is a hot subset
- Eviction: only on explicit `release()` or process exit
- Capacity bounded by `max_cache_bytes` (§8); staging beyond capacity
  returns an error, does not evict pinned chunks

**Dataset versioning** (CC-ADV-8 resolved): Pinned mode stages a
point-in-time snapshot of the dataset. The staged version is immutable
in the cache regardless of canonical updates. This is intentional —
training runs require a stable dataset across epochs. To pick up
dataset updates, the user must explicitly `release` and re-`stage`.
There is no automatic dataset-level version check.

#### Organic mode

Default for mixed workloads. LRU with usage-weighted retention.

- Chunks cached on first read, evicted on LRU when capacity is reached
- Frequently accessed chunks promoted to L1
- L2 eviction: LRU by last-access timestamp, weighted by access count
  (chunks accessed N times survive N eviction rounds)
- Metadata cache (file→chunk_list) with configurable TTL (default 5s)

#### Bypass mode

For workloads that don't benefit from caching: streaming ingest, one-shot
scans, checkpoint writes, compute-bound codes with no repeat reads.

- All reads go directly to canonical
- No L1 or L2 storage consumed
- Zero overhead beyond mode selection

### 3. Metadata cache

The cache stores file-to-chunk-list mappings with a bounded TTL:

```rust
struct MetadataEntry {
    chunk_list: Vec<ChunkId>,
    fetched_at: Instant,
    ttl: Duration,
}
```

**I-CC3** (metadata freshness and authority): File→chunk_list metadata
mappings are served from cache only within the configured TTL (default
5s). After TTL expiry, the mapping must be re-fetched from canonical
before serving chunks that depend on it. Within the TTL window, the
cached mapping is authoritative — it may serve data for files that
have since been modified or deleted in canonical. This is an accepted
consequence of the TTL window, not a correctness violation. Modifications
create new compositions with new chunk_ids; the old mapping points to
valid immutable chunks that were the file's content at fetch time.
Deletions remove the composition; the cached mapping continues to serve
the deleted file's data until TTL expiry.

**I-CC5** (staleness bound): Metadata TTL is the upper bound on read
staleness. A file modified or deleted in canonical will be visible to
a caching client within at most one metadata TTL period. The default
TTL (5 seconds) balances freshness against metadata lookup cost.

**Write-through**: When the client writes a file (creating new chunks
and a new composition), the local metadata cache is updated immediately
with the new chunk list. This provides read-your-writes consistency
within a single client process without waiting for TTL expiry.

### 4. Correctness invariants

The cache's correctness rests on a small set of stated invariants.
Each case where the cache serves (rather than bypasses) is backed by
one or more of these invariants. Cases not covered bypass to canonical.

**I-CC1** (chunk immutability): Chunks are immutable in canonical
(I-C1). A chunk fetched, verified by content-address (SHA-256 of
plaintext matches chunk_id derivation), and stored in cache is correct
for all future reads of that chunk_id. No TTL needed for chunk data.

**I-CC2** (plaintext security): Cached plaintext is overwritten with
zeros (`zeroize`) before deallocation, eviction, or cache wipe.
File-level: overwrite contents before unlink. Memory-level:
`Zeroizing<Vec<u8>>` for L1 entries. This provides logical-level
erasure; physical-level erasure on flash storage requires hardware
encryption (see §1 residual risk).

**I-CC6** (disconnect threshold): Cached entries remain authoritative
across fabric disconnects shorter than `max_disconnect_seconds`
(default 300s). Beyond this threshold, the entire cache (L1 + L2) is
wiped. Disconnect is defined as: no answer that the tenant's key still
exists for `max_disconnect_seconds`, counted from when the last such
answer was asked for. The key health check (§7) is the heartbeat. Single
failures do not matter; only a run of them as long as the limit does.
**Amended 2026-12-24:** this said "no successful RPC to any canonical
endpoint". §7 already had a key source that cannot be reached start the
same timer, and it must: a gateway that answers but cannot reach the
keyserver cannot tell the client of a shred. The cost: a keyserver
outage longer than the limit also drops unsent writes. At the default
limit they could not be stored anyway: a gateway holds a tenant's keys
for at most 300 s without the keyserver (I-K15).

**I-CC7** (error bypass): Any local cache error (L2 I/O failure,
corrupt chunk detected by CRC32 mismatch, metadata lookup failure)
bypasses to canonical unconditionally. The cache never serves data
it cannot verify. Failed L2 reads are not retried from L2 — they
go to canonical immediately.

**I-CC8** (wipe on restart / crash recovery): On process start, the
client either creates a new L2 pool (wiping any prior orphaned pools)
or adopts an existing pool identified by `KISEKI_CACHE_POOL_ID`
environment variable (see §6 staging handoff). Orphaned pools are
detected by attempting `flock` on each `pool.lock` — if the lock
succeeds, the pool is orphaned (no live process holds it) and is
wiped (zeroized and deleted). A separate `kiseki-cache-scrub` service
runs on node boot and periodically (every 60s) to clean orphaned
pools across all tenants, covering crash recovery when no subsequent
kiseki process starts on that node.

**I-CC13** (L2 integrity): L2 cache entries are protected by a CRC32
checksum computed at insert time and stored as a 4-byte trailer on
each chunk file. On L2 read, the CRC32 is verified before serving.
CRC mismatch triggers bypass to canonical and L2 entry deletion.

### 5. Policy authority and distribution

Cache policy follows the same distribution mechanism as quotas
(per `control-plane.feature` scenario "Quota enforcement during
control plane outage").

#### Policy hierarchy

```
cluster default → org override → project override → workload override
                                                      → session selection
```

Each level narrows (never broadens) the parent's settings, consistent
with ADR-020 / I-WA7.

#### Policy attributes

| Attribute | Type | Admin levels | Client selectable | Default |
|-----------|------|-------------|-------------------|---------|
| `cache_enabled` | bool | cluster, org, project, workload | No | true |
| `allowed_modes` | set{pinned, organic, bypass} | cluster, org | No | {pinned, organic, bypass} |
| `max_cache_bytes` | u64 | cluster, org, workload | Up to ceiling | 50 GB |
| `max_node_cache_bytes` | u64 | cluster | No | 80% of cache filesystem |
| `metadata_ttl_ms` | u64 | cluster, org | Up to ceiling | 5000 |
| `max_disconnect_seconds` | u64 | cluster | No | 300 |
| `key_health_interval_ms` | u64 | cluster | No | 30000 |
| `staging_enabled` | bool | cluster, org | No | true |
| `mode` | enum | workload (default) | Yes (within allowed) | organic |

**Narrowing rules** (same as I-WA7):
- `cache_enabled = false` at any level → disabled for all children
- `allowed_modes` at child ⊆ `allowed_modes` at parent
- `max_cache_bytes` at child ≤ `max_cache_bytes` at parent
- `metadata_ttl_ms` at child ≤ `metadata_ttl_ms` at parent

#### Distribution mechanism

Cache policy is carried in the same `TenantConfig` structure that
carries quotas. At session establishment, the client resolves its
effective policy through multiple paths (CC-ADV-6 resolved):

1. **Primary**: `GetCachePolicy` RPC on the data-path gRPC channel to
   any connected storage node. Storage nodes have `TenantConfig`
   (same data they use for quota enforcement). No gateway or control
   plane reachability required — the client only needs the data fabric.
2. **Secondary**: fetch from gateway's locally-cached `TenantConfig`
   (if gateway is reachable)
3. **Stale tolerance**: last-known policy persisted in L2 pool directory
   (`policy.json`). Remains effective during outages, consistent with
   quota scenario in `control-plane.feature`.
4. **Fallback**: if no policy resolvable (first-ever session, all paths
   unreachable), use **conservative defaults** (cache enabled, organic
   mode, 10 GB max, 5s TTL)
5. **Reconciliation**: on control-plane recovery, client re-fetches
   policy and applies prospectively (I-WA18 pattern — active sessions
   continue under session-start policy; new sessions use updated policy)

No parallel policy-distribution path is introduced. Cache policy is
one more field in `TenantConfig`, alongside quotas, compliance tags,
and advisory settings.

**I-CC9** (policy fallback): When effective cache policy is unreachable
at session start, the client operates with conservative defaults (cache
enabled, organic mode, 10 GB ceiling, 5s metadata TTL). The cache is
a performance feature; failing to resolve policy must not prevent data
access.

**I-CC10** (prospective policy): Cache policy changes apply to new
sessions only. Active sessions continue under the policy effective at
session establishment, consistent with I-WA18.

### 6. Staging API

*Superseded for a mount by §12 K10, which is built (2027-01-01): parts of files in place of chunks, no
manifest, a socket for the handover, and nothing that can be resumed. The C and Python libraries stage into
their own pool (2027-01-02): `kiseki_stage` and `kiseki_release`, and the same as methods of `kiseki.Client`.
The Rust interface and the two for the status below are not built.*

Client-local operation for pre-populating the cache with a dataset's
chunks in pinned mode. Pull-based — the client fetches from canonical.

#### Interface

```
# CLI (Slurm prolog, manual use)
kiseki-client stage --dataset <namespace_path> [--timeout <seconds>]
kiseki-client stage --status [--dataset <namespace_path>]
kiseki-client stage --release <namespace_path>
kiseki-client stage --release-all

# Rust API
impl CacheManager {
    async fn stage(&self, namespace_path: &str) -> Result<StageResult>;
    fn stage_status(&self) -> Vec<StagedDataset>;
    fn release(&self, namespace_path: &str);
    fn release_all(&self);
}

# Python API (via PyO3)
client.stage(namespace_path="/training/imagenet")
client.stage_status()
client.release(namespace_path="/training/imagenet")

# C FFI
kiseki_stage(handle, "/training/imagenet", timeout_secs)
kiseki_stage_status(handle, &status)
kiseki_release(handle, "/training/imagenet")
```

#### Flow (CC-ADV-11 resolved: directory tree handling)

1. Resolve `namespace_path` to composition metadata via canonical.
   If the path is a directory, recursively enumerate all files
   (compositions) up to `max_staging_depth` (default 10) and
   `max_staging_files` (default 100,000). If limits are exceeded,
   return an error with the count of files discovered.
2. Extract full chunk list from all resolved compositions
3. For each chunk not already in L2: fetch from canonical, decrypt,
   verify content-address (SHA-256), store in L2 with CRC32 trailer
   and pinned retention
4. Write `staging/<dataset_id>.manifest` listing all compositions,
   their chunk_ids, and the total byte count
5. Report progress (chunks staged / total, bytes, elapsed)

Staging is **idempotent** — re-staging an already-staged dataset is
a no-op (chunks already present). Partial staging (interrupted) can
be resumed by re-running the command.

#### Staging handoff (CC-ADV-5 resolved)

The staging CLI creates a cache pool and holds the `pool.lock` flock
for its lifetime. The workload process adopts the staging pool instead
of creating a new one:

1. Staging CLI: `kiseki-client stage --dataset /training/imagenet`
   - Creates pool, writes `pool_id` to stdout and to
     `$KISEKI_CACHE_DIR/<tenant>/staging_pool_id`
   - Stages chunks, holds flock, stays alive (daemon mode)
2. Workload process: sets `KISEKI_CACHE_POOL_ID=<pool_id>` (from
   Slurm prolog output, Lattice env injection, or the file)
   - On start, detects existing pool with matching `pool_id`
   - Adopts pool: takes over flock from staging daemon
   - Staging daemon detects flock loss, exits cleanly
3. If `KISEKI_CACHE_POOL_ID` is not set: normal fresh-pool behavior
   (create new pool, wipe orphans)

**Slurm integration**:
```bash
# prolog.sh:
POOL_ID=$(kiseki-client stage --dataset /training/imagenet --daemon)
echo "export KISEKI_CACHE_POOL_ID=$POOL_ID" >> $SLURM_EXPORT_FILE

# epilog.sh:
kiseki-client stage --release-all --pool $KISEKI_CACHE_POOL_ID
```

**Lattice integration**: injects `KISEKI_CACHE_POOL_ID` into the
workload environment after parallel staging completes across the
node set. Queries `stage --status` to verify readiness before
launching the workload.

**I-CC11** (staging correctness): Staged chunks are fetched from
canonical, verified by content-address, and stored with pinned
retention. The staging manifest records the compositions and chunk_ids
at staging time as a point-in-time snapshot. If the dataset is modified
in canonical after staging, the staged version remains correct for its
chunk_ids (immutable chunks) but stale relative to the current dataset
version. To pick up updates, the user must explicitly `release` and
re-`stage`.

### 7. Cache invalidation

The cache is primarily self-consistent due to chunk immutability
(I-C1). Explicit invalidation is needed only for metadata:

**Metadata invalidation**: TTL-based. No push invalidation from
canonical to client. The metadata TTL is the sole freshness mechanism.

**Chunk invalidation**: Not needed under normal operation (chunks are
immutable). Two exceptional cases:

1. **Crypto-shred** (CC-ADV-2 resolved): When a tenant's KEK is
   destroyed, all cached plaintext for that tenant must be wiped.
   Detection via three paths:

   - **Periodic key health check**: Client pings KMS every
     `key_health_interval` (default 30s). If the tenant KEK is
     reported destroyed (`KEK_DESTROYED` error), wipe immediately.
   - **Advisory channel**: If connected, receives shred notification
     immediately (fast path, best-effort).
   - **KMS error on next operation**: Any key fetch that returns
     `KEK_DESTROYED` triggers immediate wipe.
   - **Unreachability fallback**: If KMS is unreachable for
     `max_disconnect_seconds`, the disconnect timer triggers a full
     cache wipe (I-CC6), which covers the case where the KMS is
     unreachable *because* the KEK was destroyed.

   A client that gets answers wipes within `key_health_interval`
   (default 30 s). One that gets none wipes `max_disconnect_seconds`
   (default 300 s) after it last asked for a state that came back
   healthy. The bound is the larger of the two (amended 2026-12-24,
   `theorem.md` §7 G46; it said the smaller, which a client that is cut
   off cannot meet).

   **Amended 2026-12-24: the client asks its gateway, not the KMS.** The
   keyserver delivers key material to storage nodes only (I-T3), so a
   client cannot ask it. The native call `GetTenantKeyState` answers
   healthy or destroyed, and how old that answer is; the gateway asks the
   keyserver and never answers from its key cache. The client counts the
   time from when it asked, less the answer's age.

   **Amended 2026-12-24: the FUSE mount is a cache too.** The kernel keeps
   a file's pages across opens (`FOPEN_KEEP_CACHE`), so a mount runs the
   same check and drops them:
   - destroyed key: pages, unsent writes and names go, and the mount
     answers `EIO` from then on;
   - no healthy answer within the limit: the same goes, and the mount
     answers `EIO` until a healthy answer comes;
   - names go from the kernel as well (amended 2026-12-25: they stayed,
     because the mount held the only copy; the server holds them now, ADR-013
     "What the FUSE mount does"). The mount remembers each name that the
     kernel asked for or was given, also one that nothing has, since the
     kernel drops a name only if it is told which. Of names that nothing has,
     the kernel keeps at most 10,000;
   - a program that has a file open, or is in a directory, still sees its name
     (`/proc/self/fd`, `getcwd`), marked "(deleted)": the program was given
     it, and it is gone when the program lets go of it;
   - a name that is not UTF-8 is `EILSEQ`, not "no such file": the kernel
     would remember the latter, and no server has such a name;
   - what is mounted below the mount is detached by a wipe, because the
     kernel drops the name of the directory that it is mounted on;
   - `kiseki-client` overwrites all memory that it frees, and the buffers
     that libfuse reads requests into. (Not so over `io_uring`, where they
     are the kernel's again by then: a mount with it is refused.) Not
     covered: memory that a program was given, what the kernel frees without
     overwriting, the client's stack, and copies that a C library makes;
   - a write that was dropped, or was on its way when the gate closed, is
     reported as `EIO` by `write`, `fsync` and `close` on every handle that
     was open;
   - a mount serves nothing before the key was confirmed once: the tenant
     may have been shredded while a gateway still held its keys.

2. **Key rotation**: When the system key epoch rotates, existing
   cached plaintext remains valid (same content, different encryption
   at rest). No cache action needed — the cache holds plaintext, not
   ciphertext.

**I-CC12** (crypto-shred wipe): On crypto-shred event, all cached
plaintext for the affected tenant is wiped from L1 and L2 with
zeroize. Detection bounded as above.
No cached data from a shredded tenant is served after detection.

### 8. Capacity management

**Per-process limits**:

| Parameter | Default | Source |
|-----------|---------|--------|
| `max_memory_bytes` (L1) | 256 MB | env `KISEKI_CACHE_L1_MAX` or API |
| `max_cache_bytes` (L2) | 50 GB | policy ceiling or env `KISEKI_CACHE_L2_MAX` |

**Per-node limit** (CC-ADV-9 resolved):

`max_node_cache_bytes` (default: 80% of `$KISEKI_CACHE_DIR` filesystem
capacity). Enforced cooperatively: before inserting into L2, each
process sums total usage across all pool directories in
`$KISEKI_CACHE_DIR`. If total exceeds `max_node_cache_bytes`, the
insert is rejected (organic: evict first; pinned: staging error).
The disk-pressure check (90% filesystem utilization) remains as a
hard backstop.

**Capacity enforcement**:
- L1: strict LRU eviction at `max_memory_bytes`
- L2 organic mode: LRU eviction at `max_cache_bytes`
- L2 pinned mode: staging requests rejected with `CacheCapacityExceeded`
  when staged + proposed > `max_cache_bytes`. No eviction of pinned data.
- Combined pinned + organic: pinned chunks are never evicted by organic
  LRU. Organic eviction only considers non-pinned chunks.
- Node-wide: cooperative check against `max_node_cache_bytes` before
  any L2 insert.

### 9. Lifecycle

**Process start** (CC-ADV-1 resolved: crash recovery):
1. If `KISEKI_CACHE_POOL_ID` set: adopt existing pool (§6 handoff)
2. Otherwise: create new pool with CSPRNG `pool_id`
3. **Scavenge orphans**: scan all pool directories under
   `$KISEKI_CACHE_DIR/<tenant_id>/`, attempt flock on each `pool.lock`.
   If lock succeeds (no live holder), the pool is orphaned — zeroize
   all chunk files, delete directory. This catches prior crashes.
4. Resolve effective cache policy (§5)
5. Initialize L1 (empty `HashMap`)
6. Start background tasks: metadata TTL eviction, disk-pressure check,
   key health check (every `key_health_interval`), heartbeat RPC
   (every 60s for disconnect detection)
7. Cache operational

**Crash recovery service** (`kiseki-cache-scrub`):
A systemd one-shot service (or cron job) that runs on node boot and
every 60 seconds. Scans `$KISEKI_CACHE_DIR` for all tenant/pool
directories, wipes any whose `pool.lock` has no live flock holder.
This covers the case where no subsequent kiseki process starts on the
node after a crash.

**Steady state**:
- Reads: L1 → L2 (CRC32 verify) → canonical (decrypt + SHA-256 verify
  + store in L1/L2 with CRC32 trailer)
- Writes: straight to canonical; update local metadata cache
- Background: periodic L1 expired-entry eviction, L2 disk-pressure
  check, key health check, heartbeat RPC

**Disconnect (fabric unreachable)**:
- Reads from L1/L2 continue to be served (chunks are immutable)
- After `max_disconnect_seconds` with no answer that the tenant's key
  exists: wipe entire cache (I-CC6)
- On reconnect before threshold: resume normal operation

**Process exit (clean)**:
- Wipe L2 (zeroize all chunk files, delete pool directory)
- L1 freed with process memory (`Zeroizing` drop handles cleanup)
- Release flock on `pool.lock`

**Process exit (crash)**:
- L2 chunk files remain on NVMe (no zeroize opportunity)
- Next process start or `kiseki-cache-scrub` service detects orphaned
  pool via flock check and wipes it

### 10. Configuration surface

*As built (2027-01-02): a mount has the options of §12. C has `KisekiOptions`, Python the parameters of
`kiseki.Client`: `cache_dir`, `cache_mode`, `cache_max_bytes` and `cache_pool_id`. What they do not say comes
from `KISEKI_CACHE_DIR`, `KISEKI_CACHE_MODE`, `KISEKI_CACHE_L2_MAX` and `KISEKI_CACHE_POOL_ID`. A mode that is
unknown is an error.*

| Linkage mode | Configuration mechanism |
|-------------|----------------------|
| FUSE mount | Mount options: `-o cache_mode=organic,cache_l2_max=50G,cache_dir=/tmp/kiseki` |
| Rust API | `CacheConfig` struct passed to `Client::new()` |
| Python | `kiseki.Client(cache_mode="pinned", cache_l2_max=50*1024**3)` |
| C FFI | `kiseki_open()` with `KisekiCacheConfig` struct |
| Environment | `KISEKI_CACHE_MODE`, `KISEKI_CACHE_DIR`, `KISEKI_CACHE_L1_MAX`, `KISEKI_CACHE_L2_MAX`, `KISEKI_CACHE_META_TTL_MS`, `KISEKI_CACHE_POOL_ID` |

Priority: API/mount options > environment variables > policy defaults.
All client-set values are clamped to policy ceilings (§5).

### 11. Observability

Cache metrics exposed via the client's local metrics (not Prometheus —
client runs on compute nodes, not storage nodes):

| Metric | Type | Description |
|--------|------|-------------|
| `cache_l1_hits` | counter | L1 (memory) cache hits |
| `cache_l2_hits` | counter | L2 (NVMe) cache hits |
| `cache_misses` | counter | Cache misses (bypassed to canonical) |
| `cache_bypasses` | counter | Bypass mode reads (intentional non-cache) |
| `cache_errors` | counter | L2 I/O errors (bypassed to canonical per I-CC7) |
| `cache_l1_bytes` | gauge | Current L1 memory usage |
| `cache_l2_bytes` | gauge | Current L2 disk usage |
| `cache_staged_datasets` | gauge | Number of pinned datasets |
| `cache_staged_bytes` | gauge | Total bytes in pinned datasets |
| `cache_meta_hits` | counter | Metadata cache hits (within TTL) |
| `cache_meta_misses` | counter | Metadata cache misses (TTL expired or absent) |
| `cache_wipes` | counter | Full cache wipes (disconnect threshold, restart, crypto-shred) |
| `cache_l2_read_latency_us` | histogram | L2 NVMe read latency |
| `cache_l2_write_latency_us` | histogram | L2 NVMe write latency |

Metrics available via workflow advisory telemetry (scoped to caller)
and via local API (`cache_stats()`).

### 12. How it is built (amendment 2026-12-31, rev 4)

**What there was.** §1 to §11 were written before the mount worked through the server's POSIX verbs (ADR-042 §1.1). The modules
of `kiseki-client` had the parts, and nothing filled them: the cache held chunks by chunk id, and a client never learns one. So six proven functions
decided nothing. What the mount has instead is the kernel's page cache, which it keeps at an `open` only if the file has the version it had (ADR-013).

**What it is for.** Data that is read again and does not fit into memory, and data that is fetched before a job starts. What fits into memory
the kernel keeps already, so for a mount *the kernel is L1*. This section builds L2 for the mount, the policy, and the staging. The C and Python libraries
have the same L2 since 2027-01-02, if the program names a directory. They have no L1, as there is no kernel in front of them.

**K1. What is kept.** Parts of one version of a file, not chunks: the key is (namespace, file, version, number of the part). A part is 1 MiB, the last
one shorter. `Attr.version` is another number for each version of the content, so a part never changes, as a chunk does not. The client holds no
key of the tenant and cannot check a keyed chunk id (I-K10). The node does that when it opens the chunk, whose key depends on its content. The answer
has a SHA-256 of the bytes, and the client computes it again before it keeps them (gap G68).

**K2. The verb `ReadVersion`.** It is about one file, and is judged as a read. It is recorded as one if it asks for bytes, and else as a look at the attributes; the same switch turns both on (I-NG7). The question has a range, the version that is wanted, or none, and whether it is *strict*. The answer, 8 MiB at most, has the version of the object *that was read*,
its size, the bytes with their hash, and whether they may be kept (K4). If the file has another version than the one named, the answer has that version and no bytes.
- *Strict:* as `Read` does, it meets the barrier of `I-V3`, and first stores what was written to the file at this node. If something is still not stored then, the file has no version and nothing may be kept, and if a version was named there are no bytes: they could belong to another one. Every question for bytes is strict.
- *Not strict:* only with a length of 0, a *confirmation*. It meets the floor of an object read (`I-CS2`) and stores nothing. If something is not stored, the answer is "no version". It counts as a metadata operation, like `Getattr`.

An older server answers "unknown verb", which the mount told to programs as `EIO`. It is an outcome of its own now: the mount uses `Read`, keeps nothing, and tries again after 60 s.

**K3. Which version a read gets.** The kernel's pages belong to the file and not to who opened it. So the mount has *one state for each file*, whatever number of programs have it open: the version, when the question was asked that
gave it, and until when it counts. Beside it is the *label* of the pages: the version that all of them are of, or *unknown*. The rules:
1. An `open` asks as today, with the barrier of `I-V3`, and its answer is a *strict* one. If it is for reading, `Access` for READ and `Getattr` together confirm, counted from the earlier question. An `open` for writing only confirms nothing.
2. A strict answer replaces the state only if it was asked later than the strict answer that the state is from. Only a strict answer fills an empty state. If another verb named a version since it was asked, it counts only if it names the same one.
3. The state counts for `metadata_ttl_ms`, at most and by default 5 s (`metadata_entry_is_fresh`), clamped at the node and in the client. The next read after that asks for a confirmation, once for each file however many wait (if it fails, so do those that waited when it was asked, and one of the others asks once more), spread over the last tenth of the time.
4. The answer to a confirmation is compared with the state as it is when the answer comes. If it names the same version, the state counts for longer, from when the confirmation was asked for, and nothing else changes. If it names another or none, it proves nothing, since the node may be behind: the mount asks strictly.
5. Each change that this mount sends, whatever its outcome, clears the state before the file's lock is released, and an answer to a question that was asked before then is ignored. So does a wipe.
6. A read takes its version from the state once, and all its parts are of that version. If the server names another on the way, or none, the state is cleared and the read begins anew, and after three times it goes to the server without the cache.
7. `O_DIRECT` goes to the server always. So does a read of a file with writes of this mount that are not sent.
8. *Whenever the version in the state changes or is cleared, by whatever answer, the label becomes unknown under the same lock, and a count goes up.* From empty to a version is a change too. Answers can overtake each other, so a state may go back to an older version for a moment. The label keeps that from doing harm.
9. An `open` keeps the kernel's pages only if the label is the version of its own answer, and the state has that version too. Otherwise the kernel drops them itself, before the `open` returns to the program. The mount does not tell it to: that would wait for reads that no thread is left to fetch.
10. The label becomes the version of an `open` that dropped the pages with the first `read`, `write`, `flush` or `fsync` that carries the handle of this `open` (not with a `release`, which also comes if the kernel gave the `open` up), since the kernel is past the dropping then, and only if the count is what it was when the `open` was answered. Each `open` has a handle with a number of its own.

*Rules 8 to 10 also close a race that is there today:* the label was set when the `open` was answered, so a second `open` in the same instant could keep the old pages.

So a program that opens a file sees every write that was finished before, as without the cache (`I-V3`, close-to-open). An `open` never goes by the time in rule 3. That time bounds what a file shows that stays open, which
the kernel's pages do not do, and how long a withdrawn right to read still gets content. *A node may be behind by the floor of `I-CS2`, so the bound is the sum of the two:* 10 s by default. ADR-059 D11 allows pages to be shown to the same identity until the next `open`, so this is stricter.
While the servers cannot be reached, the cache serves until the time is over and no longer: `I-CC6` says when it is wiped, not that it may be served from.

**K4. Whether something may be kept.** The answer has one of three:
- *yes*;
- *no*: a policy says so, or HIPAA applies to the namespace or its tenant, or reads are recorded there (one from the cache would leave no record, I-NG7). The mount has one namespace, so it does what K11 says, and makes a new pool after the next *yes*. (The kernel's pages stay as they are today.)
- *cannot tell*: the node has not confirmed its copy of the control plane's state for a minute. Nothing is added, nothing is dropped, and what is there is served under K3 for at most 300 s, counted from when the question was asked that got the last *yes*. No answer at all counts as this.

The mount asks for the policy every 30 s, spread, for this reason, and to hear whose it is (K8). Anything else that changes in it counts from the next mount (I-CC10).
*How long a "no" takes:* a node's copy may be a minute old, so about 90 s for a mount that gets answers, and 60 s and 300 s for one that gets none.

**K5. The policy.** A cluster admin sets one for the cluster and a tenant's admin one for the tenant (`kiseki-admin cache`). Both hold: a switch is on if both say on, the modes are those in both, and a number is the smaller one. Where the cluster's admin has set nothing its level is the default, and what the tenant's admin has not set does not narrow. So a tenant's admin can only narrow: more than the default needs the cluster's admin first, and to take a setting back there gives no more than the default. `bypass`, which keeps nothing, is always allowed to a tenant, and to a mount that asks for it, whatever modes the policy has.
The fields: on or off, the modes, the most bytes for one mount, the time of K3, and whether staging is allowed. A change is on record before it holds (I-A7). There is no level for a project or a workload, since no credential names one (G62).
`is_cache_mode_allowed` judges each mode, and `resolve_effective_cache_mode` decides what the mount does with what it was started with. A mount that gets no answer when it starts keeps nothing, asks on, and takes the mode, the most bytes and the time from the first answer that is a *yes*: whose pool it is comes with it (K8). An earlier *no* or *cannot tell* decides nothing for good. The defaults are those of `I-CC9`: organic, 10 GB, no staging.
No policy is kept on disk: a mount serves nothing before a server has confirmed the tenant's key, so it reaches one.

*As built (2026-12-31):* an answer that carries attributes and names another version than the state clears the state, since something was finished in between. So a program that asks for the size of a growing file reads up to it at once.

**K6. Off unless there is a directory.** A mount keeps nothing on a disk unless it is given `--cache-dir`. That puts content of a tenant on a compute node's disk, and whoever runs the node decides that.
The directory and all above it must belong to the user of the mount or to root, and nobody else may write to them, except where the sticky bit is set. They are opened one after the other, and no symbolic link is followed.

**K7. The files are sealed.** §1 keeps plaintext. A process that is killed leaves it there, also after a shred, until something wipes it, and an SSD keeps overwritten data (CC-ADV-1, CC-ADV-10). So each file is sealed with AES-256-GCM
under a key that is only in the memory of the process that has the pool. The tenant, whose pool it is (K8), what the part is (K1) and its length are authenticated. The nonce is a counter under that key. The CRC32 of `I-CC13` stays, before the seal.
The process writes no core dump, and no other process of the user can read its memory unless the system allows that to root. With a pool it locks its memory, or says in a warning that it may not, and that a swap that is not encrypted can get the key. *This makes I-CC2 and I-CC12 stronger.* What a file on the disk held needs no overwriting then: without the key it says nothing.
*As built (2027-01-02), in the C and Python libraries:* the program is somebody else's, so the library neither forbids its core dumps nor locks its memory. The page of the key is locked and left out of core dumps, here and in a mount. That is what I-CC2 and I-CC12 rest on. If it cannot be locked, `open` with a cache directory fails, since nobody would read a warning.

`can_serve_chunk_from_cache` decides twice: whether a part that was fetched is kept (did its hash match), and whether one is served (did it open, does its CRC match, has the pool been wiped meanwhile).

**K8. A pool** is of one tenant, *one identity* and one mount: `<dir>/<pool id>/`, right below the directory, since users of one tenant can make nothing in each other's. *Whose* it is stands in what each file authenticates: 16 bytes that the server derives under a key of the tenant from the tenant and the identity, or from the certificate's name if there is none, and says with the policy (ADR-059 D11, I-Acc6). That name is the tenant's, so clients without an identity of a tenant share one: they have the same rights. It is no plain hash, from which who guesses a name could tell it (I-Acc8). A mount of another identity does not get the pool. The answer to each question for the policy says whose it is. If that changes while the mount runs, since its certificate was replaced, it does what K11 says at once, and then begins a new pool, if it can.
A process of the same user that means harm is outside this model: it could as well read the memory of the program.
- A pool is made under another name, locked, and then renamed. The lock is held while it lives. A mount that starts removes the pools of its user that nobody holds, also those that never got their name, after ten minutes. `kiseki-client cache --scrub` does so for all that it may remove, thus as root for everybody; the guide has a timer for it.
- The index is in memory and has a part only once it was written whole. Its file is named by its nonce, which says nothing. What does not fit (`l2_entry_fits_capacity`) makes room first: the part that was not used for longest goes, never a pinned one. Parts of a version that was replaced go first, pinned or not.
- Each pool keeps its size in one file. All pools of the directory that can be read take at most 80 % of the file system together, and nothing is written while it is more than 90 % full. Any user can write what they like about their own pool, so the others count for no more than what is used on the file system without this pool, and 1024 names are looked at.
- `--scrub` also cleans a directory that is not safe in the sense of K6. It follows no link, and leaves a directory alone that has anything in it that a pool does not have.
- Any error of the cache is a miss (`I-CC7`): the read goes to the server. A disk that gives no answer for 2 s is one, and is left alone for 30 s. The end of a mount waits until the files are gone, but no longer than 5 s without one going; what stays is sealed, and the next mount removes it.
- Files are read, opened and written on at most 16 threads of their own, with at most 256 waiting. Beyond that it is a miss, or the part is not kept.
- Opening a part takes 0.70 ms on one thread, and eight threads open 6.1 GiB in a second (release build, NVMe, 2026-12-31). A program that reads in steps of 128 KiB has the kernel ask eight times for each part. So the content of the parts that were opened last stays in memory, 8 MiB of it and at most 64 parts (`l1_needs_eviction`), and goes with the key (K11). A program that reads 4 KiB here and there still has a whole part opened each time.

**K9. What is worth keeping.** A part is fetched whole once more than half of it was asked for within the last minute, counted over all reads, if the part before it was read last, or if it is the first part of a file that is read from its start. Else a program that reads 4 KiB here and there would fetch 256 times what it asks for.
One fetch is under way for each part, and other reads of it wait for that one. The bytes go to the kernel first, and to the disk afterwards, with at most 64 MiB waiting, counted from the start of a fetch; beyond that only what was asked for is fetched, and not kept. After a part found no room, or the disk failed, nothing is fetched whole for 5 s. A file of which a part could not be had within 10 s is left out for as long. The error of a whole part is not told to a program that wanted some bytes of it: they are asked for.
In a mount of the mode *pinned* nothing is kept because it was read, only what was staged (K10): nothing would make it go. A file that had another version three times in one read is read without the cache for 5 s.

**K10. Staging.** `kiseki-client stage --dataset PATH --cache-dir DIR …` takes the options of a mount, walks the tree below the path (`staging_within_bounds`: 10 levels, 100,000 files, and whether it is allowed), and fetches each part
with `ReadVersion` into a pool, pinned, at most 16 at once. It ends with an error, and leaves nothing, if the tree is too large, the pool too small, or `--timeout` over. Then it prints the pool's id and stays; with `--daemon` it goes to the background first, before there is a key, and
the caller goes on once all is staged. It runs as the user of the mount, not as root.
- *Handing it over.* §6 has the mount take a lock that the other process holds, which no lock allows. The holder of a pool listens on a socket beside it (mode 0600; it asks the kernel for the user of the other side, and the other for whose pool it wants). A mount with
  `KISEKI_CACHE_POOL_ID` asks there. The holder stops its writer, and never writes again, also if the connection breaks. Then it sends the open file of the lock, the key and the list, and ends, whether they arrive or not. The mount makes a key of its own for what it writes, and uses the other only to open. So no counter is handed over and no nonce is used twice.
- Who comes second, or finds nobody, gets a new pool and a warning.
- `stage --status`, `--release PATH` and `--release-all` ask the same socket, whoever holds the pool.
- `stage --refresh` asks the holder to fetch what has changed since. After a kill nothing can be used again, since the key is gone.
- While it waits, the staging process watches the tenant's key and asks for the policy as a mount does, until it has handed the pool over. K4 and K11 hold for it.
- *A staged copy counts only while it is the current version.* `I-CC11` had it serve the old version until it is released, on purpose (CC-ADV-8). On a mount that would show a file as it was before a finished write, against `I-V3`, which is a lemma of the theorem, and `I-CC11` is not. A file that was changed since is read
  from the server. *What is lost:* a job whose dataset is rewritten halfway sees old and new files. Who wants one state for all epochs writes a new dataset under another name.

*As built (2027-01-01):*
- Staging needs the policy's switch for it, and that one of *organic* and *pinned* is allowed. So an admin can let only what was staged be kept: then a mount that was given a pool has the mode *pinned*, and one that was not keeps nothing. The switch is also about having the pool: if it is off when the mount asks, the mount does not take it.
- The staging program asks as a mount does. A *no* is an error at once. Without any answer it waits 60 s, also in the middle of the work.
- Levels are the names below the path, of files and of directories, ten at most. At most 100,000 files and as many directories, and one directory may have twice as many names. Symbolic links below the path are left out, and to stage one is an error.
- A file that is being written is looked at three times, half a second apart, and then it is an error.
- The socket is `<pool id>/socket`. It is there once all is staged, and the listening socket goes to the mount with the lock, so whoever asks finds one of the two. Each side asks the kernel whether the other is of the same user; root is not.
- The mount says for which tenant and for whose identity it asks, and how much it may keep. It gets nothing if one of the first two is another, if the pool holds more than that, or if a mount has the pool. It also says which bucket it mounts, and gets nothing that was staged from another: it would not hear of a *no* for that one (K4). A mount never hands a pool on. It asks once, for its first pool.
- All files of a dataset are fetched before any of an older state of it goes, and a refresh that fails leaves what there was. One staging or refresh runs at a time, and nothing is released during it. If the pool is given to a mount meanwhile, the refresh ends and what it had fetched goes.
- Sixteen may ask at once. What one side says has to arrive within 10 s as a whole, or it is given up.
- A signal is heard during the work, and so is the end of whoever started a staging in the background. Both leave nothing. The program in the background has no open file and no directory of its caller.
- If the pool is lost on its way to the mount, its files go half a minute later, when its program has ended.
- What two datasets share stays until both are released. Once nothing is staged any more, the staging program ends and its pool goes.

**K11. The wipe.** The key watch forgets the pool's keys at the moment when it closes the mount (`I-CC12`, `I-CC6`), and drops what waits to be written. What waits for the disk has neither content nor a key. No opening of a part begins after that, one under way ends without an answer, and what is on its way belongs to a pool that is gone and cannot enter the next one. A key that is just being handed over (K10) is the exception: it lives until the other side has it, at most 10 s for each side, and then the mount's own watch decides. The files are removed afterwards, and nothing waits for that. If the mount goes on later, it has a new pool.

**What it costs.** One confirmation each 5 s for each file that is being read. It asks one node, which looks into its own store, and asks the shard's leader if it did not lately (`I-CS2`). Each part is hashed twice and sealed once. It is to be measured with many mounts before the defaults stand.

**Upgrading.** All nodes first, then the first policy: an older node does not know the command and stops its control plane. After a step back nobody knows an "off", so it is not done.

**Not built:** L1 in the library (a mount has the opened parts of K8 and the kernel's pages), the levels below a tenant, a policy for the two times of §7 (options of the mount, as today), use counts in the LRU, a message at a shred (the check every 30 s decides), the counters of §11 in the workflow telemetry, namespaces in TrustedCompute (when there are any, they are a *no* of K4, F-NG5).

**In three parts:** the verb and the policy (server); the pool and the mount; the staging.

## Consequences

### Positive

- Repeat reads served from local NVMe: order-of-magnitude latency
  reduction for training datasets, inference weights, simulation input
- Staging API with scheduler handoff eliminates thundering-herd on
  job start
- Three modes match the three dominant workload patterns precisely
- Plaintext cache means cache hits avoid decryption cost entirely
- Policy model reuses existing `TenantConfig` distribution — no new
  subsystem
- Content-addressed chunk immutability makes cache correctness simple
  (I-C1 is the foundation)
- Crash recovery via flock-based orphan detection + scrubber service

### Negative

- Plaintext on local NVMe is a security surface. Mitigated by zeroize,
  file permissions, wipe-on-exit, crash scrubber, and ephemeral-only
  semantics (I-CC2, I-CC8). Residual FTL risk documented.
- Metadata TTL introduces a staleness window including for deleted
  files. Mitigated by short default (5s) and write-through for own
  writes (I-CC3, I-CC5)
- L2 NVMe cache competes with application use of local NVMe (e.g.,
  scratch, checkpoint). Mitigated by configurable per-process ceiling,
  per-node ceiling, and disk-pressure backoff (§8)
- No cross-process chunk sharing within a tenant means duplicate chunks
  when multiple jobs for the same tenant run on the same node. Accepted
  trade-off: simplicity over hit-rate optimization

### Neutral

- Bypass mode has zero overhead (no cache code on read path)
- Staging is idempotent and resumable
- Cache wipe on long disconnect is conservative but safe
- Policy distribution via data-path gRPC works in all deployment
  topologies (no gateway or control plane access required)

## Adversarial findings

| ID | Severity | Section | Finding | Resolution |
|----|----------|---------|---------|------------|
| CC-ADV-1 | Critical | §1, §9 | Crash leaves plaintext on NVMe unreachable by zeroize. Process crash skips the exit wipe path. | Resolved: startup scavenger wipes orphaned pools (flock detection). `kiseki-cache-scrub` systemd/cron service runs on boot + every 60s for nodes where no subsequent kiseki process starts. Residual FTL risk documented. §9 updated. |
| CC-ADV-2 | Critical | §7 | Crypto-shred detection has no reliable delivery path. Advisory channel is best-effort. | Resolved: periodic key health check (default 30s) as primary detection. Advisory channel as fast path. KMS error on next operation as tertiary. Unreachability falls through to disconnect timer (I-CC6). Maximum detection latency: `min(key_health_interval, max_disconnect_seconds)` = 30s default. §7 updated, I-CC12 revised. |
| CC-ADV-3 | High | §1 | L2 read verification unspecified. Full SHA-256 on every read too expensive for training throughput. | Resolved: CRC32 trailer on each L2 chunk file, verified on read. SHA-256 only at fetch time. CRC32 catches bit-flips at ~1 GB/s cost. CRC mismatch → bypass canonical + delete entry. New I-CC13. §1 updated. |
| CC-ADV-4 | High | §1 | `cache.lock` flock contradicts separate-pool semantics for concurrent same-tenant processes. | Resolved: per-process `pool_id` subdirectory (128-bit CSPRNG). Each process has own `pool.lock`. No contention between concurrent processes. L2 layout updated in §1. |
| CC-ADV-5 | High | §6 | Staging CLI is separate process — workload's wipe-on-start destroys staged data. | Resolved: staging daemon holds flock; workload adopts pool via `KISEKI_CACHE_POOL_ID` env var instead of creating new pool. Handoff mechanism specified in §6. I-CC8 revised to include adoption path. |
| CC-ADV-6 | High | §5 | Policy resolution via gateway unreachable in some topologies. | Resolved: primary path is `GetCachePolicy` RPC on data-path gRPC channel to any storage node. No gateway or control plane access required. Fallback chain: data-path → gateway → persisted last-known → conservative defaults. §5 updated. |
| CC-ADV-7 | Medium | §3, §4 | Metadata TTL authority doesn't explicitly cover file deletion case. | Resolved: I-CC3 text now explicitly states that serving data for a deleted file within TTL is an accepted consequence. I-CC5 updated to cover deletion. §3 updated. |
| CC-ADV-8 | Medium | §2 | Pinned mode has no mechanism to detect canonical dataset updates. | Resolved: documented as intentional. Pinned mode stages a point-in-time snapshot. Update requires explicit release + re-stage. §2 updated. |
| CC-ADV-9 | Medium | §8 | No aggregate capacity enforcement across processes on same node. | Resolved: `max_node_cache_bytes` policy attribute (default 80% of cache filesystem). Cooperative enforcement: each process sums all pools before inserting. Disk-pressure 90% as hard backstop. §8 updated, policy table updated. |
| CC-ADV-10 | Medium | §1 | NVMe FTL retains physical copies after software zeroize. | Resolved: acknowledged as residual risk. Recommended hardening: OPAL/SED NVMe with per-boot key rotation. §1 updated. |
| CC-ADV-11 | Medium | §6 | Staging conflates namespace path with single composition. | Resolved: staging flow now specifies recursive directory enumeration with `max_staging_depth` (default 10) and `max_staging_files` (default 100,000). §6 flow updated. |
| CC-ADV-12 | Low | §4 | I-CC3, I-CC4, I-CC5 partially overlap. | Resolved: I-CC3 and I-CC4 consolidated into single I-CC3 covering freshness, authority, and deletion case. I-CC5 retained as the externally-facing staleness guarantee. Invariant table updated. |
| CC-ADV-13 | Low | §9 | Disconnect detection mechanism unspecified. | Resolved: defined as "no successful RPC to any canonical endpoint for `max_disconnect_seconds` consecutive seconds." Client maintains `last_successful_rpc` timestamp. Background heartbeat every 60s. I-CC6 updated with detection mechanism. |
| CC-ADV-14 | Low | §11 | Missing L2 read/write latency metrics. | Resolved: added `cache_l2_read_latency_us` and `cache_l2_write_latency_us` histograms to metrics table. §11 updated. |

## Invariant impact

| Invariant | Impact |
|-----------|--------|
| I-C1 | Foundation: chunk immutability enables the cache. No change to I-C1. |
| I-K1, I-K2 | Unchanged: plaintext never leaves the compute node. Cache stores plaintext locally, same trust domain as process memory. |
| I-WA18 | Reused: cache policy changes apply prospectively. |
| I-WA7 | Reused: scope narrowing pattern for policy hierarchy. |

## New invariants

| ID | Invariant |
|----|-----------|
| I-CC1 | A chunk in pinned or organic mode is served from cache if and only if (a) the chunk was fetched from canonical and verified by chunk_id content-address match (SHA-256) at fetch time, and (b) no crypto-shred event has been detected for that tenant since fetch. Chunks are immutable in canonical (I-C1); therefore a verified chunk remains correct indefinitely absent crypto-shred. |
| I-CC2 | Cached plaintext is overwritten with zeros (zeroize) before deallocation, eviction, or cache wipe. File-level: overwrite contents before unlink. Memory-level: `Zeroizing<Vec<u8>>` for L1 entries. This provides logical-level erasure; physical-level erasure on flash storage requires hardware encryption (OPAL/SED). |
| I-CC3 | File→chunk_list metadata mappings are served from cache only within the configured TTL (default 5s). After TTL expiry, the mapping must be re-fetched from canonical. Within the TTL window, the cached mapping is authoritative: it may serve data for files that have since been modified or deleted in canonical. This is the sole freshness window in the cache design — chunk data itself has no TTL. |
| I-CC5 | Metadata TTL is the upper bound on read staleness. A file modified or deleted in canonical is visible to a caching client within at most one metadata TTL period (default 5s). |
| I-CC6 | Cached entries remain authoritative across fabric disconnects shorter than `max_disconnect_seconds` (default 300s). Beyond this threshold, the entire cache (L1 + L2) is wiped. Disconnect defined as: no answer that the tenant's key still exists for the threshold duration, counted from when the last such answer was asked for (amended 2026-12-24). |
| I-CC7 | Any local cache error (L2 I/O failure, CRC32 mismatch, metadata lookup failure) bypasses to canonical unconditionally. The cache never serves data it cannot verify. |
| I-CC8 | The cache is ephemeral. On process start, the client either creates a new L2 pool (wiping orphaned pools detected via flock) or adopts an existing pool via `KISEKI_CACHE_POOL_ID`. A `kiseki-cache-scrub` service runs on node boot and periodically to clean orphaned pools from crashed processes. |
| I-CC9 | When effective cache policy is unreachable at session start, the client operates with conservative defaults (cache enabled, organic mode, 10 GB ceiling, 5s metadata TTL). Policy is fetched via data-path gRPC (primary), gateway (secondary), persisted last-known (tertiary), or conservative defaults (fallback). |
| I-CC10 | Cache policy changes apply to new sessions only. Active sessions continue under session-start policy (consistent with I-WA18). |
| I-CC11 | Staged chunks are fetched from canonical, verified by content-address, and stored with pinned retention as a point-in-time snapshot. The staged version is immutable in the cache regardless of canonical updates. To pick up updates, the user must explicitly release and re-stage. Staging enumerates directory trees recursively up to `max_staging_depth` (10) and `max_staging_files` (100,000). |
| I-CC12 | On crypto-shred event, all cached plaintext for the affected tenant is wiped from L1 and L2 with zeroize. Detection via periodic key health check (default 30s), advisory channel notification, or KMS error on next operation. Maximum detection latency: the larger of `key_health_interval` and `max_disconnect_seconds` (amended 2026-12-24). |
| I-CC13 | L2 cache entries are protected by a CRC32 checksum computed at insert time and stored as a 4-byte trailer. On L2 read, the CRC32 is verified before serving. Mismatch triggers bypass to canonical and L2 entry deletion. |

## Spec references

- `specs/features/native-client.feature` — cache hit/invalidation/staging scenarios (extend)
- `specs/features/control-plane.feature` — cache policy distribution scenarios (extend)
- `specs/invariants.md` — add I-CC1 through I-CC13
- `specs/ubiquitous-language.md` — add cache-specific terms
- `specs/failure-modes.md` — add F-CC1 through F-CC4
- `specs/assumptions.md` — add A-CC1 through A-CC4
