# Client Cache & Staging

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

ADR-031 specifies a client-side cache that keeps decrypted plaintext
chunks on compute-node local NVMe, shared across FUSE, FFI, Python and
native Rust. The cache **library** ships in `kiseki-client`
(`cache.rs`, `staging.rs`, `policy.rs`). Most of the behaviour around it
(fetching, staging, policy, crash cleanup, and use by the FUSE mount) is
**not wired**.

This page has two parts: **What ships today** (verified against the
source) and **Designed (ADR-031), not built**, which keeps the design so
it can be built against.

> **Warning** — `kiseki-client cache --wipe` does **not** wipe existing
> cache pools. Each invocation creates a fresh, empty pool and wipes only
> that one. Cached plaintext left behind by a crashed Python or FFI
> process stays on disk until it is removed by hand. Recorded in
> [`specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) §2.

## What ships today

### Who uses the cache

| Access mode | Uses `CacheManager`? |
|-------------|----------------------|
| FUSE mount (`kiseki-client mount`) | **No.** `KisekiFuse::new` takes no cache; `--cache-mode` and `--cache-dir` have no effect |
| Python bindings (`kiseki.Client`) | Yes, one pool per `Client`. The bindings have no read path that fills it |
| C FFI (`kiseki_open` …) | Yes, one cache per handle; `kiseki_read` consults it |
| `kiseki-client cache --stats` / `--wipe` | Builds a new `CacheManager` each run (see warning) |

### Storage tiers

| Tier | Backing | Default capacity | Behaviour |
|------|---------|------------------|-----------|
| L1 | In-memory map of `Zeroizing<Vec<u8>>` | 256 MiB | LRU eviction of non-pinned entries; plaintext zeroed on drop |
| L2 | Files under the pool directory | 50 GiB | Plaintext plus a CRC32 trailer, verified on read; files `0600`. **No eviction**: an insert that would exceed capacity fails with "L2 cache capacity exceeded" |

Bypass mode creates no L2 pool and serves every lookup as a miss. The
metadata cache (file → chunk list) has a TTL; the default is 5 s.

### Pool layout

```
<cache_dir>/                    # default /tmp/kiseki-cache
  default-tenant/
    <nanos-hex>-<pid-hex>/      # one pool per CacheManager
      chunks/<prefix>/<chunk_id_hex>
      meta/
      staging/<namespace_path with / replaced by _>.manifest
```

The pool ID is derived from wall-clock nanoseconds and the process ID. It
is not random. The tenant directory is always `default-tenant`. No
`pool.lock` is held.

`wipe()` (Python `close()`/`wipe()`, FFI `kiseki_close`) clears L1 and
overwrites each L2 chunk file with zeros before unlinking it.

### Staging

Staging today **records intent only**: nothing is fetched.

```bash
kiseki-client stage --dataset /training/imagenet [--timeout <seconds>]
kiseki-client stage --status
kiseki-client stage --release /training/imagenet
kiseki-client stage --release-all
```

`--dataset` writes a manifest with zero chunks under
`<cache_dir>/default-tenant/pool/staging/` and prints "Staging request
recorded … actual chunk pre-fetch requires a running gateway
connection". `--timeout` is parsed and ignored. `--status` lists the
recorded manifests (path, chunk count, bytes).

The same holds for the library APIs:

- **Rust**: `StagingManager::record_staged(path, &chunk_ids, bytes)`,
  `list()`, `release(path)`, `release_all()`. `CacheManager` has no
  staging methods.
- **Python**: `client.stage(path)` raises `NotImplementedError`; see
  [Python SDK](python-sdk.md).
- **C FFI**: `kiseki_stage(handle, path, timeout_secs)` returns
  `KISEKI_NOT_CONNECTED`, as `kiseki_read`, `kiseki_write` and `kiseki_stat` do:
  the library does not talk to a cluster yet. `kiseki_release(handle, path)`; `kiseki_cache_stats(handle, &stats)`.
  There is no `kiseki_stage_status`.

### Configuration

The `kiseki-client` CLI (`stage`, `cache`) reads:

| Variable | Default |
|----------|---------|
| `KISEKI_CACHE_DIR` | `/tmp/kiseki-cache` |
| `KISEKI_CACHE_MODE` | `organic` (`pinned`, `bypass`; anything else → `organic`) |
| `KISEKI_CACHE_L1_MAX` | 268435456 (256 MiB), plain byte count |
| `KISEKI_CACHE_L2_MAX` | 53687091200 (50 GiB), plain byte count |

The Python bindings take constructor arguments and read no environment
variables. Rust callers build a `CacheConfig`:

```rust
let config = CacheConfig {
    mode: CacheMode::Pinned,
    cache_dir: PathBuf::from("/local-nvme/kiseki"),
    max_cache_bytes: 100 * 1024 * 1024 * 1024,
    metadata_ttl: Duration::from_secs(5),
    ..CacheConfig::default()
};
let cache = CacheManager::new(&config)?;
```

No values are clamped to any policy today.

## Designed (ADR-031), not built

Everything in this section is the ADR-031 design. The pieces that exist
as library code with no production caller are marked.

### Architecture

```
canonical (fabric) -> decrypt -> cache store (NVMe) -> serve to caller
                                     ^
                           cache hit path (no fabric, no decrypt)
```

Read path: L1 → L2 (CRC32 check) → canonical (decrypt + SHA-256 verify +
store in L1/L2). The FUSE mount is meant to use this path; today it does
not use the cache at all.

### Pools and security model

- Pools keyed by tenant (`<tenant_id_hex>/<pool_id>`), with a 128-bit
  CSPRNG pool ID and a `pool.lock` flock proving the owner is alive.
  Today the directory is `default-tenant`, the ID is time+pid, and there
  is no lock.
- L2 wiped on process exit and on long disconnect.
- Orphaned pools from crashes cleaned up on the next process start and by
  a `kiseki-cache-scrub` systemd one-shot (on boot and every 60 s).
  `scrub.rs` and `staging::find_orphaned_pools` exist, but nothing calls
  them and there is no `kiseki-cache-scrub` binary.

### Cache modes

- **Pinned**: chunks retained until explicit release; populated by
  staging or first access; staging is a point-in-time snapshot; staging
  beyond capacity returns `CacheCapacityExceeded`.
- **Organic**: LRU with usage-weighted retention; frequently accessed
  chunks promoted to L1. L2 eviction by last access, weighted by access
  count. (Today L1 evicts LRU and L2 does not evict at all.)
- **Bypass**: no L1/L2 use. (Shipped.)

### Staging flow

1. Resolve `namespace_path` to compositions via canonical. Directories
   are enumerated recursively up to `max_staging_depth` (10) and
   `max_staging_files` (100,000).
2. Extract the full chunk list.
3. For each chunk not already in L2: fetch, decrypt, verify the content
   address (SHA-256), and store it pinned in L2.
4. Write a manifest of compositions and chunk IDs.
5. Report progress. Staging is idempotent and resumable.

### Slurm and Lattice handoff

The design: a prolog runs `kiseki-client stage --dataset … --daemon`,
which holds the pool's `pool.lock` and prints a pool ID. The workload
sets `KISEKI_CACHE_POOL_ID` and adopts the pool. An epilog releases it
with `stage --release-all --pool …`. Lattice injects the pool ID after
parallel staging. **None of `--daemon`, `--pool` or
`KISEKI_CACHE_POOL_ID` exists today.** `staging::can_adopt_pool` exists
with no caller.

### Policy hierarchy

Cache policy is designed to follow the quota distribution mechanism
(`TenantConfig`):
cluster default → org → project → workload → session selection. Each
level narrows its parent.

| Attribute | Admin levels | Client selectable | Default |
|-----------|-------------|-------------------|---------|
| `cache_enabled` | cluster, org, project, workload | No | `true` |
| `allowed_modes` | cluster, org | No | {pinned, organic, bypass} |
| `max_cache_bytes` | cluster, org, workload | Up to ceiling | 50 GB |
| `max_node_cache_bytes` | cluster | No | 80% of cache FS |
| `metadata_ttl_ms` | cluster, org | Up to ceiling | 5000 |
| `max_disconnect_seconds` | cluster | No | 300 |
| `key_health_interval_ms` | cluster | No | 30000 |
| `staging_enabled` | cluster, org | No | `true` |
| `mode` | workload (default) | Yes (within allowed) | organic |

Resolution order:

1. `GetCachePolicy` RPC on the data-path channel. The servers answer it, and `kiseki-admin cache` sets
   the policy ([CLI](../api/cli.md#cache)); **no client asks yet**.
2. The gateway's cached `TenantConfig`.
3. Last-known policy in the pool's `policy.json`.
4. Conservative defaults: organic/bypass only, 10 GB, 5 s TTL, staging
   disabled.

`policy::resolve_policy`, `apply_policy` and `persist_policy` implement
steps 3-4 and the clamping, but have no production caller. Priority is
designed as API/mount options > environment > policy defaults, with
every client value clamped to the policy ceilings.

### Invalidation

- **Metadata**: TTL only (default 5 s); write-through updates the local
  metadata cache for read-your-writes within a process.
- **Crypto-shred**: on KEK destruction, wipe all cached plaintext for
  that tenant. Detection by a periodic question to the gateway (default
  every 30 s).
- **Disconnect**: wipe everything if nothing confirms the tenant's key
  for `max_disconnect_seconds` (default 300 s).

`policy::check_key_health_and_wipe` and `check_disconnect_and_wipe` exist
but nothing calls them. Today no crypto-shred or disconnect wipe happens.

### Capacity management

| Limit | Scope | Default | Designed enforcement |
|-------|-------|---------|-------------|
| `max_memory_bytes` (L1) | per process | 256 MiB | Strict LRU eviction (shipped) |
| `max_cache_bytes` (L2) | per process | 50 GiB | LRU (organic), reject (pinned). Today: reject in all modes |
| `max_node_cache_bytes` | per node | 80% of cache FS | Cooperative check before L2 insert |
| Disk-pressure backstop | per node | 90% utilisation | Hard backstop |
