# 2026-12-14 — local 3-node: W6 sweep void twice, and a 2.19× noise floor

## Status: **no perf conclusion.** The run's output is a measurement-error
bound, not a result. Its value is that it invalidates earlier local
numbers, including the 1.70× cadence figure ADR-049 rev 6 was built on.

## Frontmatter

- HEAD: `cd02acef` (+ uncommitted `harness.rs` forward-list fix)
- Hardware: dev mini-PC, 16 vCPU, Linux 7.3.8-arch1-1, single
  `/dev/nvme0n1p2` ext4 shared by all 3 nodes + client + chunk devices.
  Device `CT1000P3PSSD8` — DRAM-less QLC, no power-loss protection.
- Driver: `--protocol native --binding tcp --shape put-heavy
  --concurrency 16 --object-size 65536 --duration-secs 30 --nodes 3`
- Knob under test: `KISEKI_RAFT_FSYNC_WINDOW_US` +
  `KISEKI_RAFT_FSYNC_BATCH` (#151 / W6)

## Pass 1 — void: the knobs never reached the servers

Every arm reported `coalescer_log_hits=0`, including the ON arms.

| arm | op/s | p50 ms | p99 ms | coalescer |
|---|---:|---:|---:|---|
| off | 552.6 | 3.9 | 658.9 | off |
| w200-b16 | 743.5 | 3.1 | 536.3 | **off (intended ON)** |
| w1000-b32 | 673.1 | 4.0 | 544.3 | **off (intended ON)** |
| w5000-b64 | 404.7 | 3.5 | 728.0 | **off (intended ON)** |
| w20000-b128 | 496.4 | 3.3 | 778.6 | **off (intended ON)** |

**Root cause.** `harness.rs` spawns servers after `cmd.env_clear()` and
forwards only an explicit allowlist. Neither
`spawn_server`'s list nor `spawn_cluster_node`'s second loop
(`harness.rs:891`) contained the two W6 vars, so all five arms ran the
coalescer-OFF default. This is the same failure class the list's own
comment already records for `KISEKI_INTENT_FLUSH_INTERVAL_MS`
("finding C-5a").

Fixed by adding both vars to **both** lists. Note the fix is required in
two places: `--nodes N` uses `spawn_cluster_node`, not `spawn_server`.

**The guard was also broken.** `coalescer_log_hits` greps for the
`tracing::info!` line, but `RUST_LOG` defaults to `warn`
(`harness.rs:192`), so `hits=0` was not evidence either way. Pass 2
passes `KISEKI_PROFILE_RUST_LOG=info`.

## Pass 2 — knobs verified live, result still unresolvable

`coalescer_log_hits=3` (one per node) on every ON arm, `0` on off.

| arm | op/s | p50 ms | p99 ms | coalescer |
|---|---:|---:|---:|---|
| off | **252.9** | 3.3 | 932.8 | off ✓ |
| w200-b16 | 533.1 | 2.8 | 738.9 | ON ✓ |
| w1000-b32 | 801.9 | 2.7 | 479.4 | ON ✓ |
| w5000-b64 | **259.6** | 3.0 | 925.1 | ON ✓ |
| w20000-b128 | 982.7 | 2.7 | 170.2 | ON ✓ |

0 errors in all arms, both passes.

## The finding: a 2.19× noise floor on identical configuration

The `off` arm is byte-identical between passes, ~20 minutes apart:

```
pass 1  off → 552.6 op/s
pass 2  off → 252.9 op/s      2.19× with nothing changed
```

Within pass 2 the spread is 3.89× (252.9 → 982.7), but `w5000-b64`
(259.6) lands on top of `off` (259.6 vs 252.9) while two other ON arms
sit ~3× above it. **There is no ordering in this data.** Three of five
cells happen to look monotonic; the fourth refutes it.

Across every nominally-default local 3-node run this session: 252.9,
552.6, 697.8, 882.9, 970.8 op/s — **3.84× end to end**, though those
differ in duration and in other knobs. The 2.19× figure is the
defensible one because its two points are the same script, arm and
duration.

### What this invalidates

- **The 1.70× intent-cadence result (2026-12-14, same host) is within
  noise.** The knob *does* reach the servers — `harness.rs:891`
  forwards `KISEKI_INTENT_FLUSH_INTERVAL_MS`, so pass 1's defect does
  not apply — but 1.70× is smaller than the 2.19× error bar. ADR-049
  rev 6 was built on it and must be marked accordingly.
- Any local cluster claim below ~2.2×. Including whether the
  composition group-commit gate (`ddd0917c`) helps at all.

### What survives

- **Coalescer engagement** — binary, log-verified, not a throughput claim.
- **The device ladder** (`diskfloor.py`: 178 `fdatasync`/s, 8.93×
  concurrency scaling). One syscall in a tight loop, repeatable, and
  independent of the cluster harness.
- **The tail direction.** p99 932.8 → 170.2 at the widest window, and
  pass 1 showed the same sign. Consistent with GCP's measured −14 %
  p99 tail-only at (500 µs, 32).

## Already answered on real hardware

This experiment was run on GCP on 2026-06-01 and **rejected**:
`specs/performance/2026-06-01-gcp-w6-rejected.md`, 6 ×
`c3-standard-22-lssd`, EC-4+2, boot-verified ON for every shard:

| | OFF | ON | Δ |
|---|---:|---:|---|
| throughput | 725 op/s | 725 op/s | **0 %** |
| p99 | 108 ms | 93 ms | −14 % (tail only) |
| 3-client aggregate | 2 710 op/s | 2 741 op/s | +1 % (noise) |
| sched-switches | — | — | −41 % |

Reason: the fsync wait sits in a `try_join!` fan **parallel** to
`chunks.write_chunk` and the AppendEntries RTT — shortening one branch
does nothing while the others are the same length. The measured
binders are `intent_fan_inner` ≡ `pif.total` **12.0 ms** and
`composition_record` **13.5 ms**
(`specs/escalations/2026-08-27-write-path-to-half-read.md` §4).

**So the Raft log fsync is not the dominant serial term.** Any document
claiming otherwise — including
`docs/architecture/write-durability-stack.md` as first written — is
wrong on that point.

## Addendum — probe 4: the one thing this host DID settle

The same host that cannot resolve a 2.19× cluster effect resolves a
store-level question cleanly, because a tight loop has no harness in it.

Added `fsync_isolation.rs::measure_shared_database_amortisation_under_concurrent_writers`
— probe 1's two layouts (N separate `Database`s vs 1 shared) driven by
N writer **threads** instead of one writer loop. Probes 1-3 are
single-threaded, so the journal mutex is never contended; that blind
spot is what sent W5's layout recommendation the wrong way.

| N stores | sequential A/B | concurrent A/B |
|---:|---:|---:|
| 1 | 0.76× | 1.04× |
| 2 | 2.07× | **0.54×** |
| 4 | 4.16× | **0.32×** |
| 8 | **7.88×** | **0.20×** |

At N=8: sequential A 39.50 ms vs B 5.01 ms (sharing 7.9× cheaper);
concurrent A 8.75 ms vs B 42.93 ms (sharing **4.9× dearer**).
Concurrent layout A is near-flat (5.69 → 8.75 ms, 1.54× for 8× the
writers); concurrent layout B is linear in N (5.47 → 42.93 ms, 7.85×) —
the signature of a serialising mutex.

**Both W5 and #226 lever 3 are right about different regimes**, and
production is the loaded one. Confirms by measurement what
`specs/performance/roadmap-2026-06.md` §W5 had concluded by reasoning, and
quantifies the `composition_record` 13.5 ms binder's mechanism.

Caveat: `one durable append` read 16.122 ms in this run against
5.616 ms in the probe-1 run — 2.9× absolute variance even with
`min_of(3)`. **The ratios and scaling shapes are the result; the
absolute milliseconds are not.**

Also note probe 1 now FAILS its own 4.0× bound on this host (2.85× at
N=8) — recorded, not fixed; the bound was calibrated elsewhere and the
test is already `#[ignore]`d as an instrument rather than a gate.

## Method note

Two guards earned their place and one did not. Checking
`coalescer_log_hits` is what exposed pass 1, and re-running the `off`
arm is what exposed pass 2 — a sweep without a repeated control arm
would have reported a 3.89× "effect". The guard that failed was
trusting a log line without checking the log level.

**For future local sweeps: repeat one arm, verify the knob arrived in
the child process, and treat anything under ~2.2× as unmeasured.**
