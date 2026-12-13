# 2026-12-13 — local 3-node committer-round probe (non-networked floor)

> **This is a targeted probe, NOT a `kiseki-profile` matrix run.** It measures
> one layer — the per-shard committer's incorporate round — against a real
> 3-node Raft group on loopback. There are no protocol-level op/s here and
> nothing in it is comparable to the GCP `default` figures. It is recorded
> because it is the first measurement of any kind since 2026-06-10, and
> because it measures a code path that has never been measured at all.

| | |
|---|---|
| HEAD | `879dc45` (`parity/22c-row-audit`, = PR #319) |
| Hardware | dev workstation — AMD Ryzen 7 6800H, 16 threads, 27 GiB, ext4 on NVMe (`/dev/nvme0n1p2`), kernel 7.3.8 |
| Topology | **3 Raft nodes as 3 processes on ONE host**, loopback TCP, fjall persistent log, `sync_per_write = true` (inline `PersistMode::SyncAll` per append batch) |
| Driver | `cargo nextest run -p kiseki-log --release --run-ignored=only --test committer_round_probe --test-threads=1` |
| What changed since 2026-06-10 | the pipelined committer drain — `1c8ae68` (#230), `96fb901`, `5317a36` (#253), landed **2026-06-11**, `DEFAULT_PIPELINE_DEPTH = 2`, on by default. **No prior run measured it.** |

## Why this run exists

The two figures quoted everywhere as the current write-path binders —
`pif.total` **12.0 ms** and `composition_record` **13.5 ms** — come from the
2026-06-10 GCP run. The pipelined committer landed **one day later** and is
enabled by default in every build since. So the headline numbers describe a
code path that has not existed since June, and nothing had measured the
replacement.

`--test-threads=1` is load-bearing: nextest's default would run all three
probes concurrently, i.e. nine fsyncing Raft nodes on one disk. Given that
8 writers on one fjall Database serialize at 7.58× on this host (measured
same day, `gateway_put_serializes_on_the_journal_mutex`), that contention
would have dominated the result.

## 1. Round latency vs batch size — there IS a floor here

512 B payloads, 20 rounds per cell, serial `append_intents` (the production
sink call):

| batch | mean | p50 | min | max | intents/s/shard |
|---|---|---|---|---|---|
| 76 | 25.63 ms | 27.22 | 20.25 | 28.25 | 2,965 |
| 152 | 26.51 ms | 27.48 | 22.26 | 31.15 | 5,733 |
| 304 | 26.85 ms | 27.53 | 23.50 | 29.12 | 11,323 |
| 608 | 28.70 ms | 29.00 | 26.69 | 29.90 | 21,184 |
| 1000 | 30.30 ms | 30.64 | 26.96 | 32.42 | 33,003 |

With a 3.5 KiB inline payload the round becomes content-sensitive:
152 → 29.42 ms, 608 → **44.42 ms** (+55 % vs 512 B at the same batch).

**13× the intents costs +18 % latency.** The round is latency-floored at
~25 ms, not content-proportional.

### This contradicts the June finding, and the contradiction is the result

`committer_pipeline.rs:12-17` records the step-0 measurement as
*content-proportional* — "0.69 ms @ 76 intents → 4.29 ms @ 608 → 7.29 ms @
1000 (~7 µs/intent)" — and concludes "there is **no** 100 ms-class floor to
decouple from". On this host there is a floor: ~25 ms, 37× the June figure
at batch 76.

Both can be true of their own hardware, and the ADR-free explanation is
consistent with an independent measurement taken the same day: **one fsync
on this host costs 4.5–7.3 ms** (`fsync_isolation.rs`,
`measure_hydration_apply_cost_vs_batch_size`, and the composition
contention gate all agree). A Raft round contains several *sequential*
fsyncs — leader append, two follower appends, then apply — so 3–5 × ~6 ms
≈ 18–30 ms lands exactly on the observed floor.

**Do not read this as "June was wrong".** Read it as: the round's shape is a
property of the host's fsync cost, so "content-proportional vs
latency-floored" is not a fact about the code. The 100 ms
`KISEKI_RAFT_FLUSH_INTERVAL_MS` theory stays refuted either way — that env
var never reaches the multi-node Raft path (`committer_round_probe.rs:19-21`).

**Caveat that cuts one way:** three co-located nodes share one disk and one
page cache, so their fsyncs contend as three separate machines' would not.
This number therefore **overstates** the non-networked fsync cost and
**understates** replication latency.

## 2. Pipelining lift — larger than recorded, and depth 3 beats the default

Raw rounds, batch 608 × 24 rounds:

| depth | wall | intents/s/shard | vs depth 1 |
|---|---|---|---|
| 1 | 705.13 ms | 20,694 | — |
| 2 | 460.75 ms | 31,670 | **+53 %** |
| 3 | 395.49 ms | 36,896 | **+78 %** |

Full production drain path, 15,000 intents:

| arm | wall | intents/s/shard | vs serial |
|---|---|---|---|
| serial `drain_local` | 487.91 ms | 30,744 | — |
| pipelined depth 2 | 342.97 ms | 43,736 | **+42 %** |
| pipelined depth 3 | 281.37 ms | 53,310 | **+73 %** |

June recorded +33 % (depth 2) / +36 % (depth 3) on raw rounds and +47 % on
the drain path. Today's raw-round lift is substantially larger, which
follows directly from §1: a bigger latency floor means more off-CPU time
per round, so a second in-flight round overlaps more of it.
`committer_pipeline.rs:25-28` predicted exactly this shape for GCP's 449 ms
rounds — "the overlap fraction, and therefore the lift, is strictly larger".
This run is a weaker version of the same effect and supports the
prediction.

**Actionable, not actioned:** `DEFAULT_PIPELINE_DEPTH = 2`
(`committer_pipeline.rs:99`), so shipped builds take the +42 % and leave
depth 3's further ~22 % unclaimed. Not changed here — depth costs in-flight
memory and apply-queue depth, `MAX_PIPELINE_DEPTH = 8` is untested above 3,
and a default change wants a GCP number rather than one loopback run.

## 3. What this does and does not settle for the 12.0 ms intent fan

Settled: the `pif.*` decomposition exports and partitions —
`pif.total ≈ enqueue_wait + flush_total` at 95.7 %, with `enqueue_wait`
~80 % of the arm (`hot_path_pif_spans.rs`, same day). `enqueue_wait` is time
waiting for the flusher to take the batch, i.e. queue wait behind the
committer drain measured above. The drain is now 42 % faster by default
than the version that produced the 12.0 ms.

Not settled: the actual post-fix value of `pif.total` on real hardware.
GCP's 449 ms round is ~18× this host's ~25 ms floor, and that difference is
network RTT + remote follower fsync + apply queue — which loopback cannot
reproduce by construction. **A GCP `default`-profile run remains the only
thing that closes it.**

Also still unobserved: `pif.leader_first_hop` reads 0.000 here, as it must
on a single host with no remote hop. It remains undistinguishable between
"never emits" and "not exercised".
