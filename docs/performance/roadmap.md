# Performance roadmap — closing the gap on the 6-node GCP `default` cluster

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Companion to [`targets.md`](targets.md) (what "good" is, derived from
hardware), [`README.md`](README.md) (latest measured numbers), and
[`competitive-targets.md`](competitive-targets.md) (where those same
targets sit vs Lustre / Ceph / VAST on identical hardware). This doc
is the **gap + plan** layer: where each protocol stands on the 6-node
`default` profile, why, and the prioritised work to close it.

## Current state (2026-12-15) — read this, not the body

- **Last measured binary:** GCP `default`, 2026-06-10, main `41b23b5`:
  PUT 22 275 op/s · p99 132 ms, GET 296 808 op/s
  ([`2026-06-10-gcp-p123-validation.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-10-gcp-p123-validation.md));
  post-#256 reference cell 23 666 op/s on `896433a`, 2026-06-11 (GH #256).
  Bulk: nothing since May 2026. Later write-path commits are unmeasured.
- **One binder, nested:** the intent fan (`pif.total` 12.0 ms) sits
  *inside* the 13.5 ms `composition_record` span; ~1.5 ms is
  composition-specific. The "two binders" reading is retracted
  ([`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1).
- **ADR-047 decoupled ack is built** and has been the S3/native write path
  since 2026-05-30 (`9290e3b1`); Accepted 2026-12-15, gate-2 owed. The
  forward hop is **still on the ack path** (`pif.leader_first_hop`; no
  off-ack-path `INTENT_FORWARD` exists in `crates/`).
- **RF = N is the scaling blocker:** every node votes in every shard, so
  aggregate write throughput is modelled flat in node count; RF = 3 is
  specified (I-N3), not built
  ([`2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md)).
  ~424 ms of the 449 ms GCP committer round is unexplained.
- **Record:** [`specs/performance/INDEX.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md).
  Numbering: "W5" means #123 (ForwardToLeader WARN→DEBUG) only; the
  fsync-domain design note further down is now titled without a W-label.

Everything below is **history (2026-05-28 → 2026-12-13), not state.**
Millisecond figures in it are not interchangeable across hardware: a
durability barrier measured 5.0–8.7 ms on a consumer NVMe (2026-12-13)
and ~1 ms class on GCP c3 local NVMe.

---

# History — not state

Original baseline: the 2026-05-28 `default` matrix (RUN 3) — 6 ×
`c3-standard-22-lssd` + 3 clients, EC-4+2,
[`specs/performance/2026-05-28-gcp-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-28-gcp-matrix.md).
That snapshot records only native and S3-correctness cells; the RUN 3
bulk figures in §"Where each protocol stands" have no dated snapshot
behind them.

> Honest framing (per the project's perf-reporting posture): the
> minimal target is the `targets.md` derived number — `min(NIC, storage,
> CPU, fabric) ÷ replication`. The "ideal" is that number at full
> multi-stream saturation. We are nowhere near either on **writes**;
> **reads** are within striking distance with concurrency.

> ### The newest run predates a default-on fix to the biggest write-path arm
>
> **Measured 2026-12-13.** The newest *GCP* run is **2026-06-10**. The
> pipelined committer drain landed **2026-06-11** — `1c8ae68` (#230),
> `96fb901`, `5317a36` (#253) — and `DEFAULT_PIPELINE_DEPTH = 2`
> (`committer_pipeline.rs:99`), so it is **ON in every build since**.
> `KISEKI_COMMITTER_PIPELINE_DEPTH=0` opts back into the legacy serial drain.
>
> So the binder measured on 2026-06-10 — the intent fan, 12.0 ms, nested
> inside the 13.5 ms `composition_record` span (one binder; see the
> current-state header) — is pre-fix by one day.
>
> **A local 3-node probe has since measured the fix**
> ([`2026-12-13`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-13-local-3node-committer-probe.md)):
> pipelining is worth **+42 % at depth 2** (the default) on the full drain
> path (30.7k → 43.7k intents/s/shard). The probe's +73 % at depth 3 is an
> artifact of its pre-built saturating backlog, corrected in the same
> record — depth 3 measured flat on the production-drain A/B. That is a
> loopback number on three co-located nodes, so it bounds the
> non-networked floor only — it does not give a post-fix `pif.total`.
>
> **Why that specifically matters for the intent fan.** The `pif.*`
> decomposition exports and partitions cleanly (verified 2026-12-13,
> `crates/kiseki-log/tests/hot_path_pif_spans.rs`: `pif.total` ≈
> `enqueue_wait` + `flush_total`, 95.7 %), and `enqueue_wait` dominated at
> ~80 %. `enqueue_wait` is time waiting for the flusher to take the batch —
> i.e. queue wait behind the committer drain, whose round the 2026-06-10 GCP
> run measured at **449 ms** per ~608-intent batch, serial. Pipelining is
> precisely the fix for that wait (June 2026, local: +33 % at depth 2 on
> raw rounds, +47 % on the drain path; 2026-12-13: +42 % on the drain
> path), and the header of `committer_pipeline.rs` argues the GCP lift is
> strictly larger because those rounds are latency-dominated rather than
> CPU-bound.
>
> **This cannot be closed locally.** ~424 ms of the 449 ms is
> **unexplained** — CPU, memory, fsync physics, shard fan-out and the
> protocol chain have been ruled out
> ([RF = N escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md)
> §5 and update); the same 608-intent round costs 4.29 ms on
> 3-node loopback release, ~105× less. Only a GCP run (`infra/gcp`,
> `default` profile) settles it. Until then treat every write-path binder
> here as **pre-fix and unverified**, not as current state.


---

## TL;DR

> ⚠️ **The whole of this TL;DR is the 2026-06-01 state.** Every figure in
> it has been superseded by the 2026-06-10 measurement in the header
> above (PUT 22 275 op/s, GET 296 808 op/s, one nested binder: `pif.total`
> 12.0 ms inside `composition_record` 13.5 ms). It is kept because the three
> *falsifications* it records — no stacked off-CPU wait, no 41 ms
> route-to-leader headroom, W1 rejected — are still true and still worth
> not re-deriving. Read it as a ledger of what was ruled out, not as a
> description of the system.

**Writes top out at ~250 op/s · ~15 MB/s aggregate** on the 6-node run
(vs derived targets 5.2 GB/s S3 / 10 GB/s pNFS / 360 k op/s native);
reads scale (23 k op/s · 1.4 GiB/s).
*(2026-05-28 RUN 3. Superseded: 22 275 op/s PUT / 296 808 op/s GET on
2026-06-10. The 360 k native target was retracted 2026-06-11 — see
[`targets.md`](targets.md) §360k-retraction.)*

**2026-06-01 — three GCP passes settled the "where's the time"
question** (this supersedes both the "stacked off-CPU wait of unknown
mechanism" and the "client-side route-to-leader saves 41 ms" framings
that lived in earlier revisions of this doc — both were wrong):

> **The per-write floor under aggregate load is ~8 ms.** ~~That's
> ~3-4 ms fjall WAL fsync + ~3-4 ms quorum-replication RTT.~~
> **The apportionment is withdrawn** — see "Three corrections this
> forces" §1 below. The 8.1 ms wall was measured on GCP
> `c3-standard-22-lssd`; the 3–4 ms fsync half was never measured on
> that hardware, and on the one device where a barrier *has* been timed
> (consumer NVMe) it costs 5.0–8.7 ms — at or above the entire floor.
> Do not restate the 3–4 ms split.
> Under-loaded clusters look slower (12 ms mean at 1 client / 16 conc)
> because each openraft AppendEntries round amortises over too few
> entries. Optimally-loaded clusters approach the 8 ms floor — proven
> by mean dropping 12.3 → 8.1 ms when load went from 1 client to
> 3 clients × distinct leaders. openraft's `max_payload_entries: 300`
> batching is doing its job.

**There is no "stacked off-CPU wait" to hunt.** The off-CPU profile
under aggregate load is dominated by `kiseki-raft` threads
processing inbound AppendEntries — which is what we want them
doing — and the 47× DROP in sched-switches between 1-client and
3-client runs proves threads stay on CPU under more load. No
contention, no idle puzzle, no hidden serialisation. See
[`specs/performance/2026-06-01-gcp-partial.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-01-gcp-partial.md)
for the actual numbers.

**There is no 9-ms / 41-ms client-side-route-to-leader headroom.**
The "Pass 1 4 ms direct vs 42 ms forwarded = 10× lift available"
framing was a comparison across binaries (the 42 ms came from
2026-05-28's pre-#149 binary, the 4 ms from current main with the
WARN→DEBUG demote). When measured against the same binary under
the same load, the forward hop adds ~30% — fully amortised by
openraft batching at aggregate concurrency. **Client-side
route-to-leader would help native + FUSE only, by a small amount,
while leaving NFS / pNFS / S3 unchanged.** Don't ship that as
"the headline fix."

**W1 (batched Raft commit) was built and REJECTED.** openraft already
auto-batches concurrent `client_write`s (`max_payload_entries: 300`),
proven by 13× throughput scaling conc-1→16 *without* W1 — so
coalescing adds nothing against a 1 ms round. Reverted; ADR-046 kept
as a rejected record.

> ⚠️ **SUPERSEDED by W6 (Pass 4, the same day) — read `### W6` below
> before acting on the next THREE paragraphs** (the "actual
> multi-protocol lever" claim, the "Expected lift" projection, and the
> "Path to target" plan: all three rest on the same falsified
> hypothesis). Log fsync coalescing was
> **built (PR #152, merged), measured on GCP, and REJECTED**: server
> floor 8.1 → 8.2 ms, p50 3.95 → 3.89 ms. The fsync wait is *parallel*
> to `chunks.write_chunk` and the AE replication RTT inside the
> `tokio::try_join!` fan in `mem_gateway::write_impl`, so shortening it
> changes nothing. This document was read top-down on 2026-12-13 and
> produced the wrong recommendation because this notice was not here.

~~**The actual multi-protocol lever is log group-commit / fsync
coalescing.**~~ **FALSIFIED — see `### W6`.** Pass 1's off-CPU profile under sustained load: 12.2 %
of all sched-switch events were `kiseki-committer` in D state
(uninterruptible kernel wait on local NVMe fsync completion). Each
shard has its own `fjall::Database` today → each shard's per-AE-round
fsync hits the device queue independently. Coalesce N fsync requests
within a small window (500 µs / 32 entries) into **one** physical
`Database::persist(SyncAll)` call. **Benefits every protocol equally**
because all of NFS / S3 / pNFS / native / FUSE land on the same
`emit_chunk_and_delta` → openraft `client_write` →
`FjallRaftLogStore::append` path.

~~Expected lift: 8 ms server floor → ~3 ms (replication RTT alone with
fsync ~1 ms inside the same window). 5–8 ms p50 → ~2 ms p50. p99 75 ms
→ ~10-15 ms. **All protocols benefit by the same factor.**~~
**NOT OBSERVED.** Measured on GCP the same day: floor 8.1 → 8.2 ms,
p50 3.95 → 3.89 ms, p99 108 → 93 ms. See the W6 table below.

~~**Path to target:** log group-commit (fixes the fsync floor for all
protocols) + concurrency × shards (already pipelined via openraft's
batching). Per-write floor with group-commit ≈ ~3 ms → 6 shards × ~30
conc × 6 nodes / 3 ms ≈ 360 k aggregate, matching the ADR-042 §14
native target without consensus changes.~~ **WITHDRAWN on two counts:**
the group-commit premise was falsified (W6), and the 360 k arithmetic
itself was retracted by the 2026-06-11 hostile audit (GH #226) — the
60 k/node figure it multiplies is ADR-042 §14's single-host number with
no quorum and no replication. The audited budget is **100–200 k,
conditional**; see [`targets.md`](targets.md) §360k-retraction. The live
path to target is the ADR-047 sequencing in
[`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md) §6.

---

### Historical TL;DR (superseded 2026-06-01, kept for context)

The pre-2026-06-01 framing said:

> "The cause is not the consensus round … the delta is a stacked
> off-CPU wait … mechanism not yet proven … client-side
> route-to-leader removes the ~9 ms forward hop the GCP run paid on
> 5/6 of writes … per-write floor ≈ 1.5 ms → 18 shards × 30 conc /
> 1.5 ms ≈ 360 k. First prove the stacked-wait mechanism (off-CPU
> profile) before building the route-to-leader change."

The "stacked wait" theory was the right next step at the time (we
hadn't profiled). When we did profile (Pass 1 + Pass 3 of the
2026-06-01 GCP run), the mechanism turned out to be fjall WAL fsync
in the committer thread — a known I/O wait, not an unidentified
scheduler bug. The 41 ms was an artefact of comparing two binaries
with different log-line costs on the hot path; the same-binary
forward hop is ~30 % and gets amortised by openraft's batching at
aggregate concurrency.

---

## Where each protocol stands (6-node `default`) — **as of 2026-05-28; the write rows are superseded**

> **Every cell below is RUN 3 (2026-05-28, 6 × `c3-standard-22-lssd` +
> 3 × `c3-standard-22`, EC-4+2).** The native-PUT and native-GET rows
> are superseded by 2026-06-10 (22 275 op/s PUT / 296 808 op/s GET) —
> the "Gap" and "Bound by" columns for those two rows are wrong by ~2
> orders. The S3 / NFS / pNFS / FUSE rows have **not been re-measured
> since May**; they are the oldest live numbers in this directory and
> the June write-path campaign (~25 merged perf PRs) should have moved
> them substantially. Treat the bulk rows as *unknown*, not as *low*.
> `competitive-targets.md` marks the same cells *stale (May)* for this
> reason.
>
> The **"Minimal target" column is also stale for the native rows**: the
> 360 k op/s figure was retracted on 2026-06-11 and replaced with
> **100–200 k, conditional** ([`targets.md`](targets.md)
> §360k-retraction). The "~1500×" gap in the native-PUT row is therefore
> wrong twice over — wrong measurement and wrong target. The honest
> current figure is **22 275 measured vs 100–200 k budgeted ≈ 5–9×**.

| Protocol / op | Measured (RUN 3) | Minimal target | Gap | Bound by |
|---|---:|---:|---:|---|
| **native PUT** (64 KB, ×3∥) | 243 op/s · 15 MB/s | 360 k op/s | ~1500× | commit-bound (Raft RTT/write) |
| **native GET** (64 KB, ×3∥) | 23 k op/s · 1.4 GiB/s | 16 GB/s bulk¹ | ~11× (IOPS, not bw) | read concurrency / small-obj IOPS |
| **native mixed** | 307 op/s | — | — | commit-bound (write leg) |
| **S3 PUT** (50 MB, 1∥) | ~190 MB/s² | 5.2 GB/s aggregate | ~27× | commit-bound + single-stream |
| **S3 GET** (50 MB, 1∥) | ~180 MB/s | 16 GB/s aggregate | ~90× | single-stream TCP + S3 HTTP path |
| **NFSv3 write** | 5.9 MB/s | — | — | commit-bound (per-COMMIT) |
| **NFSv4.2 write** | 4.5 MB/s | 10 GB/s (pNFS) | ~2000× | commit-bound (per-COMMIT) |
| **pNFS write** | 4.6 MB/s | 10 GB/s | ~2000× | commit-bound |
| **NFS read** (O_DIRECT 32 MB) | 113–206 MiB/s | NIC-bound | ~12–20× | single-stream + per-op gateway read |
| **FUSE read** (16 MB) | 94 MB/s | NIC-bound | ~25× | single-stream + organic-cache flush timing |

¹ The 16 GB/s GET target is **bulk** bandwidth; the 64 KB get-heavy is
IOPS-bound (23 k op/s × 64 KB = 1.4 GiB/s). For an apples-to-apples
read, a large-object GET is the right comparison — currently only the
~180 MB/s single-stream S3 GET exists, which is itself low (see reads
below).
² S3 single-stream PUT looks fast at 190 MB/s only because a single
50 MB object is one composition / a few chunks — it does not exercise
the per-object commit tax that crushes the small-object aggregate.

---

## The write critical path (diagnosis) — **SUPERSEDED (2026-05-28 reading)**

> ⚠️ **Three of the four steps below are wrong as a description of the
> code today, and the fourth is mis-ranked.** Kept as the record of what
> the May reading said, because two of the errors are instructive.
>
> - Step 1's line reference is stale: `mem_gateway.rs:2346` is now shard
>   routing, not `chunks.write_chunk` (`wc -l` on that file is 4 871).
>   The chunk fan is now timed directly as `chunk_fan_inner` and measured
>   **0.07 µs** on the inline path (2026-06-10).
> - Step 3's "~30–45 ms RTT. One Raft entry per write. No batching, no
>   pipelining, no coalescing" is contradicted by this document's own
>   code audit two sections down: openraft batches at
>   `max_payload_entries: 300` and the round is **~1 ms**.
> - Step 4's forward hop is the one item that survived — it is now the
>   main suspect *inside* `pif.total` (12.0 ms), unresolved pending the
>   `pif.*` sub-span decomposition.
> - The current decomposition is the per-fan one, not this trace: see the
>   banner at the top of this file.

Traced through `mem_gateway::write` → `log_bridge` →
`append_forwarder` → `openraft_store`:

1. **Encrypt + chunk write, per-chunk fsync** on the writer node
   (`mem_gateway.rs:2346`, `chunks.write_chunk`) — ~5–10 ms/chunk, and
   **serialised per chunk** when chunks share a device.
2. **Composition create** — in-memory, no fsync (good; eventual
   durability) (`mem_gateway.rs:2378-2462`).
3. **Raft consensus round** — `self.raft.client_write(cmd).await`
   (`openraft_store.rs:~539`), awaited synchronously: AppendEntries to
   the shard's followers + quorum log-fsync, ~30–45 ms RTT. **One Raft
   entry per write. No batching, no pipelining, no coalescing.**
4. If the write landed on a non-leader, add a forward RTT to the leader
   (`append_forwarder.rs:39-66`) before step 3.

The p50 180 ms (vs a ~36–57 ms single-write path) is the **16 concurrent
writers queueing on the per-shard single-entry consensus pipeline** plus
hydrator-lag tail (below). The path is **~360× too slow** for the native
target.

---

## Write fix plan (prioritised)

### ⚠ Wn numbering: two incompatible series, and W8–W12 are not in this doc

There are **two** W-series in the project and they collide. Checked
2026-12-13 against `specs/performance/*.md` and `gh issue view`:

| Label | This doc's fix plan | The dated snapshot record | Disposition |
|---|---|---|---|
| W1 | batched/pipelined Raft commit (#126, ADR-046) | — | **BUILT and REJECTED** 2026-05-29 (`3fd8cc8`, reverted; retraction `92e5c5a`). ADR-046 is the project's one Rejected ADR. |
| W2 | distributed shard leaders (#99/#111/#114) | — | **LANDED.** All three issues CLOSED 2026-05-27. |
| W3 | hydrator throughput (#133) | — | **NEVER BUILT as specified; premise withdrawn.** #133 still OPEN, but this doc's own §"What getting there looks like" item 2 concludes the ~50 deltas/s was the hydrator keeping pace with a commit-bound write rate, not a hydrator defect. `KISEKI_HYDRATOR_BATCH` default was raised 1000 → 4000 in `2d3e84f` (#231) — a different fix than the one W3 proposed. |
| W4 | per-chunk fsync → group commit | — | **NEVER BUILT; largely obsolete.** Folded into #126. `chunk_fan_inner` measures 0.07 µs on the inline path (2026-06-10); W4's "~5–10 ms/chunk" can only apply to multi-chunk (>64 MiB) objects, which have not been re-measured. |
| W5 | ForwardToLeader WARN→DEBUG (#123) | — | **LANDED** 2026-05-31, PR #149. #123 CLOSED. Signal clarity, not a perf lever. |
| W6 | log fsync coalescing (#151 / PR #152) | — | **BUILT, MERGED, MEASURED, REJECTED** at production parameters. Code stays, gated off. #151 CLOSED, #152 MERGED. |
| W7 | forward-path decomposition (profile pass) | **batch `remove_seqs`** (different item!) | *This doc's* W7: **NEVER RUN.** *The snapshot series'* W7: **LANDED** (PR #170). |
| W8 | — | batched Raft commit (= this doc's W1, renumbered) | **RULED OUT** — "Raft already batches" (`2026-06-02-gcp-w11-pending-index.md:112`). |
| W9 | — | `raft_transport_rpc{op=unknown}` label cleanup (#167) | **LANDED** with W7 (PR #170). |
| W11 | — | in-memory pending-index mirror (PR #171) | **LANDED.** PUT 6 603 → 7 382 op/s. |
| W12 | — | intent-fan coalescing (PR #172) | **LANDED, UNDER-DELIVERED.** +9 % PUT against a predicted 2–3×. |

**W10 does not appear in either series** — searched
`grep -rn 'W10' specs/performance docs/performance`: no hits. Either it
was never assigned or it was assigned in conversation and never
recorded.

**Do not add a W13.** The numbering is now ambiguous enough that a new
entry would compound it; track new write-path work by GH issue and ADR,
which is what the June campaign actually did (#226, #253, #255, #256,
#267, #269 — none of them carry a W).

### W1 — Batched / pipelined Raft commit · **#126** — ❌ REJECTED (2026-05-29)
**Built (ADR-046, R+R+1) and reverted.** openraft already auto-batches
concurrent `client_write`s (`max_payload_entries: 300`) — measured 13×
throughput scaling conc-1→16 *without* W1 — so coalescing into one entry
amortises a round that's already amortised, against a round that's only
~1 ms anyway. No measurable lift (flat local + GCP). The premise below
(35 ms RTT/write) was the wrong number; the round is ~1 ms. Kept here as
the rejected analysis:

Coalesce concurrent writes arriving at a shard-leader into a **single
Raft entry per consensus round** (a bounded micro-batch: flush on N
entries or T µs, whichever first). One ~35 ms RTT then amortises across
the whole batch instead of one write.
- **Expected lift:** with a 64-deep batch, per-shard write throughput
  goes from `1/RTT` (~25 op/s) to `batch/RTT` (~1.5 k op/s); × 6 shards
  ≈ **~10 k op/s aggregate** — a ~40× lift, into the same order as reads.
- **Where:** the `append_chunk_and_delta` submit in `openraft_store` /
  `raft_shard_store`; add a per-shard batching queue ahead of
  `client_write`. openraft already pipelines AppendEntries at the
  transport layer — the gap is the gateway awaiting each proposal
  serially.
- **Effort:** ADR-grade (changes the write→commit contract; interacts
  with idempotency_key and the I-CP invariants). **Risk:** Medium-High.
- **Status: profile-first.** The 2026-05-28 code audit (below) found the
  consensus-layer batching/fsync are *already* in place, so coalescing
  is the *likely* fix but must be confirmed by a pprof decomposition of
  the 180 ms before it's worth the ADR. Not landed this pass —
  deliberately, to avoid a speculative durability-path change. #126.

### W2 — Distributed shard leaders · #99 / #111 / #114 (landed)
Spreading leaders across all 6 nodes (`namespace-create --shards 6`)
already parallelises writes across shards — verified live (6 leaders,
one per node). This is the multiplier W1 batches *within*. Keep it; it's
why aggregate isn't worse. **No further work**, but note W4.

### W3 — Hydrator throughput (F-1) · **#133** — ⚠️ PREMISE WITHDRAWN, never built
> The ~50 deltas/s figure is the hydrator *keeping pace with a
> commit-bound write rate*, not a hydrator ceiling — see §"What getting
> there looks like" item 2 below, which measured 5 k deltas drained in
> 0.03 s (~166 k/s) in-memory. #133 is still OPEN on the tracker. What
> actually landed in this area is `2d3e84f` (#231), raising
> `KISEKI_HYDRATOR_BATCH` 1000 → 4000 and making it env-tunable
> (`crates/kiseki-composition/src/hydrator.rs:180-231`) — not the
> per-delta apply-cost fix W3 proposes. The live hydrator concern is
> **#261** (GET availability collapses during deep hydration backlog),
> which is a different failure mode.

The composition hydrator applies ~50 deltas/s under burst vs a ~10 k/s
theoretical ceiling (200× under) — its RED SLA test
`hydrator_drains_5k_delta_burst_within_5s` pins this. Under sustained
writes the backlog saturates and follower reads stale. Independent of
W1 but compounds it (batched commits produce deltas faster). Fix the
per-delta apply cost (lock contention / per-delta decode) in
`hydrator.rs`.
- **Expected lift:** removes the sustained-write ceiling + the p99 tail;
  no steady-state op/s change on its own.

### W4 — Per-chunk fsync → group commit · folded into #126 — ⚠️ never built; scope now narrow
> `chunk_fan_inner` measured **0.07 µs** on the inline path (2026-06-10,
> 1.03 M ops) — the chunk fan is not on the critical path for small
> objects at all. W4 can only matter for multi-chunk (>64 MiB) objects,
> which have not been measured since May. Treat as a parked hypothesis
> scoped to bulk writes, not as pending write-path work. The line
> reference below is stale (`mem_gateway.rs:2346` is now shard routing).

Chunk writes fsync per chunk and serialise on a shared device
(`mem_gateway.rs:2346`). Batch chunk fsyncs (one fsync per device per
flush window) the way composition group-commit already does
(`fsync_pending` hooks, off by default). Compounds with W1.
- **Expected lift:** ~5–10 ms/chunk → amortised; matters most for
  multi-chunk (>64 MiB) objects.

### W5 — Forward-to-leader logged at WARN · **#123** ✅ LANDED 2026-05-31
PR #149 — `log_append_err` demotes routine `ForwardToLeader` /
`LeaderUnavailable` to DEBUG. 22 k WARN lines/run → 0. Unblocks
profiling signal but only ~0.05 % per-write CPU back (not a perf lever
on its own — the headline win is signal clarity).

### W6 — Log fsync coalescing · #151 / PR #152 LANDED, **measured + REJECTED at production parameters** (Pass 4, 2026-06-01)
**Implementation correct, hypothesis wrong, code stays in gated off.**

#### Predicted lift (2026-06-01 framing) vs measured (Pass 4, same day)

| metric | predicted | measured | verdict |
|---|---:|---:|---|
| per-write fsync (1 client) | 3 ms → 0.3 ms | 12.4 ms → 12.4 ms | ❌ no change on critical path |
| server-side floor (3 clients) | 8 ms → 3 ms | 8.1 ms → 8.2 ms | ❌ no change |
| p50 (1 client) | 4 ms → 2 ms | 3.95 ms → 3.89 ms | ❌ noise |
| p99 (1 client) | 75 ms → 10-15 ms | 108 ms → 93 ms | ⚠️ tail-only −14 % |
| sched-switches | −50 % | 1.7 M → 1.0 M (−41 %) | ✅ as predicted |

Snapshot: [`specs/performance/2026-06-01-gcp-w6-rejected.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-01-gcp-w6-rejected.md).

#### Why the hypothesis was wrong

The Pass 1 off-CPU profile **correctly identified** that 12.2 % of
sched-switch events were `kiseki-committer` in D state on local NVMe
fsync. W6 reduced those events as predicted (−41 % at 1-client load
on the same node).

But **the fsync wait sits in parallel with `chunks.write_chunk` and
the AppendEntries replication RTT inside the `tokio::try_join!` fan
in `mem_gateway::write_impl`**. Removing one parallel branch by 3 ms
does nothing when another parallel branch is the same length. Pass 4
confirmed the `chunk_write` / `raft_commit` / `composition_record`
put-phase histograms ALL show the same mean — they all stop at the
moment both fans complete.

The Pass 1 "off-CPU wait identified" was real but **off the critical
path**. We needed an on-CPU + per-fan timing breakdown to see this,
not just sched_switch.

#### Code disposition

PR #152 stays merged. The coalescer is correct (7 unit tests pass,
including a timing assertion proving callers actually park inside
the window). Two reasons:

1. **Useful for the rare workload where Raft-log fsync IS critical
   path** — high-write single-shard, small object, no EC fan, no
   replication. Niche, but real.
2. **Removing it is more risk than leaving it gated off.** The
   `fsync_barrier()` tri-state preserves the existing inline-SyncAll
   shape when env vars are unset (the default).

#### Where it lives

- `crates/kiseki-raft/src/fsync_coalescer.rs` — the coordinator
- `crates/kiseki-raft/src/fjall_log_store.rs` —
  `with_fsync_coalescing(window_us, max_batch)` opt-in builder
- `crates/kiseki-raft/src/fjall_raft_log_store.rs` —
  `open_with_fsync_coalescing(...)` openraft wrapper
- `crates/kiseki-log/src/raft/openraft_store.rs` — env-var gate
  (`KISEKI_RAFT_FSYNC_WINDOW_US`, `KISEKI_RAFT_FSYNC_BATCH`); logs
  `info!` when enabled

#### What the real lever is (next diagnostic, ~$3) — ✅ **RUN; ANSWERED. Do not commission it again.**

> ⚠️ **This diagnostic was built 2026-06-02 (`mem_gateway.rs:3470-3553`)
> and run twice** — 2026-06-01 single-client and 2026-06-10 P1/P2/P3
> validation. The `chunk_write` / `raft_commit` / `composition_record`
> labels it proposes to compare **cannot rank the branches**:
> `chunk_write` and `raft_commit` are observed with the `try_join!` wall
> value itself (`mem_gateway.rs:3553-3554`), and `composition_record` is
> a function-level span that *encloses* the fan (started `:3129`,
> observed `:3748`), so none of the three isolates a branch. The real
> per-fan labels are `chunk_fan_inner` / `intent_fan_inner` /
> `parallel_fan_wall` (`crates/kiseki-gateway/src/mem_gateway.rs:36-52,
> 3530-3553`); the legacy labels were deliberately kept for dashboard
> back-compat. **Answer: both outcomes happened in sequence** —
> `chunk_fan_inner` dominated in June (11 303 µs vs `intent_fan_inner`
> 1 712 µs), then inverted post-inlining (0.07 µs vs 12.0 ms). See the
> CORRECTION section at the end of this file.

~~Three plausible outcomes:~~ (resolved; kept for the record)
- ~~**chunk_write dominates**~~ → was true in June; fixed by inlining,
  not by an fsync change
- ~~**intent fan dominates**~~ → **is true now** (12.0 ms), and the
  in-fan attribution is the open question
- ~~**Balanced (within ~1 ms)**~~ → never observed

### W7 — Forward-path decomposition · **still not run — and now the top-priority measurement**
> ⚠️ **Numbering:** this is *not* the W7 of the dated snapshot record,
> which is "batch `remove_seqs`" (PR #170, landed). See the numbering
> table above.
>
> "Once W6 lands" is stale — W6 landed and was rejected on 2026-06-01.
> This item has since been **promoted**, not demoted: the forward hop is
> the main suspect inside the 12.0 ms `pif.total` that is now the
> write path's primary binder, and the instrument to split it
> **already exists** — seven `pif.*` sub-spans
> (`pif.total`, `.enqueue_wait`, `.flush_total`, `.local_put`,
> `.leader_first_hop`, `.topup`, `.rescue_fan`) landed in `3e02fec`
> (#226, 2026-06-10) in `crates/kiseki-log/src/intent_fan_coalescer.rs`
> and `crates/kiseki-log/src/raft_shard_store.rs:498`. The 2026-06-10
> snapshot ran against `41b23b5`, *before* that commit, which is why the
> escalation records "only `pif.total` was exported" — true of that
> build, not of the tree.
>
> **One build requirement, easy to miss:** the `pif.*` spans are behind
> the **`hot-path-trace` cargo feature, which is OFF by default**
> (`crates/kiseki-server/Cargo.toml` fans it to six crates;
> `crates/kiseki-tracing/src/hot_path.rs:11-19` — off expands to `()`,
> zero cost). A stock release binary emits nothing on
> `kiseki_hotpath_step_duration_seconds`. Build the GCP binary with
> `--features hot-path-trace` or the pass returns an empty histogram and
> looks like the instrument is missing again.
>
> **Three caveats on reading the output, before you book the cluster.**
> The 2026-12-13 amendment to
> [`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md)
> establishes: (1) `pif.flush_total` has an **unspanned region** —
> per-intent wire conversion + batch encode + peer/leader resolution —
> that only exists when `min_acks > 1`, i.e. in every real multi-node
> deployment and never single-node; children account for only ~47.6 % of
> `flush_total` at `min_acks = 2`. (2) `pif.total` / `.enqueue_wait` are
> observed **per intent** while `.flush_total` / `.local_put` / `.topup`
> are **per batch** — do not sum them per-intent; normalise by
> `kiseki_intent_put_batch_size` (the batch-max default is 64 since
> 2026-06-11 and does not bound batch size, so the ratio is not a fixed
> 1/16).
> (3) `pif.leader_first_hop` — *the* span this hunt needs, since it is
> the forward hop — is **confirmed reachable only remotely and not
> confirmed emitting**; the 3-node test covering it is `#[ignore]`d. Also
> **no CI lane compiles `hot-path-trace`**, so the ON branch of every
> `hot_timer!` site is untype-checked. Confirm emission on a real 3-node
> shard *before* spending cluster time.
>
> The prepared-but-never-run A/B is
> `KISEKI_INTENT_FAN_BATCH_MAX=128` (operator called teardown) — prepared
> against the old default 16; the default has been 64 since `88d9d53f`.

Pass 3's data says the forward hop adds ~30 % under aggregate load
(amortised by openraft batching, not the 9-ms-per-write earlier
reading). One follow-up GCP mini-pass (~30 min, ~$2).

~~**Write target trajectory (6-node):** today ~3 k op/s aggregate
(Pass 3 measured)
→ **W6 ≈ 8–12 k op/s aggregate** (fsync coalesced, floor drops to
~3 ms) → W3 sustains it under burst → the native 360 k gate needs
heavier sharding (6 shards × ~30 concurrency × 6 nodes × 1.5 ms
post-W6 floor ≈ 360 k), realistically post-W6 re-measure.~~

**Write target trajectory — superseded on every term.** W6 delivered
nothing; W3 was never built; the 360 k gate was retracted. What actually
happened: **3 k → 22 275 op/s** by 2026-06-10, via #226 (P1/P2/P3
ingress occupancy), #253, #255, #256 — none of which are in the W-series
above. The forward trajectory is the ADR-047 sequencing in
[`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md) §6,
against an audited budget of **100–200 k conditional**, not 360 k.

---

## The read path (within reach) — **small-object reads are DONE; bulk rows unmeasured since May**

> **R3 is closed.** Small-object native reads measured **296 808 op/s
> aggregate, p99 ~240 µs** on 2026-06-10 (`default`, 6 × c3-standard-22-lssd
> + 3 clients) — ×13 the 23 k below, and above every competitor band in
> [`competitive-targets.md`](competitive-targets.md) on this hardware.
> R1's "re-measure at higher ∥ before concluding a read gap" was the
> right call and the re-measure happened.
>
> **R2 (bulk single-stream) is still open and still unmeasured** since
> 2026-05-28. It is the one item in this section that is live work.
>
> One live read *availability* caveat, not in this section: **#261** —
> GETs fail, not merely slow, while a deep hydration backlog drains.

~~Reads already scale (23 k op/s · 1.4 GiB/s, 0 err) but sit below the
bandwidth targets.~~ (2026-05-28; superseded above.) They are **not**
commit-bound; the gaps are concurrency + per-protocol overhead, not a
structural wall.

### R1 — Read concurrency / multi-stream
get-heavy at ×3 clients × 16 = 1.4 GiB/s is ~18 % of one node's NIC per
client. The targets assume ≥ 8-way per client at 90 % NIC. More client
concurrency + connection-pool depth scales this; it's a measurement +
tuning lever, not a code fix. **Re-measure at higher ∥ before
concluding a read gap.**

### R2 — Bulk single-stream reads (S3 GET 180 MB/s, NFS 113–206 MiB/s)
Single-stream bulk reads are ~10× below the ~1.8 GB/s single-stream NIC
target. Suspects: per-op gateway read (decrypt path), S3 HTTP framing,
NFS per-op round-trips. The [2026-05-09 Arc-wrap fix]
already lifted single-stream GET 8.2 → 16.4 Gbps in-process; the
multi-node single-stream needs the same scrutiny (is the 64 MiB chunk
decrypt cloned/serialised on the gateway read path?). **Profile a
single-stream bulk GET on the cluster** before optimising.

### R3 — Small-object read IOPS (native 23 k → 360 k gate) — ✅ **CLOSED**
~~The native read gate (ADR-042 §14) is 60 k op/s/node TCP-framed; 23 k
aggregate is below even one node's gate.~~ **296 808 op/s aggregate
measured 2026-06-10** — comfortably past 6 × 60 k. The B1/B2
in-process backlog items cited here did **not** turn out to be what
moved it (see the note on B1 in
[`optimization-backlog.md`](optimization-backlog.md) — its premise of a
single store-wide mutex is false against
`crates/kiseki-composition/src/composition.rs:838,846`, which carry
sharded `name_locks` / `id_locks`).

---

## Bugs & findings collected this pass

Issue states re-checked 2026-12-13 with `gh issue view <n>`:

| Ref | What | Status (2026-05-28 claim) | **Tracker, 2026-12-13** |
|---|---|---|---|
| **#126** | Commit-bound writes — root cause "no batched Raft commit" + W1/W4 fix plan | updated this pass | **OPEN**, but its root cause is *withdrawn*: openraft does batch, W1 was rejected, and the 2026-06-10 binder is the intent fan (`pif.total`), nested inside `composition_record` |
| **#133** | Hydrator applies ~50 deltas/s vs ~10 k ceiling | filed this pass | **OPEN**, premise withdrawn (see W3) |
| **#123** | forward-to-leader at WARN on the hot path | open (W5) | **CLOSED** 2026-05-31 |
| **#132** | forwarded writes (#114) skip fabric PutFragment quorum | open | **OPEN** |
| **#64** | FUSE write+fsync+drop_caches → size 0 | open | **OPEN** |

Per-protocol functional state (post-#116): #127 (pNFS/NFS read-by-name,
**CLOSED** 2026-05-28) and #130 (NFSv3 write, **CLOSED** 2026-05-28) are
fixed + verified live.

> ⚠️ **#128 (NFSv3 mount) is NOT closed.** This doc asserted it fixed
> (README.md's copy of that claim is struck through);
> `gh issue view 128` returns **OPEN** ("NFSv3 mount fails on multi-node cluster (showmount
> RPC 'Unable to receive')"). One of the two is wrong and this doc cannot
> tell which — either the fix landed and the issue was never closed, or
> the claim was never verified. **Verify against a live cluster before
> repeating either statement.**

~~So the perf path is now unblocked on correctness — the remaining work
is throughput, dominated by W1.~~ W1 was rejected the following day.

---

## Code-audit findings (2026-05-28) — the roadmap above was written from
## numbers; the code says most "fixes" are already in or need profiling

> **Conclusions here held up; the line references did not.** Re-checked
> 2026-12-13: `composition.rs:573-581` is now payload encode/decode —
> the sharded `name_locks` / `id_locks` are at
> `composition.rs:838,846` (declared) and `1100-1107` (constructed).
> `mem_gateway.rs:2346` is now shard routing; `:2366` is
> `emit_chunk_and_delta_forwarding_to`. `openraft_store.rs:539` is still
> `.client_write(cmd)` — that one is accurate. The file has grown from
> ~2.5 k to 4 871 lines; expect every `mem_gateway.rs:2xxx` reference in
> this document to be off.

A deep read of the write path (gateway → log → raft → state machine)
before attempting to land the fixes turned up that **the optimisations
the gap analysis assumed were missing are largely already implemented**:

- **Raft log fsync is already batched per AppendEntries**, not per entry
  (`kiseki-raft/src/fjall_raft_log_store.rs:127` — "fjall's `commit` is
  all-or-nothing on the batch… [vs] `inner.append` per entry, burning N
  fsyncs per replication round"). The W1-as-"no batching" framing was
  wrong at the consensus-durability layer.
- **openraft batching is on** — `max_payload_entries: 300`
  (`kiseki-raft/src/config.rs:22`); it coalesces up to 300 entries into
  one AppendEntries round and pipelines replication.
- **The hydrator already batches at commit** — one `HydrationBatch` per
  poll (window = `KISEKI_HYDRATOR_BATCH`, default 4000 post-#231; 1000
  hard-coded before that — one atomic storage commit + one fsync per
  window), not per-delta (`hydrator.rs`). #133's ~50 deltas/s is a
  *per-delta staging* cost, not a missing-batch — needs profiling to
  localise.
- **B1 (CompositionStore HashMap → DashMap) is effectively already done**
  — the store has sharded `name_locks` + `id_locks`
  (`composition.rs:573-581`), an `RwLock` namespace map, and an LRU
  read-cache. The remaining serialisation is the **I-CP1**-mandated
  single redb transaction (`last_applied_seq` + state changes atomic),
  which can't be sharded away without breaking crash-consistency.
- **B4 (pre-alloc) is a no-op** — `landed.iter().map().collect()`
  (`mem_gateway.rs:2366`) already pre-sizes via `size_hint`.
- No gateway-side lock is held across `client_write`
  (`openraft_store.rs:539`); concurrent writes are *not* serialised by us.

**So the ~180 ms write latency is not explained by a missing
code-level batching/contention fix.** It is a genuine consensus-path
cost (replication RTT + per-shard serial apply + fsync + possible
hydrator feedback) whose decomposition **requires cluster profiling
(pprof on the GCP `default` cluster), not a blind code change.** The
honest conclusion of "try to land the fixes": the landable code-level
fixes are already in; W1/W3 are **profiling-blocked**, and shipping a
speculative change to the Raft commit/durability path would violate the
correctness-over-velocity posture for no measured gain.

~~**Revised W1** is therefore *profile-first*~~ — the profile was run
(2026-06-01 Passes 1–4), W1 was built, measured, and reverted, and the
180 ms it set out to decompose no longer exists (p99 132 ms, mean path
~12–13 ms, 2026-06-10).

## What "getting there" looks like, in order — **SUPERSEDED (2026-05-28 plan)**

> ⚠️ **Item 1 contradicts this document's own W1 section.** ADR-046 was
> built, measured flat, reverted, and is the project's **one Rejected
> ADR** (`specs/fidelity/INDEX.md`, re-measured 2026-12-15: "52 — 51
> Accepted, 0 Proposed, 1 Rejected (ADR-046)"). It does not need adversary
> gate-1; it was tried. **ADR-047** (decoupled write ack) is built and has
> been the S3/native write path since 2026-05-30 (Accepted 2026-12-15,
> gate-2 owed); the remaining sequencing questions are in
> [`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md) §5–6.
> Item 1's "the `raft_commit` put-phase histogram (landed) measures the
> lift" is also wrong: `raft_commit` is observed around the `try_join!`
> wall and cannot attribute a branch — use `intent_fan_inner`.

1. ~~**W1 — write coalescing → [ADR-046](https://github.com/witlox/kiseki/blob/main/specs/architecture/adr/046-write-coalescing-batched-commit.md).**
   The 2026-05-28 work pin pointed the bottleneck: openraft log-fsync +
   replication are already batched/pipelined; the gap is the **serial
   per-shard apply with no coalescing of independent writes into a
   shared consensus entry**. ADR-046 specifies the fix (a
   `LogCommand::BatchChunkAndDelta` + per-shard coalescing queue + per-
   item result fan-out, atomicity/idempotency/I-CP preserved). ~40× per
   cluster (≈250 → ~10 k op/s); 360 k needs coalescing × heavy sharding
   (ADR-041). Needs adversary gate-1 before impl. #126. The `raft_commit`
   put-phase histogram (landed) measures the lift.~~ **REJECTED — see
   above.**
2. **#2 large-object write parallelism + #3 hydrator (#133) — confirmed
   DOWNSTREAM of W1, deferred.** The chunk loop only bites >64 MB objects
   and is masked by the per-PUT commit; the hydrator drains 5 k deltas in
   0.03 s in-memory (~166 k/s) and the GCP "~50/s" is just it keeping
   pace with the commit-bound write rate. Both become measurable/worth
   doing only *after* W1 raises the write rate. Re-measure then.
3. **Re-measure the 6-node matrix** — ~~with W1+W3+W4~~ none of which
   shipped. Partially done: the *small-object* rows were re-measured
   through 2026-06-11 and reads got their honest high-∥ number
   (296.8 k). **The bulk / NFS / pNFS / FUSE rows are still the May
   numbers and this is the single largest measurement debt in this
   directory** — one Pass-D bulk cell would refresh both this doc's
   standings table and `competitive-targets.md`'s four *stale (May)*
   rows.
4. **R1/R2/R3 read tuning** — close the read bandwidth gap (concurrency,
   single-stream decrypt path, in-process backlog B1/B2).
5. **Fabric / transport** (RoCEv2, libfabric/cxi per `targets.md`) — only
   relevant *after* the software write path stops being the bottleneck;
   on `default` the NIC is the cap anyway, so this is a `compact` /
   `transport` / on-prem story, not a `default` one.

---

## Fsync coalescing domain: NOT per node (design note, 2026-12-13)

> **Label note.** This note was first written under the label "W5", which
> already belonged to #123 (ForwardToLeader WARN→DEBUG). The heading no
> longer carries it; where the text below still says "W5" it means *this
> design note*, never #123.
>
> ⚠️ **Read the CORRECTION at the end of this section before acting on
> any of it — the per-device recommendation is withdrawn.**

**Status: reasoning + a probe to settle it. Nothing here is measured yet.**
Recorded because an earlier framing in conversation said "one WAL per
node", and that is wrong for a reason worth writing down.

`fsync_coalescer.rs:43` states the constraint: the coalescer is
per-`FjallLogStore` (per-shard), and *"cross-shard coalescing would
require the shards to share a Database."* `Database::persist(SyncAll)`
is per-Database, so the Database boundary **is** the coalescing domain.

The tempting conclusion — one Database per node, all shards sharing it —
is wrong. A storage node has **4–16 NVMe devices** (`targets.md`: 4 ×
375 GB on the 6-node `default`, 8 × on the 3-node, 16 × on `transport`),
and ADR-049 routes each fjall store to a device through a per-node
`DeviceResolver`. One Database per node puts every shard's journal on one
device: fsync amortises perfectly and then every metadata write in the
node queues behind a single device's barrier, discarding the write
bandwidth and queue depth of the other 3–15.

fsync is a barrier at the **device/filesystem**, not at the process. So
the coalescing domain should be **one Database per (device, purpose)**,
with the shards the resolver placed on a device sharing that device's
Database:

| Granularity | fsyncs per AE round | Cross-device parallelism |
|---|---|---|
| per shard (today) | N shards → N fsyncs | yes, but no amortisation |
| per node | 1 | **none — 1 of 4–16 devices** |
| **per device** | 1 per device | yes, and amortised within each |

Three things follow, none of them established:

1. The win is bounded by **shards per device**, not shards per node. At
   6 shards over 4 devices the amortisation factor is ~1.5, not 6 — so
   the projected 8 ms → ~3 ms may be optimistic at low shard counts and
   only reachable when shards per device is high.
2. It interacts with ADR-049's resolver: shard→device placement becomes
   a *performance* decision, not only a capacity one.
3. The per-shard layout that landed in ADR-022 rev-6 is the correct fix
   for the sequence-collision defect but the wrong end of this axis. It
   is reversible — shard-qualified keys in a shared Database fix that
   defect equally — and should not be reversed on reasoning alone.

**What settles it:** an isolation A/B at the log layer, not another
vertical run. `crates/kiseki-log/tests/multi_shard_transport.rs:353`
(`measure_openraft_round_latency_fjall`) is the right instrument but is
single-shard, `#[ignore]`, and prints instead of asserting. Extend it to
N shards and run both layouts — N Databases vs 1 shared — and the delta
is the fsync amplification, measured directly. Assert the **scaling
shape**, following `crates/kiseki-composition/tests/pending_overlay_scaling.rs`,
not a wall-clock budget.

### Fsync-domain probe results — measured 2026-12-13

`crates/kiseki-raft/tests/fsync_isolation.rs` plus a `#[cfg(test)]`
persist counter in `fsync_coalescer.rs`. All ratio-asserting, none
`#[ignore]`d. **Machine: AMD Ryzen 7 6800H, ext4 on a Crucial
CT1000P3PSSD8 consumer NVMe.** Absolute milliseconds do NOT transfer to
the perf cluster; the shape does.

**The mechanism is confirmed.** A shared Database amortises almost
perfectly; per-shard Databases do not amortise at all:

| N shards | round, N DBs (ms) | round, 1 shared DB (ms) | per-write, N DBs | per-write, shared | ratio |
|---:|---:|---:|---:|---:|---:|
| 1 | 5.17 | 5.59 | 5.17 | 5.59 | 0.93 |
| 2 | 11.05 | 4.50 | 5.53 | 2.25 | 2.45 |
| 4 | 18.36 | 4.67 | 4.59 | 1.17 | 3.94 |
| 8 | 42.74 | 5.06 | 5.34 | 0.63 | 8.45 |
| 16 | 83.78 | 5.52 | 5.24 | 0.35 | 15.17 |
| 32 | 169.85 | 5.01 | 5.31 | 0.16 | 33.93 |

Shared-Database **round** cost is flat (4.5-6.0 ms) from N=1 to N=32;
per-shard **round** cost scales x32.8 across x32 shards. One
`persist(SyncAll)` closes a round for every shard sharing the Database.

**The coalescer's counts are exact** - physical persists = ceil(M/max_batch)
in every configuration tested (M=32/B=32 -> 1; M=64/B=8 -> 8; M=64/B=1 ->
64 as a negative control). So `max_batch` is the parameter that matters
and **`window_us` is inert at this concurrency**: the cap always fires
first. First measurement of either since the module was written.

**The barrier is 99.9% of a durable append**: append + `commit(SyncAll)`
= 5.20 ms release / 8.67 ms under load, versus 0.0049 ms for the same
append with `PersistMode::Buffer`.

### Three corrections this forces

1. **The budget's apportionment is wrong on this hardware.** "~3-4 ms of
   an ~8 ms floor attributable to fsync" implies fsync is about half.
   Measured, one barrier is **5.0-8.7 ms** - at or above the entire
   floor - and everything else in a durable append is 5-30 us. Do not
   restate the 3-4 ms figure without naming the device it came from.
2. **A shared Database is a net LOSS at N=1** (5.99 vs 4.98 ms; 9.25 vs
   5.87 ms contended), because a buffered commit plus a separate
   `persist` costs more than one `SyncAll` commit. Break-even is near
   N=2. So the per-device wording above - "may be optimistic at low
   shard counts" - should read **"is a small loss at 1 shard per device,
   break-even near 2, x3.9 at 4"**.
3. **`multi_shard_transport.rs:261` is not an fsync probe.** W5 above
   named it as an instrument to extend; it is
   `measure_openraft_round_latency`, the deliberately in-memory control
   with `data_dir=None`. Only `:353` carries fjall. Neither was
   extended - both spin up 2-node loopback openraft clusters, i.e. the
   vertical measurement W5 itself argues against.

### What these probes do NOT settle - and it is the important part

**W6 already built log fsync coalescing and it did not move the write
path** (PR #152; Pass 4: 8.1 -> 8.2 ms). The probes above confirm the
*mechanism* at the log layer and say nothing about the *critical path*.
Per-device Databases would cut barrier count exactly as measured here,
and W6's finding says that may again be invisible end-to-end, because
the barrier runs parallel to `chunks.write_chunk` and the replication
RTT inside the `try_join!` fan.

"Is the Database boundary the coalescing domain?" is now answered: yes,
and the amortisation is near-ideal. **"Does fixing it move the write
path?" is not answered, and these numbers must not be read as answering
it.**

### CORRECTION (2026-12-13, same day): the instrument exists, and it contradicts W5

Everything below this heading was written before I checked whether the
per-fan breakdown already existed. **It does, and it has been read
twice.** Rule 5 — don't create what exists — and I nearly commissioned
it a second time.

- **Built 2026-06-02**, the day after Pass 4, in
  `crates/kiseki-gateway/src/mem_gateway.rs:3467-3545`. Its comment
  documents the exact aliasing defect W6's post-mortem named, and the
  fix: each fan future now returns its own inner duration, exported as
  `chunk_fan_inner` / `intent_fan_inner` / `parallel_fan_wall`. The
  legacy `chunk_write` / `raft_commit` / `composition_record` labels
  were kept pointing at the join wall for dashboard back-compat.
- **Read 2026-06-01** (`specs/performance/2026-06-01-gcp-instrumented-single-client.md`),
  **again 2026-06-10** (`specs/performance/2026-06-10-gcp-p123-validation.md`,
  1.03M ops), and analysed in
  `specs/escalations/2026-08-27-write-path-to-half-read.md`.

**Why W6 died, now visible:** in June `chunk_fan_inner` was 11 303 µs
against `intent_fan_inner` 1 712 µs. W6 optimised the 1.7 ms branch
while an 11.3 ms branch paced the write. Exactly the equal-parallel-branch
trap, with the branches measured and very unequal.

**The picture has since inverted.** Post-inlining, 2026-06-10:

| Phase | Mean |
|---|---:|
| `inline_cache_insert` | 7.3 us |
| `encrypt` | 8.1 us |
| `chunk_fan_inner` | 0.07 us (inline: no fan) |
| `sm.append_delta_inner` | 0.43 us |
| **`intent_fan_inner` (= `pif.total`)** | **12.0 ms** |
| `composition_record` (outer span — **encloses** the fan) | 13.5 ms (~1.5 ms composition-specific) |

> **Retracted 2026-12-14:** the paragraph below read `composition_record`
> as a second, parallel binder. It is the outer span around the fan
> ([`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1),
> so the 13.5 ms is ~89 % fan and is **not** evidence of journal-mutex
> contention. The conclusion about shared Databases survives on probe 4
> below, not on this metric.

~~**This contradicts the W5 recommendation above.** `composition_record`'s
13.5 ms is characterised in the 2026-08-27 escalation as *"fjall
journal-mutex contention on the shared SmallObjectStore Database under
ingress load"* (#200-class: journal mutex + per-op overhead), despite
100 ms buffered mode. So at ingress scale a **shared** Database is
already measured as the second binder of the whole write path~~ — the
known next lever is still **KV separation / sharding the small-object
store** (#267 verdict, #226 audit lever 3), i.e. *more* Databases, not
fewer, now supported by probe 4 rather than by `composition_record`.

W5 reasoned that shards should share a Database per device to amortise
fsync. The amortisation is real (measured above, up to x33.9). But the
probes measured 30 rounds on an idle journal with no ingress load, so
they could not see journal-mutex contention — which is the cost that
sharing actually incurs in production, and it is larger than the fsync
it saves. **W5's per-device recommendation should not be acted on.** The
per-shard layout that landed in ADR-022 rev-6 is, on this evidence, the
right end of the axis after all — for a reason neither it nor W5 stated.

> **Measured 2026-12-14 — the reason, with numbers.** The above was
> reached by reasoning from the `composition_record` binder. Probe 4
> (`fsync_isolation.rs::measure_shared_database_amortisation_under_concurrent_writers`)
> now measures it directly, by running probe 1's two layouts with N
> writer *threads* instead of one writer loop. The sign inverts:
>
> | N stores | sequential A/B | concurrent A/B |
> |---:|---:|---:|
> | 1 | 0.76× | 1.04× |
> | 2 | 2.07× | **0.54×** |
> | 4 | 4.16× | **0.32×** |
> | 8 | **7.88×** (shared wins) | **0.20×** (shared loses ~5×) |
>
> At N=8: sequential A 39.50 ms vs B 5.01 ms (sharing 7.9× cheaper);
> concurrent A 8.75 ms vs B 42.93 ms (sharing **4.9× dearer**). The
> scaling shapes are unambiguous — concurrent layout A is near-flat
> (5.69 → 8.75 ms for 1 → 8 writers, 1.54×) while concurrent layout B
> is linear in N (5.47 → 42.93 ms, 7.85×), the signature of a
> serialising journal mutex.
>
> So **both W5 and lever 3 are right about different regimes**, and
> production is the loaded one. Probes 1-3 could not see this because
> they drive both layouts from a single thread, so the mutex is never
> contended — the blind spot was load-bearing and pointed the
> recommendation the wrong way. Stand on the ratios and shapes, not the
> absolute milliseconds: `one durable append` read 16.1 ms in this run
> against 5.6 ms in the probe-1 run, 2.9× absolute variance even with
> `min_of(3)`.

That makes six redesigns aimed at an assumed mechanism, and the sixth is
mine. The invariant across all of them: each was measured in isolation
or in a profile, and the question "is this the longest pole on the
critical path, under load?" was answered by reasoning rather than by the
per-fan numbers that already existed.

**The actual open question** is the one the 2026-08-27 escalation states:
in-fan attribution of the 12.0 ms — ingress-to-leader forward hop vs.
coalescer cap vs. per-peer pool vs. remote intent-put service time —
is unresolved. A live A/B of `KISEKI_INTENT_FAN_BATCH_MAX=128` was
prepared against that binary's default of 16 and never run (operator
called teardown). **The default has been 64 since `88d9d53f`
(2026-06-11)**, and the cap only short-circuits the 500 µs flush timer —
`run_flush_cycle` takes all pending, so the cap does not bound batch size
(`crates/kiseki-log/src/intent_fan_coalescer.rs:586-605`).

> ⚠️ **Correction to the escalation's wording, checked 2026-12-13: the
> `pif.*` sub-spans are NOT missing.** The escalation says "no finer
> `pif.*` sub-spans were exported in this build" — true of `41b23b5`,
> the build the 2026-06-10 snapshot ran on, and **false of the tree.**
> Seven labels exist and are emitted: `pif.total`
> (`crates/kiseki-log/src/raft_shard_store.rs:498`), `pif.enqueue_wait`,
> `pif.flush_total`, `pif.local_put`, `pif.leader_first_hop`,
> `pif.topup`, `pif.rescue_fan` (all in
> `crates/kiseki-log/src/intent_fan_coalescer.rs:211,299,345,383,431,533`),
> exported as `kiseki_hotpath_step_duration_seconds{step="pif.…"}` —
> **but only in a binary built with `--features hot-path-trace`**, which
> is not the default.
> They landed in `3e02fec` ("perf(put): composition row volatile-at-ack
> (P4) + `pif.*` fan sub-spans", #226, 2026-06-10) — *after* the snapshot
> was taken. **What is missing is a cluster run that reads them, not the
> instrument.** That is a ~30-minute GCP pass, not an implementation
> task. (`grep -rn 'pif\.' --include=*.rs crates/`.)

A run that reads the existing `pif.*` sub-spans is the next measurement.
~~ADR-047 is the tracked redesign — assessed in that escalation as the
right shape but not buildable as specified … removing the 12.0 ms
forward leaves the 13.5 ms journal.~~ **Superseded (2026-12-15):** ADR-047
decoupled ack is built and has been the S3/native write path since
2026-05-30 (`9290e3b1`; Accepted 2026-12-15, gate-2 owed); what remains
unbuilt is moving the forward hop off the ack path. And the "13.5 ms
journal" is the outer span around the fan, not a parallel branch — see
the current-state header.

### ~~The instrument that would settle it~~ — **ALREADY BUILT. This section is the mistake it warns about.**

> ⚠️ **Written before the CORRECTION above; left in place as the
> specimen.** It proposes building the per-fan breakdown. The per-fan
> breakdown has existed since 2026-06-02
> (`crates/kiseki-gateway/src/mem_gateway.rs:3470-3553`, labels declared
> at `:36-52`) and has been read twice. **Do not commission it.** Its
> diagnosis of why the legacy histograms cannot rank branches is
> correct — and is exactly the defect that commit's comment documents
> and fixes.

~~Not another layer isolation.~~ W6's own post-mortem names the gap: *"We
needed an on-CPU + per-fan timing breakdown to see this, not just
sched_switch."* The existing `chunk_write` / `raft_commit` /
`composition_record` histograms are measured around the join, so they
all report the same mean by construction and cannot rank the branches —
**which is why `chunk_fan_inner` / `intent_fan_inner` /
`parallel_fan_wall` were added beside them.** Use those.

~~**Time each branch inside the `tokio::try_join!` fan in
`mem_gateway::write_impl` separately and compare their distributions.**~~
Done. The branches are **very** unequal, and which one dominates has
already inverted once (June: `chunk_fan_inner` 11 303 µs vs
`intent_fan_inner` 1 712 µs; post-inlining 2026-06-10: 0.07 µs vs
12.0 ms).

~~Five redesigns~~ **Six** redesigns have now been aimed at an assumed
mechanism: W1 (assumed a 35 ms consensus round; it is ~1 ms), the
stacked-off-CPU-wait theory (no such wait), client-side
route-to-leader (a cross-binary artefact), W6 (assumed fsync was on the
critical path; it is parallel), the per-device framing in the design
note above (mechanism real, critical-path relevance now **contradicted**
by `composition_record`), and — counting honestly — this section, which
assumed an instrument was absent when it had been in the tree for six
months. The 2026-08-27 escalation's ledger adds two more falsified
levers outside the W-series (PR #182 receiver coalescer, reverted;
#267 blind-write, falsified) for **four-for-four on write-path levers
that looked like clear wins on paper.** Each was plausible and each was
measured — but almost all were measured somewhere other than the
critical path, under load.
