# Performance Optimization Backlog

> **Implementation reference (ist), not verified against the code.** This page describes
> how the current build is run: its names, paths, ports, flags and figures were taken from the
> code when the page was written and have not been re-checked since. What the system must
> guarantee is stated in `specs/` and the [architecture](../../docs/architecture/overview.md) pages;
> where this page disagrees with them, they win.

Optimizations discovered during the 2026-05-05 in-process spike but not
shipped. Captured here so if a future change lands in the same code
path, the relevant items can be picked up at the same time without a
fresh investigation.

> ## ⚠ Hardware and date, because this whole file is one profile
>
> **Every number in this file comes from the 2026-05-05 in-process
> `kiseki-profile` spike on a single dev workstation (16 cores, no
> network, no quorum, no replication).** None of it was measured on a
> cluster. In-process op/s from this spike are not comparable to the
> GCP `default` numbers in [`README.md`](../../docs/performance/README.md) — different
> hardware, different path, different units of work.
>
> **Re-checked 2026-12-13: B1's premise is false against the code, and
> the ranking claim built on it is superseded.** See the note on B1
> below. The write-path binder on the last measured GCP binary
> (2026-06-10, `default`) is one: the intent fan (`intent_fan_inner`,
> 12.0 ms), nested inside the 13.5 ms `composition_record` span, leaving
> ~1.5 ms composition-specific
> ([`2026-12-14-write-envelope-matrix.md`](https://github.com/witlox/kiseki/blob/main/specs/performance/2026-12-14-write-envelope-matrix.md) §1).
> It is not a B-item, and every remaining B-item is a sub-millisecond
> micro-optimisation against a path whose binder is measured in
> milliseconds. **Treat this file as a parked micro-optimisation list,
> not as a perf plan.**

Cross-reference: `docs/performance/README.md` (top-level perf state,
post-spike numbers) and the analyst handoff at
`specs/escalations/2026-05-05-analyst-handoff-adr-042-native-gateway.md`.

## Already shipped (2026-05-05 spike)

For context — what's already in the tree and what gain it carried:

| # | Change | Crate(s) | Gain |
|---|---|---|---:|
| S1 | `DecryptCache` TTL + Zeroize-on-evict + `wipe_decrypt_cache()` API for crypto-shred signal pathway. F-CC3 contract enforced. | kiseki-gateway | Security, not perf |
| S2 | Dedup short-circuit on writes: gateway calls `try_increment_if_exists(chunk_id)` before sealing — skips HKDF + AEAD + RNG on dedup hits. | kiseki-gateway, kiseki-chunk | Per-PUT HKDF saved on dedup hits |
| S3 | New trait method `try_increment_if_exists` (single critical section vs two-step `refcount` + `increment_refcount`). Implemented on `ChunkStore` and proxied through `ClusteredChunkStore`. | kiseki-chunk, kiseki-chunk-cluster | One round-trip per dedup-hit write instead of two |
| S4 | **Bugfix**: long-standing double-increment of refcount on dedup-hit writes. `ChunkStore::write_chunk` already increments internally on dedup, but the gateway's `else` branch was calling `increment_refcount` again. Fixed via the pre-seal short-circuit; the seal-then-write race-fallback path no longer re-increments. | kiseki-gateway | Correctness |
| S5 | `SyncBridge` (kiseki-chunk async wrapper): swapped `tokio::sync::Mutex` + `spawn_blocking` → `parking_lot::Mutex` + inline call. Unified with the briefly-introduced `FastBridge`. | kiseki-chunk | ~30 % of PUT-path CPU recovered |
| S6 | Namespace metadata cache (`Arc<RwLock<HashMap<NamespaceId, NamespaceMeta>>>`) on `InMemoryGateway`. Lock-free read-only check on the simple non-conditional write path eliminates one mutex round-trip. | kiseki-gateway | One mutex round-trip eliminated per PUT |
| S7 | `Arc<Mutex<CompositionStore>>` (gateway) + `Arc<Mutex<CompositionStore>>` (hydrator): `tokio::sync::Mutex` → `parking_lot::Mutex`. Audit confirmed no `.await` is held inside the lock. The `delete` path was restructured to release the guard across the Raft emit + re-acquire for the local delete. | kiseki-gateway, kiseki-composition | Lock acquisition cost dropped from ~28 % to ~3 % of PUT-path CPU |
| S8 | Promoted `parking_lot::Mutex<ChunkStore>` → `parking_lot::RwLock<ChunkStore>` in `SyncBridge`. Read methods (`read_chunk`, `refcount`, `list_chunk_ids`, `read_fragment`, `list_fragments`, `snapshot_pools`) take a read lock; writes take a write lock. Trait bound tightened to `T: ChunkOps + Send + Sync + 'static`. Was B7. | kiseki-chunk | Read parallelism on mixed workloads |
| S9 | **Correctness fix**: S3 `If-None-Match: *` raced between the conditional check and the create+bind_name. Two concurrent PUTs with the same name + If-None-Match could both succeed before. The conditional check is now folded into the create critical section, restoring atomicity AND eliminating one composition-mutex acquire on the conditional path. Was B6. | kiseki-gateway | Correctness + one fewer lock acquire |
| S10 | Removed `#[tracing::instrument]` from `write` / `read` / `delete` hot-path methods. Phase histograms cover the observability surface; per-call span machinery was a measurable per-op cost on the in-process flamegraph. Was B3. | kiseki-gateway | <5 % per-call CPU |
| S11 | Dropped eager-format `tracing::debug!` calls from per-PUT and per-chunk hot paths (`?chunk_id` in pieces loop, `entry`/`success` markers, `composition created (pre-Raft)`). `tracing::warn!` paths preserved. Was B9. | kiseki-gateway | <2 % per-call CPU |

End state: PUT 20 089 op/s → **82 k op/s** (4× lift, **1.53× read/write ratio** — at the user's 1.5× target). *In-process, single dev workstation, 2026-05-05.* (Item 3 under "What to do with this backlog" quotes **1.74×** for the same spike — one of the two is a typo and the spike log would have to settle it; the ratio on real hardware is neither: 296.8 k GET / 22.3 k PUT ≈ **13×** on GCP `default`, 2026-06-10.)

## Not shipped — performance backlog

If a future change touches any of these areas, consider also picking up
the corresponding item below.

### B1 ~~(largest remaining lift)~~ — `CompositionStore` HashMap → DashMap · ⚠️ **PREMISE FALSE; effectively superseded**

> **Checked 2026-12-13.** The "single Mutex-protected HashMap" this item
> is built on no longer exists. `CompositionStore` carries sharded
> `name_locks: Box<[parking_lot::Mutex<()>; NAME_LOCK_SHARDS]>` and
> `id_locks: Box<[parking_lot::Mutex<()>; ID_LOCK_SHARDS]>`
> (`crates/kiseki-composition/src/composition.rs:838,846`, constructed at
> `:1100-1107`, taken per-operation at `:1305,1410,1573,1770,1868,…`),
> plus an `RwLock` namespace map and an LRU read-cache. `roadmap.md`'s
> 2026-05-28 code audit reached the same conclusion independently.
>
> **What remains is not shardable**: the I-CP1-mandated single fjall
> write batch (`last_applied_seq` + state changes atomic —
> `crates/kiseki-composition/src/persistent/fjall.rs:583,675-678`) cannot
> be sharded away without breaking crash-consistency.
>
> **And the live cost in this area is a different one.** Journal-mutex
> contention on a shared fjall `Database` is real — probe 4
> (`fsync_isolation.rs::measure_shared_database_amortisation_under_concurrent_writers`,
> 2026-12-14) measures it linear in writer count (5.47 → 42.93 ms, 1 → 8
> writers) — and the named lever is **KV separation / sharding the
> small-object store into N Databases**, a storage-layout change, not a
> map swap. (The 13.5 ms `composition_record` figure is **not** evidence
> for it: that span encloses the 12.0 ms fan, leaving ~1.5 ms
> composition-specific — retracted reading in
> [`specs/escalations/2026-08-27-write-path-to-half-read.md`](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-08-27-write-path-to-half-read.md) §4.)
> Do not pick up B1 expecting to move write latency.

**Where**: `kiseki-composition::composition::CompositionStore` (the
`HashMap<CompositionId, Composition>` and the `name_index` map).

**Why** (2026-05-05 reading, premise since falsified): The post-spike
flamegraph shows ~30 % of PUT-path CPU is in
`CompositionStore::create` + downstream HashMap insert. With 16
concurrent writers on a single Mutex-protected HashMap, all inserts
serialize even though the keys never collide (composition_ids are
fresh UUIDs). A sharded HashMap (`DashMap` or per-shard `RwLock<HashMap>`)
lets parallel inserts proceed.

**Expected lift**: ~~+30 % on PUT under contention; pushes us through
100 k op/s in-process floor.~~ Unknown — the sharding it proposes is
already present in a different form.

**Effort**: 1 day. **Risk**: Medium.

**Constraints / risks**:
- DashMap's API differs from HashMap in subtle places (e.g. iteration
  doesn't lock the whole map; entry-API guards have different
  drop-order semantics). Every call site needs review.
- The persistent backend (fjall-backed `FjallStorage`, ADR-040 with the
  ADR-022 rev-2 engine swap — `kiseki-composition::persistent::fjall`)
  sits *behind* the in-memory `CompositionStore`. The DashMap change is
  at the `MemoryStorage` layer. **The two follow-on targets this bullet
  named are gone**: `FjallStorage` carries no write-behind queue (fjall
  batches natively; `persistent/fjall.rs:35-40`) and no
  `parking_lot::RwLock<HashMap>` overlay — the struct is five keyspaces
  plus a `sync_per_write` flag (`persistent/fjall.rs:143-170`).
- The hydrator's `apply_hydration_batch` (`kiseki-composition::hydrator`)
  takes the composition mutex and applies a batch atomically. Sharding
  changes "atomic batch" semantics to "atomic per-key with eventual
  cross-key visibility." Audit the hydrator's invariants (especially
  I-CP1) for whether per-key atomicity is sufficient.

### B2 — Per-thread metric counters

**Where**: `kiseki-gateway::mem_gateway::InMemoryGateway` —
`requests_total: AtomicU64`, `bytes_written: AtomicU64`,
`bytes_read: AtomicU64`, `workflow_ref_writes: [AtomicU64; 3]`.

**Why**: Every PUT does ~6 `AtomicU64::fetch_add` ops on shared
counters. With 16 workers on the same cache line, this causes ping-
pong on the L1 cache line (false sharing). The flamegraph shows it as
distributed cost across many sites; not individually large but
cumulative.

**Expected lift**: <5 % on the in-process driver. Larger on multi-
socket systems where cross-socket atomic ops are slower.

**Effort**: 0.5 day. **Risk**: Low.

**Implementation hint**: replace each `AtomicU64` with
`Arc<[CachePadded<AtomicU64>]>` (one per CPU, indexed by
`thread_local!` or `std::thread::current().id()`); `fetch_add` on the
local slot; metric exporter sums across all slots at scrape time.
The `crossbeam-utils::CachePadded` wrapper is the canonical fix.

### B3 — `#[tracing::instrument]` on hot-path methods ✅ **Picked up 2026-05-05** (S10 above)

Removed from `write` / `read` / `delete` on `InMemoryGateway`. Multipart and admin methods retain instrumentation since their per-op cost dominates the span overhead. **Persistent-store methods cleared 2026-05-28** — `ChunkStore::{read_chunk,write_chunk}` and `ClusteredChunkStore::{read_chunk_ec,write_chunk_ec}` carried `#[instrument]` + per-op `debug!` on the per-chunk read/write path *every protocol funnels through* (the GET fast path especially). Since no `release_max_level_*` cap is set, disabled callsites still cost the runtime level-check + icache footprint; span machinery is the heaviest. `warn!`/`error!` preserved.

### B4 — Pre-allocate Vec capacities on the write path · ⚠️ **largely a no-op**

> `roadmap.md`'s 2026-05-28 code audit found the cited allocation
> (`landed.iter().map().collect()`) already pre-sizes via `size_hint`.
> Expected lift was already "<2 %"; the real figure is nearer zero.


**Where**: `InMemoryGateway::write` — `let mut landed: Vec<ChunkLanded>`
is `with_capacity(pieces_len)`, but other allocations
(`emit_params.3.clone()` for chunk_ids, `chunk_ids = ...iter().map(...).collect()`)
do fresh allocations per PUT.

**Why**: Allocator pressure under high concurrency.

**Expected lift**: <2 %.

**Effort**: <30 minutes. **Risk**: None.

### B5 — DEK cache (separate ADR-04X)

Captured in `specs/escalations/2026-05-05-analyst-handoff-adr-042-native-gateway.md`
open question 8. Avoid HKDF on every read for the hot-chunk read-
repeat workload (HPC training loops re-reading the same chunks).

**Expected lift**: ~10 % on read-heavy workloads with low chunk
diversity (training datasets), zero on cold reads.

**Effort**: 1–2 days. **Risk**: Medium-High — security-relevant.
Must follow the same discipline as the plaintext cache (Zeroize,
TTL, crypto-shred-wipe signal). Requires its own ADR amending
ADR-002 / ADR-011.

### B6 — Two compositions.lock() acquisitions per PUT — collapse to one ✅ **Picked up 2026-05-05** (S9 above)

Side benefit: the conditional check is now race-free against concurrent writers to the same name (S3 If-None-Match: * atomicity restored). The previous code had a real race window between the check and the create.

### B7 — Read-mostly RwLock on the chunk store ~~?~~ ✅ **Picked up 2026-05-05** (S8 above)

### B8 — Composition record encoding lazy on persistent backend

**Where**: `kiseki-composition::persistent::fjall::FjallStorage::put`
(`persistent/fjall.rs:327`). The write-behind queue this item's second
target named (`commit_snapshot_to_redb`) no longer exists — the ADR-022
rev-2 fjall backend batches natively instead.

**Why**: Every put encodes the `Composition` via `encode_composition`
(a 1-byte version prefix + `postcard::to_stdvec`,
`persistent/encoding.rs:19-22`) before the keyspace insert, so the
encode sits inline on the write path. It could be amortized by batching
multiple puts in one encode pass.

**Expected lift**: Marginal — with the write-behind drainer gone there
is no longer an "off the hot path" variant to compare against.

**Effort**: 0.5 day. **Risk**: Low.

### B9 — `tracing::debug!` macro expansion in hot paths ✅ **Picked up 2026-05-05** (S11 above)

Hot-path debug calls deleted entirely (entry / success / per-chunk markers / pre-Raft commit). `tracing::warn!` paths preserved — those signal real problems, not steady-state. Phase histograms cover the observability surface; for ad-hoc debugging set `RUST_LOG=kiseki_gateway=trace` and exercise the relevant non-hot endpoints.

### B10 — `compositions.log().cloned()` in the write path

**Where**: `InMemoryGateway::write` at the end of the create critical
section.

**Why**: Every PUT clones the `Option<Arc<dyn LogOps + Send + Sync>>`
out of the composition store. The Arc clone is cheap (atomic
reference bump) but it's still on every PUT. If the gateway cached
the log handle separately (set once at construction), the clone could
be eliminated.

**Expected lift**: <1 %.

**Effort**: <1 hour. **Risk**: Low.

---

## What to do with this backlog

1. **If you're already touching one of these code paths** for a
   different reason, look up the corresponding entry and fold the
   optimization in. The marginal cost is low when the surrounding
   code is already in flight; the marginal cost is high if you
   schedule it standalone.
2. **If a future perf measurement shows a specific hot frame** that
   matches one of these areas, the entry has the proposed fix and
   risk profile already worked out — saves the investigation step.
3. ~~**B1 (DashMap) is the only entry that meaningfully improves the
   1.74× read/write ratio** toward the WekaFS-class 1× target. The
   rest are micro-optimizations that compound but don't change the
   shape of the curve. If WekaFS-parity becomes a hard target, B1 is
   the first ADR-grade follow-up.~~ **STALE on three counts** (checked
   2026-12-13): B1's premise is false (see its note above); the ratio
   quoted here (1.74×) contradicts the 1.53× recorded for the same
   spike twenty lines up; and the real read/write ratio on cluster
   hardware is ~13× (296.8 k GET / 22.3 k PUT, 2026-06-10), which no
   entry in this file addresses. The ADR-grade follow-up that actually
   exists is **ADR-047**, not a map swap.
4. **B5 (DEK cache)** is captured separately in the architect handoff
   for ADR-042 because it requires its own security-review-grade ADR.

When picking up an item, append a "**Picked up YYYY-MM-DD by ADR-XX**"
line so this doc tracks what's still open.
