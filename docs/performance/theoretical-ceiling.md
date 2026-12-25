# Theoretical ceiling — an analytical cost model of the data path

> **Analysis, not a measurement.** Nothing on this page was built,
> benchmarked or run against a cluster. Every ceiling below is arithmetic
> over the code as it stood on `main` `3e1798a0` (2026-12-17), a handful of
> published hardware figures, and measurements already in
> [`specs/performance/`](https://github.com/witlox/kiseki/blob/main/specs/performance/INDEX.md).
> Code citations are to that commit; line numbers drift.
> What the system must guarantee is in `specs/theorem.md`; where this page
> disagrees with it, the spec wins.

**Labels.**

- **[R]** read in the repo at the cited `file:line` on `3e1798a0`.
- **[M]** a measured figure recorded in the repo; source and date named.
- **[P]** a published hardware figure, fetched 2026-12-17 from
  `docs.cloud.google.com/compute/docs/disks/local-ssd` and
  `.../disks/performance`. The Local SSD table is Google's **generic**
  NVMe table by disk count; it is not C3-specific.
- **[A]** an assumed typical figure. Not in the repo, not fetched.
- **DERIVED** arithmetic over the above. Not evidence.

The deliberate costs this model surfaces, and the two documentation errors
it found, are recorded in
[`specs/escalations/2026-12-17-throughput-ceiling-deliberate-costs.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-17-throughput-ceiling-deliberate-costs.md).

---

## 0. Parameters

| symbol | meaning | value | source |
|---|---|---|---|
| C | max plaintext per chunk | 64 MiB | [R] `kiseki-gateway/src/mem_gateway.rs:75` |
| T_in | inline threshold (payload rides the delta) | 16 KiB default; 64 KiB ceiling; 128 B floor | [R] `kiseki-chunk/src/pool.rs:124,129,135` |
| chunk strategy | chosen once from cluster size, for every pool | N=1: R1; N=2: R2 (2 acks); N=3..5: R3 (2 acks); N≥6: EC 4+2 (4 acks) | [R] `kiseki-chunk-cluster/src/defaults.rs:39-69`; wired `kiseki-server/src/runtime.rs:1978-1997` |
| RF | Raft voters per shard | N (every node votes in every shard) | [R] escalation `2026-12-13-cluster-idle-under-full-load-rf-n.md` (`raft_shard_store.rs:1062`) |
| m_i | intent `min_acks` | 2 (env `KISEKI_MIN_ACKS`) | [R] `kiseki-log/src/raft_shard_store.rs:37,215-219` |
| N_sh | shards per namespace | max(min(3N, 64), 3) | [R] `kiseki-control/src/shard_topology.rs` `ShardTopologyConfig::default` (multiplier 3, cap 64, floor 3) |
| B_c, τ_c | intent coalescer batch cap, flush timer | 64; 500 µs | [R] `kiseki-log/src/intent_fan_coalescer.rs:598-619` |
| τ_k | committer drain tick | 50 ms | [R] `raft_shard_store.rs:43` |
| B_r, d | intents per Raft round; pipeline depth | ≤ 1000; 2 | [R] `kiseki-log/src/intent_committer.rs:54`; `committer_pipeline.rs:99` |
| — | backlog limit; max ack park | 8000 per shard; 5 s | [R] `committer_pipeline.rs:306,327` |
| — | openraft | heartbeat 500 ms; `max_payload_entries` 300; snapshot every 4000 logs | [R] `kiseki-raft/src/config.rs:31-43` |
| τ_h | hydrator poll | 100 ms | [R] `kiseki-composition/src/hydrator_registry.rs:101-104` |
| — | chunk / small / intent store group commit | 100 ms each, off the ack path | [R] `docs/operations/durability.md`; `raft_shard_store.rs:196` |
| — | decrypt cache | 256 MiB, 30 s TTL, one `parking_lot::Mutex` | [R] `mem_gateway.rs:502,538,544` |
| — | async-ack surfaces | S3 and native only; NFS and FUSE ack synchronously | [R] `kiseki-gateway/src/ops.rs:64-65` |

---

## 1. Per-operation critical path

### 1.1 Crypto per chunk (every PUT)

`chunk_identity` (`mem_gateway.rs:1659-1689`) does, per piece:

1. `derive_chunk_id` — a **keyed BLAKE3 pass over the plaintext**
   (`kiseki-crypto/src/chunk_id.rs:126-134`). The server wires
   `DedupPolicy::TenantIsolated` (`runtime.rs:2399`). The FIPS profile
   uses HMAC-SHA256 instead.
2. `chunk_secret` — a **second keyed BLAKE3 pass over the same
   plaintext**, under the scope key (`kiseki-crypto/src/object_key.rs:161-168`).
3. `wrap_object_secret` — AES-GCM over 32 bytes, O(1).

Then the dedup probe `try_increment_if_exists` (`mem_gateway.rs:3190`),
and on a miss `seal_object` (`mem_gateway.rs:3204` →
`object_key.rs:306-328`): HKDF (O(1)) and **one AES-256-GCM pass**, which
begins with a full `plaintext.to_vec()` copy (`aead.rs:80`).

Per byte written: **2 hash passes + 1 AEAD pass + 1 memcpy**, single-
threaded, inline on the tokio worker. A dedup hit skips the seal, not
the two hashes.

### 1.2 PUT, async surface (S3 / native), multi-node

```
T_put ≈ T_client(S) + S·(2/β + 1/γ) + t_comp + T_chunkfan + T_intentfan
```

β, γ are single-core BLAKE3 and AES-GCM throughput. The intent goes out
once the chunks have their quorum (`I-L5`, ADR-047 R3-11). From 2026-06
to 2026-12-25 the two ran together, and the term was their maximum.

**Chunk fan.** Chunks of one object are written **one after another**:
`for env in envelopes_for_fan { chunks.write_chunk(env, …).await? }`
(`mem_gateway.rs:3787-3796`). Per chunk:

- **Replication** (`kiseki-chunk-cluster/src/lib.rs:817-907`): local write
  first (`:824-826`), then the whole envelope to **every entry of
  `self.peers`** (`:850-879`), one `envelope.clone()` each (`:852`),
  returning once `min_acks` have acked (`:884-892`). `self.peers` is every
  fabric peer the runtime built (`runtime.rs:1877-1963, 2039-2044`), i.e.
  all N−1 other nodes. So the ingress node transmits (N−1)·S per object,
  and N copies are stored, **not** `copies` (3). At N=4 and N=5 that is
  4 and 5 copies against a configured 3.
- **EC 4+2** (`lib.rs:296-453`): Reed-Solomon encode
  (`reed-solomon-erasure = "6"`, `Cargo.toml:218`, `simd-accel` not
  enabled), 6 fragments of C/4, one stays local if this node is in the
  placement; waits for max(`min_acks`, k) = 4 acks (`lib.rs:417`).
  Ingress transmits ≈ (6 − 6/N)·S/4, i.e. 1.25·S at N=6 (DERIVED).

**Intent fan** (`intent_fan_coalescer.rs`): wait up to τ_c or B_c, then
the local `submit_batch` (`:345`) **completes before** the leader-first
RPC (`:371-392`) and any top-up. One message per batch carries the batched
intents with their inline payloads.

```
T_intentfan ≈ W_c (≤ 500 µs) + t_localput + RTT + t_peerput
```

**fsyncs on the ack path: none** — chunk, intent and small stores
group-commit every 100 ms (`durability.md`).

**Off the ack path:** the shard leader's committer ticks every 50 ms,
re-reads **all** pending intents and sorts them, O(P log P) per tick
(`committer_pipeline.rs:652-668`), and submits ≤ 1000 per Raft round, at
most 2 in flight. Each round is one AppendEntries to N−1 followers, a log
sync on **every voter** (RF=N), and apply on every node — apply writes
inline payloads into each node's small-object store. Every node's
hydrator then folds the deltas into its composition store.

### 1.3 PUT, synchronous surface (NFS / FUSE)

Chunks are written sequentially first (`mem_gateway.rs:3883-3888`), then
`emit_chunk_and_delta_forwarding_to` (`:3904`) forwards to the shard
leader, which runs a full Raft append before acking. The two fans are in
series here, not parallel.

```
T_sync ≈ crypto + T_chunkfan + RTT_fwd + RTT_AE + max(f_leader, f_follower) + f_comp
```

f is device fsync latency.

### 1.4 GET

- Composition lookup is local; a missing composition is retried every
  25 ms (`mem_gateway.rs:1990`).
- Chunks are read **sequentially** (`mem_gateway.rs:2254`): decrypt-cache
  probe (global Mutex), else storage, then one AES-GCM pass over S. No
  hash is recomputed on read.
- **Replication:** local whole-chunk read first (`lib.rs:926-932`), then
  peers one at a time (`:987`). With R = N = 3 every node has a copy, so a
  GET touches no fabric.
- **EC:** the local whole-chunk fast path is **skipped** (`lib.rs:926`,
  `if !matches!(…, Ec { .. })`). A placement slot on this node still reads
  its fragment locally (`:494-503`). All 6 fragment fetches are launched
  concurrently and **all are awaited** — "We still collect all responses"
  (`:489`, loop `:545-559`) — so latency is the slowest of 6, with a 3 s
  per-fetch timeout (`lib.rs:112`), and 1.5·S is read to return S.

### 1.5 Fabric transport

When TLS files are configured the fabric channel is `https` with client
certificates (`runtime.rs:132-175`). Chunk bytes on that channel are
already AES-GCM ciphertext (§1.1), so each hop encrypts and decrypts
them a second time. Ax-C (`specs/theorem.md:83-89`) requires an
authenticated link that "either encrypts its channel or carries tenant
data only sealed". Whether every message multiplexed on that port is
sealed — and so whether an authenticate-only mode would satisfy Ax-C —
was **not checked** here.

### 1.6 Summary (per op)

| | async PUT, inline | async PUT, large | sync PUT | GET (R) | GET (EC) |
|---|---|---|---|---|---|
| fabric RTTs on ack path | 1 | 1 per chunk, sequential, then 1 intent | per chunk + forward + AE | 0 | max of 6, per chunk |
| ingress bytes sent before ack | batched intent | R: (N−1)·S; EC: ≈1.25·S at N=6 | same | 0 | — |
| bytes stored cluster-wide | O(N·S): Raft log, small store and composition on every node | R: N·S; EC: 1.5·S | same | — | 1.5·S read |
| fsync on ack path | 0 | 0 | ≥ 2 | 0 | 0 |
| passes over S (CPU) | 2 BLAKE3 + 1 GCM (+ TLS) | same + RS | same | 1 GCM | 1 GCM (+ RS) |
| serial points | per-shard committer and Raft log | sequential chunk loop | Raft leader log | decrypt-cache Mutex | — |

Two structural results (DERIVED):

- **Every metadata and inline byte is written O(N) times** (RF = N plus
  apply on every node), so small-object throughput is flat in N.
- **Large-object latency is O(S) on one core**: no stage hashes, seals,
  fans or reads two chunks of one object at once.

---

## 2. Bottleneck model

Aggregate user-data rate X:

```
large objects
X ≤ N·B_nic / (1 + a_net)    NIC ingress (client in + peer in)
X ≤ N·D_w / a_disk           device write bandwidth, chunk pool
X ≤ 1 / (2/β + 1/γ + …)      one stream (serial per object)
  replication: a_net = N−1, a_disk = N
  EC 4+2:      a_net ≈ 1.25 (N=6), a_disk = 1.5

small objects (inline, size s, header h, LSM write amp w)
X ≤ N_sh · R_shard           committer; R_shard ≈ d·B_r / T_round
X ≤ D_log / (w·(s+h))        Raft-log device: every node logs every op
X ≤ D_small / (w·s)          small store: every node applies every payload
```

Under RF = N every small-object bound except the committer is constant
in N. The committer bound grows with N_sh up to the 64-shard cap.

### 2.1 Where the GCP Raft log lives

On the GCP profiles `KISEKI_DATA_DIR` and `KISEKI_RAFT_LOG_DIR` are
`/var/lib/kiseki` and `/var/lib/kiseki/raft`
(`infra/gcp/scripts/setup-raw-storage.sh:242,254`; `meta_dir`,
`perf-cluster.tf:307`), on the storage VM's **50 GB `pd-ssd` boot disk**
(`perf-cluster.tf:267-272`) — network-attached Persistent Disk, not Local
SSD. Google's formula gives that disk **7,500 IOPS and 264 MiB/s** [P].

---

## 3. Ceilings

### 3.1 GCP `transport` (3 × c3-standard-88-lssd; R3; RF = 3; 9 shards)

Inputs: 16 Local SSD partitions per VM, 10 chunk + 4 small + 2 meta
(`perf-cluster.tf:127-131`); generic 16-disk figures **6,240 MiB/s read,
3,120 MiB/s write per VM** [P]; Tier_1 (`perf-cluster.tf:128`) at 100 Gbps = 12.5 GB/s
(`infra/gcp/README.md:13`).

| bound | value (DERIVED) |
|---|---|
| NIC ingress 3·12.5/(1+2) | 12.5 GB/s |
| chunk-pool write, R3 = every byte on all 3 nodes | **2.0–3.3 GB/s** (10/16 of 3,120 MiB/s, up to the whole VM budget) |
| one 64 MiB stream (β≈5, γ≈8 GB/s [A]) | ~1.2 GB/s |
| large GET, R = N, local reads | 3 × 6,240 MiB/s ≈ 19.6 GB/s disk; the 3 Tier_1 clients bound lower [A] |

**Large PUT is disk-bound at ~2–3.3 GB/s**, not NIC-bound. See §5.

### 3.2 GCP `default` (6 × c3-standard-22-lssd; EC 4+2; RF = 6; 18 shards)

| bound | value |
|---|---|
| small PUT, committer at the measured GCP round | 18 × 1,354 intents/s/shard = **24.4 k op/s** [M 2026-06-10, RF-N escalation §4]; measured 22.3 k |
| small PUT, Raft-log device (pd-ssd 264 MiB/s, s+h ≈ 4.5 KiB, w = 1..2) | ~30–60 k op/s (DERIVED); at the measured 22.3 k the log takes ~98 MiB/s per node (w = 1), ~37 % of the disk (DERIVED) |
| large PUT, chunk disk: 6 × (2/4 × 1,400 MiB/s) / 1.5 | **~2.9 GB/s**, ≤ 5.9 GB/s with the whole VM budget (DERIVED, generic table) |
| large PUT, NIC: 23 Gbps/node (`perf-cluster.tf:106` comment) | 6 × 2.9 / 2.25 ≈ 7.7 GB/s (DERIVED) |

**Large PUT is disk-bound at ~3–6 GB/s.** The 2026-12-14 envelope
matrix's 11.5 GB/s is NIC-only (§5).

### 3.3 Local single node

N = 1 fsyncs the shard store per write by default (`durability.md`). On
the consumer QLC NVMe used locally (4.5–7.3 ms per barrier [M], RF-N
escalation) that is ~140–220 op/s per fsync domain (DERIVED). On tmpfs
the bound is CPU. The 2026-05-16 local 55,465 op/s native PUT at 64 KiB
[M, `2026-05-16-local-matrix.md:45`] is impossible at that fsync rate,
so that run's data root was not fsync-bound; the record does not say
which medium it used.

---

## 4. Latency floors (p50, DERIVED; RTT and device figures [A])

| op | floor |
|---|---|
| async PUT, inline, light load | RTT_client + τ_c (500 µs: the first submitter waits the full timer) + local put + RTT + peer put ≈ **0.6–0.8 ms** + RTT_client |
| sync PUT (NFS/FUSE), small | 2·RTT + max(f_L, f_F) + f_comp |
| async PUT, 64 MiB, `transport` | ~55 ms (crypto ~35 ms + upload + 2-copy fan) |
| cross-node visibility after ack | τ_c + E[tick] 25 ms + T_round + E[poll] 50 ms ≈ **75 ms + T_round** |

---

## 5. Measured figures against the model

| measured [M] | model (DERIVED) | reading |
|---|---|---|
| `default` PUT 4 KiB **22,275 op/s**, 2026-06-10 | committer 24.4 k; device 30–60 k | 0.91 of the committer bound; ~424 ms of the 449 ms round is unexplained (README) |
| `default` GET 4 KiB **296,808 op/s**, p99 ~240 µs, 2026-06-10 | — | Little's law: 48 in flight / 296,808 = 162 µs mean — bench concurrency × RTT, not a server ceiling |
| `compact` NFSv4.2 write **1.71 GB/s**, 2026-05-15 | disk 3 × 1,400 MiB/s / R3 ≈ 1.47 GB/s | **1.16× above** the disk bound — plausibly page cache in a short run |
| `compact` S3 PUT 64 MB 8-par **1.094 GB/s**, 2026-05-15 | 1.47 GB/s | 0.74 |
| `transport` S3 PUT 256 streams **16.4 Gbps = 2.05 GB/s**, 2026-05-03 | 2.0–3.3 GB/s | at the disk bound, but pre-`f362060`: 1,940 fabric quorum losses in that run |
| `transport` S3 GET 1–64 streams **7.2–10.3 Gbps**, 2026-05-03 | disk ~19.6 GB/s | 0.05–0.07. The snapshot calls its own sweeps "not trustworthy as-is" (pre-`f362060`); the model points at software (sequential chunks, no prefetch), not hardware |

---

## 6. Forced by the spec, versus chosen by the implementation

**Forced** (`specs/theorem.md`):

- **D2b** — an intent durable on ≥ ⌊RF/2⌋+1 voters before ack: ≥ 1 RTT.
  With RF = N that is O(N) per op. Shipped m_i = 2 is below it for
  N ≥ 4 (G25, `enforcement-parity.md:2535`).
- **(D)** — `refs(δ) ⊆ durable(C)` at ack: the chunk quorum is on the ack
  path.
- **(N) + Ax-C** — seal before any store: one AEAD pass. A keyed chunk ID
  (I-K10): one hash pass.
- **(O)** — one totally ordered log per shard: a per-shard serial point.
- **ADR-047 / D5** — POSIX surfaces ack after a consensus round.

**Chosen, and lowerable** (each needs a theorem check before it is
treated as free):

1. RF = N (already escalated, `2026-12-13-cluster-idle-under-full-load-rf-n.md`).
2. Replication fans to all N−1 peers, not `copies` − 1 (`lib.rs:850`).
3. One chunk strategy for the whole cluster (`lib.rs:728` reads
   `self.cfg.ec_strategy`; `runtime.rs:1978-1997` sets it once). The
   per-pool `DurabilityStrategy` reaches only slab-EC migration
   (`runtime.rs:2526`). The 16 KiB–4 MiB "replicated" band is EC 4+2 at
   N ≥ 6.
4. EC GET awaits all 6 fragments and skips the local whole-chunk path
   (`lib.rs:489, 926`).
5. Two keyed BLAKE3 passes per chunk (ID and secret). Touches I-K10 and
   the (N) proof.
6. No intra-object parallelism on PUT or GET (`mem_gateway.rs:3787, 2254`).
7. Fabric TLS re-encrypts sealed chunk bytes (§1.5).
8. The coalescer's 500 µs timer is most of the light-load inline floor.
9. Local intent put before, not beside, the peer RPC
   (`intent_fan_coalescer.rs:345`).
10. The committer re-sorts all pending intents every tick
    (`committer_pipeline.rs:652-668`).
11. On GCP the Raft log sits on network PD, not Local SSD (§2.1).

---

## 7. Not checked

- No run, local or cloud. Every ceiling is arithmetic.
- Per-core BLAKE3 / AES-GCM / Reed-Solomon rates, in-zone RTT and GCP
  fsync latency are **[A]**.
- The Local SSD figures are Google's generic table, not C3-specific.
- fjall write amplification w; whether all shards share one fjall log.
- Ingress protocol CPU constants; whether the measured runs used TLS on
  the client or fabric links.
- Whether every message on the multiplexed fabric port is sealed (§1.5).
- The unexplained ~424 ms of the 449 ms GCP committer round. §2.1 names
  a device the record does not mention, but nothing here shows it is the
  cause.
