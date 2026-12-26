# Client-Side Cache (ADR-031)

The native client includes a two-tier, read-only cache of **decrypted
plaintext chunks**, keyed by `ChunkId`. Every linkage mode shares it:
FUSE, C FFI, Python and native Rust (ADR-031 §1; glossary: *Client
cache*).

The cache is a performance feature, not a correctness mechanism. By
corollary C1 of [The Correctness Theorem](theorem.md), it is disposable
and can be rebuilt from the shard's truth.

Its confidentiality is a different matter. The cache sits inside the
tenant's **client domain** (theorem D11), so clause (N)'s first line
does not cover it. Corollary C2 says crypto-shred holds for caches
**only because** I-CC12 wipes them within the shred bound. Clause (N)'s
shred bound β is the larger of the I-K15 bound and I-CC12's wipe bound.
The wipe triggers below are therefore part of the safety argument, not
housekeeping.

---

## Architecture

```mermaid
flowchart TB
    R["Read from caller"] --> L1{"L1: in-memory<br/>zeroizing entries"}
    L1 -->|hit| OUT["Serve plaintext"]
    L1 -->|miss| L2{"L2: local NVMe pool<br/>per process, per tenant<br/>CRC32 trailer per entry"}
    L2 -->|"hit, CRC32 ok"| OUT
    L2 -->|"miss or any cache error"| CAN["Fetch from canonical<br/>verify content address<br/>decrypt"]
    CAN --> INS["Insert into L1 / L2"]
    INS --> OUT
```

- **L1 (in-memory).** Holds the active working set, evicted LRU at
  `max_memory_bytes`. Entries are zeroized on eviction or deallocation
  (I-CC2).
- **L2 (local NVMe).** The large tier for datasets and weights. Each
  entry stores the plaintext plus a 4-byte CRC32 trailer computed at
  insert time. The CRC32 is verified on every L2 read. A mismatch
  bypasses to canonical and deletes the entry (I-CC13, I-CC7). Full
  content-address verification happens once, at fetch from canonical
  (I-CC1).

**Pool isolation.** Each client process creates its own L2 pool,
identified by a 128-bit CSPRNG `pool_id`, under a per-tenant directory.
A `flock` on the pool's lock file proves the owning process is alive.
Concurrent processes of the same tenant on one node do not share pools
(ADR-031 §1). Files are readable only by the owning UID.

**Residual risk.** Software zeroize on flash gives logical erasure only.
Physical erasure needs self-encrypting drives (OPAL/SED) (I-CC2,
ADR-031 §1).

---

## Cache modes

The mode is chosen per client session at establishment, within the
modes the admin allows (ADR-031 §2, §5):

| Mode | Behaviour | Use case |
|---|---|---|
| **Pinned** | Retained against eviction until explicit release; populated by staging or first access | Declared datasets: training epochs, model weights |
| **Organic** | LRU with usage-weighted retention (default) | Mixed workloads |
| **Bypass** | No caching; every read goes to canonical | Streaming ingest, one-shot scans, checkpoint writes |

Organic eviction never touches pinned chunks. Staging beyond capacity
fails with an error rather than evicting pinned data (ADR-031 §8).

---

## Policy

Cache policy narrows down the hierarchy: cluster → org → project →
workload → session. A child never broadens its parent (ADR-031 §5).
The attributes include:

- `cache_enabled`;
- `allowed_modes`;
- `max_cache_bytes`;
- `metadata_ttl_ms`;
- `max_disconnect_seconds`;
- `key_health_interval_ms`;
- `staging_enabled`.

- **Resolution at session start (I-CC9).** The client tries, in order:
  1. the data-path RPC to a storage node;
  2. the gateway;
  3. the last-known policy persisted in the pool.

  If none is reachable, it uses conservative defaults: cache enabled,
  organic mode, 10 GB ceiling, 5 s metadata TTL.
- **Changes (I-CC10).** A policy change applies to new sessions only.

---

## Staging

Staging pre-fetches a dataset into L2 with pinned retention (glossary:
*Staging*; ADR-031 §6). It is used by a Slurm prolog, Lattice, or by
hand:

```
kiseki-client stage --dataset /path/to/data
```

1. Enumerate the compositions under a namespace path recursively. The
   walk is bounded at `max_staging_depth` 10 and `max_staging_files`
   100,000.
2. Fetch every chunk from canonical and verify its content address.
3. Store the chunks in L2 with pinned retention.
4. Write a manifest of the staged compositions and chunk IDs.

Staging is idempotent and resumable. The staged set is a
**point-in-time snapshot**: it does not follow later changes in
canonical. To pick up updates, release and re-stage (I-CC11).

### Pool handoff

The staging process and the workload may be different processes. A
Slurm prolog stages, then the job runs (ADR-031 §6, I-CC8):

1. The staging process creates the pool and holds its `flock`.
2. The workload starts with `KISEKI_CACHE_POOL_ID=<pool_id>` and adopts
   that pool, taking over the `flock`.
3. The staging process sees the lock loss and exits.

---

## Freshness

- **Metadata.** File-to-chunk-list mappings are cached for at most the
  metadata TTL (default 5 s). Within the TTL the cached mapping is
  authoritative. It may serve a file that has since been modified or
  deleted in canonical (I-CC3). The TTL is the upper bound on read
  staleness (I-CC5). There is no push invalidation (ADR-031 §7).
- **Chunk data.** No TTL. Chunks are immutable (I-C1), so a verified
  chunk stays correct until a crypto-shred.
- **Key rotation.** Needs no cache action: the cache holds plaintext,
  and rotation changes only the encryption at rest (ADR-031 §7).

---

## Lifecycle and wipe triggers

The cache is ephemeral (I-CC8). Every path that ends a cache's life
zeroizes it:

| Trigger | Required response | Source |
|---|---|---|
| Process start | Adopt a pool via `KISEKI_CACHE_POOL_ID`, or create a fresh pool. In both cases, wipe orphaned pools: those whose lock has no live holder | I-CC8, ADR-031 §9 |
| Node boot, and periodically | The `kiseki-cache-scrub` service wipes orphaned pools left by crashed processes | I-CC8 |
| Clean process exit | Zeroize and delete the L2 pool, free L1, release the lock | ADR-031 §9 |
| Crypto-shred detected | Wipe **all** of the tenant's cached plaintext, L1 and L2, with zeroize | I-CC12 |
| Disconnect beyond `max_disconnect_seconds` | Wipe the entire cache, L1 and L2 | I-CC6 |

### Crypto-shred detection (I-CC12)

Crypto-shred destroys the tenant KEK (I-K5). A cache can be wiped only
after the shred is detected. The client asks its gateway for the state of
the tenant's key every `key_health_interval` (30 s). The gateway asks the
key source and never answers from its key cache. The client does not ask
the key source itself: it holds no key (I-T3).

A connected client detects a shred within the interval. One that is cut
off cannot, and drops its cache after `max_disconnect_seconds` without an
answer (I-CC6, 300 s). So detection takes at most the larger of the two.

**What ships (2026-12-26):** `kiseki-client mount` does this. Its cache is
the kernel's pages and file names, plus the mount's unsent writes. When the
key is destroyed, all of it goes, and the mount answers `EIO` from then on.
Without an answer for too long, all of it goes too, and the mount answers
`EIO` until the key is confirmed; the names come back from the server. The
client overwrites the memory that it frees. A file whose write was dropped
answers `EIO` to every handle that was open. The L1/L2 cache library has no shipped caller.

### Disconnect (I-CC6)

Cached entries stay authoritative across disconnects shorter than
`max_disconnect_seconds` (default 300 s). A disconnect means no answer
that the tenant's key still exists, counted from when the last such answer
was asked for. A gateway that cannot reach the key source counts too. Past
the threshold, the whole cache is wiped.

This also covers a KMS that is unreachable *because* the KEK was
destroyed (ADR-031 §7).

---

## Error handling

The cache never serves data it cannot verify. Any local cache error
bypasses to canonical unconditionally (I-CC7):

- an L2 I/O failure bypasses and flags the pool for scrub;
- a CRC32 mismatch bypasses and deletes the entry;
- a metadata lookup failure bypasses to canonical.

---

## Configuration

Values are taken in this order: API or mount options, then environment,
then policy defaults. Every client-set value is clamped to the policy
ceilings (ADR-031 §10). The environment variables named by ADR-031 are:

| Variable | Meaning |
|---|---|
| `KISEKI_CACHE_MODE` | `organic`, `pinned` or `bypass` |
| `KISEKI_CACHE_DIR` | Root directory for L2 pools, on local NVMe |
| `KISEKI_CACHE_L1_MAX` | L1 ceiling (default 256 MB) |
| `KISEKI_CACHE_L2_MAX` | L2 ceiling (default 50 GB, clamped to policy) |
| `KISEKI_CACHE_META_TTL_MS` | Metadata TTL, clamped to policy |
| `KISEKI_CACHE_POOL_ID` | Adopt an existing pool (staging handoff) |

A per-node ceiling, `max_node_cache_bytes`, is enforced cooperatively
across all pools on the node (ADR-031 §8).

---

## Invariants

| ID | Rule |
|---|---|
| I-CC1 | A cached chunk is served only if it was content-address verified at fetch, with the tenant's chunk-ID function (I-K10), and no crypto-shred has been detected since |
| I-CC2 | Cached plaintext is zeroized before deallocation, eviction or wipe |
| I-CC3 | File-to-chunk metadata is served from cache only within the TTL (default 5 s) |
| I-CC5 | The metadata TTL is the upper bound on read staleness |
| I-CC6 | A disconnect beyond `max_disconnect_seconds` wipes L1 and L2 |
| I-CC7 | Any cache error bypasses to canonical |
| I-CC8 | The cache is ephemeral: a fresh or adopted pool at start; orphaned pools scrubbed |
| I-CC9 | An unreachable policy falls back to conservative defaults |
| I-CC10 | Policy changes apply to new sessions only |
| I-CC11 | Staged chunks are a point-in-time snapshot |
| I-CC12 | Crypto-shred triggers a zeroizing wipe of the tenant's cached plaintext |
| I-CC13 | L2 entries carry a CRC32 trailer, verified before serving |

There is no I-CC4.

## Formal verification

These rules are mechanized as predicates:

- cache read admission (I-CC1);
- metadata TTL freshness (I-CC3, I-CC5);
- the disconnect and crypto-shred wipe triggers (I-CC6, I-CC12);
- policy overrides (I-CC9, I-CC10);
- staging bounds (I-CC11);
- the L2 integrity rule (I-CC13).

Cache ephemerality (I-CC8) is stated in a protocol module. See
[Formal Verification](formal-verification.md). A proof of a wipe
predicate says nothing about whether anything calls it.

Gaps between this design and the shipped client are tracked in
[`specs/escalations/`](https://github.com/witlox/kiseki/tree/main/specs/escalations),
notably
[`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).
