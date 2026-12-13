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

### Correction — depth 3's "+22 %" is an artifact of this probe's shape

The first version of this record called depth 3's further ~22 % "unclaimed
by the default". **That was wrong, and the code says so explicitly.**
`DEFAULT_PIPELINE_DEPTH`'s own doc (`committer_pipeline.rs:93-98`) records
depth 3 as "+36 % vs +33 % locally; **flat on the production-drain A/B**"
while "**tripling the worst-case re-append window on failure**". The
measured June trade was: no drain-path gain, 3x the work to redo when a
round fails.

Why this probe disagreed: it preloads a **saturating 15,000-intent
backlog** and drains it in one tick. `DEFAULT_MIN_PIPELINE_BATCH`
(`= DRAIN_BATCH_CAP / 4`) exists precisely to suppress extra in-flight
rounds unless a batch is large, because GH #253 found that production
arrival — "a few intents per 50 ms tick per shard, **not** a pre-built
saturating backlog" — floods sub-batch rounds: 2.6x more
`sink_incorporate` rounds at the same per-round cost, monopolizing
follower apply until #228's 100 ms topup acks missed their window →
**sustained `QuorumLost` on ACKED writes, 0.2–0.45 % and scaling with run
length**.

A pre-built backlog clears that threshold on every submission; production
often does not. So this probe measures the one regime where deeper
pipelining always looks free, and cannot see the failure mode that set the
default. **The depth-2 default is a deliberate, evidence-backed choice.
Nothing here argues against it**, and the +42 % at depth 2 — which the
default does take — stands.

What depth actually trades, for the record: the worst-case re-append
window on failure (x depth), in-flight payload bytes against follower
memory and AppendEntries round sizes (`MAX_PIPELINE_DEPTH = 8` exists for
this, entries being MiB-class under inline-payload load), and follower
apply capacity — the one that produced acknowledged-write loss.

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

## 4. CPU flamegraph — the same conclusion from a second instrument

`profile_pipelined_drain_flamegraph` (same file) wraps the depth-2 drain in
a pprof sampling guard at 999 Hz and writes
`target/flamegraph-committer-drain.svg`. **No docker and no `perf`**: pprof
samples via `setitimer`, so it needs neither a `perf` binary nor a relaxed
`perf_event_paranoid` (2 on this host, and `perf` is not installed).
12 reps x 15,000 intents = 180,000 at 44,623 intents/s/shard — throughput
unchanged from the single-rep run, so the profile reflects the measured
regime.

**The sample count is itself the finding.** 1,133 samples at 999 Hz is
~1.13 s of CPU across all threads against 4.03 s of wall: **~0.28 cores
busy, ~72 % of the time off-CPU.** `ITIMER_PROF` only ticks while the
process burns CPU, so a single 15k drain yielded just 91 samples and had to
be looped to attribute anything. CPU is not the constraint on this path —
which is §1's latency-floor result reached by an independent instrument.

Of the CPU that *is* spent (cumulative, scaffolding frames filtered):

| share | frames |
|---|---|
| **26.5 %** | `tcp_transport::decode_request_body` → `decode_outer_tuple` → `postcard::de::from_bytes` |
| **24.1 %** | `tcp_transport::encode_request_body` → `encode_outer_tuple` → `postcard::ser` (`AllocVec::try_push` alone 19.8 %) |
| 15.4 % | `ShardSmInner::apply_command` → `apply_one_incorporate` |
| 11.3 % | `FjallRaftLogStore` |
| 7.0 % | `ShardSmInner::push_recent_and_evict` |
| 6.6 % | fjall worker pool (`worker_tick`) |

So **~50 % of all CPU is postcard encode+decode of Raft AppendEntries
bodies.** Not a new discovery — the 2026-06-03 GCP run already named
`tcp_transport::decode_request_body` as a lever at 75.8 % and distinguished
it from #199's log-store decode. This reproduces it locally and adds the
encode half.

**Caveat, and it is the price of dropping docker:** all three nodes share
this process, so leader-side encode and follower-side decode both appear
here and cannot be attributed per node. In production a node is leader for
some shards and follower for others, so a merged view is not meaningless —
but it is not a per-node profile. Separating them needs process-per-node,
which is what `docker-compose.3node.profile.yml` was for.

**What this does NOT license.** Halving serde CPU would not halve the
round: at 0.28 cores the path is waiting, not computing. Encode/decode do
sit inline in the round, so part of that 50 % is on the critical path — but
how much is unmeasured. The honest next question is which share of the
~25 ms floor is fsync, which is RTT, and which is serde. **This profile
does not separate them.**

### Two defects found in the profiling rig itself

- **`docker-compose.3node.profile.yml` documents a capture that cannot
  work.** Its header says `docker kill --signal SIGUSR1 … writes
  /pprof/node{1,2,3}.pb.gz`. **There is no SIGUSR1 handler anywhere in the
  tree**; `main.rs:192-203` renders the flamegraph on *graceful shutdown*,
  reached through the SIGTERM/SIGINT handler at `runtime.rs:3329-3350`
  (whose comment at `:3332` says "the profile driver does too"). SIGUSR1's
  default disposition terminates the process, so the report never renders.
  The working capture is `docker compose stop -t 60` — the default 10 s
  grace may not cover drain + render. Also `KISEKI_PPROF_OUT=/data/pprof.pb.gz`
  receives an **SVG**, not a protobuf, and `/data` is a named volume rather
  than a bind mount to `./pprof-out`, so retrieval needs `docker cp`.
- **The profile image cannot be rebuilt in this environment.**
  `Dockerfile.server.profile` is `FROM rust:slim`, a moving tag now on
  Debian 13 (trixie), and `deb.debian.org` is unreachable here, so
  `apt-get` reports every package unlocatable — `make` and `perl` included.
  The existing `kiseki-server-profile:local` is 6 months old and straddles
  the 2026-06-11 pipeline landing, so profiling it would measure an unknown
  build. The in-process probe above is the available instrument until the
  Dockerfile pins a base image.

## 5. Heap profile — both instruments land on the same line of code

`tests/committer_drain_heap.rs::profile_pipelined_drain_heap`, a **separate
test binary** because dhat needs a `#[global_allocator]` and that is
crate-scoped: instrumenting the allocator inside `committer_round_probe.rs`
would have measured §1–§2's latency numbers through a profiling allocator.
The cost of that isolation is a duplicated 3-node harness, flagged in the
file to keep in sync. The profiler is built *after* bootstrap, election and
the 15,000-intent fixture build, so what it reports is the drain's own
allocation behaviour.

One depth-2 drain, 15,000 intents, 512 B payload each (7.3 MiB of payload):

| | |
|---|---|
| peak heap | **101.96 MiB** in 227,026 blocks |
| total allocated | **465.32 MiB** in 424,680 blocks |
| **per intent** | **31.8 KiB and 28.3 allocations** |
| still live when the drain returned | **98.6 MiB** in 225,312 blocks |

**31.8 KiB allocated per 512-byte intent is a ~62x amplification**, and the
map says where it goes:

| share | site | blocks |
|---|---|---|
| **19.1 %** (88.78 MiB) | `postcard::ser::AllocVec::try_extend` | 1,210 |
| **12.9 %** (60.00 MiB) | `postcard::ser::AllocVec::try_push` | 612 |
| 11.3 % (52.44 MiB) | *unattributed* — stacks trimmed at 24 frames | 180,329 |
| 6.3 % (29.33 MiB) | `lz4_flex::block::compress` (fjall) | 90 |
| 5.8 % (26.88 MiB) | `ShardSmInner::append_delta_inner` | **15** |
| 5.6 % (25.97 MiB) | `fjall_log_store::encode::<Entry<…>>` | 90 |
| 5.6 % (25.96 MiB) | `byteview::ByteView::with_size_unzeroed` | 45 |
| 4.7 % (21.97 MiB) | `<[u8]>::to_vec` | 45,000 |
| 3.7 % (17.31 MiB) | `tcp_transport::encode_request_body` | 61 |
| 3.1 % (14.65 MiB) | `<[u8]>::to_vec` | 30,000 |
| 1.6 % (7.32 MiB) | `committer_pipeline::intent_to_item:178` | 15,000 |

### The finding: postcard grows its buffer instead of reserving it

`try_extend` + `try_push` together are **32 % of all allocation — 148.8 MiB
— in 1,822 blocks.** Few blocks, enormous bytes: that is a `Vec` being
grown by repeated reallocation, each realloc copying the whole buffer.
`AllocVec` has no size hint, so serializing a ~608-intent AppendEntries
body walks the doubling ladder and copies the partial body at every rung.

**This is the cross-check that makes it credible: the CPU profile
independently put `AllocVec::try_push` at 19.8 % of samples** (§4), with
postcard encode+decode ~50 % of all CPU. Two instruments, different
mechanisms, same site. It is also the same lever the 2026-06-03 GCP run
named when it flagged `tcp_transport::decode_request_body` at 75.8 %.

A reserve-before-serialize on the AppendEntries encode path is therefore a
concrete, cheap candidate. **Not attempted here, and not a latency claim:**
§4 showed the path at 0.28 cores, so removing allocation churn reduces CPU
and allocator pressure, not necessarily the ~25 ms floor.

By contrast `intent_to_item:178` is exactly 7.32 MiB in 15,000 blocks —
512 B once per intent, one clean copy of the payload, nothing to fix.
`append_delta_inner`'s 26.88 MiB in **15** blocks is ~1.79 MiB per
allocation: batch-sized buffers, worth a look but few of them.

### Retained memory — flagged, not resolved

**98.6 MiB of the 101.96 MiB peak was still live when `drain_tick` and
`flush_in_flight` returned** — 97 %, in 225,312 blocks, ~15 blocks per
intent. Divided across the three co-located nodes that is ~32.9 MiB per
node for 15,000 intents. Pre-compaction Raft log plus state-machine
retention makes that plausible **by design** — 15k x 512 B x 3 nodes is
23 MiB of payload before any index or cache — and `ShardSmInner::
push_recent_and_evict` (7.0 % of CPU in §4) is a bounded recent-cache with
an evictor. **But this probe did not test the bound**: it never triggers
compaction or a snapshot, so "retained" and "unbounded" are
indistinguishable in this data. Do not read it either way without a probe
that drains repeatedly and watches the live figure settle.

### Caveats

- **11.3 % of bytes and 180,329 of 424,680 blocks are unattributed** —
  `trim_backtraces(Some(24))` truncated those stacks, leaving them charged
  to the allocator entry point. Block-count attribution is therefore
  incomplete; the byte-level ranking is the trustworthy part.
- Three nodes in one process, so leader-side encode and follower-side
  decode allocations are merged and cannot be attributed per node — the
  same limit as §4.
- dhat's instrumented allocator is slower than the system one, so the
  4.85 s wall of this run is **not** comparable to §1–§2's timings. Only
  the allocation figures transfer.


---

## 6. Shard-count sweep — the capacity model, tested

Run 2026-12-13, same host, `measure_round_latency_vs_shard_count`
(`committer_round_probe.rs`). Fixed 3 nodes, S shards driven concurrently,
10 rounds of 608 intents each. **Predictions were written into the test's
rustdoc before it was run**, so this is not a post-hoc reading.

| shards | mean ms | p50 ms | agg int/s | per-shard/s | vs linear | device fsync/s |
|---|---|---|---|---|---|---|
| 1 | 28.65 | 28.34 | 21,131 | 21,131 | 1.00x | 105 |
| 2 | 29.82 | 29.32 | 40,347 | 20,173 | 0.95x | 201 |
| 4 | 30.22 | 29.79 | 79,771 | 19,943 | 0.94x | 397 |
| 8 | 33.86 | 34.02 | 136,735 | 17,092 | 0.81x | 709 |
| 16 | **64.52** | 63.60 | **144,245** | 9,015 | **0.43x** | 744 |

`device fsync/s` = `S x (1000/mean_ms) x 3` — RF=N=3 here, and all three
nodes share this host's single NVMe, so every voter's barrier lands on one
device.

### What it shows

**The capacity model's signature is present and unambiguous.** Latency is
flat to S=4 (+5.5 % across a 4x fanout) while aggregate scales 3.78x; by
S=16 latency has **doubled** while aggregate gained 5.5 % over S=8. Flat
latency under capacity, proportional latency growth and a flatlined
aggregate past it — that is saturation, and the knee is between S=4 and
S=8.

**The ceiling is a measured constant: ~710-745 fsync/s on this device.**
S=8 reaches 709 and bends; S=16 reaches 744 and stops. The resource that
binds is barrier throughput, exactly as `throughput = B x N x D / RF`
assumes.

### What it falsifies

**Shard fanout does not explain the GCP round.** Saturated at 16 shards —
past the knee, latency inflated 2.25x — this host still commits in
**64.5 ms** against GCP's **449 ms**. So the unexplained ~424 ms is **not**
fsync capacity and **not** per-node shard load. Whatever produces it is
absent from a 3-node loopback cluster: the network, the ingress/gateway
layers above the committer, or the 6-node quorum width (4-of-6 vs 2-of-3).
That narrows the search and rules out the mechanism this probe was built to
test.

### What it predicts for RF

The binding quantity is **stores per node**, and that is precisely where RF
enters. At the ADR-defined 64-shard cap on a 22-node cluster:

| | stores/node | vs this host's knee |
|---|---|---|
| **RF=3** (specified) | `64x3/22` = **8.7** | at/below the knee |
| **RF=N** (built) | `64x22/22` = **64** | **~8x past it** |

Scaled for dedicated devices (each node owning ~720 fsync/s rather than
three nodes sharing one), the per-node knee is ~22 stores; RF=3's 8.7 sits
comfortably under it and RF=N's 64 sits ~3x past. Either way the ordering
holds: **RF=3 keeps every node under its barrier ceiling at the designed
shard cap, and RF=N puts every node well past it.**

### The node bound is not CPU — measured

Re-run with `/proc/self/stat` sampling bracketing the measured window:

| shards | cores busy | us CPU/intent | agg int/s |
|---|---|---|---|
| 1 | 0.47 | 23.0 | 20,551 |
| 2 | 0.89 | 22.2 | 40,162 |
| 4 | 1.53 | 21.0 | 73,041 |
| 8 | **3.00** | 21.4 | 140,297 |
| 16 | **2.82** | 19.3 | 146,041 |

**At saturation the process uses 3 of 16 cores (19 %), with 13 idle.** This
process hosts all three nodes, so per node it is ~1 core. CPU per intent is
**flat at ~21 us** across a 7x throughput range; divided by the 3 voters
that is ~7 us per node per intent, which agrees with the drain flamegraph's
6.3 us — two independent instruments, same figure.

**Row 16 is the decisive one: CPU *falls* (3.00 -> 2.82 cores) while wall
time doubles.** Same work, more waiting. A compute ceiling would pin CPU and
hold it; this is blocking.

### What blocks: one shared ext4 journal

`findmnt` reports `target/` on `/dev/nvme0n1p2`, **ext4**. `/proc/fs/jbd2/
nvme0n1p2-8/info` reports a single journal for that filesystem with
**22,838 us average transaction commit time** and **25 handles per
transaction**. The handle batching is how ~744 fsync/s coexists with 23 ms
commits, and 23 ms is the same order as the measured 29 ms round.

On ext4 every `fsync` forces a jbd2 commit, and **jbd2 serializes commits
per filesystem**. All three nodes' data directories live on this one
filesystem, so locally 3xS shard databases funnel through a single journal.

**This corrects the per-node inference above.** The earlier draft scaled the
local ceiling by 3 to guess a "~22 stores/node" knee on dedicated hardware,
treating the contention as a pure co-location artifact. That reasoning was
wrong in an instructive way: **a production node also has one filesystem for
its `data_dir`, hence one journal**, so all of *that node's* shard databases
serialize through it regardless of how many nodes exist. The knee is
therefore a **per-journal** property — measured here at ~24 stores per
journal (3 nodes x 8 shards) — and on dedicated hardware it maps directly
onto stores per node:

| at 64 shards / 22 nodes | stores/node | vs the ~24-store journal knee |
|---|---|---|
| **RF=3** (specified) | 8.7 | comfortably under |
| **RF=N** (built) | 64 | **~2.7x past** |

Same conclusion as before, now resting on the mechanism rather than on a
scaling guess.

**It also surfaces a second, independent lever.** Per-node journal
contention is relievable *without* membership changes — by spreading a
node's shard databases across filesystems, or by tuning the journal. That is
orthogonal to RF=3 and cheaper; it does not fix the node-count-independence
(only RF does), but it raises the per-node knee.

**Caveats.** The jbd2 figures are cumulative since boot (490,054
transactions), not sampled across the measured window, so 22.8 ms is this
filesystem's lifetime average rather than this run's. Journal cost and raw
device-flush cost are **not separated** by this evidence — a jbd2 commit
contains device flushes. Separating them needs a run with each node on its
own filesystem. One host, one device, three nodes sharing it: absolute
figures do not transfer. RF is *not* isolated here: at N=3, RF=N and RF=3
coincide, so this run measures the per-node-load mechanism, not the RF
difference itself. A node-count sweep on one host cannot isolate RF either
(added nodes would contend for the same device), which is why it was not
run; separating them needs real hardware.
