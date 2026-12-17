# 2026-12-14 — Write envelope matrix, and a correction to the binders

**Envelope math, not execution.** Nothing on this page was run. Every
input is either a measured number with a cited source or a declared
constant from `infra/gcp/perf-cluster.tf`. Derived values are labelled
DERIVED and are arithmetic, not evidence.

This page exists because the question "what is the max throughput?" was
being answered from two numbers — `intent_fan_inner` 12.0 ms and
`composition_record` 13.5 ms — that do not mean what the escalation
says they mean.

> **Correction, 2026-12-17.** The 6-node "11.5 GB/s" ceiling used in
> §5–6 and §9 is `23 Gbps × 6 / 1.5` — the NIC alone. The `default`
> chunk pool is 2 of the 4 Local SSDs per VM (`perf-cluster.tf:105-112`);
> at Google's generic 4-disk write figure (1,400 MiB/s per VM), EC 4+2
> bounds aggregate bulk PUT near **2.9 GB/s**, at most 5.9 GB/s with the
> whole VM budget (DERIVED). The tables below are left as recorded; read
> their 6-node columns as an upper bound the disks do not reach. See
> [`docs/performance/theoretical-ceiling.md`](../../docs/performance/theoretical-ceiling.md)
> §3.2 and
> [`specs/escalations/2026-12-17-throughput-ceiling-deliberate-costs.md`](../escalations/2026-12-17-throughput-ceiling-deliberate-costs.md) §2.

## 1. The correction: the two binders are one binder

[`2026-08-27-write-path-to-half-read.md`](../escalations/2026-08-27-write-path-to-half-read.md)
§4 presents these as **"the two surviving binders"**, with
`composition_record` sitting *"beside"* the fan, and reasons from there
that *"remove the 12 ms forward, leave the 13.5 ms journal, ceiling
barely moves."* `crates/kiseki-composition/src/persistent/fjall.rs:1172`
goes further and calls it *"~13.5 ms of a ~25 ms write path"*.

**Read the spans. They are nested, not parallel.**

| | `mem_gateway.rs` |
|---|---|
| `composition_record_started` captured | **:3129** |
| `tokio::try_join!(chunk_fan_fut, intent_fan_fut)` | **:3529** |
| `observe_put_phase("composition_record", …elapsed())` | **:3748** |

The fan sits *inside* the `composition_record` span, at function-level
indentation reached on every path. So:

| quantity | value |
|---|---:|
| `composition_record` (outer span) | 13.5 ms |
| `intent_fan_inner` (inside it) | 12.0 ms |
| **composition-specific work** | **1.5 ms (11%)** |

Consequences:

1. **`12.0 + 13.5 = 25.5 ms` double-counts the fan.** The serial
   per-object path is **13.5 ms**, not 25.5 ms. The "~25 ms write path"
   in `fjall.rs:1172` is wrong.
2. **There is one binder, not two.** 89% of `composition_record` *is*
   the fan.
3. **§4's central inference is inverted.** Removing the 12 ms fan would
   leave ~1.5 ms, not 13.5 ms — the ceiling would move a great deal, not
   "barely".
4. The reading of `composition_record` as *"fjall journal-mutex
   contention on the shared SmallObjectStore Database"* was applied to a
   number that is mostly the fan. `chunk_write` and `raft_commit` are
   worse: `:3553`/`:3554` observe them with `parallel_fan_wall`
   **literally**, as declared back-compat aliases.

**What survives.** Journal-mutex contention on a shared `Database` is
real — probe 4
(`fsync_isolation.rs::measure_shared_database_amortisation_under_concurrent_writers`)
measures a shared `Database` as linear in writer count (5.47 → 42.93 ms
for 1 → 8) against near-flat separate ones. The KV-separation lever
(#267 verdict, #226 lever 3) may well be right. It is not supported by
`composition_record`, and its size is not 13.5 ms.

**A second inconsistency, unresolved.** Little's Law on the same run:
192 in flight (conc64 × 3 clients) at 22,275 op/s implies a **8.62 ms**
mean. Both binders exceed it. The phase block is labelled
`storage-1, 1.03M ingress ops` and the run spans conc64/128/256 cells
whose implied means are 8.6/23.6/42.6 ms, so the figures are plausibly a
blend across cells — which means **they are not attributable to the
22,275 op/s cell**. Not resolved here.

## 2. Methods

| method | shape | status |
|---|---|---|
| **single-box multi-instance** | 1 host, N server processes, `tempfile::TempDir` per node | all WALs + chunks + composition on one consumer SSD (CT1000P3PSSD8, **no PLP**). 2026-12-14: control arm moved **2.19×** with nothing changed — **cannot resolve anything below that** |
| **gcp 3-node compact** | 3 × `c3-standard-44-lssd`, 8 NVMe/node, 46.3 Gbps measured | source of every large-object number below |
| **gcp 6-node default** | 6 × `c3-standard-22-lssd`, 4 NVMe (2 chunk + 1 fast-small + 1 fast-meta), 23 Gbps/node | source of the 4 KiB numbers; **no large-object measurement exists** |

## 3. Measured basis

| quantity | value | source |
|---|---:|---|
| PUT 4 KiB, 6-node | **22,275 op/s** (= 91 MB/s) | 2026-06-10 `41b23b5`, 18 shards |
| GET 4 KiB, 6-node | **296,808 op/s** | same |
| NFSv4.2 write agg, 3-node | **1.71 GB/s** | 2026-05-15, 2 clients fio bs=1M direct=1 |
| S3 PUT 64 MB, 3-node | **1.094 GB/s** | 2026-05-15, 1 client 8-par |
| S3 PUT 1 MB serial | **103.7 MB/s** | 2026-05-15, Raft-commit bound |

**1.71 GB/s is the largest aggregate measured anywhere in this repo, and
it is on 3 nodes.** The 6-node fabric has never been measured for bulk.

## 4. Capacity — two cells don't fit

6-node default: 0.75 TB chunk pool × 6 = **4.50 TB raw** → **3.00 TB**
usable at EC-4+2 (1.5× amp), 1.50 TB at R-3.

| size | 10× | 100× | 1000× | 10000× |
|---:|---:|---:|---:|---:|
| 10 MB | 0.1 GB | 1.0 GB | 10 GB | 100 GB |
| 100 MB | 1.0 GB | 10 GB | 100 GB | 1.00 TB |
| 1000 MB | 10 GB | 100 GB | 1.00 TB | **10.0 TB — 3× OVER** |
| 10000 MB | 100 GB | 1.00 TB | **10.0 TB — 3× OVER** | **100 TB — 33× OVER** |

## 5. The crossover — where the 13.5 ms floor stops mattering

An object is latency-bound when `size / bandwidth < 13.5 ms`, i.e. below
`crossover = BW × 13.5 ms`. **A faster fabric has a *higher* crossover.**

| method | crossover | latency-bound sizes in this matrix |
|---|---:|---|
| 3-node NFSv4.2 (1.71 GB/s) | 23.1 MB | 10 MB |
| 3-node S3 64 MB (1.09 GB/s) | 14.8 MB | 10 MB |
| 6-node wire (11.5 GB/s, DERIVED) | **155.2 MB** | **10 MB, 100 MB** |

## 6. The answer to "optimal config": concurrency

Streams needed to saturate the fabric, `size / (13.5 ms + size/BW)`:

| size | 3-node 1.71 GB/s | 6-node 11.5 GB/s (DERIVED) |
|---:|---:|---:|
| 10 MB | 3.3 | **16.5** |
| 100 MB | 1.2 | 2.6 |
| 1000 MB | 1.0 | 1.2 |
| 10000 MB | 1.0 | 1.0 |

Single-stream achievable throughput:

| size | 3-node | 6-node (DERIVED) |
|---:|---:|---:|
| 10 MB | 0.52 GB/s | **0.70 GB/s** (vs 11.5 ceiling — 16× short) |
| 100 MB | 1.39 GB/s | 4.51 GB/s |
| 1000 MB | 1.67 GB/s | 9.95 GB/s |
| 10000 MB | 1.71 GB/s | 11.32 GB/s |

**The optimal config is therefore a function of object size, not of the
cluster.** At 10 MB you need ≥16 concurrent writers to see the fabric;
below that you are measuring the 13.5 ms floor. At 10 GB one stream
suffices. This is the single most actionable number on this page, and it
follows from the *corrected* binder — the 25.5 ms reading would have put
the 10 MB requirement at ~31 streams.

## 7. Time to write (bandwidth-bound cells)

At the measured 3-node 1.71 GB/s:

| size | 10× | 100× | 1000× | 10000× |
|---:|---:|---:|---:|---:|
| 10 MB | 0.1 s | 0.6 s | 5.8 s | 58.5 s |
| 100 MB | 0.6 s | 5.8 s | 58.5 s | 9.7 m |
| 1000 MB | 5.8 s | 58.5 s | 9.7 m | 1.62 h |
| 10000 MB | 58.5 s | 9.7 m | 1.62 h | 16.24 h |

Serial latency floor, independent of size and bandwidth: 1,000 objects
= 13.5 s, 10,000 objects = 2.2 min.

## 8. Small objects — where the binder binds

22,275 op/s × 4 KiB = **91 MB/s**. That is 5.3% of the 3-node bulk rate,
on twice the nodes. The binder governs this regime and essentially only
this regime; the large-file matrix above is bandwidth arithmetic in
which 13.5 ms is a rounding error above ~155 MB.

Holding op/s flat across sizes (1,459 MB/s at 64 KiB, etc.) is an
**assumption** — only 4 KiB was measured. The 64 KiB *read* point
(22,668 op/s · 1,417 MiB/s) is suggestively close but is a different
path.

## 9. What to measure next

1. **6-node bulk write.** The entire right-hand column is DERIVED from
   `23 Gbps × 6 / 1.5`. One `fio bs=1M` run settles it.
2. **A concurrency sweep at 10 MB** — §6 predicts saturation at ~16
   streams and 0.70 GB/s at 1. Both are falsifiable in one run.
3. **Re-export `pif.*` sub-spans.** §1's nesting means in-fan
   attribution has never been measured; only `pif.total` was exported.
4. **Resolve the Little's Law gap** in §1 by exporting phase histograms
   per concurrency cell rather than per run.
