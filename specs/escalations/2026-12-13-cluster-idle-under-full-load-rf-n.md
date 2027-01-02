# Under full load the cluster is idle — RF=N makes aggregate throughput independent of node count

**Status** (2027-01-02): **open: needs a measurement.** The cause is gone: three voters
per shard, and shards split by themselves. The effect was not measured.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open** — performance and architecture. Clause: (P) only.

**Date:** 2026-12-13
**HEAD:** `d286164` (`parity/22c-row-audit`, PR #319; main at `36fefa5`)
**Asked of:** architect — "the goal is cluster performance, not node
performance. Under full load the cluster should pull full load and not sit
waiting."
**Stance:** adversary. Every figure below is either measured today on this
host and named as such, or derived from code that is cited by file and
line. Derived figures are marked **[derived]** and are not presented as
measurements.

## Cross-references

- [`2026-08-27-write-path-to-half-read.md`](2026-08-27-write-path-to-half-read.md)
  — establishes "the gap to budget is **65× WAIT … not work**" and ledgers
  the levers that were built and reverted. **This escalation names the
  mechanism that one measures.** It does not mention RF anywhere.
- [`../performance/2026-12-13-local-3node-committer-probe.md`](../performance/2026-12-13-local-3node-committer-probe.md)
  — the CPU and heap profiles cited here.
- [`../../docs/performance/targets.md`](../../docs/performance/targets.md)
  §360k-retraction — the audited 100–200 k envelope.
- `specs/invariants.md` I-N3 / I-N4 — the RF=3 requirement, both marked
  **"Spec-only (ADR-035)"**.
- `specs/architecture/adr/035-node-lifecycle-drain.md` §164-168 — the drain
  algorithm that presumes voter subsets.

---

## 1. Verdict

**A saturated cluster leaves its hardware idle, and the reason is
structural, not a tuning deficit.** Under load the write path runs at
**0.28 cores** with **~72 % of wall-clock off-CPU**. Nothing is saturated —
not CPU, not memory, not the device, not the NIC. The system is waiting.

It is **not busy-waiting**, and the distinction matters for diagnosis: a
spin would appear as ~100 % CPU. The profile shows the opposite, so the
cost is genuine blocking on durability barriers and acknowledgements.

The structural cause: **every node is a voter in every shard.** Cluster
write throughput is therefore

```
throughput = B × N × D / RF        B = intents/round, N = nodes,
                                   D = fsyncs/s per device, RF = voters/shard
```

and with `RF = N` this reduces to **`B × D` — a constant.** Each node added
contributes one device of capacity *and* one more fsync to every shard's
round. **The two cancel exactly.** Adding nodes cannot increase aggregate
write throughput, which is precisely the symptom the perf programme has
been chasing since June.

**Correction (2026-12-13, same day): RF=N is NOT a spec violation.** An
earlier revision of this file said "I-N3 requires RF=3. The implementation
does not restrict voter sets at all." That was wrong, and wrong in the
direction that would have sent someone to "fix" a conformant system.

I-N3 reads "The cluster MUST NOT operate **below** RF=3 for any shard at any
intermediate state during a drain." That is a **floor, not a target**, and
RF=N satisfies it for every N >= 3 — conservatively, with more replicas than
required. I-N4 goes further and writes the quota the other way round:
`DrainRefused: insufficient capacity to maintain **RF=N**`.

So no invariant is violated, and that is precisely why no gate flagged
this: **there is nothing here for a gate to catch.** The cost is real and
measured, but it is a consequence of a choice nobody recorded making, not a
breach of a rule.

What the spec layer actually contains is a **contradiction**, which is the
question for the architect:

| source | says | status |
|---|---|---|
| I-N3 | RF >= 3 (floor) | Spec-only (ADR-035) |
| I-N4 | "maintain RF=N" | Spec-only (ADR-035) |
| ADR-030:25 | "50-node cluster, RF=3" | assumed in a CAPACITY calculation |
| code (`raft_shard_store.rs:1062`) | `cluster_size = peers.len()` -> RF=N | shipped |

ADR-030 assumes RF=3 when sizing disks. Nothing decides it as the placement
policy. Both I-N3 and I-N4 are marked **Spec-only** by `invariants.md`'s own
status column — unbuilt, by the spec's own admission.

Note also that RF=N and the throughput model are not in conflict about
durability: RF=N is *stronger* on replication and *weaker* on aggregate
throughput. The trade is real in both directions, which is why it is a
decision and not a defect.

## 2. What is idle, measured

| resource | under load | capacity | utilisation |
|---|---|---|---|
| CPU | **0.28 cores** (1,133 pprof samples @999 Hz over 4.03 s wall) | 16 threads | **~2 %** |
| memory | 101.96 MiB peak heap | 27 GiB | **<0.5 %** |
| device (projected, 22 nodes RF=3) | ~19 fsync/s/node **[derived]** | ~200 fsync/s (measured 4.5–7.3 ms/barrier) | **~10 %** |

The heap profile adds that the path allocates **31.8 KiB and 28.3
allocations per 512-byte intent** (~62× amplification), ~50 % of it postcard
`AllocVec` growth on the AppendEntries encode path — the same site the CPU
profile puts at 19.8 % of samples, and the same lever the 2026-06-03 GCP run
named as `decode_request_body` at 75.8 %.

**That allocation churn is real and worth fixing, and it is not the
bottleneck.** At 0.28 cores there is no CPU shortage to relieve. Recording
it here so it is not mistaken for the cause.

## 3. The mechanism, in code

| layer | what it says |
|---|---|
| **Spec** (I-N3) | "The cluster MUST NOT operate below **RF=3** for any shard at any intermediate state during a drain." Status: **Spec-only (ADR-035)** — never implemented. |
| **ADR-035** §164-168 | For every shard where the target "holds a **voter slot**", compute `remaining_voters = voters - {target}`, then "check whether a replacement voter can be placed … **not already in the voter set**". |
| **Code** | `runtime.rs:865-866` builds `peers` from all of `cfg.raft_peers` → `RaftShardStore::new` → `raft_shard_store.rs:1137` `initialize_membership(&self.peers)` → `openraft_store.rs:316-325` maps **every** peer into `members` and calls `raft.initialize(members)`. |

Two consequences follow, and the second is independent of performance:

1. **Per-node replica count equals the shard count**, not `3·S/N`. At 6
   nodes / 18 shards that is 18 separate inline-fsyncing fjall Databases per
   node (`raft/shard-{id}`); at 22 nodes / 64 shards it is 64. Each is its
   own fsync domain, in the layout `crates/kiseki-raft/tests/fsync_isolation.rs`
   measures as **linear in N and 33.9× worse than a shared domain at N=32**.
2. **ADR-035's drain algorithm cannot execute.** Its replacement step
   requires a node outside the shard's voter set; under RF=N no such node
   ever exists. The check is unsatisfiable at every cluster size. Latent
   only because the orchestration was never built.

So one root cause blocks two specified behaviours: **write scaling** and
**drain re-replication**.

## 4. What this costs in aggregate terms

Cluster throughput is `shards × per-shard rate`, with
`S = max(min(3N, 64), 3)` (`shard_topology.rs:41`, `shard_cap: 64`; multiplier 3 at `:40`).
Per-shard rate from the 2026-06-10 GCP run: 608 intents / 449 ms =
1,354 intents/s/shard. The model reproduces that run within 9 %
(18 × 1,354 = 24.4 k modelled vs **22.3 k measured**), which is the basis
for using it.

| | RF = N (built) | RF = 3 (specified) |
|---|---|---|
| scaling in N | **constant** `B·D` | **linear** `B·N·D/3` |
| 6 nodes | ~24 k | ~24 k |
| 22 nodes (cap binds) | ~24 k | **86.6 k** **[derived]** |
| 100 nodes | ~24 k | 86.6 k (cap-limited) |
| quorum per commit | `⌈(N+1)/2⌉` — 12-of-22 at 22 nodes | 2-of-3, constant |

With the depth-2 pipelining already default, 86.6 k × 1.42 ≈ **123 k
[derived]**, which clears the audited 100 k floor **at today's unexplained
449 ms round**.

**Therefore the 449 ms round is not what blocks the cluster target.** It is
an *efficiency* defect: hitting 100 k that way needs ~22 nodes running at
~10 % of device capacity and ~2 % of CPU. It costs hardware and p99 latency,
not reachability. **RF=N is what blocks reachability**, because under it no
node count reaches the target.

This reclassification is the point of the escalation. The programme has
been optimising per-shard latency — the efficiency axis — while the
scaling axis was blocked by an unimplemented invariant.

## 5. What is NOT claimed

- **No claim that fsync capacity is today's binding constraint.** It is
  not: ~424 ms of the 449 ms round is unexplained by CPU, memory, fsync
  physics (~25 ms local floor for the same batch) or the protocol chain.
  An earlier draft of this analysis computed a 2× gain from halving fsync
  demand; that assumed a fsync-capacity-bound round, which contradicts the
  measurement, and it is withdrawn.
- **No claim that RF=3 improves per-shard rate**, though it should (quorum
  2-of-3 rather than a majority of N; half the stores per node at N=6).
  §4 conservatively holds the rate constant.
- **The +42 % pipelining credit may not hold under production arrival.**
  It was measured on a pre-built saturating backlog;
  `DEFAULT_MIN_PIPELINE_BATCH` exists specifically to suppress extra
  in-flight rounds when batches are small, after GH #253 traced over-eager
  submission to sustained `QuorumLost` on ACKED writes. Without that
  credit the figure is 86.6 k and 100 k is missed by 1.15×.
- **Local figures do not transfer.** 21,184 intents/s/shard on 3-node
  loopback vs 1,354 on GCP is 15.6×, confounded by hardware and the absent
  network.

## 6. Asked of the architect

1. **Is RF=N deliberate?** No ADR records it. If it is a durability
   decision (every node holds all metadata), it needs an ADR and I-N3 needs
   amending, because the two currently contradict. If it is not, it is a
   defect against I-N3.
2. **Voter-set placement is unowned.** ADR-035 covers drain-time
   *replacement*; nothing covers *initial* placement. ADR-052 and ADR-053
   were deleted (merged), so the slot is empty — and per the earlier-ADR
   rule this wants an amendment to ADR-009/ADR-035 rather than a new ADR.
3. **Priority.** This outranks the 424 ms RCA under a cluster-performance
   goal: the RCA buys efficiency on a curve that is flat, while RF=3 makes
   the curve rise.

## 7. The experiment that would settle it

Measure round latency and per-node fsync rate against **node count** and
**shard count** independently. The two gaps predict different curves:

- **RF=N coupling** → round latency grows with node count at fixed shards.
- **The 424 ms** → round latency is flat in both, and the constant stays
  unexplained.

Both are testable on the `default` GCP profile without implementing
anything, by varying node count and the shard multiplier. That measurement
should precede the fix, so the fix has a number to be judged against.

### Update, 2026-12-13 — the shard half has been run

`measure_round_latency_vs_shard_count` (3 nodes, S shards concurrent;
full table in
[`../performance/2026-12-13-local-3node-committer-probe.md`](../performance/2026-12-13-local-3node-committer-probe.md)
§6) returns a textbook saturation curve: latency flat to S=4 while
aggregate scales 3.78x, then at S=16 latency **doubles** (28.65 -> 64.52 ms)
while aggregate gains 5.5 %. The binding resource is barrier throughput at
a measured **~710-745 fsync/s** per device.

**Two results, one confirming and one falsifying:**

1. **The capacity model's mechanism is real.** Per-node store count binds,
   and `stores/node` is exactly where RF enters. At the 64-shard cap on 22
   nodes, RF=3 gives 8.7 stores/node and RF=N gives **64** — the former at
   or under the measured knee, the latter several times past it.
2. **Shard fanout does NOT explain the 449 ms.** Saturated past its knee,
   this host still commits in 64.5 ms. So the unexplained ~424 ms is
   neither fsync capacity nor shard load, and §1's reclassification of it
   as an efficiency defect is unaffected — but its cause is still
   unidentified, and now with two more mechanisms ruled out.

**RF is not isolated by this run**: at N=3, RF=N and RF=3 coincide. The
node-count half remains unrun and cannot be run honestly on one host, where
added nodes contend for the same device. It needs the GCP profile.
