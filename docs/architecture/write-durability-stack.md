# Write Durability Stack

Where a write becomes durable: every store between the client's call and the disk, and everything that calls `fsync`.
[Data Flow](data-flow.md) says what a write passes through, [Write Durability](write-durability.md) what must hold, and
[Durability](../operate/durability.md) what an operator can set and what each setting can lose.

---

## The stack

```mermaid
flowchart TB
    subgraph GW["Gateway"]
        direction LR
        G1["Cut into pieces<br/>64 MiB at most"] --> G2["Seal each piece"] --> P1["Build the delta<br/>choose the shard"]
    end

    subgraph DATA["Content, first"]
        direction TB
        D1["Chunk store<br/>copies or erasure coding"]
        D3["Small objects<br/>SmallObjectStore"]
    end

    subgraph META["Metadata, then"]
        direction TB
        M1["Intents<br/>FjallIntentStore"]
        M2["Raft log<br/>FjallRaftLogStore"]
        M3["Compositions<br/>FjallStorage"]
        M1 -->|"incorporated"| M2
        M2 -->|"applied"| M3
    end

    subgraph DEV["Node"]
        direction LR
        FS["File system of each tier<br/>one journal each"]
        RAW["Raw devices"]
        NV["Disk<br/>volatile cache, then flash"]
        FS --> NV
        RAW --> NV
    end

    GW --> DATA
    DATA --> META
    M1 -.->|"F1 · every 100 ms"| FS
    M2 ==>|"F2 · each append"| FS
    M3 -.->|"F3 · each batch"| FS
    D1 -.->|"F4 · every 100 ms"| RAW
    D3 -.->|"F5 · every 100 ms"| FS
```

The content goes first. Nothing goes to the log before its chunks have their quorum (I-L5), because the leader of a shard puts every
intent that it finds into the log.

---

## Where `fsync` is called

| | Store | When | Grows with the load | Setting |
|---|---|---|---|---|
| **F1** | Intents, one store for each shard | by a timer, also when nothing was written | no | `KISEKI_INTENT_FLUSH_INTERVAL_MS` (100; 0: each write) |
| **F2** | **Raft log**, one for each shard | **once for each batch of entries** | **yes** | `KISEKI_RAFT_FSYNC_WINDOW_US` with `KISEKI_RAFT_FSYNC_BATCH` merge several. Off unless both are set |
| **F3** | Compositions, one for the node | once for each batch that is applied | with the batches | `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` (not set: each batch) |
| **F4** | Chunks | by a timer | no | `KISEKI_CHUNK_FLUSH_INTERVAL_MS` (100) |
| **F5** | Small objects, one for the node | by a timer | no | `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` (100; 0: each write) |

- **An acknowledged write may be in the page cache of its replicas only**, for up to one interval. If all of them lose power within
  it, it is gone. That is the declared limit of the failure model (axiom F4).
- A POSIX `fsync` flushes the windowed stores before it returns.
- A node's vote is always synced before it is given: a node that forgets its vote could vote twice in one term.
- `KISEKI_RAFT_FLUSH_INTERVAL_MS` is read by a server of a single node only.

F2 is the only one whose number grows with the requests. It is not for that reason what limits the speed: several entries go into one
append, and other steps of a write take as long.

---

## Which of these stores is the truth

Under [the theorem](theorem.md) (D5) the truth of a shard is three things: its base, the retained log, and the intents.

- **Intents are not a scratch area.** An S3 or native write is acknowledged while it is there and nowhere else. Who deletes intents
  deletes acknowledged writes.
- **The composition store is the base**, not a copy of the log. The log is pruned, and below that point nothing can be replayed.
  A node that lost its store gets it from another voter (ADR-040 §D6.2).
- **Chunk metadata is about this node's disks only.** It is not replicated, and must not be copied to another node.

The log may be pruned only when the base is durable on a quorum and a replica that joins can get it (I-L4).

---

## Disks

The Raft log is in the data directory. The intents, the small objects, the compositions and the chunk metadata are each a tier
(ADR-049) that can be on a disk of its own. Chunks go to the raw devices. What to choose is in
[Planning](../install/planning.md#disks-of-a-storage-node).

Three mechanisms below the stores change what an `fsync` costs:

- **The journal of the file system.** ext4 has one for each file system. Directories on one mount share it, and its commits are merged;
  only separate mounts have separate ones.
- **Writeback throttling.** The kernel slows background writes down to protect reads (`wbt_lat_usec`). That works against many `fsync`s.
- **The disk's own cache.** A disk with power-loss protection answers a flush from memory. One without has to write to flash first, and
  is slower by orders of magnitude.

What that means on one consumer disk without protection (CT1000P3PSSD8, ext4, a developer machine, 2026-12-14):

| Operation | one at a time | 16 at once |
|---|---|---|
| read of 4 KiB | 5,664 /s | 111,279 /s |
| write of 4 KiB, not synced | 281,948 /s | |
| write of 4 KiB and `fdatasync` | **178 /s** | **1,605 /s** |
| write of 4 KiB and `fsync` | 81 /s | |

So the number of reads that a disk can do says nothing about a log on it, and a disk for the metadata needs power-loss protection.

**One database for many writers costs more than it saves.** Eight threads that each sync were about five times slower in one shared fjall
database than in eight separate ones, since they wait for one journal (the same machine and day,
`measure_shared_database_amortisation_under_concurrent_writers` in `crates/kiseki-raft/tests/fsync_isolation.rs`). The intents and the Raft log have
one database for each shard. The small objects and the compositions have one for the whole node, so all shards of a node meet there.
