# Kiseki Formal Verification Suite (`anneal.rs` + Lean 4)

This directory contains Kiseki's machine-checked formal verification suite combining:

1. **24 In-Place Rust MIR Verification Units** built with Google's [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`), capturing compiled MIR directly from **153 production functions** under `crates/` and replaying total-correctness proofs inside a standalone, sandboxed Lean 4.35.0 kernel (`linux_bwrap`, ExecSeal Tier 1) with **zero duplicated `.rs` files** in `verification/`.
2. **5 Mechanized Lean 4 Distributed Protocol & Crash-Recovery Modules** (`verification/protocols/`) proving **24 state-machine and crash-recovery theorems** across quorum intersection, decoupled write durability, out-of-order chunk refcount convergence, block-journal mid-apply crash recovery, per-shard hydrator compaction-gap safety, and dynamic shard split/merge/drain protocols — independently replayed through `leanexport` + `nanoda_bin`.

Together, the suite provides formal proof coverage across **all 19 invariant families** defined in [`specs/invariants.md`](../specs/invariants.md). For the full architectural overview, spec-first methodology, memory/FFI contracts, and trust boundary documentation, see [`docs/architecture/formal-verification.md`](../docs/architecture/formal-verification.md).

---

## 1. In-Place Rust MIR Units (`verification/inplace_*/`)

All 24 in-place Anneal units (153 proven production functions) pass standalone Lean 4 kernel replay (`[6/6]`) with **`0 sorry`**, **`taint_reasons: []`**, and only Lean's standard propositional extensionality axiom (`[propext]`).

> **Reachability caveat.** A receipt proves a theorem about a captured function
> body. It says nothing about whether production code ever *calls* that body, so
> the 153 figure is the size of the proven set, **not of the protected surface**.
>
> Of the 145 `pub fn` items across the 21 `*_kernel.rs` modules, **119 are
> referenced from workspace `src/`** and 26 have no caller anywhere. Those 26
> are tracked line-by-line in
> [`kernel-coverage-allow.txt`](kernel-coverage-allow.txt) and gated by
> [`kernel-coverage.py`](kernel-coverage.py) (`make kernel-coverage`, step
> `[5/5]` of `verify.sh`, and its own CI job), which fails on any *new* orphan
> and on any allowlist entry that has gone stale. The list is a burn-down: wire
> the function into its call path and delete its line, or drop the function and
> its spec.
>
> **Being referenced is still not being enforced.** The 2026-12-11 boundary
> audit found rules that pass that check while their *only* caller is itself a
> function nothing invokes — the proven rule sits behind a dead wrapper, so the
> shipped system does not apply it. Four such cases were shipping blockers.
> `kernel-coverage.py --report` lists these depth-2 candidates; they are
> reported but deliberately **not** gated, because the regex call-graph is too
> coarse to block on (trait dispatch collapses by name, binaries are not
> modelled), so the list contains false positives and must be read by hand.
> The gate's current summary line reports the split: of the 119 referenced,
> **8 are reachable only through a wrapper nothing calls** and **29 only from
> test code**. Phase 22b of `specs/implementation/enforcement-parity.md`
> replaces the fixed depth-2 heuristic with reachability to a declared root
> set and makes it gating.
>
> Treat "153 verified functions" as a statement about proofs, and this section
> as the statement about coverage.

| # | Unit Directory | Mode & Profile | Live Production Rust Target | Invariants & ADRs Verified | Verdict |
|---|----------------|----------------|-----------------------------|----------------------------|---------|
| 1 | `inplace_shard_inline_threshold/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-log/src/shard_inline_threshold.rs` (1 fn) | **`I-SF1`**, **`ADR-030 §3`**: `[floor, ceiling]` clamp envelope, exact interior `avail / proj` quotient, `proj = 0` safety | `selected_unit_verified` |
| 2 | `inplace_pool_capacity_thresholds/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-chunk/src/device.rs` (6 fns) | **`I-C5`**, **`I-D3`**, **`ADR-024`**, **`ADR-048`**: NVMe `(75,85,92,97)` & HDD `(85,92,97,99)`, 5-state `PoolHealth`, client vs internal write admission, SMART wear/sector evacuation | `selected_unit_verified` |
| 3 | `inplace_format_versioning/` | `selected_unit` (`UnitTheoremV2`) | `crates/kiseki-common/src/versioning.rs` (1 fn) | **`I-CP3`**, **`ADR-004`**: Rolling-upgrade wire-format compatibility (`Compatible`, `ForwardCompatible`, fail-closed `Incompatible`) | `selected_unit_verified` |
| 4 | `inplace_time_and_skew_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/time_kernel.rs` (6 fns) | **`I-T5`**, **`I-T6`**, **`I-T7`**: Joint HLC strict lexicographic monotonicity & ceiling detection; overflow-free clock-skew classification & write refusal | `crate_verified` |
| 5 | `inplace_block_extent_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-block/src/extent_kernel.rs` (5 fns) | **`I-C7`**, **`ADR-029`**: Overflow-immune `Extent` bounds, saturating end, bidirectional adjacency, and interval-union merge | `crate_verified` |
| 6 | `inplace_log_shard_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-log/src/shard_kernel.rs` (4 fns) | **`I-O6`**, **`F-O6`**, **`I-L4`**, **`I-A4`**, **`ADR-033/034`**: 7-state `ShardState` write gate, busy mutex, multi-consumer + audit GC watermark floor | `crate_verified` |
| 7 | `inplace_node_drain_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/node_drain_kernel.rs` (7 fns) | **`I-N1`..`I-N7`**, **`I-SF3`**, **`I-SF4`**, **`ADR-035`**: 5-state node lifecycle matrix, RF-floor drain gate, caught-up learner promotion, migration concurrency cap | `crate_verified` |
| 8 | `inplace_client_ffi_kernel/` | `selected_unit` (`UnitTheoremV2` FFI) | `crates/kiseki-client/src/ffi_kernel.rs` (3 `extern "C"` fns) | **`I-B2`**, **`I-B4`**, **`ADR-043`**: C-ABI non-null handle/pointer check, `(ptr, len)` slice guard, `u64` out-pointer read-after-write & disjointness frame law across all 8 FFI exports | `selected_unit_verified` |
| 9 | `inplace_block_alloc_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-block/src/block_alloc_kernel.rs` (6 fns) | **`I-C7`**, **`I-C8`**, **`ADR-029`**: Power-of-two block alignment, free-range bounds, split-remainder conservation, dual-superblock magic/version/generation check | `crate_verified` |
| 10 | `inplace_crush_placement_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-chunk/src/crush_placement_kernel.rs` (7 fns) | **`I-C3`**, **`I-C4`**, **`I-C6`**, **`I-C9`**, **`I-D1`..`I-D5`**, **`ADR-024/048`**: Distinct-device fragment placement, removed-device index lifting, 3-band inline/slab/direct routing, device lifecycle & safe removal | `crate_verified` |
| 11 | `inplace_inline_budget_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/inline_budget_kernel.rs` (5 fns) | **`I-L7`**, **`I-L9`**, **`I-SF2`**, **`I-SF7`**, **`ADR-030`**: System-disk soft/hard metadata pressure clamp (`FLOOR = 128 B`) and Raft inline MiB/s throughput guard | `crate_verified` |
| 12 | `inplace_shard_topology_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/shard_topology_kernel.rs` (6 fns) | **`I-L10`**, **`I-L11`**, **`I-L12`**, **`I-L15`**, **`I-SF4`**, **`ADR-033`**: Initial shard formula `max(4, ceil(1.5*N))`, ratio floor, round-robin leader tie-break, `[start, end)` key routing, `[2h, 24h]` backoff | `crate_verified` |
| 13 | `inplace_split_merge_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-log/src/split_merge_kernel.rs` (7 fns) | **`I-L6`**, **`I-L8`**, **`I-L13`**, **`I-L14`**, **`I-O1`**, **`I-O2`**, **`I-O5`**, **`ADR-034/040`**: 3D shard ceiling split trigger, unpruned replay gate, cross-shard `EXDEV`, `< 25%` 24h merge admission, HLC tie-break order | `crate_verified` |
| 14 | `inplace_tenant_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-control/src/tenant_policy_kernel.rs` (9 fns) | **`I-T1`..`I-T4c`**, **`I-X1`**, **`I-K9`**, **`I-K14`**, **`I-O3`**, **`I-C2b`**: 128-bit tenant isolation, `AccessRequest` lifecycle & expiry, hierarchical quota, compliance staleness floor & compression veto, retention-hold GC veto | `crate_verified` |
| 15 | `inplace_key_epoch_dedup_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` (7 fns) | **`I-K1`..`I-K8`**, **`I-K10`..`I-K12`**, **`I-X2`**, **`I-CP2`**, **`ADR-044`**: Rotation epoch window, strictly monotonic rotation, atomic DEK re-wrap switch, crypto-shred compliance gate, dedup policy admission, circuit breaker | `crate_verified` |
| 16 | `inplace_view_pin_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-view/src/view_pin_kernel.rs` (6 fns) | **`I-V1`..`I-V4`**, **`I-CS2`**, **`I-CS3`**: Positive MVCC pin TTL clamp, expiry & sequence protection, bounded-staleness read window, monotonic view watermark & `Building -> Ready` transition | `crate_verified` |
| 17 | `inplace_audit_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-audit/src/audit_policy_kernel.rs` (6 fns) | **`I-A1`..`I-A6`**: Strictly monotonic audit sequence, coherent tenant export filter, cluster-admin tenant anonymization, audit GC consumer watermark & safety-valve gap marker | `crate_verified` |
| 18 | `inplace_advisory_telemetry_budget_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-advisory/src/telemetry_budget_kernel.rs` (8 fns) | **`I-WA5`**, **`I-WA8`**, **`I-WA15`**, **`I-WA16`**, **`I-WA17`**, **`ADR-020/021`**: `k >= 5` anonymity floor, covert-channel payload/delay bucketing, batched audit flush, hint payload & token-bucket rate caps | `crate_verified` |
| 19 | `inplace_advisory_workflow_policy_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/advisory_policy_kernel.rs` (9 fns) | **`I-WA1`..`I-WA4`**, **`I-WA6`**, **`I-WA7`**, **`I-WA9`..`I-WA14`**, **`I-WA18`**: Hierarchical hint budgets, `Enabled/Draining/Disabled` opt-out lifecycle, strict monotonic phase ring, capability ceiling, uniform `SCOPE_NOT_FOUND` anti-oracle | `crate_verified` |
| 20 | `inplace_client_cache_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-client/src/client_cache_kernel.rs` (10 fns) | **`I-CC1`..`I-CC12`**, **`I-O4`**, **`ADR-031`**: L1/L2 cache epoch & revocation check, 30s metadata TTL, 5s disconnect & crypto-shred cache wipe, shred detection latency bound, `CacheMode` compliance override, staging caps | `crate_verified` |
| 21 | `inplace_spiffe_san_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-common/src/spiffe_san_kernel.rs` (8 fns) | **`I-Auth1`..`I-Auth4`**, **`I-K13`**, **`I-B1`**, **`I-B3`**, **`I-NG4`**, **`ADR-042`**: RFC 3986 percent-decode normalization, control/slash/NUL smuggling rejection, unique tenant SAN rule, non-empty `[1, 256]` idempotency key | `crate_verified` |
| 22 | `inplace_pnfs_security_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-gateway/src/pnfs_security_kernel.rs` (7 fns) | **`I-PN1`..`I-PN8`**, **`ADR-038`**: Dual-opt-in NFS plaintext gate + single-tenant cap + halved 60s TTL, 8-op DS allowlist, constant-time `fh4` MAC + expiry check, active-node layout eligibility | `crate_verified` |
| 23 | `inplace_native_gateway_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-proto/src/native_gateway_kernel.rs` (10 fns) | **`I-NG1`..`I-NG17`**, **`ADR-042`**, **`ADR-047`**: Trusted-compute dual opt-in, `sync_apply` POSIX vs async surface selection, stream cap, fenced-write precedence (`lease -> epoch`), stream framing FSM, monotonic inode, CXI pre-decode DoS guard | `crate_verified` |
| 24 | `inplace_fuse_safety_kernel/` | Whole-module `crate` (`CrateTheorem`) | `crates/kiseki-fuse/src/fuse_safety_kernel.rs` (9 fns) | **`I-FUSE-1`..`I-FUSE-8`**, **`ADR-043`**: Exactly-once `ReplySlot` finalization & `EIO` drop fallback, panic/cancel isolation & guaranteed `in_flight` slot release, `ZeroOnCancel` drop zeroization, non-blocking `EAGAIN` backpressure, watchdog recovery | `crate_verified` |

---

## 2. Distributed Protocol & Crash-Recovery Proofs (`verification/protocols/`)

Multi-node Raft message interleavings, out-of-order RPC arrivals, and mid-flush power failures are modeled and proved as mechanized Lean 4.35.0 state machines (`0 sorryAx`, constructive `[propext, Quot.sound]` axioms, replayed by `nanoda_bin`):

| # | Lean 4 Module | Invariants & ADRs Verified | Key Mechanized Theorems |
|---|---------------|----------------------------|-------------------------|
| 1 | `protocols/DecoupledAckRaft.lean` | **`I-L1`**, **`I-L2`**, **`I-L3`**, **`I-L5`**, **`I-CS1`**, **`I-NG2`**, **`I-NG16`**, **`ADR-047`** | `quorum_intersection_nonempty`, `acked_write_survives_in_every_recovery_quorum`, `committed_log_entry_immutable`, `step_preserves_invariant` (all-or-nothing multi-chunk visibility), `posix_sync_commit_immediately_visible` |
| 2 | `protocols/ChunkRefcountConvergence.lean` | **`I-C1`**, **`I-C2`**, **`I-C2b`**, GH `#241` | `applyTrace_preserves_digest`, `refcount_converges_order_independently` (`pending_decrements` drains to `0` and `liveRefcount = adds - decs` under arbitrary arrival order), `early_decrement_commutes_with_create`, `gc_eligible_iff_zero_net_refs_and_no_holds` |
| 3 | `protocols/BlockJournalCrash.lean` | **`I-C8`**, **`ADR-029`** | `applyOp_idempotent`, `crash_mid_apply_recovery_exact` (crashing after any partial bitmap flush `k` and wiping volatile memory recovers the exact target bitmap and free-list complement), `replay_batch_idempotent` |
| 4 | `protocols/HydratorCompactionGap.lean` | **`I-CP1`**, **`I-CP4`**, **`I-CP5`**, **`I-CP5b`**, **`I-CP6`**, **`I-V1`**, **`I-V2`**, **`I-X3`**, **`ADR-040`** | `empty_read_deltas_never_false_halts` (`I-CP5b`), `positive_gap_evidence_halts` (`I-CP5`), `batch_commit_preserves_replay_prefix`, `halt_noninterference_across_shards` (`I-CP4`), `transient_retry_bounded_and_promotes` (`I-CP6`) |
| 5 | `protocols/TopologyDrainAndMerge.lean` | **`I-N3`**, **`I-N5`**, **`I-L14`**, **`I-L15`**, **`I-O1`**, **`I-SF3`**, **`I-SF5`**, **`I-SF6`**, **`I-PN5`**, **`I-PN9`** | `stepMigration_preserves_rf_floor`, `eviction_implies_all_shards_replaced_and_at_rf`, `split_range_exact_partition`, `mergeDeltasByHlc_preserves_sorted`, `inline_redb_gc_preserves_all_live_deltas`, `topology_event_or_lag_always_evicts_affected_layout` |

---

## Directory Layout

```text
verification/
├── README.md                                      # Suite overview & quickstart (zero .rs duplication)
├── batch.json                                     # Anneal batch manifest (schema_version 1, all 24 MIR units)
├── verify.sh                                      # End-to-end gate: [1/5] zero-dup, [2/5] Anneal batch, [3/5] receipt audit, [4/5] protocols + kernel replay, [5/5] kernel reachability
├── kernel-coverage.py                             # Gate [5/5]: every verified kernel fn must have a production caller
├── kernel-coverage-allow.txt                      # Burn-down list of verified-but-unreachable kernel fns (30)
├── inplace_shard_inline_threshold/                # Unit 1:  crates/kiseki-log/src/shard_inline_threshold.rs
├── inplace_pool_capacity_thresholds/              # Unit 2:  crates/kiseki-chunk/src/device.rs
├── inplace_format_versioning/                     # Unit 3:  crates/kiseki-common/src/versioning.rs
├── inplace_time_and_skew_kernel/                  # Unit 4:  crates/kiseki-common/src/time_kernel.rs
├── inplace_block_extent_kernel/                   # Unit 5:  crates/kiseki-block/src/extent_kernel.rs
├── inplace_log_shard_kernel/                      # Unit 6:  crates/kiseki-log/src/shard_kernel.rs
├── inplace_node_drain_kernel/                     # Unit 7:  crates/kiseki-control/src/node_drain_kernel.rs
├── inplace_client_ffi_kernel/                     # Unit 8:  crates/kiseki-client/src/ffi_kernel.rs
├── inplace_block_alloc_kernel/                    # Unit 9:  crates/kiseki-block/src/block_alloc_kernel.rs
├── inplace_crush_placement_kernel/                # Unit 10: crates/kiseki-chunk/src/crush_placement_kernel.rs
├── inplace_inline_budget_kernel/                  # Unit 11: crates/kiseki-common/src/inline_budget_kernel.rs
├── inplace_shard_topology_kernel/                 # Unit 12: crates/kiseki-control/src/shard_topology_kernel.rs
├── inplace_split_merge_kernel/                    # Unit 13: crates/kiseki-log/src/split_merge_kernel.rs
├── inplace_tenant_policy_kernel/                  # Unit 14: crates/kiseki-control/src/tenant_policy_kernel.rs
├── inplace_key_epoch_dedup_kernel/                # Unit 15: crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs
├── inplace_view_pin_kernel/                       # Unit 16: crates/kiseki-view/src/view_pin_kernel.rs
├── inplace_audit_policy_kernel/                   # Unit 17: crates/kiseki-audit/src/audit_policy_kernel.rs
├── inplace_advisory_telemetry_budget_kernel/      # Unit 18: crates/kiseki-advisory/src/telemetry_budget_kernel.rs
├── inplace_advisory_workflow_policy_kernel/       # Unit 19: crates/kiseki-common/src/advisory_policy_kernel.rs
├── inplace_client_cache_kernel/                   # Unit 20: crates/kiseki-client/src/client_cache_kernel.rs
├── inplace_spiffe_san_kernel/                     # Unit 21: crates/kiseki-common/src/spiffe_san_kernel.rs
├── inplace_pnfs_security_kernel/                  # Unit 22: crates/kiseki-gateway/src/pnfs_security_kernel.rs
├── inplace_native_gateway_kernel/                 # Unit 23: crates/kiseki-proto/src/native_gateway_kernel.rs
├── inplace_fuse_safety_kernel/                    # Unit 24: crates/kiseki-fuse/src/fuse_safety_kernel.rs
├── protocols/                                     # Mechanized Lean 4.35.0 distributed protocol & crash proofs
│   ├── lean-toolchain                             # Pinned leanprover/lean4:v4.35.0
│   ├── DecoupledAckRaft.lean                      # Quorum intersection, ADR-047 durability, I-L3/I-L5/I-NG16
│   ├── ChunkRefcountConvergence.lean              # Out-of-order refcount parking & GC convergence (I-C1/I-C2/I-C2b)
│   ├── BlockJournalCrash.lean                     # Mid-apply redb journal crash recovery & idempotence (I-C8)
│   ├── HydratorCompactionGap.lean                 # Atomic hydrator progression & no-false-halt (I-CP1..6, ADR-040)
│   ├── TopologyDrainAndMerge.lean                 # Voter drain RF floor, split partition, HLC merge, bus lag (I-N3/5, I-L14/15, I-PN5/9)
│   └── AllProtocols.lean                          # Umbrella entrypoint & #print axioms audit
└── receipts/                                      # Machine-verifiable Anneal Receipt v3 JSON artifacts (24 files)
```

---

## Reproducing Verification Locally

### Prerequisites

1. Linux x86_64 with `bwrap` (`bubblewrap`) and `python3` installed for Anneal's ExecSeal Tier 1 sandbox and receipt/axiom auditing.
2. Install `cargo-anneal` (`v0.2.0-alpha.17`) and provision its pinned `rustc` + Lean 4.35.0 toolchain (including `leanexport` and `nanoda_bin`):
   ```bash
   cargo install --locked cargo-anneal@0.2.0-alpha.17
   cargo anneal setup
   ```

### Run the Full Suite (24 MIR Units + Receipt Audit + 5 Protocol Proofs)

```bash
make verify-lean
# or directly:
./verification/verify.sh
```

### Run Only the Distributed Protocol Proofs (~1 second)

```bash
./verification/verify.sh --protocols-only
```

### Run a Single Anneal MIR Unit

```bash
cargo anneal verify \
  --request verification/inplace_fuse_safety_kernel/request.json \
  --receipt-out verification/receipts/inplace_fuse_safety_kernel.receipt.json
```
