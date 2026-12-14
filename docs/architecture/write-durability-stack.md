# Write Durability Stack

[Data Flow](data-flow.md) describes *what* a write passes through —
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
        G1["Encrypt<br/>tenant KEK wraps system DEK"]
        G2["Content-defined chunking<br/>Rabin fingerprint"]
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

Thick edge `F2` is the dominant durability cost. Dotted edges are
timer- or batch-amortised; solid is per-operation.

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

### F2 — the Raft log, and why it dominates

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

Order-of-magnitude demand, 6 nodes at RF=3:

```
cluster ops        = 6 × 3,700   = 22,200 op/s
log appends (RF=3) = × 3         = 66,600 appends/s
per node           = ÷ 6         = 11,100 appends/s
```

| AE batching | fsync/s per node |
|---|---|
| none — 1 entry per round | ~11,100 |
| ~10 entries per round | ~1,110 |
| plus F1 timer traffic | +~100 |

So a WAL tier needs **thousands of `fdatasync`/s**, and the figure is
dominated by F2 rather than by the cadence knobs. This is arithmetic
from the config, not a measurement.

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

---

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

Two things follow. Reads exceed durable writes by **69×** at matched
concurrency, so read IOPS predicts nothing about WAL throughput. And
concurrent `fdatasync` scales **8.93×** from 1 to 16 threads — fsync
does *not* serialise on the journal, so a node with several stores to
flush should issue them **together** rather than staggered (I-DI12).

---

## Status of the claims on this page

| Claim | Basis |
|---|---|
| Layer order, store types, fsync call sites | Read from source, cited above |
| Device ladder (178 `fdatasync`/s, 8.93× scaling) | Measured, one consumer drive |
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

- [Data Flow](data-flow.md) — the logical path
- [Durability](../operations/durability.md) — per-knob loss windows
- [Raft Consensus](raft.md)
- ADR-047 — decoupled ack, intent stores
- ADR-049 — device inventory and tier placement
