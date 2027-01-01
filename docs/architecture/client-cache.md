# Client-Side Cache (ADR-031)

A FUSE mount can keep what it reads on a disk of the compute node. The
kernel's page cache is its first tier, and a *pool* of sealed files the
second. ADR-031 §12 is what is built; §1 to §11 are the design from
which it came, and hold where §12 says nothing else. How to use it is in
[Client Cache & Staging](../guide/client-cache.md). The C and Python
libraries have no cache of this kind.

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
    R["Read of a program"] --> K{"The kernel's pages"}
    K -->|hit| OUT["Content"]
    K -->|miss| V["Which version of the file?<br/>known for 5 s at most"]
    V --> P{"Pool on the disk<br/>opens and checksum is right"}
    P -->|yes| OUT
    P -->|"no, or any error"| S["ReadVersion at a storage node<br/>this version, with its SHA-256"]
    S --> OUT
    S -.->|"hash is right, and it may be kept"| P
```

- **What is kept** is a part of 1 MiB of one version of a file. A version
  never changes, so a part does not either. Another version is another
  part.
- **Which version** a read gets is decided for each file and not for each
  program, since the kernel's pages belong to the file. An `open` always
  asks the server (I-V3).
- **Sealed.** Each file has AES-256-GCM under a key that only the memory
  of the mount has, with the tenant, the identity, the part and the length
  authenticated. The CRC32 of I-CC13 is inside the seal.
- **Whether it may be kept** a storage node says with each answer: what
  both admins set, no HIPAA, and no recorded reads (I-CC9, I-NG7).

**Pool isolation.** A pool is of one mount and one identity (I-Acc6). A
`flock` on its lock file proves that its process is alive. Two mounts on
one node share nothing.

**What stays on a flash disk** after the files are removed cannot be read
without the key, which is gone.

---

## Cache modes

The mode is chosen per client session at establishment, within the
modes the admin allows (ADR-031 §2, §5):

| Mode | Behaviour | Use case |
|---|---|---|
| **Pinned** | Retained against eviction until explicit release; populated by staging (not built yet) | Declared datasets: training epochs, model weights |
| **Organic** | What was not used for longest goes first (default) | Mixed workloads |
| **Bypass** | No caching; every read goes to canonical | Streaming ingest, one-shot scans, checkpoint writes |

Organic eviction never touches pinned chunks. Staging beyond capacity
fails with an error rather than evicting pinned data (ADR-031 §8).

---

## Policy

A cluster admin sets one policy for the cluster, a tenant's admin one for
the tenant, and a mount has options. Each can only narrow the one before
(ADR-031 §12 K5): on or off, the modes, the most bytes for a mount, the
time for which a version counts, and whether staging is allowed.

- **At the start (I-CC9).** The mount asks a storage node, and keeps
  nothing until it has an answer. The defaults, where the cluster's admin
  has set nothing: on, organic, 10 GiB, 5 s, no staging.
- **Changes (I-CC10).** A change applies to new mounts only, except for whether
  anything may be kept at all: a mount hears of that within about 90 s.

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

- **Which version.** What a mount knows of it counts for 5 s at most, and
  only for files that stay open (I-CC3, I-CC5). There is no push.
- **Content.** Counts for as long as its version does, until the key goes.
- **Key rotation.** Needs no cache action: the cache holds plaintext,
  and rotation changes only the encryption at rest (ADR-031 §7).

---

## Lifecycle and wipe triggers

The cache is ephemeral (I-CC8). Every path that ends a cache's life
zeroizes it:

| Trigger | Required response | Source |
|---|---|---|
| A mount starts | Remove the pools of its user that nobody holds | I-CC8, ADR-031 §12 K8 |
| `kiseki-client cache --scrub`, from a timer | The same for every user, if it runs as root | I-CC8 |
| The mount ends | Remove the pool | ADR-031 §9 |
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
the kernel's pages and file names, the pool on the disk, plus the mount's unsent writes. When the
key is destroyed, all of it goes, and the mount answers `EIO` from then on.
Without an answer for too long, all of it goes too, and the mount answers
`EIO` until the key is confirmed; the names come back from the server. The
client overwrites the memory that it frees. A file whose write was dropped
answers `EIO` to every handle that was open. Of the pool the key goes first, so that
its files are worth nothing from that moment on, and then the files.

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

- a part that cannot be read, does not open or has another checksum is
  removed, and read from the server;
- what cannot be written to the disk is not kept.

---

## Configuration

The options of a mount are in [Client Cache & Staging](../guide/client-cache.md),
and the admins' settings in [`kiseki-admin cache`](../api/cli.md#cache). All
pools below one directory take at most 80 % of its file system.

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
