# Python and C

**Neither library reads or writes objects.** Programs in Python and C use a
[FUSE mount](fuse-mount.md), or [S3](s3.md) with any S3 library. This page says what the two
libraries have.

## C

The header is `crates/kiseki-client/include/kiseki_client.h`, the library `libkiseki_client`.
Both are in the client archive of a release. To build it:

```bash
cargo build --release -p kiseki-client --features ffi
cc my_program.c -Icrates/kiseki-client/include -Ltarget/release -lkiseki_client
```

| Function | What it does |
|---|---|
| `kiseki_open(seed, &handle)` | Makes a handle with a cache in this process. It does not connect to `seed` |
| `kiseki_close(handle)` | Frees it and removes its cache |
| `kiseki_read`, `kiseki_write`, `kiseki_stat` | Return `KISEKI_NOT_CONNECTED` |
| `kiseki_stage`, `kiseki_release` | Return `KISEKI_NOT_CONNECTED`. Use [`kiseki-client stage`](client-cache.md#staging) with a mount |
| `kiseki_cache_stats(handle, &stats)` | The counters of that cache. Hits stay at zero, as nothing fills it |

The header also has a small C++ class, `kiseki::Client`, around the same functions. `kiseki_open`
reads three variables:

| Variable | Default | |
|---|---|---|
| `KISEKI_CACHE_MODE` | `organic` | `organic`, `pinned` or `bypass` |
| `KISEKI_CACHE_DIR` | `/tmp/kiseki-cache` | The directory of the cache |
| `KISEKI_CACHE_L2_MAX` | 50 GiB | Its size in bytes |

## Python

The module `kiseki` (feature `python` of the crate `kiseki-client`, made with PyO3) is not in a
release, there is no package for it, and no CI job builds it. This may be a start, and is not
tested:

```bash
pip install maturin
maturin develop -m crates/kiseki-client/Cargo.toml --features python
```

```python
import kiseki

client = kiseki.Client(cache_mode="organic", cache_dir="/local-nvme/cache")
print(client.cache_stats())
client.close()
```

| Parameter of `Client` | Default | |
|---|---|---|
| `cache_mode` | `"organic"` | `"pinned"` or `"bypass"`. **Any other word counts as `"organic"`** |
| `cache_dir` | `"/tmp/kiseki-cache"` | |
| `cache_l2_max` | 50 GiB | Bytes |
| `meta_ttl_ms` | 5000 | |

| Method | What it does |
|---|---|
| `stage`, `stage_status`, `release`, `release_all` | Raise `NotImplementedError` |
| `cache_stats()` | `l1_hits`, `l2_hits`, `misses`, `l1_bytes`, `l2_bytes`, `wipes` |
| `cache_mode()` | The mode |
| `declare_workflow()`, `end_workflow(id)` | An id that this process makes. No server hears of it |
| `wipe()`, `close()` | Empty the cache and remove its files |
