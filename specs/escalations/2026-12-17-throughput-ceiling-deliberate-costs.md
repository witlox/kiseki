# Throughput ceiling: implementation costs the theorem does not require, and two hardware doc errors

**Status** (2027-01-02): **partly open.** Item 1 is fixed (#599). Items 2 to 7 are
decisions that are still owed.

**Earlier status** (2026-12-17): **open (architect)** for §1 — no code changed,
each item is a decision, not a defect. §2's two doc errors are **fixed in
place** by the change that adds this file.

**Date**: 2026-12-17
**From**: analysis (`docs/performance/theoretical-ceiling.md`)
**To**: architect
**Severity**: Low for correctness; they set the throughput ceiling.
Nothing here was measured. Every figure is code reading on `main`
`3e1798a0` or arithmetic, labelled as in the ceiling page.

---

## 1. Costs chosen by the implementation, not forced by `specs/theorem.md`

Each was checked against code on `3e1798a0`. Lowering any of them needs a
theorem check first; none is claimed free.

1. **Replication fans to every peer, not `copies − 1`.**
   `ClusteredChunkStore::write_chunk` sends the whole envelope to each
   entry of `self.peers` (`crates/kiseki-chunk-cluster/src/lib.rs:850-879`),
   and the runtime puts every fabric peer there
   (`crates/kiseki-server/src/runtime.rs:1877-1963, 2039-2044`). At N = 4
   and N = 5 the cluster stores 4 and 5 copies against
   `defaults_for`'s `copies: 3` (`defaults.rs:50-54`), and the ingress node
   sends (N−1)·S. The 2026-05-31 tiered-storage escalation (line 132)
   describes the N−1 fan as design; nothing records the mismatch with
   `copies`.
2. **The hot-path chunk strategy is cluster-wide.** `write_chunk` and
   `read_chunk` dispatch on `self.cfg.ec_strategy` (`lib.rs:728, 926, 938`),
   set once from cluster size (`runtime.rs:1978-1997`). A pool's own
   `DurabilityStrategy` reaches only slab-EC migration (`runtime.rs:2526`).
   At N ≥ 6 the 16 KiB–4 MiB "replicated" band (`kiseki-chunk/src/pool.rs:139`)
   is EC 4+2: 6 RPCs and 4 acks per chunk.
3. **EC GET skips the local whole-chunk path and awaits all 6 fragments**
   (`lib.rs:926`; "We still collect all responses", `:489`; loop
   `:545-559`). It reads 1.5·S and its tail is the slowest of 6. The local
   fragment slot is still read locally (`:494-503`).
4. **Two keyed BLAKE3 passes over every chunk's plaintext on write**:
   `derive_chunk_id` (`kiseki-crypto/src/chunk_id.rs:126-134`, wired
   `TenantIsolated` at `runtime.rs:2399`) and `chunk_secret`
   (`object_key.rs:161-168`), both from `chunk_identity`
   (`kiseki-gateway/src/mem_gateway.rs:1671, 1680`). One keyed pass could
   produce both, but that touches I-K10 and the (N) proof.
5. **Fabric TLS re-encrypts sealed bytes.** With TLS configured the fabric
   channel is `https` with client certs (`runtime.rs:132-175`); chunk bytes
   on it are already AES-GCM ciphertext (`object_key.rs:306-328`). Ax-C
   (`specs/theorem.md:83-89`) accepts an authenticated link that carries
   tenant data only sealed. Not checked: whether every message on the
   multiplexed port (ADR-041) is sealed, which an authenticate-only mode
   would need.
6. **No intra-object parallelism**: PUT writes an object's chunks in a
   sequential loop (`mem_gateway.rs:3787-3796`, sync path `:3883-3888`);
   GET reads them sequentially (`:2254`).
7. **On the GCP perf profiles the Raft log is on network Persistent Disk.**
   `KISEKI_RAFT_LOG_DIR=/var/lib/kiseki/raft`
   (`infra/gcp/scripts/setup-raw-storage.sh:254`; `meta_dir`,
   `infra/gcp/perf-cluster.tf:307`) is on the 50 GB `pd-ssd` boot disk
   (`perf-cluster.tf:267-272`). Google's formula gives that disk 7,500
   IOPS and 264 MiB/s (fetched 2026-12-17). Under RF = N every node's log
   takes every inline op. This does not explain the unexplained ~424 ms of
   the 449 ms GCP round; it is a device the RF-N escalation's §5 "fsync
   physics" exclusion does not name.

RF = N is the largest item and is already escalated
(`2026-12-13-cluster-idle-under-full-load-rf-n.md`); `min_acks = 2` below
⌊RF/2⌋+1 is G25 (`specs/implementation/enforcement-parity.md:2535`).

## 2. Documentation errors, fixed in place

1. **`infra/gcp/README.md` described `transport` as NIC-bound.** It said
   "8 × local NVMe (3 TB)" and disks "≈ 32 GB/s aggregate read" that are
   "deliberately faster than the NIC". The terraform provisions 16
   partitions (`perf-cluster.tf:127`). Google's generic 16-disk Local SSD
   figures are 6,240 MiB/s read and 3,120 MiB/s write per VM — below the
   12.5 GB/s Tier_1 NIC, write by ~4×. With R3 on 3 nodes every byte is
   written on every node, so bulk PUT is disk-bound at ~2–3.3 GB/s
   (DERIVED). The README now says so. The same row also gave `default`
   Tier_1 50 Gbps; `perf-cluster.tf:106` sets `storage_tier_1 = false`.
2. **`specs/performance/2026-12-14-write-envelope-matrix.md` §5–6 derived
   the 6-node 11.5 GB/s ceiling from the NIC alone** (§9: "`23 Gbps × 6 /
   1.5`"). The `default` chunk pool is 2 of 4 Local SSDs per VM
   (`perf-cluster.tf:105-112`); at the generic 4-disk 1,400 MiB/s write,
   6 × (2/4 × 1,400 MiB/s) / 1.5 ≈ 2.9 GB/s, up to 5.9 GB/s if the chunk
   pool had the whole VM budget (DERIVED). A dated correction note was
   added to the snapshot; its tables are left as recorded.

## 3. Asked of the architect

- Is the N−1 replication fan intended (then `copies` is wrong for N = 4,
  5), or should the fan stop at `copies − 1` placement targets?
- Should the hot path honour a pool's `DurabilityStrategy`?
- Should EC GET return at k fragments, preferring data shards?
- Is an authenticate-only fabric mode wanted, and which fabric messages
  are not sealed today?
