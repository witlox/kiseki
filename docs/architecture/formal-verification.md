# Formal Verification (Lean 4)

Kiseki uses [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`) and the **Lean 4** (`v4.35.0`) theorem prover to mathematically verify domain invariants, memory/FFI safety boundaries, and distributed state-machine protocols across **all 19 invariant families** in `specs/invariants.md`.

Where [ADR-037](../decisions/adr/037-test-infrastructure.md) (unit tests, property-based tests, Cucumber BDD scenarios, and multi-node fault injection) exercises runtime behavior across sampled executions, Lean 4 verification proves exhaustive mathematical correctness across **every** legal input, caller-memory layout, and protocol interleaving — with **zero code duplication** (`0` `.rs` files in `verification/`).

---

## Assurance pyramid

```
                    ┌────────────────────────────────────────┐
                    │   Lean 4 Distributed Protocol Proofs   │  Inductive invariants & crash
                    │   (verification/protocols/*.lean)      │  recovery over unbounded traces
                    ├────────────────────────────────────────┤
                    │   Lean 4 + Anneal In-Place MIR Proofs  │  Exhaustive total correctness &
                    │   (24 units, 153 live Rust functions)  │  memory frame laws over 2^64+ inputs
                    ├────────────────────────────────────────┤
                    │   BDD & Multi-Node Integration         │  End-to-end Raft, gRPC, S3, NFS &
                    │   (kiseki-acceptance, Docker Compose)  │  FUSE cluster workflows (ADR-037)
                    ├────────────────────────────────────────┤
                    │   Property & Unit Tests                │  Randomized state-space & edge
                    │   (proptest, cargo nextest)            │  sampling per crate
                    └────────────────────────────────────────┘
```

Kiseki's formal verification suite operates at two complementary layers:

1. **In-place compiled Rust MIR proofs (`verification/inplace_*/`)**: 24 Anneal units verifying **153 live production Rust functions** across 13 workspace crates (`kiseki-common`, `kiseki-block`, `kiseki-chunk`, `kiseki-log`, `kiseki-control`, `kiseki-crypto`, `kiseki-view`, `kiseki-audit`, `kiseki-advisory`, `kiseki-proto`, `kiseki-gateway`, `kiseki-fuse`, and `kiseki-client`), proving:
   - **Total termination (`¬ Diverges`)**: Every verified function terminates in a finite number of MIR steps.
   - **Absence of panics, arithmetic traps, and UB (`WellFormed`)**: No integer overflow traps, division-by-zero faults, out-of-bounds accesses, misaligned pointer dereferences, or uninitialized reads occur for any valid input.
   - **Exact relational postconditions (`Behavior` & `SatisfiesPost`)**: Return values and mutated `CallerMemory` allocations satisfy declarative specifications authored directly from `specs/invariants.md` and Kiseki's ADRs.
2. **Mechanized distributed protocol & crash-recovery proofs (`verification/protocols/`)**: 14 Lean 4 modules proving **93 inductive and trace-equivalence theorems** for multi-node quorum durability, out-of-order Raft refcount convergence, mid-apply block-journal crash recovery, per-shard hydrator compaction-gap handling, and dynamic shard split/merge/drain protocols.

---

## Verification pipeline (`rustc` MIR & protocol specs to independent Lean 4 kernels)

Anneal verifies compiled Rust **Mid-level Intermediate Representation (MIR)** directly on live `.rs` files in `crates/` rather than source-level syntax macros or copied Rust models:

```
  Production Rust (crates/*/*.rs)     Declarative Spec (Spec.lean)
            │                                     │
            ▼                                     ▼
   Pinned rustc Frontend               Preflight Audit [4/6]
   captures typed MIR                  hashes Spec.lean (SHA-256)
            │                                     │
            ▼                                     │
     Captured.lean                                │
  (Trusted.MirAst value)                          │
            │                                     │
            └──────────────┬──────────────────────┘
                           ▼
                Expected.lean + Proof.lean
             (elaborated inside linux_bwrap)
                           │
                           ▼
            Standalone Lean 4 Kernel Replay [6/6]
            (audits axioms, 0 sorry, untainted)
                           │
                           ▼
              Cryptographic Receipt v3 (.json)
```

Each Anneal unit executes six fail-closed phases inside a `bubblewrap` (`linux_bwrap`, ExecSeal Tier 1) sandbox with network access disabled:

1. **Input staging**: Resolves `request.json` (`selected_unit` or whole-module `crate` scope) against live `../../crates/...` files and pins SHA-256 source digests.
2. **MIR capture**: Compiles the Rust target with Anneal's pinned `rustc` toolchain and lowers every required callable body into a pure Lean AST (`Captured.lean`).
3. **Toolchain lock admission**: Verifies cryptographic hashes of the pinned Lean 4.35.0 toolchain, `Trusted.MirSemantics`, and proof libraries.
4. **Specification preflight**: Type-checks `Spec.lean` in isolation and commits its SHA-256 hash before `Proof.lean` is elaborated.
5. **Proof elaboration**: Elaborates `Proof.lean` against `Expected.claim`, discharging `Trusted.MirSemantics.CrateTheorem` (Profile v1 `lean-miri`) or `Trusted.MirSemantics.UnitTheoremV2` (Profile v2 `CallerMemory`).
6. **Standalone kernel replay & receipt emission**: Replays all compiled `.olean` declarations from scratch in an independent kernel checker (`leanexport` + `nanoda_bin`), verifying **`0 sorry`**, **`[propext]`**-only axioms, and **`taint_reasons: []`**, then emits a cryptographic Receipt v3 JSON artifact under `verification/receipts/`.

In parallel, `./verification/verify.sh` compiles all 5 distributed protocol modules in `verification/protocols/` with `-DwarningAsError=true`, audits `#print axioms` across all 24 exported protocol theorems (`0 sorryAx`, constructive axioms `⊆ {propext, Quot.sound}`), and replays their transitive declaration cone (`1,309` kernel declarations) through `nanoda_bin`.

---

## Spec-first methodology (avoiding "echo specs")

A formal proof only adds assurance if `Spec.lean` expresses **what Kiseki's architecture requires**, not an operational copy of how the Rust `if` / `match` branches are written. Every specification in `verification/` follows three engineering rules:

### 1. Declarative, bidirectional (`↔`) laws over unbounded `Nat`

Rust implementations operate on bounded machine integers (`u8`, `u16`, `u32`, `u64`, `u128`) using sequential control flow and saturating or checked arithmetic. By contrast, `Spec.lean` states mathematical equivalences over unbounded natural numbers (`Nat`).

For example, 5-state pool capacity classification (`I-C5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md)) is specified as simultaneous regime equivalences rather than an `if/else if` cascade:

```lean
def SatisfiesIC5AndADR024 (warn crit ro full used variantIdx : Nat) : Prop :=
  variantIdx < 5 ∧
  -- I-C5 client placement admission: accepted iff strictly below critical.
  ((variantIdx = 0 ∨ variantIdx = 1) ↔ used < crit) ∧
  -- ADR-024 internal compaction/repair headroom: accepted iff strictly below read-only.
  ((variantIdx = 0 ∨ variantIdx = 1 ∨ variantIdx = 2) ↔ used < ro) ∧
  -- ENOSPC boundary: Full iff at or above full.
  (variantIdx = 4 ↔ full ≤ used) ∧
  -- ReadOnly drain-only band [ro, full).
  (variantIdx = 3 ↔ (ro ≤ used ∧ used < full)) ∧
  -- Critical internal-headroom band [crit, ro).
  (variantIdx = 2 ↔ (crit ≤ used ∧ used < ro)) ∧
  -- Warning telemetry band [warn, crit).
  (variantIdx = 1 ↔ (warn ≤ used ∧ used < crit)) ∧
  -- Healthy normal operating band [0, warn).
  (variantIdx = 0 ↔ used < warn)
```

### 2. Multi-function relational contracts

Where a domain invariant spans multiple operations, `Spec.lean` relates them jointly:

- **Hybrid Logical Clock (`I-T5`, `inplace_time_and_skew_kernel`)**: Relates `hlc_tick_valid`, `hlc_tick_phys`, and `hlc_tick_logical` simultaneously — proving clock exhaustion occurs iff `(phys = u64::MAX ∧ logical = u32::MAX ∧ now ≤ phys)` and every valid tick strictly advances `(phys, logical)` lexicographically without regressing wall-clock time.
- **FUSE Reply & Bridge Slot Discipline (`I-FUSE-1`, `I-FUSE-2`, `I-FUSE-4`, `I-FUSE-7`, `inplace_fuse_safety_kernel`)**: Relates `reply_can_finalize`, `reply_drop_action`, `classify_bridge_outcome`, and `bridge_outcome_releases_slot` — proving unconsumed replies trigger `EIO` + counter increment on drop, consumed replies are drop no-ops, and every task outcome (`Normal`, `Panicked`, `Cancelled`) releases its `in_flight` slot.

### 3. Constructive non-vacuity witnesses

Every `Spec.lean` module includes machine-checked witness theorems proving its preconditions and relational laws are inhabited by concrete Kiseki domain values (e.g., [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) `100 MiB` inline budget defaults, [ADR-024](../decisions/adr/024-device-management-and-capacity.md) NVMe/HDD thresholds, [ADR-043](../decisions/adr/043-system-library-ffi.md) `NULL` and live aligned `CallerMemory` buffers, [ADR-038](../decisions/adr/038-pnfs-layout-and-ds-subprotocol.md) dual-opt-in NFS security states, and [ADR-043](../decisions/adr/043-system-library-ffi.md) FUSE watchdog recovery scenarios).

---

## Zero-duplication in-place architecture

Anneal's Stage 0 admission gate restricts verified units to `core` and `alloc` (rejecting external Cargo dependencies such as `tokio`, `tonic`, `serde`, `openraft`, and `fjall`). Kiseki achieves **100% zero-duplication verification** across the workspace using two complementary in-place modes:

### Mode A: Direct in-place module verification (`selected_unit`, Profile v2)

Self-contained modules inside production crates (`core`/`alloc`-only) and `unsafe extern "C"` FFI entrypoints are verified directly in place on their production `.rs` files under `crates/`. Profile v2 (`Trusted.MirSemantics.UnitTheoremV2`) models byte-level `CallerMemory`, shared references (`&self`), algebraic data types (`enum` payloads), and raw-pointer dereferences (`*const T`, `*mut T`, `*mut u64`) with explicit caller safety preconditions (`SpecsV2.safety`) and memory non-interference frame laws.

### Mode B: Leaf `*_kernel.rs` production submodules (`crate`, Profile v1 `lean-miri`)

Where pure decision logic lives alongside `serde`-, `tokio`-, or `libc`-dependent types in a crate, Kiseki places the pure arithmetic, state-machine, and validation functions in a sibling leaf submodule (`crates/<crate>/src/*_kernel.rs`) re-exported and called directly by the parent module. Compiling that production submodule in `crate` mode yields a whole-module **Profile v1 (`Trusted.MirSemantics.CrateTheorem`)** proof (`crate_verified`, covering 100% of MIR bodies in the module) connected directly to Anneal's **`lean-miri` semantic equivalence bridge**.

---

## Coverage: all 22 invariant families, 202 of 211 invariants

> **Heading corrected twice on 2026-12-14 — read the per-invariant figure,
> not the family one.** It originally read "Complete coverage across all 19
> invariant families". The catalogue then grew to **22** families (`I-TQ`
> from ADR-045, `I-SE` from ADR-048, `I-DI` from ADR-049 were promoted out
> of their ADRs), making it 19 of 22. Lean modules 6-14, added later the same
> day, gave every family coverage — so it is now 22 of 22.
>
> That round trip is the reason the family count is a poor headline: it went
> complete → incomplete → complete without the evidence underneath changing
> character. The per-invariant figure is harder to satisfy trivially:
> **202 of 211 invariants are named by some `.lean` file; 17 families are
> fully covered and 5 are partial** (`I-NG` 29/30, `I-K` 18/20, `I-FUSE`
> 6/8, `I-O` 6/9, `I-Auth` 3/4). The 9 uncovered invariants are
> deliberately not mechanized; `verification/README.md` gives the reason per
> ID. And none of modules 6-14 is bound to production Rust by an Anneal unit,
> so their share of that coverage is Specified-and-Proven, never Enforced.

### Layer 1: 24 In-Place Anneal MIR Units (`153` live production functions)

| # | Unit | Profile | Live Production Module | Invariants & ADRs | Proved Guarantees |
|---|---|---|---|---|---|
| 1 | `inplace_shard_inline_threshold` | Profile v2 | `crates/kiseki-log/src/shard_inline_threshold.rs` | `I-SF1`, [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | Output within `[floor, ceiling]`; exact `avail / proj` in interior; `proj = 0` division-by-zero freedom. |
| 2 | `inplace_pool_capacity_thresholds` | Profile v2 | `crates/kiseki-chunk/src/device.rs` | `I-C5`, `I-D3`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md) | NVMe `(75,85,92,97)` & HDD `(85,92,97,99)` constructors; 5-state `PoolHealth` (`Healthy`, `Warning`, `Critical`, `ReadOnly`, `Full`); client vs internal compaction/repair write admission; SMART wear (`>90%`) & bad-sector (`>100`) auto-evacuation. |
| 3 | `inplace_format_versioning` | Profile v2 | `crates/kiseki-common/src/versioning.rs` | `I-CP3`, [ADR-004](../decisions/adr/004-schema-versioning-and-upgrade.md) | `Compatible` iff `r = w`; `ForwardCompatible` iff `w < r`; fail-closed `Incompatible` iff `r < w` with unswapped `{ reader, writer }` fields. |
| 4 | `inplace_time_and_skew_kernel` | Profile v1 | `crates/kiseki-common/src/time_kernel.rs` | `I-T5`, `I-T6`, `I-T7` | Joint 3-fn HLC lexicographic monotonicity & `(u64::MAX, u32::MAX)` exhaustion; symmetric overflow-free `|local - remote|` skew distance; 3-band classification & write refusal above `hard_limit_ms`. |
| 5 | `inplace_block_extent_kernel` | Profile v1 | `crates/kiseki-block/src/extent_kernel.rs` | `I-C7`, [ADR-029](../decisions/adr/029-raw-block-device-allocator.md) | Overflow-immune `Extent` bounds, saturating exclusive end, exact `off_a + len_a = off_b` adjacency, bidirectional merge guard, and interval-union start offset. |
| 6 | `inplace_log_shard_kernel` | Profile v1 | `crates/kiseki-log/src/shard_kernel.rs` | `I-O6`, `F-O6`, `I-L4`, `I-A4`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md) | 7-state `ShardState` write gate (`Maintenance`, `Election`, `QuorumLost`, `Retiring` read-only) & split/merge busy mutex; multi-view + audit GC watermark floor & stalled consumer detection. |
| 7 | `inplace_node_drain_kernel` | Profile v1 | `crates/kiseki-control/src/node_drain_kernel.rs` | `I-N1`..`I-N7`, `I-SF3`, `I-SF4`, [ADR-035](../decisions/adr/035-node-lifecycle-drain.md) | 5-state node lifecycle transition matrix (`Evicted` terminal absorbency), RF-floor drain gate, voter/leader eligibility, caught-up learner promotion gate, and `max(1, N/10)` migration cap. |
| 8 | `inplace_client_ffi_kernel` | Profile v2 (FFI) | `crates/kiseki-client/src/ffi_kernel.rs` | `I-B2`, `I-B4`, [ADR-043](../decisions/adr/043-system-library-ffi.md) | `unsafe extern "C"` non-null pointer validation, `(ptr, len)` slice validation (`NULL` rejected iff `len > 0`), and `u64` out-pointer read-after-write exactness + universal disjointness frame law wired across all 8 C-ABI exports. |
| 9 | `inplace_block_alloc_kernel` | Profile v1 | `crates/kiseki-block/src/block_alloc_kernel.rs` | `I-C7`, `I-C8`, [ADR-029](../decisions/adr/029-raw-block-device-allocator.md) | Power-of-two block size (`b & (b - 1) == 0`), extent alignment, overflow-free free-range containment, allocation split conservation, and dual-superblock validation. |
| 10 | `inplace_crush_placement_kernel` | Profile v1 | `crates/kiseki-chunk/src/crush_placement_kernel.rs` | `I-C3`, `I-C4`, `I-C6`, `I-C9`, `I-D1`..`I-D5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md) | Distinct-device fragment feasibility, injective removed-device index lifting, 3-band write size routing (`Inline` / `Slab` / `DirectChunk`), prospective EC immutability, and 4-state device lifecycle (`RemoveDevice` iff `Removed`). **Two documentation defects recorded 2026-12-14, both unresolved:** (1) this row claims `I-C9`, which `specs/invariants.md` does not define — the catalogue's chunk family ends at `I-C8`, so this claim cannot be checked against any specified rule and must either be dropped or the invariant written; (2) the "4-state device lifecycle" is a four-state abstraction of a lifecycle that **both** authorities specify as five states — I-D2 (`Healthy`, `Degraded`, `Evacuating`, `Failed`, `Removed`) and ADR-050 §1 (`Active`, `Draining`, `Evacuating`, `Failed`, `Removed`, itself conflicting with I-D2 on the first two names). State which of the five the kernel collapses or omits; a bare "4-state" reads as agreement with a catalogue that says five. |
| 11 | `inplace_inline_budget_kernel` | Profile v1 | `crates/kiseki-common/src/inline_budget_kernel.rs` | `I-L7`, `I-L9`, `I-SF2`, `I-SF7`, [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | System-disk hard/soft metadata budget breach detection (`FLOOR = 128 B` override), reason-code classification, and sliding-window Raft inline MiB/s throughput guard. |
| 12 | `inplace_shard_topology_kernel` | Profile v1 | `crates/kiseki-control/src/shard_topology_kernel.rs` | `I-L10`, `I-L11`, `I-L12`, `I-L15`, `I-SF4`, [ADR-033](../decisions/adr/033-initial-shard-topology.md) | Overflow-free initial shard formula `max(4, ceil(1.5 * N))`, tenant shard request floor, ratio-floor check, deterministic lowest-`(count, NodeId)` leader tie-break, `[start, end)` key routing, and `[2h, 24h]` exponential backoff. |
| 13 | `inplace_split_merge_kernel` | Profile v1 | `crates/kiseki-log/src/split_merge_kernel.rs` | `I-L6`, `I-L8`, `I-L13`, `I-L14`, `I-O1`, `I-O2`, `I-O5`, [ADR-034](../decisions/adr/034-shard-merge.md), [ADR-040](../decisions/adr/040-persistent-metadata-stores.md) | 3D hard shard ceiling split trigger, unpruned-log replay admission (`gc_watermark <= 1`), cross-shard `EXDEV`, `< 25%` 24h adjacent merge admission with post-merge ratio floor, and total-order `(HLC, shard_id, seq)` merge comparator. |
| 14 | `inplace_tenant_policy_kernel` | Profile v1 | `crates/kiseki-control/src/tenant_policy_kernel.rs` | `I-T1`..`I-T4c`, `I-X1`, `I-K9`, `I-K14`, `I-O3`, `I-C2b` | Exact 128-bit `TenantId` equality (`hi` + `lo`), `AccessRequest` lifecycle & TTL expiry, hierarchical quota containment & overflow-free write admission, `max(view_pref, compliance_floor)` staleness, compliance compression veto, `[60s, 3600s]` key-cache TTL, and retention-hold GC veto. |
| 15 | `inplace_key_epoch_dedup_kernel` | Profile v1 | `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` | `I-K1`..`I-K8`, `I-K10`..`I-K12`, `I-X2`, `I-CP2`, [ADR-044](../decisions/adr/044-convergent-encryption-for-dedup.md) | Rotation epoch window `[min_retained, current]`, overflow-checked epoch increment, atomic DEK re-wrap completion gate, compliance-gated crypto-shredding, `DedupPolicy` ceiling enforcement, and `Closed/Open/HalfOpen` KMS circuit breaker. |
| 16 | `inplace_view_pin_kernel` | Profile v1 | `crates/kiseki-view/src/view_pin_kernel.rs` | `I-V1`..`I-V4`, `I-CS2`, `I-CS3` | Positive MVCC pin TTL clamp, overflow-free pin expiry & sequence protection (`!expired ∧ seq <= pinned_seq`), bounded-staleness read check, monotonic view watermark progression, and `Building -> Ready` lifecycle transition. |
| 17 | `inplace_audit_policy_kernel` | Profile v1 | `crates/kiseki-audit/src/audit_policy_kernel.rs` | `I-A1`..`I-A6` | Strictly increasing audit sequence numbers, coherent tenant export inclusion (matching tenant events + system events affecting tenant), cluster-admin tenant-data exclusion, audit watermark GC gate, and safety-valve gap marker & backpressure throttle. |
| 18 | `inplace_advisory_telemetry_budget_kernel` | Profile v1 | `crates/kiseki-advisory/src/telemetry_budget_kernel.rs` | `I-WA5`, `I-WA8`, `I-WA15`, `I-WA16`, `I-WA17`, [ADR-020](../decisions/adr/020-workflow-advisory.md), [ADR-021](../decisions/adr/021-advisory-architecture.md) | `k >= 5` telemetry anonymity floor, covert-channel payload size & retry-delay bucketing, batched audit flush trigger, prefetch-tuple (`<= 16384`) & `4 KiB` hint payload caps, and token-bucket declare/hint rate admission. |
| 19 | `inplace_advisory_workflow_policy_kernel` | Profile v1 | `crates/kiseki-common/src/advisory_policy_kernel.rs` | `I-WA1`..`I-WA4`, `I-WA6`, `I-WA7`, `I-WA9`..`I-WA14`, `I-WA18` | Hierarchical `org >= proj >= workload` hint budget containment, `Enabled -> Draining -> Disabled` opt-out transitions & declare/hint gates, strictly monotonic phase-advance & bounded ring eviction, capability-subset clamp, and uniform `SCOPE_NOT_FOUND` anti-oracle mapping. |
| 20 | `inplace_client_cache_kernel` | Profile v1 | `crates/kiseki-client/src/client_cache_kernel.rs` | `I-CC1`..`I-CC12`, `I-O4`, [ADR-031](../decisions/adr/031-client-side-cache.md) | L1/L2 chunk read admission (key cache valid, epoch current, unrevoked, not disconnected), 30s metadata freshness, 5s disconnect & `Shredded`/`Unreachable` cache wipe, `2 * poll_ms` shred detection bound, L1/L2 capacity checks, compliance `CacheMode` veto, and staging bounds. |
| 21 | `inplace_spiffe_san_kernel` | Profile v1 | `crates/kiseki-common/src/spiffe_san_kernel.rs` | `I-Auth1`..`I-Auth4`, `I-K13`, `I-B1`, `I-B3` (**both UNDEFINED** — see `specs/invariants.md` §"Catalogue notes"), `I-NG4`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md) | ASCII & lowercase classification, hex nibble decoding, RFC 3986 unreserved & percent-decoded byte admission (rejecting `%2F`/`%5C`/`%00`/control smuggling and uppercase unreserved evasion), unique tenant SAN count (`count == 1`), and `[1, 256]` idempotency key length. |
| 22 | `inplace_pnfs_security_kernel` | Profile v1 | `crates/kiseki-gateway/src/pnfs_security_kernel.rs` | `I-PN1`..`I-PN8`, [ADR-038](../decisions/adr/038-pnfs-layout-and-ds-subprotocol.md) | Dual-opt-in NFS plaintext gate (`allow_plaintext_nfs && KISEKI_INSECURE_NFS`) + single-tenant restriction + halved `60s` layout TTL (`<= 300s` cap), 8-op DS allowlist (`NFS4ERR_NOTSUPP` default), constant-time `fh4` MAC + strict expiry (`now < expiry`), active-node layout eligibility, and segment range coverage. |
| 23 | `inplace_native_gateway_kernel` | Profile v1 | `crates/kiseki-proto/src/native_gateway_kernel.rs` | `I-NG1`..`I-NG17`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md), [ADR-047](../decisions/adr/047-decoupled-write-ack.md) | Trusted-compute dual opt-in + transport gate, `sync_apply` POSIX vs async write classification, stream-count cap, fenced-write evaluation order (`lease -> epoch -> write`), active-node lease gate, workflow-ref write policy, `Open -> Data -> Finalized` stream FSM, monotonic non-zero inode allocation, node-bindings consistency, and CXI pre-decode DoS bounds. |
| 24 | `inplace_fuse_safety_kernel` | Profile v1 | `crates/kiseki-fuse/src/fuse_safety_kernel.rs` | `I-FUSE-1`..`I-FUSE-8`, [ADR-043](../decisions/adr/043-system-library-ffi.md) | Exactly-once `ReplySlot` CAS finalization, `EIO` + metric fallback on unconsumed drop, bridge panic/cancel isolation -> `EIO` + guaranteed `in_flight` slot release, `ZeroOnCancel` drop zeroization, non-blocking `EAGAIN` slot backpressure, underflow-free pending counter release, session exit classification, and bounded watchdog remount vs lazy unmount (`MNT_DETACH`). |

### Layer 2: 14 Mechanized Lean 4 Distributed Protocol & Crash-Recovery Modules (`93` theorems)

| # | Module (`verification/protocols/`) | Invariants & ADRs | Mechanized Guarantees |
|---|---|---|---|
| 1 | `DecoupledAckRaft.lean` | `I-L1`, `I-L2`, `I-L3`, `I-L5`, `I-CS1`, `I-NG2`, `I-NG16`, [ADR-047](../decisions/adr/047-decoupled-write-ack.md) | Pigeonhole quorum intersection (`univ.length < |qW| + |qR| -> qW ∩ qR ≠ ∅`); zero lost acknowledged writes across arbitrary leader-election quorums; append-only committed Raft log immutability; inductive invariance of all-or-nothing multi-chunk composition visibility; immediate `posixAppliedSeq = committedLog.length` visibility on `syncPosix = true` commits. |
| 2 | `ChunkRefcountConvergence.lean` | `I-C1`, `I-C2`, `I-C2b`, GH `#241` | Immutable payload digest once created; mutual exclusion (`liveRefcount = 0 ∨ pendingDecrements = 0`) and signed balance conservation (`liveRefcount + decs = pendingDecrements + adds`); order-independent convergence to `(pendingDecrements = 0, liveRefcount = adds - decs)` across arbitrary out-of-order `DecrementChunkRefcount` / `ChunkAndDelta` arrivals; exact commutativity of `[decRef, createOrDedup d]` and `[createOrDedup d, decRef]`; GC eligibility iff `adds = decs ∧ retentionHolds = 0`. |
| 3 | `BlockJournalCrash.lean` | `I-C8`, [ADR-029](../decisions/adr/029-raw-block-device-allocator.md) | Per-record `AllocExtent`/`FreeExtent` bitmap idempotence; universal mid-apply crash-recovery exactness (`crash_mid_apply_recovery_exact`: crashing after flushing any prefix `k` of a committed journal batch — even with overlapping extents — and corrupting volatile memory, then running `recoverFromJournal`, yields the exact target bitmap `applyBatchToBitmap bm0 batch` and exact free-list complement `!(diskBitmap blk)`); crash-during-recovery batch replay idempotence. The journal modelled here is the block allocator's JSON WAL at `journal.json` (`kiseki-block::journal`), not a key-value store — earlier wording calling it a `redb` journal was never accurate, and `verification/protocols/BlockJournalCrash.lean` still carries it in its own doc comments. |
| 4 | `HydratorCompactionGap.lean` | `I-CP1`, `I-CP4`, `I-CP5`, `I-CP5b`, `I-CP6`, `I-V1`, `I-V2`, `I-X3`, [ADR-040](../decisions/adr/040-persistent-metadata-stores.md) | Empty `read_deltas` responses never trigger false compaction-gap halts even when `shardTip > lastAppliedSeq` (`I-CP5b`); positive gap evidence (`first.seq > lastAppliedSeq + 1` or `logPrunedError`) immediately halts while preserving `(derivedState, lastAppliedSeq)` (`I-CP5`); contiguous batch commits preserve exact `replayPrefix fullLog lastAppliedSeq` equivalence (`I-CP1`, `I-V1`, `I-V2`, `I-X3`); halting one shard never interferes with sibling shards (`I-CP4`); transient errors promote to permanent skip at `maxRetries` (`I-CP6`). |
| 5 | `TopologyDrainAndMerge.lean` | `I-N3`, `I-N5`, `I-L14`, `I-L15`, `I-O1`, `I-SF3`, `I-SF5`, `I-SF6`, `I-PN5`, `I-PN9`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md), [ADR-035](../decisions/adr/035-node-lifecycle-drain.md), [ADR-038](../decisions/adr/038-pnfs-layout-and-ds-subprotocol.md) | `AddLearner -> CatchUp -> PromoteVoter -> RemoveVoter` preserves `activeVoters >= RF` at every step (peaking at `RF + 1`); node eviction completion implies every shard reached `drainingVoterRemoved` with `activeVoters >= RF`; key-range split partitions `[lo, hi)` into `[lo, mid) ⊔ [mid, hi)` with zero gap and zero overlap; HLC merge of sorted shard delta streams preserves total `SortedByHlc` causal order; inline small-object store GC below `gcWatermark` preserves 100% of live deltas; `TopologyEventBus` normal delivery and lag-overflow flush both guarantee immediate eviction of affected pNFS layouts. |

---

## C-FFI memory safety and frame contracts (`ADR-043`, `I-B2`, `I-B4`)

`kiseki-client` exposes 8 `unsafe extern "C"` entrypoints (`kiseki_open`, `kiseki_close`, `kiseki_read`, `kiseki_write`, `kiseki_stat`, `kiseki_stage`, `kiseki_release`, `kiseki_cache_stats`) in `crates/kiseki-client/src/ffi.rs`, all delegating pointer and buffer validation/writes through `crates/kiseki-client/src/ffi_kernel.rs`. Under Anneal Profile v2 (`inplace_client_ffi_kernel`), three `extern "C"` boundary primitives are formally verified over `CallerMemory`:

1. **`kiseki_ffi_check_nonnull(ptr: *const u8)`**: Proved over arbitrary raw pointers (`PtrAddr.null` or live/dangling address) to return `KisekiStatus::InvalidArgument` iff `ptr == NULL` and `KisekiStatus::Ok` otherwise, leaving `CallerMemory` strictly unchanged (`cmOut = cmIn`).
2. **`kiseki_ffi_check_slice_ptr(ptr: *const u8, len: usize)`**: Proved to reject `(NULL, len > 0)` with `KisekiStatus::InvalidArgument`, admit zero-length `(NULL, 0)` slices without UB, and leave `CallerMemory` strictly unchanged (`cmOut = cmIn`).
3. **`kiseki_ffi_write_u64_out(value: u64, out_ptr: *mut u64)`**:
   - **Caller safety obligation (`SpecsV2.safety`)**: `out_ptr` is either C `NULL` or points to 8 in-bounds, 8-byte-aligned (`alignLog2 = 3`) bytes of a live, mutable allocation in `CallerMemory`.
   - **Null isolation**: When `out_ptr` is `NULL`, returns `KisekiStatus::InvalidArgument` with `cmOut = cmIn`.
   - **Read-after-write exactness**: When `out_ptr` is non-null, returning `KisekiStatus::Ok` guarantees `loadIndirectV2 (entryMemoryWithCaller cmOut) u64Ty ⟨aid, offset⟩ = .ok (some (.scalar value))`.
   - **Universal disjointness frame law**: Every typed place `(rTy, rPlace)` in a distinct allocation (`aid ≠ rPlace.allocId`) or non-overlapping byte range (`offset + 8 ≤ rPlace.offset` or `rPlace.offset + size ≤ offset`) retains its exact pre-call `loadIndirectV2` value.

---

## Production defects caught and closed during formal verification

Authoring `Spec.lean` directly from `specs/invariants.md` and Kiseki's ADRs — rather than transcribing existing Rust branches — surfaced five classes of concrete spec-vs-code discrepancies and edge-case defects, all fixed in production `crates/`:

| Subsystem & Governing Spec | Defect Surfaced by Spec-First Verification | Production Resolution |
|---|---|---|
| **Pool capacity headroom** (`I-C5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md)) | `PoolHealth` in `crates/kiseki-chunk/src/device.rs` modeled only 4 states (omitting `ReadOnly`), conflating client placement rejection (`Critical`) with internal compaction/repair cutoff. | Expanded `PoolHealth` to 5 states (`Healthy`, `Warning`, `Critical`, `ReadOnly`, `Full`) with distinct `accepts_client_placements` (`< critical_pct`) and `accepts_internal_writes` (`< readonly_pct`) gates so slab compaction and EC repair retain headroom above `critical_pct`. |
| **64-bit integer overflow at multi-PiB scale** (`I-SF2`, `I-L10`, `I-L11`, `I-L13`) | `total * u64::from(pct) / 100` in `system_disk.rs` overflowed `u64` above `~184 PiB`, and shard-ratio multiplications (`shards * 1000 >= nodes * floor`) could wrap at extreme `u32`/`u64` boundaries. | Replaced raw multiplication-before-division with exact `(bytes / 100) * p + ((bytes % 100) * p) / 100` quotient-remainder decomposition and `u128`-widened ratio comparisons across `inline_budget_kernel.rs`, `shard_topology_kernel.rs`, and `split_merge_kernel.rs`. |
| **SPIFFE URI percent-encoding & SAN uniqueness** (`I-Auth3`, `I-NG4`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md)) | Ad-hoc URI checks risked inconsistent handling of percent-encoded path separators/NUL/control bytes (`%2F`, `%5C`, `%00`), uppercase unreserved percent-encoding evasion, or certificates carrying multiple tenant SANs. | Unified `kiseki-transport::spiffe` and `kiseki-gateway::native::canonical_san` on `spiffe_san_kernel.rs`, enforcing RFC 3986 decoded-byte admission and strict `tenant_san_count == 1` uniqueness. |
| **FUSE cancelled-task slot leak & drop telemetry** (`I-FUSE-2`, `I-FUSE-4`, `I-FUSE-7`, [ADR-043](../decisions/adr/043-system-library-ffi.md)) | `CancelGuard::drop` in `crates/kiseki-fuse/src/bridge.rs` replied `EIO` on task cancellation/panic without calling `release_slot`, permanently leaking an `in_flight` slot and `pending_count`; `BridgedReply::drop` also omitted the `kiseki_fuse_drop_without_consume_total` increment. | Wired `fuse_safety_kernel.rs` (`bridge_outcome_releases_slot`, `reply_drop_action`) into `bridge.rs` and `reply.rs`, guaranteeing `in_flight` slot release on every task exit path (`Normal`, `Panicked`, `Cancelled`) and consistent unconsumed-reply telemetry. |
| **C-FFI raw pointer & slice guards** (`I-B2`, `I-B4`, [ADR-043](../decisions/adr/043-system-library-ffi.md)) | `kiseki_open` lacked a `seed_addr == NULL` check prior to C-string traversal, `kiseki_write` lacked a `(data == NULL && data_len > 0)` guard before `slice::from_raw_parts`, and `kiseki_read` invoked `copy_nonoverlapping` unconditionally even when `copy_len == 0`. | Routed all 8 `extern "C"` exports in `crates/kiseki-client/src/ffi.rs` through `kiseki_ffi_check_nonnull`, `kiseki_ffi_check_slice_ptr`, and `kiseki_ffi_write_u64_out` in `ffi_kernel.rs`, and guarded `copy_nonoverlapping` on `copy_len > 0`. |

---

## Trusted computing base and scope boundaries

- **In the Trusted Computing Base (TCB)**:
  - Anneal's pinned `rustc` frontend and MIR extractor (`Captured.lean` generation).
  - Anneal's mechanized MIR operational semantics (`Trusted.MirSemantics`, Profile v1 `lean-miri` & Profile v2 `CallerMemory`).
  - The independent Lean 4 kernel replay tools (`leanexport` + `nanoda_bin`, `0 sorry`, admitting only `propext` and `Quot.sound`) and each unit's declarative `Spec.lean` / protocol definitions.
- **Outside MIR / state-machine model scope** (validated by [ADR-037](../decisions/adr/037-test-infrastructure.md) integration, BDD, and e2e suites):
  - `tokio` async work-stealing runtime internals, `tonic` HTTP/2 wire framing, `aws-lc-rs` C cryptographic implementations (AES-256-GCM, SHA-256, HKDF, HMAC), Linux kernel FUSE `/dev/fuse` character device implementation, and hardware storage persistence (`fsync` / NVMe controller flush semantics).
  - Full Rust stacked/tree-borrows aliasing rules for functions mixing `&mut` references and raw pointers in the same MIR body.

---

## Running and extending the verification suite

### Prerequisites

Install `cargo-anneal` (`v0.2.0-alpha.17`) on Linux x86_64 (requires `bwrap` / `bubblewrap` and `python3`) and provision the pinned toolchain once:

```bash
cargo install --locked cargo-anneal@0.2.0-alpha.17
cargo anneal setup
```

### Verification commands

```bash
# Full gate: zero-duplication check + 24 Anneal MIR units + Receipt v3 taint audit + 14 Lean 4 protocol proofs
make verify-lean

# Fast protocol-only gate (~1s): compile 5 distributed protocol modules + axiom audit + nanoda_bin replay
./verification/verify.sh --protocols-only

# Single Anneal MIR unit
cargo anneal verify \
  --request verification/inplace_fuse_safety_kernel/request.json \
  --receipt-out verification/receipts/inplace_fuse_safety_kernel.receipt.json
```

### CI gate

GitHub Actions runs `./verification/verify.sh` automatically via [`.github/workflows/formal-verification.yml`](https://github.com/witlox/kiseki/blob/main/.github/workflows/formal-verification.yml) on pushes and pull requests touching `crates/**` or `verification/**`, caching `cargo-anneal` and its SHA-256-locked Lean 4.35.0 toolchain across runs.

### Adding a new verified invariant

1. **Maintain zero duplication**: Point `request.json` directly at a `core`/`alloc`-only module in `crates/` (`selected_unit`), or place pure decision functions in a leaf `*_kernel.rs` submodule inside the owning production crate (`crate` Profile v1 `lean-miri`) called directly by production code.
2. **Author `Spec.lean` from `specs/` first**: State the requirement from `specs/invariants.md` or the governing ADR as a declarative `Prop` over `Nat` / `CallerMemory`, and prove a constructive non-vacuity witness theorem before writing `Proof.lean`.
3. **Prove `Expected.claim` without `sorry`**: Discharge termination, well-formedness, and the relational postcondition using only standard Lean axioms.
4. **Register in `verification/batch.json` (or `verification/protocols/AllProtocols.lean`)**: Run `make verify-lean` and confirm all receipts report `"taint_reasons": []`.
