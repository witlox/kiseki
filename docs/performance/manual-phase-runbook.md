# Manual-phase perf-run runbook

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../architecture/overview.md) pages;
> where this page disagrees with them, they win.

For when you don't trust `perf-suite.sh` to halt cleanly and want to
capture diagnostics if any phase wedges. Mirrors the suite script
phase-for-phase but runs each block on its own so a single wedge
doesn't poison the downstream measurements.

> ## ⚠ Written 2026-05-16 for the `compact` profile; three framings are stale
>
> Re-checked 2026-12-13. The *procedure* still holds — phase-at-a-time,
> capture-before-unstick — and `infra/gcp/benchmarks/perf-suite.sh`,
> `perf-common.sh` and `phases/` all still exist. What is stale:
>
> 1. **"F-1 risk phase" throughout is a 2026-05-15 label.** The hydrator
>    *wedge* was fixed (PR #146/#147 era) and the `default` profile has
>    since run the full matrix repeatedly. Keep the pre/post hydrator
>    snapshots in Phase 4 — they are cheap and still diagnostic — but do
>    not skip phases 4b / 9 / 9b on the assumption that F-1 is live.
>    The surviving hydrator-adjacent failure is **#261** (GET
>    availability collapses during deep hydration backlog), which is an
>    *error-rate* symptom on reads, not a write wedge.
> 2. **"returns a leader + 3 shards"** (pre-flight) is the 3-node
>    `compact` shape. Runs from 2026-05-27 onward used 6-node `default`
>    with 6 shards, and the 2026-06-11 run used **18 shards**. Assert the
>    shard count you provisioned, not 3.
> 3. **Phase 6's S3 PUT latency loop (1 KB × 100 serial curl)** is a
>    latency probe only. It cannot produce a throughput number and must
>    not be quoted as one; it also does not exercise the per-op quorum
>    tax that binds the current write path.
>
> Phase 11 below adds the snapshot of the `pif.*` and `*_fan_inner`
> histograms — the write-path binder's only attribution surface.
>
> **Re-checked 2026-12-15 — further corrections applied in place:**
> VM names are `kiseki-ctrl` and `kiseki-storage-N`
> (`infra/gcp/perf-cluster.tf:262,446`), not `bench-ctrl` / `storage-1`;
> `.gcp-build/` is gitignored and not part of the repository; the
> personal staging bucket is replaced by `<your-bucket>`; the intent-fan
> batch-cap default is 64, not 16; and there is one nested write-path
> binder, not two.

## Why

The 2026-05-15 evening GCP run wedged at Phase 4 (+205 s). The suite
script's trap-on-EXIT preserved phase-0 through phase-3 results, but
phases 4b–10 never ran and the in-flight phase-4 state was lost.
Running phases standalone makes that recovery shape explicit and adds
per-phase log capture.

## Pre-flight checklist (do all three before any phase)

- **Binaries are current**: the tarballs in `gs://<your-bucket>/` match
  the commit you're testing. The build below assumes a
  `.gcp-build/build.sh` run inside rockylinux:9. **`.gcp-build/` is
  gitignored (`.gitignore:76`) — that script is not in the repository**;
  it exists only in a maintainer's working tree, so supply your own
  rocky9 build script producing `kiseki-{server,client}-x86_64.tar.gz`.
  If the build host can't reach `objects.githubusercontent.com`
  (sandbox/firewall), bind-mount a host-provided protoc at
  `/usr/local/bin/protoc:ro` (the maintainer's script honoured a
  pre-staged protoc; yours must do the same for this to help):

      docker run --rm \
        -v $(pwd):/src \
        -v $(pwd)/.gcp-build/cache-target:/src/target \
        -v $(pwd)/.gcp-build/cache-cargo:/root/.cargo \
        -v $(pwd)/.gcp-build/dist:/out \
        -v $(which protoc):/usr/local/bin/protoc:ro \
        -w /src rockylinux:9 \
        bash /src/.gcp-build/build.sh

  Upload with `gcloud storage cp .gcp-build/dist/kiseki-{server,client}-x86_64.tar.gz gs://<your-bucket>/`
  and point `binary_url_base` in `infra/gcp/perf.auto.tfvars` at it.
- **Benchmark scripts are staged**: `bash infra/gcp/scripts/stage-benchmarks.sh`
  packages `infra/gcp/benchmarks/` into a tarball and uploads it
  alongside the binaries. `setup-bench-ctrl.sh` fetches it on boot
  and lands `bench`, `perf-common.sh`, `phases/`, etc. at
  `/opt/kiseki-bench/` (#54). Without this, the controller VM boots with
  an empty results dir and the operator has to ssh-tee scripts up.
- **Local wire smoke passes**: `docker compose -f docker-compose.3node.yml up -d --wait`
  followed by a kernel `mount -t nfs4 -o vers=4.2 kiseki-node1:/ /mnt/test`
  from the `kiseki-pnfs-client:test` image. If mount fails, the wire
  fixes broke the kernel path — stop, don't apply terraform.
- **Cluster is up + healthy**: `terraform -chdir=infra/gcp apply` ;
  `gcloud compute ssh kiseki-ctrl -- 'curl -sf http://<storage-1-ip>:9090/cluster/info'`
  returns a leader and the shard count you provisioned (3 on the old
  `compact` runs; 18 on the 2026-06-11 `default` run).

## Running one phase at a time

SSH to `kiseki-ctrl` (the bench controller VM), then `cd` into the
benchmarks dir and source the shared helpers:

```bash
gcloud compute ssh kiseki-ctrl --zone=<your-zone>
cd /opt/kiseki-bench
source ./perf-common.sh   # sets ALL_STORAGE, CLIENT_ARRAY, RESULTS (perf-common.sh:39-41,82)
discover_leader           # sets LEADER_S3, LEADER_ID, LEADER_HOST (perf-common.sh:262-286)
echo "leader=$LEADER_HOST"
mkdir -p $RESULTS
```

After each phase block below, inspect its result file before continuing:

```bash
tail -20 "$RESULTS/<phase>.txt"
```

If a phase hangs for >5 min beyond its expected duration, **kill it
and capture diagnostics** (see "When something wedges" below)
before deciding whether to continue.

### Phase 0 — health + leader (free; do first)

```bash
source ./perf-common.sh && discover_leader
echo "Leader: node $LEADER_ID → S3=$LEADER_S3 NFS=$LEADER_HOST:2049"
```

Expected duration: < 5 s. If discover_leader fails, the cluster's
not actually healthy — terraform / boot script problem, not a kiseki
problem.

### Phase 1 — cluster state snapshot

```bash
for ip in $ALL_STORAGE; do
  curl -sf "http://$ip:9090/cluster/info" | tee -a "$RESULTS/cluster-state.txt"
done
```

Expected: every node reports the same leader_id and the same shard set
(the count you provisioned — not necessarily 3).
Drift means a follower hasn't fully joined.

### Phase 3 — inter-node TCP bandwidth (iperf3 baseline)

```bash
# (Phase 2 is informational, no measurement.)
LEADER_IP=$(echo "$ALL_STORAGE" | tr ' ' '\n' | sed -n "${LEADER_ID}p")
for cip in "${CLIENT_ARRAY[@]}"; do
  node_ssh "$cip" "iperf3 -c $LEADER_IP -t 30 -P 4 -J" \
    | python3 -c 'import sys,json; d=json.load(sys.stdin); bps=d["end"]["sum_received"]["bits_per_second"]/1e9; print(f"  client→leader: {bps:.1f} Gbps")' \
    | tee -a "$RESULTS/bandwidth.txt"
done
```

Expected: ~45 Gbps on Tier_1 (`compact`, measured 46.3 Gbps on
2026-05-15). The `default` profile is below the Tier_1 floor; its
per-node figure is unmeasured — `targets.md` uses ~21 Gbps and
`perf-cluster.tf` comments ~23 Gbps — so record what you get rather than
comparing to a fixed number. **If iperf3 is below
expected, stop — kiseki throughput will be wire-bound and no other
phase is interpretable.**

### Phase 4 — NFSv4 write (this is the F-1 risk phase)

The 2026-05-15 wedge happened here. Before running, take a baseline
hydrator-backlog snapshot from the leader:

```bash
curl -sf "http://$LEADER_HOST:9090/metrics" | \
  grep -E 'hydrator|composition_pending|raft_lag' > "$RESULTS/phase4-pre.txt"
```

Then run the parallel write. **Cap fio with `--runtime` and
`--time_based` so a single client's slow disk doesn't extend the phase
indefinitely.** Stock perf-suite uses an open-ended `--size`; that's
what let the 2026-05-15 wedge hide.

```bash
PIDS=""
for idx in 0 1 2; do
  CIP="${CLIENT_ARRAY[$idx]}"
  ( node_ssh "$CIP" "
    mkdir -p /mnt/kiseki-nfs-leader && umount /mnt/kiseki-nfs-leader 2>/dev/null
    mount -t nfs4 -o vers=4.2,rsize=1048576,wsize=1048576 $LEADER_HOST:/ /mnt/kiseki-nfs-leader
    fio --name=nfs-w --directory=/mnt/kiseki-nfs-leader --rw=write --bs=1m \
      --size=8G --numjobs=4 --direct=1 --runtime=120 --time_based \
      --group_reporting --output-format=json 2>/dev/null \
      | python3 -c 'import sys,json; d=json.load(sys.stdin); print(d[\"jobs\"][0][\"write\"][\"bw\"]/1024, \"MB/s\")'
    umount /mnt/kiseki-nfs-leader
  " | tee -a "$RESULTS/nfs-write.txt" ) &
  PIDS="$PIDS $!"
done
for pid in $PIDS; do wait $pid; done
```

After it returns, snapshot hydrator state again:

```bash
curl -sf "http://$LEADER_HOST:9090/metrics" | \
  grep -E 'hydrator|composition_pending|raft_lag' > "$RESULTS/phase4-post.txt"
diff "$RESULTS/phase4-pre.txt" "$RESULTS/phase4-post.txt"
```

If the post snapshot shows hydrator backlog (pending compositions ↑,
apply_duration p99 ↑ past 1 s), **F-1 reproduced** — file finding,
skip downstream phases that drive sustained writes (4b, 9, 9b).
FUSE / S3 latency phases (5, 6, 8) are still safe to run; they're
not write-saturating.

### Phase 4b — pNFS write+read

Skip if Phase 4 surfaced F-1. Otherwise mirror Phase 4 with
`vers=4.1` and verify LAYOUTGET via mountstats:

```bash
# (same fan-out shape as Phase 4, with vers=4.1)
# After write+read, check kernel saw a layout:
node_ssh "${CLIENT_ARRAY[0]}" 'grep -A5 "/mnt/kiseki-pnfs" /proc/self/mountstats | grep -i layout || echo "NO LAYOUT"' \
  | tee -a "$RESULTS/pnfs-layout.txt"
```

If "NO LAYOUT", pNFS fell back to MDS — record that and continue.

### Phase 5 — FUSE single-client (write/read/random/metadata)

Single-client, ~5 min wall clock. F-1 risk minimal (single writer).
Lift from perf-suite.sh lines 168–228 (section `# 5.`).

### Phase 6 — S3 PUT latency (1 KB × 100)

```bash
for i in $(seq 1 100); do
  curl -sS -w '%{time_total}\n' -o /dev/null -X PUT \
    -H "Content-Length: 1024" --data-binary "$(head -c 1024 /dev/urandom | base64)" \
    "http://$LEADER_S3/latency-test/obj-$i"
done | python3 -c 'import sys; lats=sorted(float(l)*1000 for l in sys.stdin if l.strip()); print(f"p50={lats[len(lats)//2]:.1f}ms p99={lats[int(len(lats)*0.99)]:.1f}ms")' \
  | tee -a "$RESULTS/s3-latency.txt"
```

### Phase 7 — S3 sequential write (single client, sweep object size)

Single-client. Lift from perf-suite.sh lines 254–278 (section `# 7.`).

### Phase 8 — S3 read throughput

Reads back the objects Phase 7 wrote. Lift from perf-suite.sh
lines 280–298 (section `# 8.`).

### Phase 9 — S3 parallel write (single namespace fan-out)

Same F-1 risk shape as Phase 4. If Phase 4 surfaced F-1, **skip**
Phase 9 — we already know the answer.

### Phase 9b — S3 parallel write (per-client namespace)

Same F-1 risk. Skip if Phase 9 wedged.

### Phase 10 — Prometheus metrics snapshot

Always safe to run. Captures end-state hydrator + raft + chunk-store
counters for the postmortem.

### Phase 11 — per-fan + `pif.*` decomposition (add this; it is the current binder's only attribution surface)

The write path's binder on the last measured GCP binary (2026-06-10) is
the intent fan, `intent_fan_inner` (12.0 ms), nested inside the 13.5 ms
`composition_record` span — one binder, not two
([`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1).
Nothing in phases 0–10 reads it.

**Build requirement**: the `pif.*` sub-spans are behind the
`hot-path-trace` cargo feature, **off by default**
(`crates/kiseki-tracing/src/hot_path.rs:11-19`). A stock release binary
emits nothing on `kiseki_hotpath_step_duration_seconds`. Build the
server with `--features hot-path-trace`, or this phase returns empty.

```bash
for ip in $ALL_STORAGE; do
  curl -sf "http://$ip:9090/metrics" | grep -E \
    'kiseki_gateway_put_phase_duration|kiseki_hotpath_step_duration_seconds|kiseki_intent_put_batch_size' \
    > "$RESULTS/fan-decomp-$ip.txt"
done
```

Read in this order:

- `kiseki_gateway_put_phase_duration_seconds{phase=chunk_fan_inner|intent_fan_inner|parallel_fan_wall}`
  — the real per-branch latencies. **Do not rank branches with
  `phase=chunk_write|raft_commit|composition_record`**: `chunk_write`
  and `raft_commit` are observed with the `try_join!` wall value itself
  (`crates/kiseki-gateway/src/mem_gateway.rs:3553-3554`), and
  `composition_record` is the outer function-level span that *encloses*
  the fan (started `:3129`, observed `:3748`), so it reads the fan plus
  ~1.5 ms of composition work.
- `kiseki_hotpath_step_duration_seconds{step="pif.*"}` — splits
  `intent_fan_inner` into `enqueue_wait` / `flush_total` /
  `local_put` / `leader_first_hop` / `topup` / `rescue_fan`. This is
  the measurement the 2026-08-27 escalation names as the next pass.

The paired A/B to run in the same session:
`KISEKI_INTENT_FAN_BATCH_MAX=128` vs the default — prepared on
2026-06-10 against the then-default 16 and never run. **The default has
been 64 since `88d9d53f` (2026-06-11)**, and the cap only short-circuits
the 500 µs flush timer: `run_flush_cycle` takes all pending intents, so
the cap does not bound batch size
(`crates/kiseki-log/src/intent_fan_coalescer.rs:586-605`). Capture
`kiseki_intent_put_batch_size` alongside so the A/B can be read.

**Do not sum the `pif.*` children naively.** `pif.total` and
`pif.enqueue_wait` are observed per *intent*; `pif.flush_total`,
`pif.local_put` and `pif.topup` per *batch* — normalise by the observed
`kiseki_intent_put_batch_size`, not by a fixed 1/cap. `pif.flush_total` also has an unspanned region (wire
conversion, batch encode, peer/leader resolution) that exists only when
`min_acks > 1`, and `pif.leader_first_hop` is not yet confirmed to emit
on a real multi-node shard. See the 2026-12-13 amendment to
`specs/escalations/2026-08-27-write-path-to-half-read.md` before
interpreting anything this phase captures.

## When something wedges

If a phase exceeds its expected duration by 2×, kill it and capture
diagnostics BEFORE moving on:

```bash
# 1. Identify the hung fio / kiseki process
for cip in "${CLIENT_ARRAY[@]}"; do
  node_ssh "$cip" "pgrep -fa 'fio|kiseki' | head -5"
done

# 2. Capture leader stack trace (gdb attached → log) — last resort
gcloud compute ssh kiseki-storage-1 --zone=<your-zone> -- \
  'sudo gdb -batch -ex "thread apply all bt" -p $(pidof kiseki-server)' \
  > "$RESULTS/leader-stacks.txt"

# 3. Capture metrics snapshot (often reveals the queue)
curl -sf "http://$LEADER_HOST:9090/metrics" > "$RESULTS/wedge-metrics.txt"

# 4. Capture per-node syslog (in case OOM-killer fired)
for ip in $ALL_STORAGE; do
  node_ssh "$ip" 'sudo dmesg -T | tail -50' > "$RESULTS/syslog-$ip.txt"
done

# 5. THEN unstuck the cluster (umount stale NFS, kill fio, etc.)
for cip in "${CLIENT_ARRAY[@]}"; do
  node_ssh "$cip" 'umount -f /mnt/kiseki-* 2>/dev/null; pkill -9 fio'
done
```

Upload the wedge artifacts to the results bucket and file an issue
with the metrics snapshot + stack trace before re-running.

## Teardown

```bash
gcloud storage cp -r $RESULTS gs://$KISEKI_PERF_BUCKET/manual-$(date +%Y%m%d-%H%M)/
terraform -chdir=infra/gcp destroy -auto-approve
```
