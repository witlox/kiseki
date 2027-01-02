# Durability

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

This document is the operator's reference for what each performance
knob trades against data durability. **Read this before turning on any
of the group-commit flags** — most of them shift latency from per-write
fsync to a periodic background flush, which means a power loss can
discard writes that the application has already seen succeed.

**Production target is 10-100+ nodes** with Replication-3 or EC-4+2 (or
larger codes). At that scale Raft replication and the under-replication
scrub shrink the per-node loss window, but they do not remove it:
a correlated power loss across every node holding a write inside its
flush window loses that write (I-L5; the failure model is stated in
[the theorem](../architecture/theorem.md), axiom Ax-F4). The group-commit
flags trade a bounded loss window for throughput; they are not free.
The single-node and 3-node configurations documented below are
dev / smoke-test setups; they tolerate the group-commit loss window
because they don't carry production data, not because anyone has
designed them to be safe under power loss.

> **Warning — group commit is the default.** With no env vars set,
> chunk data, inline small objects and (multi-node) intents are
> flushed every 100 ms, not per write. An unclean power loss can drop
> up to ~100 ms of writes the application already saw succeed, unless
> the write path you use really forces durability (see
> [fsync(2) semantics](#fsync2-semantics) — several do not today).

> **Warning — data outside `KISEKI_DATA_DIR`.** The ADR-049 tier resolver
> can place the inline small-object, intent, composition and chunk-metadata
> stores on a mount other than `KISEKI_DATA_DIR`. When the server runs as
> root on a host whose root filesystem is NVMe or SSD, that mount can be
> `/` — in docker compose, the container's writable layer, which is
> discarded on redeploy. Acknowledged inline data has been lost this way.
> ADR-049 rev 7 requires tier paths to lie on persistent storage;
> **specified, not built** — see
> [`2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-12-adr049-tier-resolver-picks-unusable-mounts.md).
> Run the server as a non-root user, or check
> `$KISEKI_DATA_DIR/kiseki-tier-paths.json` after first boot.

## Where each flag opens a loss window

A single write touches four durable stores. Each group-commit flag
converts one of them from fsync-per-write to a periodic flush, which is
exactly where that store's loss window comes from. `fsync(2)` is meant
to be the override: it should drive `gateway.fsync_pending()`, which
forces every windowed store to commit before the call returns. That is
so for NFS; for remote FUSE clients it is **specified, not enforced** today — see
[fsync(2) semantics](#fsync2-semantics).

```mermaid
flowchart LR
    app["Application<br/><code>write()</code>"]
    gw["Gateway"]

    subgraph windowed["Group-committed — bounded loss window"]
        chunk["Chunk store<br/><code>CHUNK_FLUSH_INTERVAL_MS</code><br/>always on when DATA_DIR set"]
        small["Inline small objects<br/><code>SMALL_OBJECT_FLUSH_INTERVAL_MS</code>"]
        intent["Per-shard intent store<br/><code>INTENT_FLUSH_INTERVAL_MS</code>"]
    end

    subgraph durable["fsync per write by default"]
        comp["Composition store<br/><code>COMPOSITION_FLUSH_INTERVAL_MS</code>"]
        raft["Raft log<br/><code>RAFT_FLUSH_INTERVAL_MS</code>"]
    end

    app --> gw
    gw --> chunk
    gw --> small
    gw --> intent
    gw --> comp
    gw --> raft

    app -. "<code>fsync(2)</code> forces<br/>fsync_pending()" .-> windowed

    classDef data fill:#1d4a44,stroke:#2a9d8f,color:#d6efe9
    classDef meta fill:#4a3a1c,stroke:#e9a13b,color:#f6e4c4
    classDef fabric fill:#242a36,stroke:#6b7a90,color:#c8cad8
    class chunk,small data
    class comp,raft,intent meta
    class app,gw fabric
```

*Teal is data, amber is the metadata spine. Everything inside the upper
box can lose up to its flush interval on unclean power loss; everything
in the lower box is durable per write until you set its flag.
`RAFT_FLUSH_INTERVAL_MS` is read only on single-node deployments; on a
cluster the Raft log is not driven by it at all. The dotted `fsync(2)`
arrow is the design — which client paths reach it today is listed under
[fsync(2) semantics](#fsync2-semantics).*

Two consequences worth internalising before you touch a flag:

- **Chunk group commit is always on** when `KISEKI_DATA_DIR` is set, so
  the default configuration already carries a ~100 ms chunk window. It
  is not opt-in.
- **Composition and chunk windows interact.** If composition is durable
  per write but chunks are windowed, a crash can leave a composition row
  pointing at fragments that were never flushed — so the orphan check at
  startup matters. Widening both is self-consistent; widening only one
  is the case that needs the scrub.

---

## Default behavior

With **no env vars set** (and `KISEKI_DATA_DIR` set — without it every
store is in memory and nothing survives a restart; see
[configuration](../admin/configuration.md#storage)), the shipped
behaviour is:

| Store | Default | Code |
|-------|---------|------|
| Chunk store | group commit, 100 ms (always on) | `runtime.rs`, `KISEKI_CHUNK_FLUSH_INTERVAL_MS` `.unwrap_or(100)` |
| Inline small-object store | group commit, 100 ms | `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` `.unwrap_or(100)` |
| Per-shard intent store (multi-node) | group commit, 100 ms | `raft_shard_store.rs` `DEFAULT_INTENT_FLUSH_INTERVAL_MS = 100` |
| Composition store | fsync per write | `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` unset |
| Raft log, single-node | fsync per write | `KISEKI_RAFT_FLUSH_INTERVAL_MS` unset |

| Event | Effect |
|-------|--------|
| Process crash / SIGKILL | no loss — the kernel still owns the dirty pages (for the chunk store since 2026-12-25; before, a killed process lost its latest chunk records) |
| Power loss / kernel panic | up to ~100 ms of chunk, inline and intent writes on that node that were accepted but not yet flushed |

Do not read this as "per-write fsync by default": three of the five
stores are windowed out of the box. The "fsync per write" rows are the
conservative half; setting `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` makes
the composition store windowed too. The local single-node FUSE
put-heavy benchmark hit ~2 800 op/s with the composition store at
per-write fsync and ~10 000+ op/s with it windowed (May 2026 matrix).

---

## Performance flags that trade durability for throughput

> Looking for `KISEKI_DISABLE_PNFS_LAYOUT`? It's a perf-correctness
> knob (NFSv4.1 fast-path workaround), not a durability knob —
> documented in [`performance.md`](performance.md#kiseki_disable_pnfs_layout-deprecated--leave-unset).


### `KISEKI_CHUNK_FLUSH_INTERVAL_MS` (chunk-store flush interval)

| Aspect | Value |
|---|---|
| Default interval | `100` ms |
| Group commit | **always on** when `KISEKI_DATA_DIR` is set (since `681de37`) |
| Disable group commit | not exposed — would require code change to `set_sync_per_write(true)`. Do **not** set `0`: unlike the small-object and intent knobs, `0` is not an opt-out here and is reported to reach `tokio::time::interval(0)`, which panics (not run; [escalation §2](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md)) |
| Recommended for production | default (`100` ms) |
| Recommended for perf bench | default |

When `KISEKI_DATA_DIR` is set, the chunk store ALWAYS runs in group-
commit mode: per-write fsync is skipped, and a periodic flush task
syncs the device, and then the chunk records if any changed, every N ms. The env var only tunes N.
The gateway's `fsync_pending` hook does the same, and callers at the same
time share one sync, so FUSE / NFS callers using `fsync(2)` still get
POSIX-compliant durability.

This was landed in `681de37` because per-write fsync was serializing
parallel chunk writers through the kernel's writeback queue (5
parallel 16 MiB PUTs went from ~620 ms total to ~370 ms after the
fix). Reverting to per-write fsync is not exposed via env var
because no production workload has been identified that benefits
from it — the under-replication scrub handles the loss window
mitigation on multi-node, and single-node deployments without
replication shouldn't be hosting durable data anyway.

**Loss window on power loss:** up to N ms of chunk data that the
gateway accepted but the kernel hadn't yet flushed. With erasure coding
there is one gap: the nonce, tag and key epochs that a node keeps for
another node's fragment are in a store that nothing syncs, so after a
power loss it can have the fragment without them.

**Multi-node mitigation:** the under-replication scrub (`kiseki-chunk-
cluster::scrub_scheduler`) walks `cluster_chunk_state` rows on
restart. Any chunk whose local copy is missing gets re-fetched from
peers via `GetFragment`. For Replication-3 with at most one
simultaneous power loss, every lost chunk has 2 surviving copies.
For EC-4+2 the under-replication scrub reconstructs from parity.
At the production scale (10-100+ nodes) simultaneous loss across a
quorum is the dominant constraint, not the per-node loss window.

**Single-node:** dev / smoke-test only. Loss window is a feature of
the group-commit pattern; not a target.

---

### `KISEKI_SMALL_OBJECT_FLUSH_INTERVAL_MS` (inline small-object store group commit, #212)

| Aspect | Value |
|---|---|
| Default interval | `100` ms (group commit **on by default** when `KISEKI_DATA_DIR` is set) |
| Disable group commit | set to `0` (strict per-write fsync) |
| Recommended for production | default (`100` ms) |
| Recommended for perf bench | default |

The `SmallObjectStore` (inline file content, ADR-030) is hit once per
inline PUT on the gateway ack path AND per applied entry in every
hosted shard's Raft state machine — all through one shared fjall
journal. Until #212 it was the last store running per-write
`PersistMode::SyncAll`, which serialized the gateway hot path and all
local shard appliers on one fsync-under-mutex. Default is now
page-cache per write (`PersistMode::Buffer`) + one periodic
`SyncAll` every N ms + a registered `fsync_pending` hook.

**Loss window on power loss:** up to N ms of locally-materialized
inline content. The same bytes are quorum-durable in the intent
(fanned to `min_acks` peers at ack) and ride the Raft-replicated
delta, so restart replay of the retained log re-seeds the store; a
snapshot-build flush barrier guarantees the log is never purged past
un-flushed inline puts.

**Multi-node mitigation:** intent quorum + Raft log replay, as above.

**Single-node:** dev only — same caveat as the chunk flag.

---

### `KISEKI_INTENT_FLUSH_INTERVAL_MS` (per-shard intent store group commit, #212)

| Aspect | Value |
|---|---|
| Default interval | `100` ms (group commit **on by default** on multi-node Raft deployments) |
| Disable group commit | set to `0` (strict per-write fsync) |
| Recommended for production | default (`100` ms) |
| Recommended for perf bench | default |

ADR-047's decoupled write ack — which applies to the S3 and native
surfaces only (`WriteSurface::is_async_ack_eligible`); NFS and FUSE
writes stay synchronous — records every such PUT in a per-shard
durable intent store and fans it to `min_acks` peers before acking.
Until #212 every coalesced intent batch paid a full fsync on the
producer AND on each fanned peer — stricter than the spec: ADR-047
rev-2 O4 / I-L5 define the ack durability point as **page cache on
`min_acks` nodes**. Default is now `PersistMode::Buffer` per batch
(OS page cache — survives process crash) + a periodic `SyncAll`
every N ms + a registered `fsync_pending` hook
(`RaftShardStore::flush_intent_stores`).

**Loss window on power loss:** an acked write is lost only if **all
`min_acks` nodes holding its intent lose power simultaneously**
within the flush window — the documented I-L5 whole-cluster
correlated-loss case. Any single-node power loss is recovered from
the surviving intent replicas (intent-recovery on election).

**A node that comes back from a power loss** may lack intents it had
acknowledged. It knows this from the machine's boot id, and does not
vouch for the shard's writes until the leader has had an answer from
every voter and the log has everything they held (a few seconds, no
action needed). While it is in that state **and** another voter is
away, a 3-voter shard keeps taking writes, but reads that must see the
latest write (NFS, FUSE, an S3 request with `x-kiseki-perspective`)
and deletes are refused. Bring back the missing voter. If that takes long, the leader logs `the settled floor does not move`,
and at 2 million writes in that state the shard refuses new S3 and
native writes. A node that is stopped with SIGTERM before a reboot is
not in this state.

**A node that never comes back** has to be drained, and while all the
other nodes are up and none is in the state above. Each of its shards
then stops counting it and removes it, and no acknowledged write is
lost. As long as another voter of a shard is away or unsure, that shard
keeps the dead node as a voter, the drain waits, and the leader logs
`drain: voter not fenced; not removed`. So drain a dead node soon: a
second loss before that can block the shard until one of the two is
back with its disk, or until two cluster admins
[force the dead node out](../admin/cluster-management.md#forcing-a-dead-node-out),
which can lose acknowledged writes.

**After restoring a node's data directory from a backup,** delete the
file `starts` in it before the first start. It counts the node's
starts, so that a node never orders two writes at the same position.

**Verification:** the discriminating test is a simultaneous hard
kill of `min_acks` nodes' power (not a single-node kill — `min_acks`
replication already covers that regardless of this knob).

**Single-node / `min_acks=1`:** the page-cache window has no
replica to recover from — set `0` if a single-node deployment
hosts data that matters (dev / smoke only).

---

### `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` (composition store group commit)

| Aspect | Value |
|---|---|
| Default | unset (per-write fsync via `PersistMode::SyncAll`) |
| Recommended value when set | `100` ms |
| Recommended for production | unset on single-node, `100` on multi-node |
| Recommended for perf bench | `100` |

When set, the composition store is opened with
`with_eventual_durability(true)` (`fjall.rs:228`) — every write
returns after its WAL append (`PersistMode::Buffer`) instead of
fsyncing. A periodic task calls `flush()` every N ms, forcing the WAL
to disk with `PersistMode::SyncAll`. The gateway's `fsync_pending`
hook is handed the same flusher (`runtime.rs`, the
`KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` block) — but see
[fsync(2) semantics](#fsync2-semantics) for which client paths actually
reach that hook today.

This was added to fix the FUSE p99 = 160 ms tail observed in the
May 2026 single-node matrix — root cause was per-write composition
store fsync contending with the chunk store's periodic device.sync
on the same disk.

**Loss window on power loss:** up to N ms of composition metadata
that the gateway accepted. The chunks are durable (per the chunk-
store group-commit guarantee above), but the `composition_id →
chunks` mapping may be lost — meaning the user-visible file is
unrecoverable even though the bytes are on disk.

**Multi-node mitigation:** the composition hydrator
(`kiseki-composition::hydrator`) replays Raft-committed deltas on
restart. Any composition whose local copy is missing gets
reconstructed from the per-shard Raft log replayed by peers. At
production scale this means the per-node loss window is invisible
to applications.

**Single-node:** dev only — same caveat as the chunk flag.

---

### `KISEKI_RAFT_FLUSH_INTERVAL_MS` (Raft log group commit — single-node only)

> **This knob has no effect on any cluster of 2+ nodes.** It is read
> only on the single-node log-store path (`runtime.rs`, the
> `else if let Some(ref dir) = cfg.data_dir` arm). Whenever
> `KISEKI_NODE_ID > 0` and `KISEKI_RAFT_PEERS` lists more than one peer,
> the node builds `RaftShardStore` instead, and the value is never read:
> it neither widens the loss window nor raises throughput. See
> [`2026-12-14-raft-flush-interval-is-inert-in-multi-node.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-raft-flush-interval-is-inert-in-multi-node.md).

| Aspect | Value |
|---|---|
| Default | unset (per-write fsync via `PersistMode::SyncAll`) |
| Applies to | single-node deployments only |
| Recommended for production (multi-node) | leave unset — it is ignored |
| Recommended for single-node perf bench | `100` |

When set on a single-node deployment, the Raft log (`kiseki-log::persistent_store::PersistentShardStore`)
opens via the `open_eventual` constructor — every log append commits
with `PersistMode::Buffer` (queues in the WAL, no fsync) and a
periodic background task drives one `PersistMode::SyncAll` every
N ms. When unset, every Raft append fsyncs inline.

Per the inline comment in `runtime.rs`: **"PUT path was fsync-bound
at ~31 k op/s with sync-per-write"** — setting this knob is what
unlocks the in-process-persistent matrix's 125 k op/s. Equivalent
shape to the chunk + composition group-commit flags above; landed
in `d5c56ad` (perf: eventual durability for FjallLogStore via
flush interval).

**Loss window on power loss (single-node):** up to N ms of Raft log
entries that were accepted but not yet flushed. With no peers there is
nothing to recover them from — single-node group commit moves writes
the application already saw succeed into the loss window. Dev only.

**Multi-node:** not applicable — the knob is not read (see above).

---

### `KISEKI_OBSERVABILITY=off` (perf-cluster opt-out)

| Aspect | Value |
|---|---|
| Default | unset (on) |
| Set to `off` / `0` / `false` / `disabled` | bypass `InstrumentedLogOps` + `InstrumentedKeyManager` wrappers |
| Recommended for production | unset (on) |
| Recommended for perf bench | `off` (clean baseline) |

Disables the metric-record + tracing-span wrappers around `LogOps` and
`KeyManagerOps` calls. Pure observability change — **does not affect
durability**. Use for perf-cluster runs (`infra/gcp/transport`) where
you need a clean baseline.

The hot-path `#[tracing::instrument]` macros are already at
`level = "debug"`, so production `RUST_LOG=info` / `warn` settings
already short-circuit span creation. The wrappers themselves cost
~100 ns per call (one atomic counter increment + one histogram
observation). For a 100 k op/s workload that's ~0.01 % overhead;
turn off only when measuring against a sub-µs baseline.

---

### `KISEKI_HYDRATOR_TRANSIENT_RETRIES` (composition hydrator backoff)

| Aspect | Value |
|---|---|
| Default | `100` (`DEFAULT_TRANSIENT_RETRY_THRESHOLD`, `kiseki-composition/src/hydrator.rs`) |
| Range | any non-negative integer |
| Recommended for production | default |

Number of retries before the hydrator declares a delta `stuck` and
halts. Lower values fail faster on a malformed delta; higher values
absorb more transient failures. **Does not affect durability of
already-applied deltas** — only how aggressively the hydrator gives
up on a problematic one. A halted hydrator surfaces as the
`composition_hydrator_halted` field of
`GET /cluster/shards/{shard_id}/leader`; there is no Prometheus gauge of that name.

---

### `KISEKI_RAFT_THREADS` (Raft worker pool size)

| Aspect | Value |
|---|---|
| Default | `max(num_cpus / 2, 4)` |
| Recommended | default |

Worker thread count for the dedicated Raft tokio runtime. **Does not
affect durability** — every Raft write still goes through the
configured per-shard log store (fjall-backed when `KISEKI_DATA_DIR`
is set, in-memory otherwise). Tuning is purely a CPU-allocation
trade-off between Raft and the data-path runtime.

---

## A knob that is NOT a durability trade

### `KISEKI_LOG_SEQUENCE_PRECHECK` (per-shard log collision assertion)

Listed here because operators will look for it among the `KISEKI_*`
knobs, **not** because it belongs with the flags above. It opens no loss
window and trades nothing for throughput — it trades CPU for detection,
which is the opposite direction.

| | |
|---|---|
| Default | **off** |
| Accepts | `1` / `true` / `on` / `yes` |
| Loss window | **none** — this is not a durability knob |
| Cost when on | one keyspace read per append, on the hot metadata path |
| On detection | the append is **refused** with `AlreadyExists`; the existing record is never overwritten |

**Single-node only.** The variable is read by
`kiseki-log::persistent_store::PersistentShardStore`, which is the
single-node log store; multi-node clusters use `RaftShardStore` and
never read it — the same shape as `KISEKI_RAFT_FLUSH_INTERVAL_MS`.

When enabled, verifies the shard's log holds no record at the sequence
about to be written. It exists to catch a regression in per-shard log
keying — the defect fixed in ADR-022 rev-6, where every shard shared one
fjall database keyed by a bare shard-local sequence, so one shard's
delta 1 overwrote another's and the clobbered shard then ceased to exist
on restart.

Off by default because after rev-6 that collision is **structurally
impossible**: each shard owns its database, so the key cannot collide.
The check is therefore an assertion, and its value is catching a
regression in the layout rather than guarding a live hazard — which is
what the tests in `crates/kiseki-log/src/persistent_store.rs` are for.
Paying a read before every append on the hot path for an impossible case
is the wrong default.

It exempts `SequenceNumber::BUFFERED` (`u64::MAX`, the split-cutover
sentinel), because two buffered writes to one shard legitimately share
it. Without that exemption the knob would convert a latent bug into a
false-positive outage on the split path.

## fsync(2) semantics

POSIX defines `close(2)` and `fsync(2)` differently:

- **`close(2)`**: releases the file descriptor. No durability
  guarantee. POSIX explicitly permits losing data that was written
  but not `fsync`'d before close.
- **`fsync(2)`**: blocks until all of this file's data and metadata
  is on stable storage.

**The design** (specified): `fsync(2)` drives `gateway.fsync_pending()`,
which runs every registered server-side fsync hook (composition store +
chunk store (device and records) + small-object store + per-shard intent stores, #212)
and returns only once data is durable.

**What ships** — verified 2026-12-15:

| Client path | `close(2)` | `fsync(2)` / COMMIT |
|---|---|---|
| FUSE (`kiseki-client mount`) against a server | drains the dirty buffer through the gateway; group-commit window applies | calls the client gateway's `fsync_pending()`. None of the client's remote gateways (`NativeRemoteGateway`, `RemoteHttpGateway`, `Nfs4Client`) override it, so it is the trait default `Ok(())` (`kiseki-gateway/src/ops.rs`): **no server-side flush is forced** |
| Native protocol `Fsync` RPC | — | the server handler calls `fsync_pending()` (`native/server.rs`). No shipped client sends this RPC (escalation §2, not traced here), so in practice nothing reaches it |
| NFSv3 | — | COMMIT, and a WRITE that asks for `DATA_SYNC` or `FILE_SYNC`, store the write buffer and call `fsync_pending()`. Other WRITEs answer `UNSTABLE` |
| NFSv4 | the write buffer is stored; group-commit window applies | as NFSv3 |

> **Warning — FUSE fsync does not force durability today.**
> An application that calls `fsync(2)` on a remote FUSE mount gets
> success without the server forcing its group-commit stores to disk.
> Recorded in §2 (remote `fsync_pending`) of
> [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md).
> Until fixed, the only bound on loss is the flush intervals above.

Apps that need durability must still call `fsync(2)` after critical
writes — that is the POSIX contract of every Linux filesystem (ext4,
btrfs, XFS), and it is the call the fix will honour.

---

## Failure-mode matrix

Three columns to track:
- **Default** = `KISEKI_DATA_DIR` set, no other env vars. Chunk,
  small-object and (multi-node) intent group commit are on at 100 ms;
  composition and the single-node Raft log are at per-write fsync.
- **+composition GC, single-node** = `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS=100`.
- **+composition GC, multi-node R-3** = same env var on a 3-node
  Replication-3 cluster.

`KISEKI_RAFT_FLUSH_INTERVAL_MS` is not a column: on multi-node it is
ignored, and on single-node it adds the Raft log to the windowed stores.

| Failure | Default | +composition GC, single-node | +composition GC, multi-node R-3 |
|---|---|---|---|
| Process crash / SIGKILL | no loss | no loss | no loss |
| OS reboot, no power loss | no loss | no loss | no loss |
| Single-node power loss after `close(2)` | up to 100 ms of chunk + inline data (composition is durable per write, so a comp→chunks mapping can point at chunks that were lost) | up to 100 ms of chunk + inline data + composition metadata; comp and chunks may not align — orphan checks at startup | the lost node recovers from peers (chunk scrub, composition hydrator); no loss unless the same writes were also in the window on every other replica |
| Power loss after `fsync(2)` | **not guaranteed today** — see [fsync(2) semantics](#fsync2-semantics): remote FUSE and NFS fsync/COMMIT do not force the server stores | same | same |
| Single disk failure | no loss (RAID / EC handles) | no loss | no loss |
| Single node failure (multi-node) | no loss (Raft majority) | n/a | no loss |
| Quorum loss (≥ 2 of 3 down) | accepted writes durable, new writes blocked | n/a | same |
| Whole-cluster power loss | each node can lose its last ~100 ms window; writes in the window on every replica are lost; run scrub at startup | per-node loss window of chunk + inline + composition state | same as default for chunk and inline; composition recovers from the Raft log on each node |

The intended invariant is that **`fsync(2)` is always durable**,
regardless of which flags are on, and that the group-commit flags only
affect writes the application didn't explicitly flush. That invariant is
**specified, not enforced** on the NFS and remote FUSE paths today (see
above).

---

## Recommended configurations by deployment

### Single-node dev / laptop

```bash
# Defaults. Chunk group commit is always on (100 ms loss window on
# unclean power loss); composition is durable per-write. Apps that
# need durability call fsync(2) explicitly.
unset KISEKI_COMPOSITION_FLUSH_INTERVAL_MS
unset KISEKI_OBSERVABILITY
```

### Multi-node production (3+ nodes, Replication-3 or EC)

```bash
# Composition group commit ON; chunk, inline and intent group commit
# are already on at 100 ms by default. A node that loses its window
# recovers from peers (chunk scrub, composition hydrator) unless the
# same writes were in the window on every replica.
# Do NOT set KISEKI_RAFT_FLUSH_INTERVAL_MS — multi-node ignores it.
export KISEKI_COMPOSITION_FLUSH_INTERVAL_MS=100
export KISEKI_CHUNK_FLUSH_INTERVAL_MS=100
```

### Perf cluster (GCP `compact` / `transport` profile, throughput baseline)

```bash
# Group-commit flags ON + observability OFF for clean baseline.
# KISEKI_RAFT_FLUSH_INTERVAL_MS is omitted: the GCP profiles are
# multi-node, where it is ignored. The "~31 k → ~125 k op/s" lift
# quoted for it was measured on the single-node in-process-persistent
# matrix and does not apply to a cluster.
export KISEKI_COMPOSITION_FLUSH_INTERVAL_MS=100
export KISEKI_CHUNK_FLUSH_INTERVAL_MS=100
export KISEKI_OBSERVABILITY=off

# pNFS layouts are now ON by default. The earlier 0.5 MB/s pNFS
# read regression was a server bug (fresh OPEN stateid seqid=0 +
# OPEN_DELEGATE_NONE_EXT mis-encoded as v4.2 instead of v4.1)
# resolved in commit `d7d90a5` (2026-05-10) — multi-node compose
# now reads at 800+ MB/s. Layouts are for reading only; clients
# write through the MDS.
#
# Leave KISEKI_DISABLE_PNFS_LAYOUT unset (or "0") for normal use.
# Set to "1" only if you need to force the MDS metadata-stream
# fallback for A/B testing or pNFS debugging.
# export KISEKI_DISABLE_PNFS_LAYOUT=1
```

### Single-node FUSE benchmark

```bash
# All three group-commit flags ON, observability OFF. Accepts the
# 100 ms loss window — single-node has no peers to recover from,
# so dev / smoke-test only.
export KISEKI_RAFT_FLUSH_INTERVAL_MS=100
export KISEKI_COMPOSITION_FLUSH_INTERVAL_MS=100
export KISEKI_CHUNK_FLUSH_INTERVAL_MS=100
export KISEKI_OBSERVABILITY=off
```

---

## Verifying durability under group commit

After enabling a group-commit flag, sanity-check the read-back path:

```bash
# 1. Write a file via FUSE.
echo "hello world" > /mnt/kiseki/durability-test.txt

# 2. fsync(2) explicitly.
fsync_test /mnt/kiseki/durability-test.txt   # any tool that calls fsync

# 3. Hard kill (NOT a graceful shutdown — kill -9 the kiseki-server).
sudo kill -9 $(pgrep kiseki-server)

# 4. Restart and read back.
kiseki-server &
sleep 2
cat /mnt/kiseki/durability-test.txt   # MUST print "hello world"
```

Note what this does and does not test: `kill -9` leaves dirty pages in
the kernel, so it passes even when no fsync reached the server stores —
it cannot detect the remote-FUSE / NFS gap described above. Only a
power cut (or a VM hard reset) between steps 2 and 3 tests the fsync
path.

If step 4 fails, file a bug with the `/metrics` snapshot showing
`kiseki_chunk_persistent_write_phase_duration_seconds` and whether the
runtime log contains `fsync hook: composition store (fjall) registered`.

---

## Cross-reference

- Performance numbers and the May 2026 fix sweep: [`docs/performance/README.md`](../performance/README.md)
- ADR-029 §Group commit for the chunk-store rationale
- ADR-040 §D6 / §D8.1 for the composition store / hydrator design
- `commit 681de37` — chunk-store group commit landing
- [`2026-12-15-shipped-surfaces-violate-the-theorem.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-15-shipped-surfaces-violate-the-theorem.md) — the NFS COMMIT and remote-fsync gaps above
- [The theorem](../architecture/theorem.md) — clause (D) and the failure model (Ax-F4) these windows are measured against
