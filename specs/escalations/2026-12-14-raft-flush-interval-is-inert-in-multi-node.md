# `KISEKI_RAFT_FLUSH_INTERVAL_MS` is inert in every multi-node deployment — recommended for production, set by GCP and compose, read only on the single-node path

**Status** (2027-01-02): **partly open.** The docs and the compose files are right.
Left: `infra/gcp/scripts/setup-raw-storage.sh` still sets the interval, and the budget
per log of ADR-049 §D4.6 is not built.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open** — performance and configuration; ADR-049 rev 6 (Proposed) carries the position. Clauses: (P), Π; the loss window it touches is Ax-F4.

**Date:** 2026-12-14
**HEAD:** `d4ee5615` (`perf/shard-sweep-journal-bound`; `origin/main` at
`fcfe25a3`, the squash of PR #320)
**Asked of:** architect — arising from "should the raft flush interval be
dynamic based on load, because it seems like a backpressure mechanism?"
**Stance:** adversary. Every figure was measured on this host today with
`kiseki-profile`; every code claim is cited by file and line. **§7 retracts
three claims made earlier in this same investigation** — read it before
reusing any number from the first pass.

## Cross-references

- [`2026-08-27-write-path-to-half-read.md`](2026-08-27-write-path-to-half-read.md)
  — "the gap to budget is **65× WAIT … not work**".
- [`2026-12-13-cluster-idle-under-full-load-rf-n.md`](2026-12-13-cluster-idle-under-full-load-rf-n.md)
  — independent mechanism for the same "cluster is idle" observation.
- `specs/architecture/adr/046-write-coalescing-batched-commit.md` §4
  (line 54) / §L1 (line 108) — the depth-gate rule, in a **REJECTED** ADR.
- `docs/operations/durability.md:253-259`, `:427` — the recommendation and
  loss-window claim contradicted below.
- **ADR-049 rev 6 §D4.6** (2026-12-14) — the amendment answering asks 3,
  4 and 6: durability cadence becomes a `TierPolicy` dimension, the raw
  per-store interval is replaced by a per-WAL loss-window budget with a
  device-derived floor and staggered phases. Its Q39 carries ask 5
  (measure the resolved-tier case before tuning the formula).
- `infra/gcp/scripts/setup-raw-storage.sh:323`, `docker-compose.3node.yml`,
  `crates/kiseki-profile/src/harness.rs:861` — the three places that set it.

---

## 1. Verdict

`KISEKI_RAFT_FLUSH_INTERVAL_MS` is read in **exactly one place**
(`crates/kiseki-server/src/runtime.rs:1108`), and that place sits inside the
`else if let Some(ref dir) = cfg.data_dir` arm of the `log_store` selector.
The selector's first arm is taken whenever the node has peers:

```rust
// crates/kiseki-server/src/runtime.rs:861
let log_store: … = if cfg.node_id > 0 && cfg.raft_peers.len() > 1 {
    // Multi-node Raft: consensus-replicated log store.
    … kiseki_log::RaftShardStore::new(…)
```

So on **any** cluster of 2+ nodes the knob is parsed and discarded. The
periodic fsync task it is documented to start
(`runtime.rs:1126-1146`) never spawns. `RaftShardStore` holds
`Arc<OpenRaftLogStore>` per shard (`raft_shard_store.rs:98`); the
`FjallLogStore` / `PersistentShardStore` pair the knob drives is never
constructed on that path. `FjallRaftLogStore::open` has **zero production
callers** anywhere in `crates/`.

Three places set it on multi-node clusters:

| where | value | nodes |
|---|---|---|
| `infra/gcp/scripts/setup-raw-storage.sh:323` (systemd unit) | 100 | 3–6 |
| `docker-compose.3node.yml` (×4) | 100 | 3 |
| `crates/kiseki-profile/src/harness.rs:861` | 100 | `--nodes N` |

And `docs/operations/durability.md:259` recommends it **specifically for
multi-node**:

> | Recommended for production | `100` (multi-node Raft re-replicates the
> loss window) |

with `:427` describing the consequence:

> `KISEKI_RAFT_FLUSH_INTERVAL_MS=100` widens the per-node loss window to
> also cover the last ≤ 100 ms of Raft log appends.

**Neither happens.** On multi-node the window is not widened (so durability
is *better* than documented) and the throughput lift the knob exists for is
not obtained either. The doc's own prose names the store —
`kiseki-log::persistent_store::PersistentShardStore` — which is the
single-node store; the contradiction is visible in the documentation itself.

## 2. How this was found: a metric that reported zero

Ask 1 of the first draft of this escalation was "instrument the barrier".
Three series were added (`crates/kiseki-raft/src/log_metrics.rs`):
`kiseki_raft_log_barrier_entries`, `_duration_seconds`, `_total`, wired into
`FjallLogStore::flush` and `::fsync_barrier`, threaded through
`ShardDbConfig` (the single construction point) and registered as
`ServerMetrics::raft_log`. Three unit tests pass; all three families export.

Against a live 3-node cluster, **every series read zero** — including
`barrier_duration_seconds_count`, which counts barriers regardless of how
many entries they covered:

| series | 100 ms arm | 5 ms arm |
|---|---|---|
| `barrier_entries_count` | 0 | 0 |
| `barrier_duration_seconds_count` | 0 | 0 |
| `barrier_total` | 0 | 0 |

A zero barrier count on a cluster taking ~20–28 k writes is not a
measurement, it is an unwired instrument. That is the same failure shape
`CLAUDE.md` already records for the `I-FUSE-n` regex — **an instrument that
cannot see a thing reports neither pass nor fail for it** — and it is the
only reason the inert knob was noticed at all. The metrics are retained: on
the single-node path they measure the real barrier, and their silence on
multi-node is now a positive signal that the path differs.

## 3. What the knobs that *do* work are worth

Reachable on multi-node, because both sit after the `log_store` chain closes
at `runtime.rs:1172`:

- `KISEKI_CHUNK_FLUSH_INTERVAL_MS` — `runtime.rs:1332`
- `KISEKI_COMPOSITION_FLUSH_INTERVAL_MS` — `runtime.rs:2073`

Also multi-node-reachable and **not varied in any run here**:
`KISEKI_INTENT_FLUSH_INTERVAL_MS` (`raft_shard_store.rs:912`), which governs
intent-store group commit and is the likeliest real lever on this path.

Measured, `--protocol native --binding tcp --shape put-heavy --concurrency
16 --object-size 65536 --duration-secs 30 --nodes 3`, no profiler attached,
all three interval knobs moved together:

| arm | throughput | p50 | p99 | errors |
|---|---|---|---|---|
| 100 ms | 673.5 op/s | 2.99 ms | 440 ms | **359 — arm invalid** |
| 5 ms | **949.0 op/s** | 3.11 ms | 187 ms | 0 |

The 100 ms arm **fails the suite's own C-2 rule** ("never report numbers
while ops are failing"), so the honest reading is: one valid data point at
949 op/s, and an unexplained 359-error arm that needs its own
investigation. **No throughput ratio is claimed.** Whatever difference
exists belongs to the chunk and composition flushers, not to the Raft knob.

## 3b. The dominant off-CPU stack is the per-shard intent flusher — its cadence effect is RETRACTED as within-noise

A frame-pointer rebuild (`RUSTFLAGS="-C force-frame-pointers=yes"`, full
workspace, 2026-12-14) resolved a caller chain that two earlier traces
could not:

```
fjall::journal::writer::Writer::persist
  ← fjall::journal::Journal::persist
    ← fjall::db::Database::persist
      ← kiseki_log::raft_shard_store::RaftShardStore::spawn_intent_flusher::{closure}
        ← tokio blocking pool
```

Not the Raft log, and not the composition store. **Before frame
pointers every fjall persist from every caller collapsed into one map
key**, because the stacks were 2 frames deep — which is why that entry
appeared to total 945 s and to "grow 41 %" between runs. It was never
one stack.

Off-CPU attribution, 3 nodes, 30 s window, clean run (0 errors, 0 map
overflow):

| call site | blocked |
|---|---|
| idle park (tokio blocking pool) | 1794.6 s — **not work** |
| `apply_hydration_batch` | 426.1 s (142 s/node) |
| intent-flusher fsync | 425.8 s (142 s/node) |
| `FileBackedDevice::write` | 105.2 s |

Cadence sweep — untraced, 3 nodes × 9 shards, concurrency 16, 64 KiB,
30 s per arm, **only** `KISEKI_INTENT_FLUSH_INTERVAL_MS` varying
(Raft/composition/chunk pinned at 5 ms):

| `INTENT_FLUSH_INTERVAL_MS` | op/s | MiB/s | p50 | p99 | errors |
|---|---|---|---|---|---|
| `0` (strict per-write fsync) | 349.7 | 21.86 | 35.1 ms | 280.9 ms | 0 |
| `100` (**default**) | 882.9 | 55.18 | 3.2 ms | 215.9 ms | 0 |
| `500` | 1132.3 | 70.77 | 2.6 ms | 206.9 ms | 0 |
| `2000` | **1498.7** | 93.67 | 2.6 ms | **137.6 ms** | 0 |

Monotonic, zero errors throughout, and not yet asymptotic at 2000 ms.
This was originally read as the default leaving **1.70×** on the table
against 2000 ms, and as the first lever in this investigation that
demonstrably moved the number.

> ⚠ **RETRACTED 2026-12-14 — within noise.** A later sweep on this same
> host re-ran a byte-identical control arm and measured **552.6 →
> 252.9 op/s, a 2.19× swing with nothing changed**
> (`specs/performance/2026-12-14-local-3node-raft-fsync-void.md`). An
> error bar of 2.19× cannot resolve a 1.70× effect, so **no cadence
> conclusion survives from this table.**
>
> The knob is *not* the problem: `harness.rs:891` does forward
> `KISEKI_INTENT_FLUSH_INTERVAL_MS` to the spawned servers, so unlike
> the W6 sweep this reading is not a plumbing artifact. It is simply
> unresolvable on a host where three nodes, the client and the chunk
> devices share one consumer SSD. The monotonicity is the kind of
> pattern that noise produces readily in four samples — the W6 sweep
> produced an equally clean-looking 3.89× ordering that a repeated
> control arm then destroyed.
>
> The cadence default may still be costly. Deciding it needs the
> `default` GCP profile (ADR-049 Q39). ADR-049 rev 6 cites this section
> and has been corrected accordingly.

Raising the interval does widen the I-L5 window, which is a real cost,
not a free win — but a bounded and spec-sanctioned one: ADR-047 rev-2
§O4 puts the ack durability point at page cache on `min_acks` nodes, so
single-node power loss is still covered by the surviving intent
replicas. Only correlated power loss of every `min_acks` holder within
the window loses an acked write.

## 3c. The knob is per-store; the cost is per-node × shards

`raft_shard_store.rs:831` opens a **separate** `FjallIntentStore` per
shard (`base.join(shard_id)/intents`) and calls
`spawn_intent_flusher` for each. The knob is written and documented as
though it configures one flusher. It configures every per-shard
flusher, independently and unsynchronised.

Per-node shard count under ADR-033 is not small, and does not shrink
with the cluster. With `initial_shards = max(min(3N, 64), 3)` and each
shard replicated to RF nodes, per-node replicas are `RF × shards / N`:

| cluster | shards | per node (RF=3) |
|---|---|---|
| 3 nodes | 9 | **9** |
| 10 nodes | 30 | **9** |
| 21 nodes | 63 | **9** |
| 22+ (cap binds) | 64 | 192/N, falling |

Below the 64-shard cap the `3 × N` multiplier and the `/N` spread
cancel exactly: **~9 intent stores per node at any cluster size.** So
the measured fsync amplification is the designed steady state, not a
small-cluster artifact — at the default cadence, **9 × 10 = 90
fsyncs/sec/node**, not 10. Nothing in ADR-047, `durability.md` or the
code comment reasons about that aggregate, and `multiplier` is
admin-configurable (ADR-033 §1), so raising it to 6 doubles per-node
fsync rate with nothing indicating that is what it does.

Mitigation exists and was not in play here: `intent_store_base`
resolves through ADR-049 tiered placement
(`boot_paths.rs:100`, `resolved_tier(FjallStoreTier::IntentStore)`),
falling back to `data_dir` only when no tier pointer exists. Locally
that fallback put all 27 WALs on one ext4 filesystem sharing one jbd2
journal. Whether separate devices dissolve the effect is **unmeasured**
and is a GCP question.

## 3d. Where the 100 ms default came from: nowhere

`DEFAULT_INTENT_FLUSH_INTERVAL_MS = 100`
(`raft_shard_store.rs:196`). Its entire stated justification is the
comment above it:

> Default flush cadence for the intent store's group commit (#212).
> **Matches `KISEKI_CHUNK_FLUSH_INTERVAL_MS` / the composition
> flusher.**

It is 100 ms because its neighbours are 100 ms. Checked against the
layers that should own the number:

| source | what it says about the interval |
|---|---|
| ADR-047 (owns the ack contract) | **no cadence value at all** — zero occurrences |
| ADR-047 rev-2 §O4 / I-L5 | specifies the durability *point* (page cache on `min_acks`), never the window that sizes it |
| `docs/operations/durability.md:185` | "Recommended for production: default (`100` ms)" — no loss budget computed |
| `raft_shard_store.rs:194` | "matches the other two knobs" |

So three knobs sit at 100 ms by mutual reference, none anchored to a
measurement or to a stated loss tolerance. The other 100 ms values in
the specs (ADR-026's Raft heartbeat, the hydrator poll cadence in
I-CP6) are unrelated parameters that happen to share the number.

This is the same defect class as §1: a durability/throughput parameter
governed by a commit message rather than by a decision record. **Its
cost remains unpriced** — §3b's 1.70× is retracted as within-noise, so
the objection here is that the constant is unjustified, not that it is
expensive. Those are different claims and only the first is supported.

## 3e. Ground truth: what the disk can actually do

Everything above was measured without once establishing the hardware
floor. Doing that reframes all of it. Device: `CT1000P3PSSD8`
(Crucial P3 Plus — DRAM-less QLC consumer NVMe, `write_cache = write
back`, no power-loss protection), ext4 on `/dev/nvme0n1p2`:

| operation | QD1 | QD16 | QD32 |
|---|---|---|---|
| random 4 KiB read | 5,664 | 111,279 | **133,981** |
| 4 KiB write, unsynced | **281,948** | — | — |
| 4 KiB write + `fdatasync` | **178** | **1,605** | — |
| 4 KiB write + `fsync` | **81** | — | — |
| sequential buffered | 1,107 MiB/s | — | — |

**Reads exceed 130 k IOPS; durable writes manage 178/s.** That is a
69× gap at matched 16-way concurrency and ~1,580× between buffered and
durable at QD1. Differential diagnosis, all on the same host:

- **not CPU/kernel** — unsynced writes reach 281,948 IOPS on the same
  code path;
- **not the device or PCIe link** — reads reach 133,981 IOPS;
- **not a lock or journal serialisation** — concurrent `fdatasync`
  against separate files scales **8.93×** from 1→16 threads;
- **it is the device's durable-write path.** Without PLP every FLUSH
  waits on a NAND commit: 5.6 ms `fdatasync`, 12.4 ms `fsync`.

### What this does NOT establish: where kiseki bottlenecks

An earlier draft of this section read "kiseki sustains ~970 PUT/s
against a durable ceiling of 842–1,605/s, so it is running at 60–100 %
of what this disk can do, and the local write path is hardware-bound."
**Both halves of that are wrong**, and the second is the more
misleading.

**Unit error.** PUT/s and fsync/s are not the same quantity. Group
commit makes one fsync cover many writes, so they do not convert 1:1 —
kiseki could exceed 1,605 PUT/s without exceeding the fsync ceiling.
The sweep's own data shows the amortisation:

| interval | fsync/s demanded | PUT/s achieved | PUTs per fsync |
|---|---|---|---|
| 0 (sync per write) | = op/s | 349.7 | **1** |
| 100 ms | 300 | 882.9 | **~3** |
| 2000 ms | 15 | 1,498.7 | **~100** |

Only the `interval=0` arm is genuinely fsync-pinned (349 op/s sits
inside the measured 180–1,605 band). Raising the interval does not make
fsyncs faster; it makes each cover more work. Group commit converts a
latency problem into a batching problem. At the 100 ms default, 300
fsync/s against ~1,605 available is ~19 % utilisation — **not**
saturation.

**Category error, which matters more.** "Hardware-bound" describes this
*test configuration*, not kiseki. The durability path for one write
reaches `min_acks` replicas of a shard's Raft group, which live on
**different nodes** and therefore **different disks**: latency is the
`max` over replicas, not a sum, and cluster durable capacity is
`N × per_node_capacity`. **That aggregation is the design, and this
harness collapses it** — three co-located "nodes" share one
`/dev/nvme0n1p2`:

| | this box | real 3-node | 100-node |
|---|---|---|---|
| WALs | 30 | 30 | ~900 |
| **physical devices** | **1** | **3** | **100** |
| WALs per device | **30** | 9 | 9 |

That is 3× the WAL density *and* 1/3 the devices — a ~9× handicap
against a real 3-node cluster, before the drive being consumer QLC
rather than PLP. Worse, the paths that production separates are
co-resident here: chunk data, WAL and composition all land on one drive
behind one ext4 journal. Visible directly in the bpf trace —
`FileBackedDevice::write` 518.7 s *alongside* `Writer::persist` 945.3 s,
chunk payload competing with WAL fsync for one device. Separating them
is what ADR-049's tiers exist for, and the harness honours none of it
(the intent tier falls back to `data_dir` — Q39).

### What remains unexplained

Removing 285 fsync/s (100 ms → 2000 ms) bought 616 op/s while fsync
looked only ~19 % utilised. Either aggregate demand is well above
intent alone (composition + chunk flushers + payload writes on the same
device, plausibly 2–3×, which would approach saturation), or an fsync
costs more than its own latency by stalling concurrent writers. **This
document cannot distinguish those** and does not assert either.

### And the cost is load-independent

`raft_shard_store.rs:907` is a blind `tokio::time::interval` that calls
`flush()` with no dirty check. An idle shard fsyncs every interval
forever, so those 300 fsync/s are burned **at zero load**. The tax
scales with `stores × 1/interval`, not with write rate.

### Consequences for the earlier sections

- "More WALs contend" (§3c) is **wrong as a mechanism**. More WALs
  issuing concurrent fsyncs extract *more* aggregate durable
  throughput (8.93× scaling). They hurt by spending a fixed
  load-independent rate from a scarce budget — a different defect with
  a different fix.
- **Staggering is backwards.** For 30 stores: staggered ≈ 30 × 5.6 ms
  ≈ 168 ms; issued concurrently ≈ 30/1,605 ≈ 19 ms. Batching is ~9×
  faster for identical fsync count and identical exposure. ADR-049
  rev 6 I-DI12 has been inverted accordingly.
- **No local write number characterises kiseki.** June's 3,712
  op/s/node was PLP-class Local SSD. Every PUT figure in this document
  measures 30 WALs plus chunk payload plus composition on one consumer
  QLC SSD.
- **The 1.70× cadence result is retracted entirely** (§3b), not merely
  configuration-specific: a 2.19× control-arm swing on this host cannot
  resolve it. ADR-049 rev 6 was built on it and now rests on the
  structural argument alone. Whether cadence matters on a PLP-class
  per-node device is Q39, unmeasured. The amendment's
  *shape* survives either way; its magnitude does not transfer.

### Production consequence

Two separable conclusions, and only the first is a system finding.

**1. Media class is an insufficient predicate (transferable).** The
same `MediaType::Nvme` label spans three orders of magnitude in the
only metric a WAL cares about. A WAL-hosting tier needs a
**durable-write requirement** (≥ 10 000 `fdatasync`/s/node) verified by
a **boot probe**, not a media preference. ADR-049 rev 6 §D4.6.1. This
stands on the device ladder alone and does not depend on anything
measured about kiseki.

**2. Per-node fsync demand does not grow with the cluster.**
`stores_per_node = RF × shards / N` ≈ **9**, constant below ADR-033's
64-shard cap and *falling* (`192/N`) above 22 nodes. So demand is
`9 / interval` ≈ 90 fsync/s/node at the default — the same for a
100-node cluster as for a 3-node one, and under 1 % of a PLP device.
On correct hardware the metadata path is not expected to be the
write-path ceiling; chunk bandwidth, network, EC encode and Raft
round-trips are the candidates. **Expectation, not measurement** — this
host cannot test it.

### Standing consequence for this document

**There is still no valid measurement of the write path.** Every
throughput figure here was taken on a configuration that collapses the
per-node device aggregation the design depends on. The GCP
`default`-profile re-run is not a refinement; it is the only thing that
can produce a number about kiseki rather than about this drive.

## 4. The ADR position, corrected

ADR-046 §L1 specifies exactly the depth-gate rule the original question
proposed — *"flush immediately while queue depth < 2 … a depth-1 write never
waits `FLUSH_INTERVAL`"* — but ADR-046's status is:

> **❌ REJECTED (2026-05-29) — built, measured flat, reverted.**

`KISEKI_WRITE_COALESCE_MAX_BATCH` / `_FLUSH_US` have zero occurrences
anywhere in the repository because the code was reverted, not because it was
never written. The rejection is about **entry batching (W1)** — openraft
already auto-batches via `max_payload_entries: 300` — and says nothing about
fsync cadence (W6, `a46d8088`).

**But the adaptive-interval question is now moot for the Raft log on
multi-node**, because there is no interval in effect to make adaptive. The
question should be re-asked of `KISEKI_INTENT_FLUSH_INTERVAL_MS`, which is
the cadence knob that *is* live on that path.

ADR-046's rejection note also pre-registered the standing mystery: *"The
real write bottleneck is a **stacked off-CPU wait** in the full-server commit
pipeline (~15 ms local / ~42 ms GCP), mechanism still unproven."* Still
unproven; nothing here resolves it.

## 5. The servers are idle (unchanged, and the one robust result)

pprof, 99 Hz, 3-node, node 1: **107 samples ≈ 1.08 s of CPU across a 30 s
window — 3.6 % of one core.** CPU splits between `crc32c` under
`FileBackedDevice::write` (14.0 %) and `aws_lc_0_47_0_aesni_gcm_encrypt`
(13.1 %). The bound is off-CPU. pprof-rs delivers `SIGPROF` to an arbitrary
thread and undercounts in threaded processes, so treat this as a floor —
even a 10× undercount leaves the cluster idle.

## 6. A separate observability defect: four phase labels, one measurement

`kiseki_gateway_put_phase_duration_seconds_sum` reports, byte-identically:

| phase | arm A | arm B |
|---|---|---|
| `chunk_write` | 344.7443770019999 | 331.93973116999996 |
| `parallel_fan_wall` | 344.7443770019999 | 331.93973116999996 |
| `raft_commit` | 344.7443770019999 | 331.93973116999996 |
| `composition_record` | 344.7793525380002 | 332.0615186920006 |

Three labels are identical to the last digit, the fourth within 0.04 %.
These stages run inside the parallel fan, so the fan's wall time is recorded
four times under four names. The breakdown **cannot attribute cost between
chunk write and Raft commit** — the one question an operator would use it
for. Any "raft_commit is N % of the PUT" statement built on it is unsound.

## 7. Retractions from the first pass of this investigation

Stated plainly, because these numbers were already written down:

1. **"100 ms → 5 ms is 3.7× (129.9 → 479.8 op/s), attributable to
   `KISEKI_RAFT_FLUSH_INTERVAL_MS`."** Wrong twice over: three knobs moved
   together, and the Raft one was inert on that 3-node topology.
2. **"The servers measured 129.9 op/s at 100 ms."** Taken with the pprof
   guard attached. Same configuration without it: **673.5 op/s** — the
   profiler was a **~5× confound** that was not controlled for. Any
   throughput figure from a `KISEKI_PPROF_OUT` run is a profiling number,
   not a performance number.
3. **"`raft_commit` is 75 % of the operation."** Rests on the §6
   conflation; the correct statement is "the parallel fan is 75 %".

Additionally, "`kiseki_intent_commit_batch_size` is ~1.00 in both arms"
stands as measured but licenses nothing about the Raft log — it measures the
intent store. (In hindsight that metric was pointing at the right
subsystem; §3b arrived there by a different route.)

Two further retractions, from the later passes:

4. **"`Writer::persist` rose 41 % (669 s → 945 s) after the hydration
   fix."** Void. Both figures are a *merged map key*: with 2-frame
   stacks every fjall persist from every caller summed into one entry.
   The earlier run also overflowed its stack map, truncating totals and
   dropping entries outright (`FileBackedDevice::write` is absent from
   it and 518.7 s in the next run — it did not appear from nowhere).
   Neither run supports a before/after comparison of anything.
5. **"The shared ext4/jbd2 journal theory was wrong."** That retraction
   was itself too broad. What the bare-process run refuted was *docker*
   as the cause; it could not refute ext4, because it also placed every
   WAL on the same ext4 filesystem. §3c restores the mechanism on
   direct evidence (`jbd2_log_wait_commit` and `rq_qos_wait` on
   `kiseki-raft` threads; 27 WALs, one journal) rather than the latency
   inference originally used.

6. **"The fsyncs serialise on one jbd2 journal" / "9 WALs contend".**
   Refuted by §3e: concurrent `fdatasync` scales 8.93× to 16 threads,
   which a shared journal would prevent. The ext4 journal is at most
   secondary; the dominant cost is the device's durable-write path.
   Note this is the *third* position taken on ext4 in this document —
   asserted, retracted, restored, now refuted — and only the last one
   rests on a direct measurement of the mechanism.
7. **The staggered-phase design** (ADR-049 rev 6, first draft).
   Inverted: batching concurrent fsyncs is ~9× faster than spreading
   them for identical durability.

A note on method, since it cost four passes and most of a day. A CPU
sampler (pprof) can only ever report "not CPU", which it did three
times. Blocked time needs an off-CPU tool; off-CPU stacks need frame
pointers to be attributable; and **none of it means anything until the
hardware floor is known.** The correct first measurement was ten
minutes of `fdatasync` benchmarking (§3e) — it would have framed every
later number, and without it three application-level mechanisms were
proposed for what is substantially a device limit. Measure the floor
before attributing the gap.

## 8. Asks

1. **Decide what `KISEKI_RAFT_FLUSH_INTERVAL_MS` should do on multi-node.**
   Either wire it into the `RaftShardStore`/`OpenRaftLogStore` path, or make
   it a hard error / loud warning when set with `raft_peers.len() > 1`.
   Silently discarding a durability knob is the worst of the three.
2. **Fix `docs/operations/durability.md:253-259` and `:427`** regardless of
   (1) — today they recommend for multi-node production a knob that
   multi-node ignores, and describe a loss window that multi-node does not
   have.
3. **Derive `DEFAULT_INTENT_FLUSH_INTERVAL_MS` from a stated loss
   tolerance, or record that it is a guess (§3d).** 100 ms is currently
   justified only by matching two neighbouring knobs, and §3b prices
   that choice at 1.70×. The decision belongs in ADR-047, which owns
   the ack contract and today names no interval. The same question
   applies to the chunk and composition defaults it was copied from.
4. **Decide whether the cadence should be per-node rather than
   per-store (§3c).** At the designed ~9 shards/node the knob yields
   90 fsyncs/sec/node, which neither the ADR nor the operator doc
   acknowledges; `multiplier` is admin-tunable, so this scales with a
   setting nobody connects to fsync rate. A per-node budget, or
   staggered flusher phases, would decouple the two.
5. **Measure the intent tier on separate devices before optimising
   further (§3c).** `intent_store_base` can resolve to its own mount
   via ADR-049. Locally it fell back to `data_dir`, putting 27 WALs on
   one ext4 journal. If tiered placement dissolves the effect, the
   cadence default matters far less than §3b suggests — and that is a
   GCP measurement, not a local one.
6. **Adopt the adaptive-cadence question here instead of on the Raft
   knob.** The original question ("should the flush interval be
   dynamic under load, it looks like backpressure") is moot for the
   Raft log, which has no live interval on multi-node (§1) — but it is
   live and quantified for the intent flusher. ADR-046 §L1's rejected
   depth-gate rule is the obvious starting shape.
7. **Investigate the 359 errors** in the earlier 100 ms arm —
   unexplained, and they invalidated an entire arm. (Distinct from the
   400 k device-full errors, which are explained: a 4 GiB file-backed
   device filling 45 s after tracing stopped.)
8. **Fix the §6 phase-label conflation** so the next measurement can
   attribute rather than total.
9. **Make the intent flusher demand-driven (§3e).**
   `raft_shard_store.rs:907` flushes on a blind timer with no dirty
   check, so 30 stores burn 300 fsync/s at zero load — ~20 % of the
   measured device budget for nothing. This is the only one of the
   proposed changes that reduces *idle* cost, and it is independent of
   both cadence and placement.
10. **Add a durable-write requirement + boot probe for WAL tiers
    (ADR-049 rev 6 §D4.6.1).** `MediaType::Nvme` spans three orders of
    magnitude in fsync rate; the resolver currently treats it as
    sufficient. Needs a number (≥ 10 000 `fdatasync`/s/node) and a
    probe, plus a boot warning when `write_cache = write back` without
    power-loss protection — a durability hazard independent of speed.
11. **Call `IntentStore::prune`.** It exists (`intent.rs:205/337`) and
    has **zero production callers** — both call sites are inside
    `mod tests` (from line 1570). Measured intent growth is
    ~0.25 MiB/s/node ≈ 21 GiB/day/node at ~700 op/s, never reclaimed.
    The journal itself is bounded (fjall truncates after memtable
    flush, with defaults we never chose — every `Database::builder`
    call in the tree uses them); the accumulating LSM data is not.
    Unrelated to cadence, and arguably more urgent.

## 9. What this does not claim

- **No regression.** The knob has been inert on multi-node for as long as
  the `RaftShardStore` branch has existed; nothing got worse.
- **No throughput ratio**, per §3 — one arm is invalid.
- **Not the write gap.** §3e supersedes the earlier framing: local PUT
  throughput sits at 60–100 % of this device's measured durable-write
  ceiling, so the gap to June's 3,712 op/s/node is substantially a
  hardware-class difference (consumer QLC vs PLP Local SSD), not an
  unexplained software deficit. What remains genuinely unmeasured is
  kiseki's behaviour on PLP-class storage.
- **No throughput claim about PLP hardware.** Every figure here is from
  one consumer SSD. The ≥ 10 000 `fdatasync`/s requirement is derived
  from the June target, not measured.
- **Run-to-run variance is ±33 %**, not the ±10 % claimed mid-
  investigation: three nominally identical configs gave 697.8 / 882.9
  / 970.8 op/s (one had concurrent `du` I/O, one a 60 s duration). No
  single-arm difference under ~1.5× should be trusted — which includes
  the hydration group-commit change, whose effect sits inside that
  band and remains unproven at cluster level.
- **No claim about GET**, which was never under test.
