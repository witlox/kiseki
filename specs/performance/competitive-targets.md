# Competitive perf targets — kiseki vs the field on identical GCP hardware

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../../docs/architecture/overview.md) pages;
> where this page disagrees with them, they win.

Back-of-napkin comparison of kiseki against the systems we get asked
about. The core three: **Lustre** (HPC reference), **Ceph**
(general-purpose open source), **VAST** (commercial disaggregated
all-flash). The [extended field](#extended-field--ibm-storage-scale--weka--daos--beegfs)
(added 2026-06-12, GH #275): **IBM Storage Scale** (GPFS/ESS),
**WEKA**, **DAOS**, **BeeGFS**. Same hardware shape, same NIC and
storage ceilings — the differences are purely architectural
(replication, metadata distribution, write path, dedup) and
software-level (years of hardening, kernel client vs userspace).

Companion to:
- [`targets.md`](../../docs/performance/targets.md) — kiseki's own derived targets per GCP profile
- [`roadmap.md`](roadmap-2026-06.md) — gap analysis + planned work
- [`README.md`](../../docs/performance/README.md) — latest measured numbers

> **How to use this doc:** when re-measuring on a 6-node GCP cluster
> (or a similar-shape on-prem deployment), compare each protocol's
> aggregate number to the right-hand columns. If kiseki is *below* a
> competitor's well-hardened number on the same hardware, the gap is
> still in the implementation. If kiseki is at-or-above, the win is
> real and the next bottleneck is somewhere else (NIC, storage,
> client concurrency).
>
> **Numbers are derived, not measured.** None of the three
> competitors are run on c3-standard-22-lssd in this comparison —
> public benchmarks on identical GCP shapes don't exist. The numbers
> are interpolated from each system's community / vendor benchmarks
> on similar Xeon-Platinum + NVMe hardware and adjusted for the
> NIC/storage ceilings of this profile. **Update derivations, don't
> celebrate the gap.**

## Hardware reference — GCP `default` profile

Same shape for everyone. The ceilings apply uniformly; what differs
is how much of them each system can actually use.

| Resource | Per node | Cluster aggregate (6 nodes) | Aggregate to 3 clients |
|---|---:|---:|---:|
| NIC | ~21 Gbps = 2.6 GB/s each way | 15.6 GB/s each way | 7.8 GB/s each way (3 × 2.6) |
| Local NVMe write (all 4 devices) | 4 × 1.6 GB/s = 6.4 GB/s | 38 GB/s | — |
| Local NVMe read (all 4 devices) | 4 × 3.2 GB/s = 12.8 GB/s | 77 GB/s | — |
| **kiseki chunk pool write** (2 of 4 devices, ADR-049 §D8.2) | 2 × 1.6 GB/s = 3.2 GB/s | 19 GB/s | — |
| CPU AES-NI | 22 × 5 GB/s = 110 GB/s | 660 GB/s | — |

**Binding constraint for bulk I/O: NIC.** For a system using all four
NVMe, storage and CPU are ≥ 2.5× above NIC. **kiseki as provisioned on
this profile is not that system:** `infra/gcp/perf-cluster.tf` (`default`:
`fast_small_disks = 1`, `fast_meta_disks = 1`) gives the chunk pool only 2
of the 4 NVMe, so its write ceiling is ~1.2× the NIC and its usable
chunk capacity is 3.00 TB at EC-4+2
([`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §4).
The ceiling for sequential reads/writes is still set by the network. Differentiation between systems is mostly in how
efficiently they use the NIC, what replication overhead they take,
and how fast their metadata path is.

## Comparison table

| | **kiseki today**¹ | **kiseki targets**² | **Lustre**³ | **Ceph (CephFS)**⁴ | **VAST**⁵ |
|---|---:|---:|---:|---:|---:|
| **Replication shape** | EC-4+2 (1.5× write) for chunk data; **metadata + inline small objects replicated to every node (RF = N, 6× on this profile)**⁰ | EC-4+2 (1.5× write) | typically R-1 + RAID (**none** on local SSD) | R-3 (3× write) | EC-4+2 + dedup (~0.75× effective) |
| **Durability on GCP local SSD** | full (cross-node) | full (cross-node) | **none** — VM dies = data dies | full (3-way) | full (cross-DNode) |
| **Aggregate sequential read** | *never measured* (May's 1.4 GiB/s was 64 KB native get-heavy, an IOPS cell, not sequential) | ~16 GB/s | 8–10 GB/s | 11–13 GB/s | 12–14 GB/s |
| **Aggregate sequential write** | *never measured* (May's ~15 MB/s was 64 KB native put-heavy, an IOPS cell) | ~5.2 GB/s | 5–8 GB/s (R-1, low durability) | ~5 GB/s (R-3) | 8–10 GB/s |
| **Single-stream bulk read** (per client) | *stale (May: ~180 MB/s)* | ~1.8 GB/s | 2–3 GB/s | 0.8–1.5 GB/s | 2–3 GB/s |
| **Single-stream bulk write** (per client) | *stale (May: ~190 MB/s)* | ~1.8 GB/s | 1.5–2.5 GB/s | 0.5–1.2 GB/s | 1.5–2 GB/s |
| **Small-file 4 KB write IOPS** (aggregate, fresh) | **27.9 k op/s**¹ | ~~360 k~~ audited: 100–200 k conditional, **presumes RF = 3** (see "Where kiseki is today") | 30–80 k (MDS-bound) | 5–20 k (MDS + OSD) | 50–150 k |
| **Small-file 4 KB write IOPS** (sustained at 3.8 M objects) | **15.1 k op/s** (was 10.6 k pre-#269) | flat-at-fresh is the target | — | — | — |
| **Small-file 4 KB read IOPS** (aggregate, settled) | **275 k op/s** | similar order | 100–200 k | 30–80 k | 100–200 k |
| **Small-write p99 latency** | 39 ms @ conc16 · 142 ms @ saturation (closed-loop) | ~5 ms | ~1–3 ms | ~5–20 ms | ~0.3–1 ms with Optane; **~3–8 ms without**⁶ |
| **Metadata create** (mkdir/create op/s) | *stale (May: ~30 op/s under the since-fixed F-1 wedge)*⁷ | ~5 k op/s | 80–150 k (single MDS) | 5–15 k | 50–100 k |

⁰ Every node is a voter in every shard as shipped
(`crates/kiseki-log/src/raft_shard_store.rs:1062`), and inline payloads
travel in the shard's Raft log. I-N3 specifies RF = 3 but that placement
is not built; see
[`specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md).
¹ Small-file rows measured 2026-06-11 on GCP `default` (post-#256/#255
fix validation, main `896433a`, 18-shard topology) — see GH #256. There
is **no dated snapshot for this run in `specs/performance/`**. GH #256's
post-fix comment records the reference cell at 23 666 op/s (60 s
sustained 22 487) and settled GET at 275 261; the source of the 27.9 k
fresh / 15.1 k at 3.8 M figures was not located (checked 2026-12-15) —
quote them with that caveat.
Bulk + metadata rows are **stale May-2026 numbers** that predate the
entire June write-path campaign (~25 merged perf PRs, small-file
writes ×97 since); re-measure before quoting (one Pass-D bulk cell
suffices — bulk does not pay the per-op quorum tax that gated the
small-file rows).
² From [`targets.md`](../../docs/performance/targets.md) `default` profile — derived from
`min(NIC, storage, CPU) ÷ replication × utilization`.
³ Lustre on **local NVMe with R-1** is bandwidth-optimal but has no
durability on GCP (VM ephemeral SSD dies with the VM). The 5–8 GB/s
write number assumes the same R-1 shape kiseki uses for its 5.2 GB/s
target; a realistic prod Lustre on GCP would put OSTs on PD-SSD or
Filestore, which slashes bandwidth ~5×.
⁴ Ceph + BlueStore on NVMe. R-3 default is the binding constraint
on writes (every byte goes 3× over the NIC → ~5 GB/s aggregate at
~15.6 GB/s cluster NIC ÷ 3). Reads at 11–13 GB/s = ~75–85% of NIC
since R-3 reads from one replica. CephFS small-file IOPS is the
known weakness; MDS journal + PG primary serialise per-create.
⁵ VAST sells appliances (Ceres, Universal Storage) with Optane DCPMM
write-buffer + QLC tier. Faithful GCP emulation isn't possible. The
numbers shown are *VAST's algorithms* (similarity dedup, EC across
DNodes, no metadata bottleneck, NFS-direct path) running on
c3-standard-22 with NVMe-only — **the sub-millisecond write latency
disappears without Optane.**
⁶ VAST's famous sub-100-µs write latency is the Optane buffer's
~100 ns. On c3-standard-22 (no Optane), the buffer goes to NVMe
(~10 µs), and the equivalent p99 is ~3–8 ms — same order as Ceph.
⁷ Under hydrator backlog (the F-1 condition before #146 + #147); a
quiet cluster hits ~2 k op/s. **The F-1 wedge itself is fixed in
[#147](https://github.com/witlox/kiseki/pull/147); the steady-state
metadata floor is the upstream commit-pipeline question
([#126](https://github.com/witlox/kiseki/issues/126)).**

## Per-system commentary

### Lustre (LNet over TCP)

The HPC reference filesystem. Centralised MGS/MDS, parallel OSTs,
kernel client. Best aggregate bulk throughput of the three "real"
systems — close to NIC-bound on reads (~8–10 GB/s = ~70% of cluster
NIC at 3 clients).

**Big asterisk on GCP:** Lustre on local SSD has **no real durability
story**. Lustre relies on the OST having a RAID-backed disk or
appliance. On c3-standard-22-lssd, the VM ephemeral SSD dies with the
VM. Realistic prod use needs OSTs on PD-SSD or Filestore, which slashes
bandwidth ~5×.

The "5–8 GB/s write" entry assumes the same R-1, local-NVMe shape
kiseki uses for its 5.2 GB/s target. Apples-to-apples on durability,
Lustre on GCP is closer to ~1 GB/s aggregate write.

**Metadata:** single-MDS shape caps at ~80 k creates/s. DNE
(Distributed Namespace) scales this 4–8× but is rarely deployed.

### Ceph (CephFS + RADOS)

Most general-purpose, weakest perf of the three. R-3 default crushes
write throughput (every byte goes 3× over the NIC) — aggregate
sequential write at ~5 GB/s is just NIC ÷ 3. Reads are better
because R-3 reads from one replica. BlueStore on NVMe is efficient
(~75–85% of raw bandwidth).

**Small files are the known weakness.** MDS journal + OSD PG primary
serialise per-create. CephFS at 4 KB-create has been measured at
5–20 k aggregate on similar shapes; community benchmarks regularly
show this. Latency p99 is ~5–20 ms for a 4 KB write because of the
3-way commit.

**Where kiseki competes:** Ceph's R-3 ceiling vs kiseki's EC-4+2 +
decoupled-ack (ADR-047) is a **2× write-bandwidth advantage on
paper**; the small-file IOPS gap is the deliberate
ADR-047 leaderless intent design.

### VAST

Closest to kiseki in *philosophy* — disaggregated frontend (CNode) +
backend (DNode), EC across DNodes, similarity-based dedup +
compression, no central metadata server, NFSv3/v4.1 + S3 + SMB
protocols.

**The architecture assumes Optane DCPMM as a persistent write buffer
(~100 ns latency).** On c3-standard-22 there's no Optane; the write
buffer goes to NVMe (~10 µs), so the famous sub-100-µs write latency
falls to ~500 µs–3 ms — same order as Ceph.

Bulk throughput stays — VAST's read/write data plane is NIC-bound,
~12–14 GB/s aggregate is realistic on this shape.

**Dedup ratio is workload-dependent.** VAST claims 2–5× similarity
dedup on typical data; kiseki measured **6.03×** on the 2026-05-28
GCP run (better, because content-addressed dedup hits exact-chunk
matches that similarity dedup also finds — *for content with high
exact-chunk redundancy*; on truly random / encrypted data both go to
1.0×).

**Small-file IOPS is good** because metadata is distributed (no
single MDS), but the "100 k+" numbers usually come from the Optane
buffer — without it, ~30–80 k is realistic.

## Extended field — IBM Storage Scale / WEKA / DAOS / BeeGFS

Added 2026-06-12 ([#275](https://github.com/witlox/kiseki/issues/275)).
Same methodology as the core table: published benchmarks located,
then **deflated to this shape's 2.6 GB/s-per-node TCP NIC and
no-RDMA / no-DPDK / no-PMem constraints**, with each derivation
adversarially re-checked against the NIC/NVMe ceilings and the
EC/replication write-amplification accounting. These four are even
more derivation-heavy than the core three: every headline number
for SSS/WEKA/DAOS/BeeGFS was published on InfiniBand, 100–400 Gbps
Ethernet + RDMA, or DPDK kernel-bypass — hardware classes this
profile does not have. Ranges are wide on purpose.

| | **kiseki today**¹ | **kiseki targets**² | **IBM Storage Scale**⁸ | **WEKA**⁹ | **DAOS**¹⁰ | **BeeGFS**¹¹ |
|---|---:|---:|---:|---:|---:|---:|
| **Replication shape** | EC-4+2 (1.5×) | EC-4+2 (1.5×) | ECE 4+2p (1.5×) + 3-way fast-write log (~3× small-write) | EC 4+2 (1.5×) | EC 2+1 (1.5×, client-side parity) or RF-2 (2×) | R-1 (1.0×, **none**) or buddy-mirror R-2 (2×) |
| **Durability on GCP local SSD** | full (cross-node) | full | full, with caveats⁸ | full (zero spare failure domains at 6 nodes) | **opt-in** — default object class is rd_fac=0 (none) | **none** (R-1) / partial (mirrored — acks on receipt, not fsync) |
| **Aggregate sequential read** | *stale (May)* | ~16 GB/s | 5.5–7.0 GB/s | 4–6.5 GB/s | 5.5–7.0 GB/s | 5.5–7.0 GB/s |
| **Aggregate sequential write** | *stale (May)* | ~5.2 GB/s | 3.5–5.3 GB/s | 2.5–4.5 GB/s | 3.5–5 (EC 2+1) · 2.6–3.5 (RF-2) | 5.5–6.5 (R-1, no durability) · 3–5 (mirrored) |
| **Single-stream bulk read** | *stale (May)* | ~1.8 GB/s | 1.2–2.3 GB/s | 0.5–1.5 GB/s | 0.8–2.0 (interception lib) · 0.3–1.0 (plain dfuse) | 1.0–2.2 GB/s |
| **Single-stream bulk write** | *stale (May)* | ~1.8 GB/s | 0.8–1.8 GB/s | 0.3–1.0 GB/s | 0.6–1.5 GB/s | 0.8–1.8 (R-1) · 0.5–1.2 (mirrored) |
| **Small-file 4 KB write IOPS** (aggregate, fresh) | **27.9 k** | 100–200 k conditional | 15–50 k | 30–120 k | 25–80 k (RF-2) | 20–60 k creates (pure overwrites ~100–300 k) |
| **Small-file 4 KB read IOPS** (aggregate, settled) | **275 k** | similar order | 100–400 k | 150–400 k | 120–350 k | 150–400 k |
| **Small-write p99 latency** | 39 ms @ conc16 · 142 ms @ saturation | ~5 ms | 3–20 ms | 1.5–6 ms | ~1–5 ms (TCP, thinly sourced) | 1–5 (R-1) · 2–10 (mirrored) |
| **Metadata create** (op/s) | *stale (May)*⁷ | ~5 k | 20–60 k unique-dir · **5–25 k shared-dir** | 10–35 k | 40–150 k (interception lib; plain dfuse: low thousands) | 40–120 k (1–2 MDS); one hot dir = one MDS |

⁸ **IBM Storage Scale**: anchors are IBM's own IO500 submissions —
the *software-defined-on-Ethernet* one (SC23 "IBM Cloud HPC": 199
nodes, 100 GbE, ior-easy 758/787 GiB/s, mdtest-easy-write 3.16 M,
**mdtest-hard-write 28.3 k cluster-wide**) and the ESS 3500/3200
appliance runs, deflated to the 2.6 GB/s TCP NIC. The shared-dir
create plateau (22–34 k) is invariant from 2 appliance building
blocks to 199 nodes — a real wall, not a hardware artifact. No
published 4 KB *sync-write* number on TCP without the appliance
fast-write log exists; the 15–50 k range is modeled (3× replicated
log RTT-stacked over TCP). Durability caveats: 6 nodes is *below*
IBM's recommended 7+ for 4+2P rebuilds (after one rebuild-to-spare,
node fault tolerance degrades below 2), and 21 Gbps sits under
ECE's ≥25 Gbps support floor — an unvalidated config IBM would not
commit performance numbers on.
⁹ **WEKA**: anchors are WEKA's published AWS matrix (8× i3en.12xlarge
backends, 7 *dedicated* cores each, DPDK: 36.2 GiB/s read, 1.98 M
read / 405 k write IOPS) — all of it kernel-bypass. WEKA's own docs
class kernel/UDP fallback mode at a fraction of DPDK mode (the
verifier held the dossier to 10–25 % retention); the backend network
"must be DPDK-based" per current docs, so a no-DPDK TCP deployment
is effectively outside the supported envelope, and c3-standard-22-lssd
is not on WEKA's supported GCP backend list at all. The dedicated-core
tax (~7 of 22 vCPU) comes off the top. On *its* hardware (100–200 Gbps,
DPDK), WEKA's small-file numbers pull far ahead of this table.
¹⁰ **DAOS**: best-grounded TCP anchor in the whole field — Manubens
et al. (IPDSW'24) ran DAOS 2.4 on GCP over the *sockets/tcp provider*
(per-server 3.86 GiB/s write SSD-bound / 6.25 GiB/s read
network-bound), plus Google Parallelstore (managed DAOS) per-TiB
rates. Caveats that matter: POSIX is a FUSE daemon (dfuse) — the good
small-I/O numbers require the LD_PRELOAD interception library;
durability is opt-in (rd_fac=0 default, and Parallelstore at GA is a
*scratch tier* — its IOPS anchor carries no redundancy cost);
operations assume HPC staffing (certificates, daos_agent everywhere,
provider tuning, dedicated engine cores).
¹¹ **BeeGFS**: anchors are Dell's Ready-Solution benchmark (5 storage
servers, 24× NVMe + dual IB-EDR each: 132/121 GB/s — ~26 GB/s per
server, NIC-deflated here) and ThinkParQ's 2015 metadata whitepaper
(42 k creates/s per MDS instance on 2013 hardware; 4 KB payloads drop
create rates 22–50 % in their own data). No erasure coding exists —
redundancy is 2× mirror or nothing; mirror acks on *receipt by both
buddies*, not fsync, so a correlated zone event inside the flush
window loses acked writes. Per-directory metadata placement means a
single-directory create storm lands on exactly one MDS. BeeGFS 8
(2025) added mandatory license registration and capacity thresholds
even for community use.

### IBM Storage Scale (GPFS / ESS / ECE)

The enterprise parallel-FS reference. Symmetric distributed metadata
(no MDS — distributed token managers + per-file metanodes), client-side
striping across all NSD servers, kernel client, protocol surface via
separate CES nodes (Ganesha NFS, SMB, NooBaa S3). On this shape the
realistic config is Erasure Code Edition 4+2p + the 3-way replicated
fast-write log for small/sync writes.

**Big asterisk: every hero number is an appliance on InfiniBand.**
ESS 3500 = 126 GB/s read per 2U building block over 8× HDR200; the
"30 M IOPS per rack" figure is 4 KiB NVMe-oF *reads that bypass the
POSIX filesystem entirely* (IBM's own SC23 deck footnotes this).
There is no published TCP-without-appliance 4 KB write number at all.
Small/sync writes pay ~3× network amplification into the replicated
log *before* the 1.5× EC destage — RTT-stacked over TCP, which is why
the small-write column looks nothing like the marketing. Licensing is
per-TiB, and the kernel client chases kernel versions.

**Where kiseki competes:** shared-directory small-file ingest. SSS's
own data plateaus at 22–34 k creates/s cluster-wide *regardless of
scale* (2 building blocks or 199 nodes); kiseki's 27.9 k fresh /
15.1 k sustained measured sits inside that band today, on hardware
three classes below IBM's, with the consensus-batching redesign still
ahead. On bulk bandwidth SSS's client-side striping is mature and
NIC-efficient — expect it to win the bulk rows until kiseki's
re-measure lands.

### WEKA

The AI-darling parallel FS: fully distributed metadata, userspace
SPDK/DPDK data path, EC-style distributed protection (N+2), POSIX +
NFS + S3 + SMB + GDS. Philosophically the closest thing to "what if
the filesystem assumed NVMe and fast networks from day one."

**Big asterisk: WEKA without DPDK is not really WEKA.** The published
numbers all assume kernel-bypass networking with pinned dedicated
cores (7 of each backend's cores in the reference setup) and
SR-IOV-class NICs; current docs require the backend network to be
DPDK-based, and this exact GCP shape is not on the supported backend
list. In kernel/UDP fallback the data path retains a fraction of its
headline performance. On supported hardware (100–200 Gbps, DPDK,
bigger instances) WEKA's small-file write IOPS band (and sub-ms
latency) pulls well ahead of everything else in this doc — that is
the honest comparison on *their* turf.

**Where kiseki competes:** deployment shape and cost. On a plain-TCP,
no-kernel-bypass, shared-core cloud cluster — i.e. this profile —
the deflated WEKA band (30–120 k writes) overlaps kiseki's trajectory
rather than dominating it, while kiseki runs without per-TB
subscription licensing, dedicated-core taxes, or an unsupported-config
asterisk. 4 KB reads: kiseki's measured 275 k sits at the top of
WEKA's deflated 150–400 k band.

### DAOS

The IO500 leader (Aurora: >20 TiB/s) and the most architecturally
modern of the field: key-value-native object store, userspace,
no-PMem-required since Metadata-on-SSD (2.4+), POSIX via dfuse/libdfs,
EC with client-side parity. Now foundation-governed (ex-Intel) with
Google's Parallelstore as the managed offering.

**Big asterisks:** TCP is a second-class provider (validated mainly
on verbs/CXI; small RPCs become host-CPU-bound without RDMA offload).
POSIX small-I/O needs the interception library — plain dfuse is poor.
Durability is *opt-in* and the famous benchmark numbers (including
Parallelstore's) run with zero data redundancy; configuring RF-2/EC
costs the client NIC directly (client-side parity). Operationally it
assumes an HPC team.

**Where kiseki competes:** durability-by-default and operational
surface. A kiseki cluster's writes are quorum-replicated before ack
out of the box — for S3/native, to the page cache of `min_acks` nodes
(ADR-047 §O4, I-L5 group-commit window), not fsync'd; see the durability
note under "Extended-field verdict". DAOS's comparable-redundancy band (25–80 k
writes at RF-2) overlaps kiseki's measured numbers once the
redundancy tax is honestly applied. DAOS's metadata/IOPS ceiling on
proper fabrics is far higher — on *this* TCP shape the gap compresses
to ~2–3× on the most defensible anchors.

### BeeGFS

The pragmatic mid-market parallel FS: separate metadata + storage
services, kernel client, per-directory metadata placement,
buddy-mirroring as the only redundancy mechanism (enterprise-licensed).
Easy to stand up, RDMA-first heritage, TCP supported.

**Big asterisk: like Lustre, the default deployment has no durability
story on cloud local SSD** — R-1 striping means one lost VM corrupts
essentially every large file. Buddy mirroring (2×) closes the hole
*partially*: it acks on receipt by both buddies (not fsync), has no
EC option (50 % capacity efficiency), and is a paid feature. The
impressive unmirrored write row (5.5–6.5 GB/s — best in the extended
field) is the durability-free configuration; mirrored, it lands at
3–5 GB/s.

**Where kiseki competes:** same as vs Lustre — durability per byte of
bandwidth. Apples-to-apples (mirrored BeeGFS vs EC-4+2 kiseki),
kiseki's 1.5× write amplification beats BeeGFS's 2.0× and adds
cross-node EC. **It does not have "fsync-honest acks" on the S3/native
path:** ADR-047 §O4 puts the ack durability point at page cache on
`min_acks` nodes, so — like BeeGFS mirroring — correlated power loss of
every `min_acks` holder inside the flush window loses acked writes. Per
ADR-047 §O4, POSIX/synchronous surfaces and stricter pools use
`sync_per_write=true`. On metadata,
BeeGFS's per-directory→one-MDS design means hot-directory create
storms hit the same wall kiseki's sharded composition avoids by
hash-spreading names.

### Extended-field verdict (vs kiseki today, measured 2026-06-11/12)

- **4 KB reads (275 k measured)**: at or above the top of every
  deflated band in the extended field (SSS 100–400 k, WEKA 150–400 k,
  DAOS 120–350 k, BeeGFS 150–400 k) — and kiseki's number is
  *measured on this exact hardware* while theirs are interpolations.
- **4 KB writes (27.9 k fresh / 15.1 k sustained)**: inside the
  SSS / DAOS-with-redundancy / BeeGFS-create bands; below WEKA's band
  even deflated. The consensus-batching redesign (#226 successor) is
  what targets the upper halves of these bands.
- **Durability-honesty ranking on cloud local SSD**: kiseki = WEKA =
  SSS (cross-node redundancy, by default) > DAOS (opt-in) > BeeGFS
  (paid, partial) > Lustre (none). Half the field's headline numbers
  quietly assume the durability-free configuration. **Qualifier
  (2026-12-15):** kiseki's S3/native ack point is page cache on
  `min_acks` nodes (ADR-047 §O4 / I-L5), not fsync — the same
  correlated-power-loss exposure this page holds against BeeGFS mirroring,
  bounded by the group-commit flush window (see
  [`docs/operate/durability.md`](../../docs/operate/durability.md)). The
  ranking is about redundancy by default, not about fsync-before-ack.
  The competitor columns' ack semantics were not re-checked.
- **Nobody in the field escapes the NIC**: all four aggregate-read
  columns converge on 5.5–7 GB/s because 3 clients × 2.6 GB/s is the
  ceiling for everyone. Differentiation on this shape is small-file
  IOPS, latency, and durability semantics — which is exactly where
  kiseki's design effort (ADR-042/047) went.

### Extended-field sources (for derivation updates)

- **SSS**: SSUG SC23 perf update (IO500: ESS 3500 + the 199-node
  100 GbE "IBM Cloud HPC" software-defined run — the key Ethernet
  anchor); SSUG episode 19 (SC21, ESS 3200); ECE planning guide
  (`ibm.com/docs` SS8QUM — node minimums, ≥25 Gbps floor); SPEC
  SFS2014 swbuild submissions.
- **WEKA**: docs.weka.io performance-testing matrix (the 8×
  i3en.12xlarge reference), networking-in-wekaio (DPDK/UDP modes,
  backend DPDK requirement), GCP supported-machine-types page,
  architecture + distributed-data-protection whitepapers.
- **DAOS**: Manubens et al., "Exploring DAOS Interfaces and
  Performance", IPDSW'24 / arXiv:2409.18682 (**GCP + tcp provider —
  the best comparable anchor in this doc**); Google Parallelstore GA
  blog (per-TiB rates, scratch-tier caveat); daos.io Aurora IO500;
  Hennecke ISC'24 fabric-support deck; MD-on-SSD admin docs.
- **BeeGFS**: Dell Ready-Solution kbdoc 000130963 (132/121 GB/s,
  5 storage servers, IB-EDR); ThinkParQ 2015 metadata whitepaper
  (42 k creates/MDS-instance, payload-drop data); beegfs-docs
  mirroring semantics; ThinkParQ enterprise-features + BeeGFS 8
  licensing pages.

## Where kiseki's *targets* place us

Reading the table top-to-bottom on the targets column:

- **Aggregate read — 16 GB/s** → matches VAST, beats Ceph 25%,
  matches Lustre. NIC-bound just like the others.
- **Aggregate write — 5.2 GB/s @ EC-4+2** → **1.5× better than Ceph
  (R-3)**, close to VAST-without-Optane, beats Lustre-with-durability
  (which on GCP would be ~1 GB/s).
- ~~**Small-file IOPS — 360 k op/s** → **2–4× better than VAST,
  ~30× better than Ceph, ~3–5× better than Lustre.**~~ **The 360 k
  derivation was RETRACTED 2026-06-11** (hostile audit, GH #226 — see
  [`targets.md`](../../docs/performance/targets.md) §360k-retraction); the table above already
  strikes it, this paragraph had not caught up. **Read instead:
  small-file write IOPS — 100–200 k, conditional.** At the audited
  budget's midpoint that is still ~1× VAST's floor, ~10× Ceph, and
  below Lustre's ceiling — a materially weaker claim than the one struck
  above. The ADR-042 + ADR-047 design point stands as the *mechanism*;
  the number it was quoted with does not.
- **Write latency p99 — 5 ms** → matches Ceph 4 KB write, beats
  Lustre under MDS load, loses to VAST-with-Optane (sub-1 ms) but
  matches VAST-without-Optane.

## Where kiseki is *today* (2026-06-11)

The June campaign (~25 merged perf PRs: ADR-047 decoupled ack, fjall
sweeps, P1–P4, the fan/committer roadmap, the #256 O(N²) overlay fix,
#255 replication byte-budget) moved the small-file rows from
"30–300× behind" to competitive:

- **4 KB read IOPS: 275 k aggregate, 0 errors** — **above every
  competitor's band on this shape.** The read path delivers the
  design promise today.
- **4 KB write IOPS: 23.7 k aggregate** — **beats Ceph's entire band
  for the first time**; below Lustre's floor and ~half VAST's floor.
  *(Three write figures circulate for this week and they are not the
  same measurement: **22 275 op/s** = 2026-06-10 reference cell, main
  `41b23b5`, conn1/conc64 × 3 clients, cold throwaway namespace;
  **23.7 k** = this section, 2026-06-11; **27.9 k fresh / 15.1 k at
  3.8 M objects** = the table above, 2026-06-11 post-#256/#255, main
  `896433a`, 18-shard. Quote one with its date, shape and commit — never
  the bare number.)*
  Cumulative ×97 since the May matrix, ×2.4 since the June-10
  baseline (day-normalized ×3.0 vs the 10 k calibration reference).
- **The remaining write gap is architectural, not implementational.**
  Per-op ack costs one intent-quorum network round (~8 ms blocking at
  saturation, conc64 closed-loop — on GCP `c3-standard-22-lssd`; the
  per-fan decomposition of the 2026-06-10 binary names **one** binder,
  the intent fan `intent_fan_inner` ≡ `pif.total` **12.0 ms**, nested
  inside the 13.5 ms `composition_record` span — ~1.5 ms
  composition-specific, everything else in microseconds; the earlier
  "two binders" reading is retracted by
  [`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1).
  **Added 2026-12-15:** a second, structural limit sits above this one.
  As shipped every node is a voter in every shard (RF = N), so aggregate
  write throughput is modelled as flat in node count (~24 k on 6 nodes,
  reproducing the measurement within 9 %); the 100–200 k budget presumes
  RF = 3 placement, which is specified (I-N3) but not built —
  [`2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md).
  ADR-047's decoupled ack is not a future lever here: it has been the
  S3/native write path since 2026-05-30 (`9290e3b1`; Accepted
  2026-12-15, gate-2 owed), so every number above already includes it.
  Levers since June 10 each measured
  ×1.3–1.4 against ×2 projections — the signature of a latency-bound
  path. Reaching ~~the 360 k design point~~ **the audited 100–200 k
  conditional budget that replaced it** (the 360 k derivation was
  retracted the same week — [`targets.md`](../../docs/performance/targets.md)
  §360k-retraction) and the ~5 ms p99 goal
  requires changing the unit of consensus at the ingress boundary
  (batched quorum rounds with per-op acks riding the batch) — an
  ADR-grade design decision, tracked as the successor to the #226
  occupancy analysis. Route-to-leader (#135) is the one remaining
  conventional lever (naive 6-ingress spread measured **negative**
  on the healthy binary — un-routed fan adds non-leader contention).
- **Bulk bandwidth rows are unmeasured since May.** Everything that
  made small writes ×97 faster should move bulk writes massively
  (the May 15 MB/s was the since-fixed commit-pipeline era); one
  Pass-D cell updates both rows.
- Known availability caveat under write bursts: GETs can fail (not
  just slow) while the hydrator digests a sustained-burst backlog
  ([#261](https://github.com/witlox/kiseki/issues/261)).

## Honest framing for prod consumers

> "Beats Ceph on small-file writes and beats everything in its class
> on small-file reads (275 k/s aggregate, measured — above the
> deflated bands of VAST, IBM Storage Scale, WEKA, DAOS, and BeeGFS
> on this hardware), with cross-node redundancy *by default* (EC for
> chunk data, every-node replication for metadata and inline objects;
> S3/native acks at page cache on `min_acks` nodes per ADR-047 §O4)
> that Lustre and stock BeeGFS cannot offer on cloud local SSD, and
> measured 6× dedup. Small-file write IOPS (27.9 k fresh / 15.1 k
> sustained) is inside the Storage-Scale / DAOS-with-redundancy
> bands but ~half of VAST/WEKA-class; closing that gap is a planned
> consensus-batching design change, not incremental tuning. On
> RDMA/DPDK hardware this profile doesn't have, WEKA and DAOS pull
> ahead — this comparison is the same-cloud-cluster one. Bulk
> bandwidth unmeasured since the write-path overhaul — re-run
> pending. Pre-production."

## Caveats

1. **Public competitor numbers on identical GCP shapes don't exist**
   (one partial exception: DAOS has a published GCP-over-TCP paper,
   which is why its derivation is the best-grounded). Interpolated
   from each system's community / vendor benchmarks on similar
   Xeon-Platinum + NVMe hardware. Update the derivations when better
   data lands.
2. **All competitors have years of perf hardening**; kiseki has had
   ~3 months of measured perf work and is still pre-prod.
2a. **The TCP/no-DPDK shape penalizes WEKA and DAOS hardest** — both
   are kernel-bypass-native. On the hardware they target (100–400
   Gbps + RDMA/DPDK), their small-file and latency numbers pull far
   ahead of this table. This comparison answers "same cloud cluster,
   who does what" — not "best possible deployment of each system."
3. **Replication shape matters more than the filesystem name.** A
   Ceph + EC-2+1 pool would beat kiseki's *current* numbers. A
   kiseki cluster with EC-8+2 (also supported) would beat the
   EC-4+2 numbers above.
4. **GCP local SSD is the equaliser** — same NIC, same NVMe, same
   kernel. No system can exceed 15.6 GB/s aggregate NIC ceiling. The
   differentiation is in latency, IOPS, and **how much of the NIC
   each system actually uses**.
5. **Lustre's "no durability on local SSD" caveat is the loud one.**
   The bandwidth numbers shown assume the kiseki-style EC durability
   shape; a fair-on-durability Lustre comparison on GCP needs OSTs on
   persistent disk, dropping bulk write bandwidth ~5×.

## How to update this doc

When re-measuring kiseki on the `default` profile, update the
"kiseki today" column from the latest matrix snapshot in
[`README.md`](../../docs/performance/README.md). The competitor columns shift only on:
- A published competitor benchmark on a directly comparable shape
  (same NIC, same NVMe-only storage, same node count).
- A change in replication shape (e.g. defaulting kiseki to EC-8+2
  would shift the kiseki targets, not the competitor columns).
- A change in GCP hardware (e.g. Tier_1 NIC bump on `transport`
  profile — see [`targets.md`](../../docs/performance/targets.md) `compact` / `transport`
  sections; this doc covers `default` only).

For other GCP profiles (`compact`, `transport`), add a sibling
section below or a separate table — the methodology in
[`targets.md`](../../docs/performance/targets.md) section "Methodology" applies uniformly.

## Where kiseki ACTUALLY outperforms today (2026-06-12, measured)

1. **Small-file reads: above every competitor's band — all seven.**
   275 k op/s aggregate 4 KB GETs (settled data) vs Lustre/VAST
   100–200 k, Ceph 30–80 k, and the extended field's deflated bands
   (SSS 100–400 k, WEKA 150–400 k, DAOS 120–350 k, BeeGFS
   150–400 k) on this hardware class — and kiseki's number is
   measured, theirs interpolated. How: content-addressed inline
   tier + decrypt cache + the ADR-042 TCP-framed path — no MDS hop,
   no per-read consensus.
2. **Small-file writes vs Ceph: 1.4–5×.** 27.9 k fresh / 15.1 k
   sustained vs Ceph's 5–20 k band. How: ADR-047 decoupled ack
   (quorum-intent, batch-amortized fan) instead of per-op 3-way
   commit.
3. **Durability on cloud local SSD vs Lustre: categorical.** Cross-
   node EC/replication survives VM loss; Lustre on local SSD does
   not.
4. **Dedup: 6.03× measured** (2026-05-28) vs VAST's claimed 2–5×.

## Known failure modes & limits (2026-06-12, measured)

- **Write amplification ~15–35×** (2026-06-12 reading): every 4 KiB PUT
  lands several durable copies per replica (intent journal / raft log /
  small store / composition + WALs) before LSM compaction re-writes.
  **Corrected 2026-12-15:** the replica count is not 3 — as shipped every
  node is a voter in every shard (RF = N, 6 on `default`;
  `raft_shard_store.rs:1062`), so the cluster-wide copy count scales with
  N. The 2026-06-12 reading that this amplification is *the throughput
  governor* because "sustained load saturates the storage device" is not
  supported by the later record: the 2026-12-13 local profile found
  ~0.28 cores busy, ~72 % off-CPU and nothing saturated, and names RF = N
  as the structural limit
  ([`2026-12-13-cluster-idle-under-full-load-rf-n.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-13-cluster-idle-under-full-load-rf-n.md));
  no GCP run has re-tested it. Survivors per the #226/#267 audits: fjall
  KV-separation; reducing required copies. The intent store's share was
  fixed (#269: epoch-partitioned, +42% sustained confirmed); the rest is
  open.
- **Read availability collapses under sustained cloud-rate ingest at
  volume (#261)**: GETs fail (not just slow) while millions of writes
  of apply backlog drain; reads on settled data are clean (68 k op/s
  local at 1 M objects). Error class capture pending (needs cloud-rate
  arrival). Release-gating for mixed sustained workloads.
- **Replication catch-up frame cap (#255): FIXED** — byte-budgeted
  batches + env escape hatches + restart-under-volume BDD guard.
- Local dev boxes are device-bound: single consumer NVMe saturates at
  ~1/15th of the logical write rate; absolute local numbers are not
  comparable to cluster hardware.
