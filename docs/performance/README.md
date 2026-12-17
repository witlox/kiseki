# Performance

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

Where the numbers stand, what bounds them, and how to reproduce them.
The time-series record of every run is
[`specs/performance/`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md);
those files are dated snapshots, this page moves with `main`.

## Pages in this section

Read in this order.

| Page | What it is | Kind |
|---|---|---|
| [Theoretical ceiling](theoretical-ceiling.md) | Big-O cost model of the write and read paths, and the ceiling each GCP profile allows. Names the binding resource per regime and the costs the theorem does not require. | analysis, 2026-12-17 |
| [Current measurements](#current-measurements) (below) | Last measured numbers, and why they are not HEAD. | measured |
| [Targets](targets.md) | What "good" is on a given hardware shape. | derived |
| [Capacity planning](capacity-planning.md) | Metadata and small-tier sizing budget. | derived |
| [Roadmap](roadmap.md) | Gap analysis and the write/read work ledger. Read its banner; the body is history. | plan + history |
| [Competitive targets](competitive-targets.md) | Back-of-envelope comparison with Lustre, Ceph, VAST and others on the same GCP hardware. | derived |
| [Optimization backlog](optimization-backlog.md) | Parked micro-optimisations from the 2026-05-05 in-process spike. | parked |
| [Manual perf-phase runbook](manual-phase-runbook.md) | Running the GCP suite one phase at a time. | procedure |
| [`perf-gate-baseline.toml`](https://github.com/witlox/kiseki/blob/main/docs/performance/perf-gate-baseline.toml) | Baseline read by `scripts/perf-gate.sh`. | config |

Operators tuning for throughput should also read
[`docs/operations/durability.md`](../operations/durability.md): the
group-commit flags trade durability for throughput, and its matrix gives
the loss window under each failure mode.

## The ceiling, in one paragraph

From [theoretical-ceiling.md](theoretical-ceiling.md) (arithmetic, not a
run): small-object writes are bound by the per-shard committer round
today and, because every node votes in every shard (RF = N), every other
small-object bound is flat in node count. Large-object writes on the GCP
profiles are **bound by Local SSD write bandwidth, not the NIC**: ~2–3.3
GB/s on `transport`, ~3–6 GB/s on `default` (derived from Google's
generic Local SSD table). A single stream is capped near ~1.2 GB/s (on
assumed per-core crypto rates)
because no stage processes two chunks of one object at once.

## Current measurements

> Re-checked 2026-12-15. The newest *GCP* run in
> [`specs/performance/`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md) is
> **2026-06-10**; the newest records of any kind are local probes and an
> envelope analysis dated 2026-12-13/14 (see History below).
> Last measured state on GCP, `default` profile (6 × `c3-standard-22-lssd`
> + 3 × `c3-standard-22`, europe-west1-b). **These are the last measured
> binaries, not HEAD:** at least 14 commits have touched the write-path
> crates since `896433a`
> (`git rev-list --count 896433a..HEAD -- crates/kiseki-{log,gateway,composition,raft}/src`,
> 2026-12-15), and GH #256 records a ±20 % GCP day-to-day factor.
>
> | Op | Measured | Run |
> |---|---:|---|
> | native PUT 4 KiB (conn1 × 3) | **22 275 op/s** · p99 132 ms | 2026-06-10, main `41b23b5` |
> | native GET (get-heavy conc16 × 3) | **296 808 op/s** · p99 ~240 µs | 2026-06-10, main `41b23b5` |
> | native PUT reference cell, post-#256 fix | 23 666 op/s · p99 142 ms (60 s sustained 22 487) | 2026-06-11, main `896433a`, 18 shards — GH #256 comment, **no dated snapshot in `specs/performance/`** |
> | 4 KB write IOPS, fresh / at 3.8 M objects | 27.9 k / 15.1 k op/s | 2026-06-11, main `896433a` — **source not located** in `specs/performance/` or GH #256; quote with that caveat |
> | 4 KB read IOPS, settled | 275 k op/s (275 261, 0 errors) | 2026-06-11, main `896433a` — GH #256 comment |
>
> **Bulk bandwidth (S3 / NFS / pNFS / FUSE) has not been re-measured
> since May 2026** — the newest bulk cell is NFSv4.2 write **11.7 MiB/s**
> on 2026-05-29 ([`2026-05-29-gcp-137-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-29-gcp-137-matrix.md)),
> 6-node bulk aggregate has never been measured; the largest aggregate in
> the record is 1.71 GB/s on 3 nodes (envelope matrix §3).
>
> **Write-path binder (2026-06-10 binary `41b23b5`):** one, not two. The
> intent fan (`intent_fan_inner` ≡ `pif.total`, **12.0 ms**) is nested
> *inside* `composition_record` (**13.5 ms** outer span), so
> composition-specific work is ~1.5 ms and `12.0 + 13.5` double-counts the
> fan — see
> [`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1,
> which retracts the "two binders" reading in
> [`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md) §4.
> That binary also predates P4 (`3e02fec`) and the pipelined committer.
>
> **Scaling, as shipped:** every node is a voter in every shard (RF = N,
> `crates/kiseki-log/src/raft_shard_store.rs:1062`), so aggregate write
> throughput is modelled as constant in node count — see
> [`specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md).
> Whether RF = N is deliberate is an open architect question.

> ### The newest run predates a default-on fix to the biggest write-path arm
>
> **Measured 2026-12-13.** The newest *GCP* run is **2026-06-10**. The
> pipelined committer drain landed **2026-06-11** — `1c8ae68` (#230),
> `96fb901`, `5317a36` (#253) — and `DEFAULT_PIPELINE_DEPTH = 2`
> (`committer_pipeline.rs:99`), so it is **ON in every build since**.
> `KISEKI_COMMITTER_PIPELINE_DEPTH=0` opts back into the legacy serial drain.
>
> So the write-path binder measured on 2026-06-10 — the intent fan,
> **12.0 ms**, nested inside the 13.5 ms `composition_record` span (one
> binder, not two; see the banner above) — is pre-fix by one day.
>
> **A local 3-node probe has since measured the fix**
> ([`2026-12-13`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-13-local-3node-committer-probe.md)):
> pipelining is worth **+42 % at depth 2** on the full drain path
> (30.7k → 43.7k intents/s/shard), which is what the default takes. The
> probe's further +73 % at depth 3 is **an artifact of its pre-built
> saturating backlog** — corrected in the same record (§"Correction"):
> depth 3 measured flat on the production-drain A/B, which is why the
> default is 2. That is a loopback number on three co-located nodes, so
> it bounds the non-networked floor only — it does not give a post-fix
> `pif.total`.
>
> **Why that specifically matters for the intent fan.** The `pif.*`
> decomposition exports and partitions cleanly (verified 2026-12-13,
> `crates/kiseki-log/tests/hot_path_pif_spans.rs`: `pif.total` ≈
> `enqueue_wait` + `flush_total`, 95.7 %), and `enqueue_wait` dominated at
> ~80 %. `enqueue_wait` is time waiting for the flusher to take the batch —
> i.e. queue wait behind the committer drain, whose round the 2026-06-10 GCP
> run measured at **449 ms** per ~608-intent batch, serial. Pipelining is
> precisely the fix for that wait (June 2026 local measurement: +33 % at
> depth 2 on raw rounds, +47 % on the drain path; 2026-12-13: +42 % on the
> drain path), and the header of `committer_pipeline.rs` argues the GCP
> lift is strictly larger because those rounds are latency-dominated
> rather than CPU-bound.
>
> **This cannot be closed locally.** ~424 ms of the 449 ms round is
> **unexplained**: the record has ruled out CPU, memory, fsync physics,
> shard fan-out and the protocol chain
> ([RF = N escalation](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md)
> §5 and its 2026-12-13 update). The same 608-intent round costs 4.29 ms
> on 3-node loopback release, ~105× less. Only a GCP run (`infra/gcp`,
> `default` profile) settles it. Until then treat every write-path binder
> here as **pre-fix and unverified**, not as current state.

## History

The chronological record lives in
[`specs/performance/INDEX.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md).

> Until 2026-12-17 this page also carried the May 2026 snapshot tables
> (2026-05-15 morning and evening, 2026-05-27, 2026-05-28), their
> closed-issue lists (#36–#39, all closed 2026-05-15), a post-#116
> correction note and a superseded W1 "batched commit" summary. Each table is in the dated snapshot linked
> below; the removed text is in git history.

Latest few, as of 2026-12-15:

| Date | Snapshot | One-liner |
|---|---|---|
| 2026-12-14 | [Write envelope matrix + binder correction](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) | Envelope math, not a run. The "two binders" are **one, nested**: `composition_record` (13.5 ms) encloses the 12.0 ms fan; composition-specific work ~1.5 ms. 6-node bulk aggregate never measured. |
| 2026-12-14 | [Local 3-node W6 sweep, void twice](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-local-3node-raft-fsync-void.md) | No perf conclusion: a byte-identical control arm swung 2.19×. One consumer QLC SSD under three nodes — local write numbers do not characterise kiseki. |
| 2026-12-13 | [Local 3-node committer-round probe](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-13-local-3node-committer-probe.md) | Probe, no protocol op/s. Pipelined drain +42 % at depth 2 (the default); ~0.28 cores busy, ~72 % off-CPU under load. |
| 2026-06-10 | [GCP P1/P2/P3 validation (#224)](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-10-gcp-p123-validation.md) | **Last GCP reference run.** PUT ceiling 22.3 k op/s (cold ≡ warm, decay gone, p99 357→132 ms), GET 296.8 k. Ack wall is the intent fan, `pif.total` 12.0 ms, nested inside the 13.5 ms `composition_record` span (the snapshot's "12.0 + 13.5" reading is retracted by the 2026-12-14 matrix). |
| 2026-06-10 | [GCP group-commit saturation sweep](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-10-gcp-group-commit-sweep.md) | First honest saturation matrix (dedup-proof bench): 12.7 k warm / 14.5 k cold @ conc64/conn1. conn=4/8 pools LOSE ~40 % vs one multiplexed conn. Surfaced #220. |
| 2026-06-04 | [GCP slice-4 realistic mount shape](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-04-gcp-slice4-realistic.md) | conn=1 sustains 61 % of conn=16 PUT (was 31 %). The idealised "35× short" framing was misleading — PUT was at the physics-derived ceiling for a synchronous-commit architecture. |
| 2026-06-02 | [GCP W12 intent-fan coalescing](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-02-gcp-w12-intent-fan-coalescing.md) | +9 % PUT against a predicted 2–3×. |
| 2026-06-01 | [GCP W6 rejected](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-06-01-gcp-w6-rejected.md) | Log fsync coalescing measured and REJECTED: floor 8.1 → 8.2 ms. The fsync wait is parallel to the chunk fan and the AE RTT. |
| 2026-05-29 | [GCP post-#137 matrix](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-29-gcp-137-matrix.md) | #137 chunk-store write parallelism VALIDATED: native put-heavy 6.3× (253 → 1 595 op/s), mixed 7.0×. |
| 2026-05-28 | [GCP full protocol matrix (#116)](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-28-gcp-matrix.md) | native get-heavy 22,668 op/s; surfaced #127 (POSIX read-by-name, closed 2026-05-28) and #128 (NFSv3 mount — **OPEN** per `gh issue view`, 2026-12-13). |
| 2026-05-27 | [GCP capacity management (#116)](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-27-gcp-capacity.md) | #115 full NVMe wired as chunk device; writes commit-bound (253 op/s); FUSE mount hang (later fixed, #124). |
| 2026-05-15 evening | [GCP compact PARTIAL](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-15-gcp-compact-evening-partial.md) | Phase 4 wedged on hydrator backlog; NFS/FUSE/pNFS not measured. F-1/F-2 to file. |
| 2026-05-15 morning | [GCP compact](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-15-gcp-compact.md) | First post-libfuse-swap GCP run; 3 product bugs surfaced (#36/#37/#38). |
| 2026-05-09 | [libfuse-swap](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-09-libfuse-swap.md) | FUSE GET +25% on multi-thread libfuse session loop. NFSv4.1 read 0.5 → 923 MB/s. |
| 2026-05-07 | [post-pNFS-pool](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-07-post-pnfs-pool.md) | pNFS GET 17 k → 80 k op/s (round-robin DS pool). |
| 2026-05-07 | [local matrix](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-07-local-matrix.md) | FUSE leapfrogs every protocol (52 k PUT / 115 k GET); NFS PUT degradation surfaced. |
| 2026-05-05 | [ADR-042 native local](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-05-adr042-native-local.md) | First end-to-end native-binding measurement. A-NG11 gate at 15 % — Phase 9 perf slice pending. |
| 2026-05-03 | [GCP transport](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-03-gcp-transport.md) | First multi-node GCP run. Surfaced fabric write quorum-loss bug (fixed in `f362060`). |
| 2026-05-03 | [local baseline](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-05-03-local-baseline.md) | Post-fix May matrix; the "May 2026 baseline" later snapshots delta against. |

## How to run the matrix

### Local single-node (kiseki-profile)

```bash
# Build server with profiling features
cargo build --release -p kiseki-server --features pprof
CARGO_TARGET_DIR=target-dhat cargo build --release \
  -p kiseki-server --features dhat

# Build the driver
cargo build --release -p kiseki-profile

# Full 5×3 matrix (CPU + heap, ~30 min)
bash crates/kiseki-profile/run-all.sh

# Resume only missing combinations (idempotent)
bash crates/kiseki-profile/resume.sh
```

Before running, note three things about these scripts (checked 2026-12-15):

- **This is a profiling matrix, not a performance matrix.** `run-all.sh`
  drives the pprof- and dhat-enabled servers; the 2026-12-14 escalation
  measured the attached pprof guard as a ~5× throughput confound
  ([`2026-12-14-raft-flush-interval-is-inert-in-multi-node.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-14-raft-flush-interval-is-inert-in-multi-node.md)
  §7 item 2). Treat any op/s it prints as a profiling number.
- **Binary paths default to one maintainer's checkout** (`run-all.sh:24-26`,
  `resume.sh:17-19`). Set `PROFILE_BIN`, `SERVER_PPROF_BIN` and
  `SERVER_DHAT_BIN` to your own build outputs.
- **Server data dirs default to a tempdir**, usually tmpfs, where fsync is
  close to free (`run-all.sh:9-14`). Export `KISEKI_PROFILE_DATA_ROOT` on a
  real disk for anything durability-related.

### Multi-node on GCP

Set your GCP project ID once:

```bash
export KISEKI_GCP_PROJECT=<your-gcp-project>
```

Put the rest in `infra/gcp/perf.auto.tfvars` (gitignored — never commit it):

```hcl
project_id  = "<your-gcp-project>"
region      = "europe-west1"     # required for transport (c3-standard-88-lssd unavailable in west6)
zone        = "europe-west1-b"
profile     = "default"          # or "compact", "transport", "gpu"
                                 # ("default" is the terraform default and the
                                 #  profile every run from 2026-05-27 onward used)
release_tag = "v2026.43.759"     # pulls tarballs from GitHub releases
                                 # (the 2026-05-15 release — pin the commit
                                 #  you are actually testing, not this tag)
```

Then:

```bash
cd infra/gcp
terraform init
terraform apply -auto-approve

# Drive each phase manually rather than running the full suite at
# once — that way you stop at the first error instead of carrying
# on for several minutes through 500-class failures.
gcloud compute ssh kiseki-ctrl --zone=<your-zone>
# on ctrl: source /etc/kiseki-bench.env, then run individual sections
```

> **`.gcp-build/` is gitignored** (`.gitignore:76`). The `ssh-helper.sh`
> and `build.sh` scripts this page used to reference live only in one
> maintainer's working tree and carry that maintainer's project and key
> settings; they are not part of the repository. The VM names above come
> from `infra/gcp/perf-cluster.tf` (`kiseki-ctrl`, `kiseki-storage-N`,
> `kiseki-client-N`).

Tear down when done — `c3-standard-44-lssd` is ~€10/hr; `c3-standard-88-lssd` is ~€22-30/hr:

```bash
terraform destroy -auto-approve
```

**Testing unreleased binaries**: build in a rocky9 container, push to your own
GCS staging bucket, and override `binary_url_base` in your tfvars to point at
it. The boot scripts append `/kiseki-{server,client}-<arch>.tar.gz` to whatever
URL you set. The build command below assumes a `.gcp-build/build.sh` that
**is not in the repository** (gitignored, see above); you need your own
rocky9 build script producing those tarballs.

```bash
docker run --rm \
  -v $PWD/../..:/src \
  -v $PWD/../../.gcp-build/cache-target:/src/target \
  -v $PWD/../../.gcp-build/cache-cargo:/root/.cargo \
  -v $PWD/../../.gcp-build/dist:/out \
  -w /src rockylinux:9 \
  bash /src/.gcp-build/build.sh

gcloud storage cp ../../.gcp-build/dist/kiseki-{server,client}-x86_64.tar.gz \
  gs://<your-staging-bucket>/
# then in perf.auto.tfvars:
#   binary_url_base = "https://storage.googleapis.com/<your-staging-bucket>"
```
