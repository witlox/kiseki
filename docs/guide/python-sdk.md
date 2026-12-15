# Python SDK

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Kiseki has Python bindings via [PyO3](https://pyo3.rs/) in
`crates/kiseki-client/src/python.rs`, enabled with the `kiseki-client`
crate's `python` feature. They expose the client cache library, staging
bookkeeping and workflow-advisory session IDs. They do **not** expose
data reads or writes: workloads read through a [FUSE mount](fuse-mount.md)
or the S3/NFS gateways.

This page has two parts: **What ships today** (verified against
`python.rs`) and **Designed (ADR-031), not built**.

## What ships today

### Building

There is no `pyproject.toml` for the bindings, and no CI job builds them.
The PyO3 module is declared as `kiseki` (`#[pymodule] fn kiseki`), while
the Rust library is named `kiseki_client`. The build recipe below has not
been verified. Treat it as a starting point:

```bash
pip install maturin
maturin develop -m crates/kiseki-client/Cargo.toml --features python
```

### `kiseki.Client`

```python
import kiseki

client = kiseki.Client(
    cache_mode="organic",           # "pinned", "organic", or "bypass"
    cache_dir="/tmp/kiseki-cache",  # L2 directory
    cache_l2_max=50 * 1024**3,      # L2 max bytes (default: 50 GiB)
    meta_ttl_ms=5000,               # metadata TTL in ms (default: 5000)
)
```

| Parameter | Type | Default | Behaviour |
|-----------|------|---------|-------------|
| `cache_mode` | `str` | `"organic"` | `"pinned"`, `"bypass"`; **any other string silently becomes `"organic"`** |
| `cache_dir` | `str` | `"/tmp/kiseki-cache"` | A new pool directory `<cache_dir>/default-tenant/<id>/` is created per `Client` (except in bypass mode) |
| `cache_l2_max` | `int` or `None` | `None` → 50 GiB | L2 capacity in bytes |
| `meta_ttl_ms` | `int` | `5000` | Metadata cache TTL |

The constructor reads **no environment variables**. Values are not
clamped to any tenant or cluster policy.

| Method | What it does today |
|--------|--------------------|
| `stage(namespace_path) -> None` | Records a staging entry with **no chunks**. Nothing is fetched. |
| `stage_status() -> list[str]` | Paths recorded by `stage()` |
| `release(namespace_path) -> None` | Removes the entry and invalidates its recorded chunks (none, since `stage()` records none) |
| `release_all() -> None` | Same, for all entries |
| `cache_stats() -> CacheStatsView` | Counters of this client's cache instance |
| `cache_mode() -> str` | `"pinned"`, `"organic"` or `"bypass"` |
| `declare_workflow() -> int` | Returns a 128-bit workflow ID from a local `ClientAdvisory` session |
| `end_workflow(workflow_id) -> None` | Ends that local session |
| `wipe() -> None` | Wipes L1 and this client's L2 pool. Zeroizes L1 entries on drop and L2 chunk files before deletion |
| `close() -> None` | Same as `wipe()` |

Nothing in the bindings puts chunks into the cache. The Python API has no
read path, so the hit and miss counters stay at zero unless other code in
the same process uses this cache instance.

### `kiseki.CacheStatsView`

Read-only attributes: `l1_hits`, `l2_hits`, `misses`, `l1_bytes`,
`l2_bytes`, `wipes` (all `int`). `repr()` is
`CacheStats(l1_hits=…, l2_hits=…, misses=…, l1_bytes=…, l2_bytes=…, wipes=…)`.

### Example

```python
import kiseki

client = kiseki.Client(cache_mode="pinned", cache_dir="/local-nvme/cache")
wf_id = client.declare_workflow()
try:
    # ... training loop reads from a FUSE mount, e.g. /mnt/kiseki/... ...
    print(client.cache_stats())
finally:
    client.end_workflow(wf_id)
    client.close()
```

## Designed (ADR-031), not built

The ADR-031 design gives the Python client the full cache and staging
behaviour described in [Client Cache & Staging](client-cache.md):

- **Staging** that resolves a namespace path to compositions, recursively
  enumerates directories (up to depth 10 and 100,000 files), fetches and
  verifies every chunk, and pins it in L2. Staging would be idempotent
  and resumable.
- **Environment overrides** `KISEKI_CACHE_MODE`, `KISEKI_CACHE_DIR`,
  `KISEKI_CACHE_L1_MAX`, `KISEKI_CACHE_L2_MAX`, with constructor
  parameters taking priority. These variables are read today only by the
  `kiseki-client` CLI, not by the bindings.
- **Policy clamping**: client-set values clamped to the effective tenant
  and cluster policy ceilings. `policy.rs` has the resolution and
  clamping functions, but nothing in production calls them.
- **Advisory integration**: workflow IDs correlated with the server's
  `WorkflowAdvisoryService` for telemetry feedback. Today
  `declare_workflow()` makes a local ID only.
- **Staging handoff** via a cache-pool ID (`KISEKI_CACHE_POOL_ID`). Not
  present in code.
