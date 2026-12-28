# Write Durability Stack (operational)

> **Implementation reference (ist), not verified against the code.** This page describes how the current build is run: its names, paths, ports, flags and figures were taken from the code when the page was written and have not been re-checked since. What the system must guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages; where this page disagrees with them, they win.

[Data Flow](../architecture/data-flow.md) describes *what* a write passes through —
contexts, deltas, chunks. This page describes *where it becomes
durable*: every layer between the client call and the NAND cell, and
every point at which something calls `fsync`.

The distinction matters because the layers that dominate write cost are
below the ones the logical data flow names. A delta "committed via
Raft" is, three layers down, an `fdatasync` on a per-shard fjall journal
on a specific mount.

---

## The stack

```mermaid
flowchart TB
    subgraph CLI["1 · Client surface"]
        direction LR
        C1["Native client<br/>Rust · C FFI · PyO3"]
        C2["Protocol gateway<br/>S3 · NFSv4 · pNFS · FUSE"]
    end

    subgraph GW["2 · Gateway"]
        direction LR
        G1["Chunking<br/>content-defined"]
        G2["Seal each chunk<br/>DEK derived from system master key + object secret<br/>object secret stored wrapped under tenant KEK"]
        G1 --> G2
    end

    subgraph CMP["3 · Composition"]
        direction LR
        P1["Build delta<br/>record chunk refs"]
        P2["Route to shard<br/>ADR-033"]
    end

    subgraph META["4a · Metadata path — RaftShardStore"]
        direction TB
        M1["Intent store<br/>FjallIntentStore"]
        M2["Raft log<br/>OpenRaftLogStore"]
        M3["Composition store<br/>FjallStorage"]
        M1 -->|"fast-ack<br/>ADR-047"| M2
        M2 -->|"apply"| M3
    end

    subgraph DATA["4b · Payload path"]
        direction TB
        D1["Chunk storage"]
        D2["EC-4+2 encode"]
        D3["SmallObjectStore"]
        D1 --> D2
    end

    subgraph STORE["5 · Storage engine"]
        direction LR
        FJ["fjall<br/>journal 0.jnl + LSM keyspaces"]
    end

    subgraph MOUNT["6 · Mounts — ADR-049 tiers"]
        direction LR
        FAST["/mnt/fast-meta"]
        SMALL["/mnt/fast-small"]
        RAW["raw chunk pool<br/>2 devices"]
    end

    subgraph FS["7 · Filesystem"]
        direction LR
        E1["ext4"]
        E2["jbd2 journal commit<br/>one per filesystem"]
        E1 --> E2
    end

    subgraph BLK["8 · Block layer"]
        direction LR
        B1["blk-mq"]
        B2["rq_qos · writeback throttle<br/>wbt_lat_usec"]
        B1 --> B2
    end

    subgraph DEV["9 · Device"]
        direction LR
        V1["NVMe FLUSH"]
        V2["Volatile cache"]
        V3["NAND"]
        V1 --> V2 --> V3
    end

    CLI --> GW
    GW --> CMP
    CMP -->|"metadata"| M1
    CMP -->|"payload"| D1
    CMP -->|"small object"| D3

    M1 -.->|"F1 · timer 100 ms"| FJ
    M2 ==>|"F2 · per append batch"| FJ
    M3 -.->|"F3 · per hydration batch"| FJ
    D2 -->|"F4 · per device policy"| RAW
    D3 --> SMALL

    FJ --> FAST
    FAST --> E1
    SMALL --> E1
    E2 --> B1
    RAW --> B1
    B2 --> V1
```

Thick edge `F2` is the only durability point that scales with request
rate. Dotted edges are timer- or batch-amortised.

The gateway chunks first and then seals each chunk, because a chunk's
ID and object secret derive from that chunk's plaintext (ADR-003 Rev 2,
I-K10).

> *Implementation note (unverified against code):* when this page was
> written the build chunked at a fixed 64 MiB size; content-defined
> (Rabin) chunking is specified but was not built.

> **It is not therefore the dominant cost.** *(As measured in 2026-06. Since
> 2026-12-25 the chunks go first and the intent after them, ADR-047 R3-11.)* F2 sat in a
> `tokio::try_join!` fan *parallel* to `chunks.write_chunk` and the
> AppendEntries RTT, so shortening it does nothing while the other
> branches are the same length. Measured on GCP 2026-06-01: enabling
> the #151/W6 coalescer moved throughput **725 → 725 op/s (0 %)**, p99
> −14 % tail-only
> (`specs/performance/2026-06-01-gcp-w6-rejected.md`). The measured
> binders, as recorded 2026-08-27, were `intent_fan_inner` ≡ `pif.total` **12.0 ms** and
> `composition_record` **13.5 ms**
> (`specs/escalations/2026-08-27-write-path-to-half-read.md` §4) — the
> latter being journal-mutex contention on the single shared
> `SmallObjectStore` `Database`, not an fsync-count problem. An earlier
> revision of this page called F2 "the dominant durability cost"; that
> was wrong.

---

## Where the `fsync` calls are

Four distinct durability points, with very different cost models. Only
`F2` scales with request rate.

| | Layer | Trigger | Rate | Source |
|---|---|---|---|---|
| **F1** | Intent store | **Blind timer**, no dirty check | `stores_per_node / interval`, load-**independent** | `raft_shard_store.rs:907` |
| **F2** | **Raft log** | **`SyncAll` inline per `append_batch`** | **per AppendEntries round — scales with load** | `fjall_raft_log_store.rs:389` |
| **F3** | Composition store | Per hydration batch, coalesced | per batch | `persistent/fjall.rs:699` |
| **F4** | Chunk device | Per device policy | per chunk write | `FileBackedDevice` |

### F1 — intent store

`FjallIntentStore` opens at `<tier>/<shard_id>/intents`
(`raft_shard_store.rs:831`). Group commit is the default per ADR-047
rev-2 §O4 / I-L5: the ack durability point is page cache on `min_acks`
replicas, and a periodic flusher bounds the power-loss window.

The flusher is a bare `tokio::time::interval` that calls `flush()`
**unconditionally** — it does not check whether anything was written. An
idle shard therefore fsyncs forever at `1/interval`. With ~9 shard
replicas per node at the 100 ms default that is ~90–100 fsync/s per
node **at zero load**.

`KISEKI_INTENT_FLUSH_INTERVAL_MS=0` opts back into strict per-write
fsync.

### F2 — the Raft log, the only load-scaling fsync

The multi-node path takes `RaftShardStore` (`runtime.rs:861`), whose
log store resolves as:

```
OpenRaftLogStore
  └─ FjallRaftLogStore          openraft LogStore impl
       └─ FjallLogStore         fjall_raft_log_store.rs:96
            └─ fjall Database
```

**By default `append_batch` performs the `SyncAll` inline** — one fsync
per AppendEntries round, per shard. This is a *per-operation* cost, not
a timer-amortised one, and it is the only durability point that grows
with request rate.

An opt-in coalescer exists (#151 / W6): setting **both**
`KISEKI_RAFT_FSYNC_WINDOW_US` and `KISEKI_RAFT_FSYNC_BATCH` switches
`append_batch` to `PersistMode::Buffer` and merges fsyncs in a window
(`openraft_store.rs:247`). It is **off unless both are set**.

A node's **vote** is synced before it is given, with the coalescer on or
off: a node that forgets its vote could vote twice in one term. Until
2026-12-28 the coalescer left it to the next window. The committed
position is synced every time as well.

Order-of-magnitude demand, 6 nodes at RF=3:

```
cluster ops        = 6 × 3,700   = 22,200 op/s   (3,700 op/s/node: GCP measurement, 2026-06)
log appends (RF=3) = × 3         = 66,600 appends/s
per node           = ÷ 6         = 11,100 appends/s
```

| AE batching | fsync/s per node |
|---|---|
| none — 1 entry per round | ~11,100 |
| ~10 entries per round | ~1,110 |
| plus F1 timer traffic | +~100 |

So a WAL tier needs **thousands of `fdatasync`/s** of *capability*, and
that requirement is set by F2 rather than by the cadence knobs. This is
arithmetic from the config, not a measurement — and capability is not
the same as it being the binding constraint. On the GCP profile
measured 2026-06-01 it was not (see the note under the diagram); openraft batches
entries per AppendEntries round, so the no-batching row above is an
upper bound that production does not reach.

### Note: `KISEKI_RAFT_FLUSH_INTERVAL_MS` is inert here

It governs `FjallLogStore`'s own periodic flush, which the openraft
wrapper bypasses by syncing inline. It is read only at
`runtime.rs:1108`, inside the single-node `data_dir` arm. See
`specs/escalations/2026-12-14-raft-flush-interval-is-inert-in-multi-node.md`.

---

## Which mount each layer lands on

ADR-049 assigns tiers per `FjallStoreTier`. The GCP `default` profile
(`infra/gcp/perf-cluster.tf:63`) gives each of 6 storage nodes four
local NVMe devices:

| Devices | Mount | Carries |
|---|---|---|
| 2 | raw chunk pool | chunk payload (**F4**) |
| 1 | `/mnt/fast-small` | SmallObjectStore |
| 1 | `/mnt/fast-meta` | Raft log, intent, composition, chunk meta (**F1·F2·F3**) |

Separating these is the point of the tiers: payload bandwidth and
metadata fsync latency contend for entirely different device
characteristics. When the intent tier has no pointer it falls back to
`data_dir` (`boot_paths.rs:100`), which collapses the separation.

**But only the mounts are separated, not their tuning.**
`setup-raw-storage.sh:99-100` provisions both through **one**
`provision_lvm_mount` function: identical `mkfs.ext4 -F -E
lazy_itable_init=0,lazy_journal_init=0`, identical `-o noatime,discard`,
identical `-I 64k` stripe, only the label differing. So `fast-meta` —
which carries F1·F2·F3 — gets a filesystem tuned no differently from the
payload store. Separate mounts do buy separate jbd2 journals, which is
real; separate tuning was never applied. See
[`2026-12-14-fast-meta-and-fast-small-get-identical-filesystems.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-fast-meta-and-fast-small-get-identical-filesystems.md).

Note also that these four stores are not equivalent. Under
[The Correctness Theorem](../architecture/theorem.md) (D5) a shard's truth is three
things: the shard base (the composition store below the GC boundary),
the retained Raft log, and the intent set. Intents are not disposable
staging: an S3 or native write is acknowledged while it exists **only**
as a quorum-durable intent, so losing intents loses acknowledged writes.
(The code's `LeaderSink` — named in escalations and `kiseki-log`, not in
ADR-047 — would change how intents reach the log, not whether they are
truth.) Chunk meta is node-local physical layout that must **not** be
replicated.

Composition is the interesting one, and an earlier revision of this
paragraph got it wrong. It called the index "a materialised view the
runtime already treats as rebuildable", citing `runtime.rs:2070-2072`
(*"Raft re-replicates lost compositions via the under-replication scrub
on restart"*). That was an over-read on two counts:
`kiseki-chunk-cluster/src/scrub.rs` contains **zero** occurrences of
"composition" — the under-replication scrub covers chunk data — and the
index cannot in general be replayed from the log at all.
`prune_deltas_below_gc_boundary` (`state_machine.rs:799`) drains
`deltas`, and `snapshot_bytes` serialises that same `Vec`, so below the
GC boundary there is nothing left to replay; a rebuild there halts
(I-CP5b). Pinned by
`kiseki_composition::hydrator::tests::boot_rebuild_cannot_restore_a_pruned_shard_and_says_so`.

So the composition store's durability is **load-bearing**: it is the
materialised state that outlives the log's bounded window — the shard
base of theorem D4. The log is a bounded recent window; this store is
the unbounded materialised set.

Node-local durability is **not** enough to license pruning. Amended
I-L4 lets the GC boundary advance only when the base is durable to the
quorum standard **and obtainable by any replica that joins the shard**.
Until 2026-12-18 each node's composition store could not be
transferred, so a node that lost it after pruning could not rebuild it,
and its hydrator halted. ADR-040 §D6.2 (rev 6) is now built:
- A halted hydrator pulls its shard's base, `(κ_p, p)`, from another
  voter over the Raft aux channel.
- It installs the base in one batch with its `last_applied_seq`.
- It then resumes at `p + 1`.

It accepts a base only if the base is ahead of it and the retained log
continues where the base ends. Adding a replica to a pruned shard is
still refused (`guard_replica_add`), and `add_learner` has no production
caller. See
[`2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-a-node-joining-a-pruned-shard-halts-permanently.md).

---

## Metadata is sharded across nodes, and converges within one

The sharding stops one layer above the disk:

| Store | Scope | Per node |
|---|---|---|
| Intent store (`FjallIntentStore`) | **per shard** | ~9 |
| Raft log (`FjallRaftLogStore`) | **per shard** | ~9 |
| **`SmallObjectStore`** (`runtime.rs:731`) | **per node** | **1** |
| **Composition store** (`FjallStorage`, `runtime.rs:2076`) | **per node** | **1** |
| Chunk meta (`fjall_meta.rs:76`) | per node | 1 |

ADR-033 spreads 18 shards (6 nodes) over independent Raft groups with
distributed leaders, so metadata genuinely is distributed *between*
nodes. But every one of those shards funnels its applies back through
one `SmallObjectStore`. `runtime.rs:720` states the consequence:

> *"this store is hit once per inline PUT on the gateway ack path AND
> per-entry in every hosted shard's Raft apply — all through one fjall
> journal whose per-write `SyncAll` serialized the node."*

**Measured penalty (2026-12-14, probe 4,
`fsync_isolation.rs::measure_shared_database_amortisation_under_concurrent_writers`).**
Probe 1 drives both layouts from a single thread and concludes a shared
`Database` amortises fsync. Re-running with N writer *threads* inverts
the sign:

| N stores | sequential A/B | concurrent A/B |
|---:|---:|---:|
| 1 | 0.76× | 1.04× |
| 4 | 4.16× | **0.32×** |
| 8 | **7.88×** shared wins | **0.20×** shared loses ~5× |

Concurrent separate `Database`s are near-flat (5.69 → 8.75 ms for 1 → 8
writers); one shared `Database` is linear in N (5.47 → 42.93 ms) — a
serialising journal mutex. In that 2026-12-14 run, sharing won only
with a single writer, and production is the loaded case. It was read as
the `composition_record` 13.5 ms binder (recorded 2026-08-27), and the named unbuilt lever is **more** `Database`s —
KV separation or sharding the `SmallObjectStore` (#267 verdict, #226
audit lever 3).

Ratios and scaling shapes are the result here; absolute milliseconds
are not (`one durable append` read 16.1 ms in that run against 5.6 ms
in probe 1's).

## Why layers 7–9 are not pass-through

Three mechanisms below the storage engine change the cost of an
`fsync`, and none is visible from the application:

- **jbd2 (layer 7)** — ext4 has one journal per *filesystem*. Separate
  directories on one mount share it; only separate **mounts** get
  independent journals. It does batch concurrent fsyncs into shared
  commits, so cost is sublinear in the number of WALs.
- **Writeback throttling (layer 8)** — `wbt_lat_usec` throttles
  background writeback to protect foreground latency. Fsync-heavy
  workloads interact badly with it; databases commonly set it to `0`.
- **FLUSH handling (layer 9)** — the decisive one. A drive with
  power-loss protection acknowledges FLUSH from capacitor-backed DRAM;
  one without must commit to NAND. **This is a three-orders-of-magnitude
  difference, and `MediaType::Nvme` does not distinguish it** — hence
  the durable-write requirement and boot probe in ADR-049 §D4.6.1.

### Measured floor on one consumer device

Dev host, `CT1000P3PSSD8` (DRAM-less QLC, no power-loss protection),
ext4, 2026-12-14. **One drive, one host — a hardware-class
illustration, not a baseline for any deployment.**

| Operation | QD1 | QD16 | QD32 |
|---|---|---|---|
| random 4 KiB read | 5,664 | 111,279 | 133,981 |
| 4 KiB write, unsynced | 281,948 | — | — |
| 4 KiB write + `fdatasync` | **178** | **1,605** | — |
| 4 KiB write + `fsync` | **81** | — | — |

Two things followed from that 2026-12-14 measurement. Reads exceeded
durable writes by **69×** at matched concurrency, so read IOPS predicts
nothing about WAL throughput. And concurrent `fdatasync` scaled
**8.93×** from 1 to 16 threads — fsync did *not* serialise on the journal, so a node with several stores to
flush should issue them **together** rather than staggered (I-DI12).

---

## Status of the claims on this page

| Claim | Basis |
|---|---|
| Layer order, store types, fsync call sites | Read from source when the page was written, cited above; not re-checked |
| Device ladder (178 `fdatasync`/s, 8.93× scaling) | Measured 2026-12-14, one consumer drive |
| Per-node fsync demand (~11,100 appends/s) | Arithmetic from config — **not measured** |
| GCP tier split | Terraform, `perf-cluster.tf:63` |
| PLP drives sustain 10k–100k fsync/s | **Expectation — unmeasured** |
| Whether metadata is the production ceiling | **Open.** ADR-049 Q39 |

No write-path throughput figure has been taken on hardware that
represents the target: every local measurement puts all WALs, chunk
payload and composition on one consumer device, collapsing the
per-node aggregation the durability path depends on.

---

## See also

- [Data Flow](../architecture/data-flow.md) — the logical path
- [Durability](durability.md) — per-knob loss windows
- [Raft Consensus](../architecture/raft.md)
- ADR-047 — decoupled ack, intent stores
- ADR-049 — device inventory and tier placement
