# Formal Verification (Lean 4)

Kiseki uses [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`) and the **Lean 4** (`v4.35.0`) theorem prover at two layers: **28 Anneal units** prove per-function contracts of **180 production Rust functions** against their compiled MIR, **10 Lean 4 protocol modules** prove **81 replayed theorems** about abstract models of distributed protocols. The **mechanized theorem** (`verification/theorem/`, 45 modules) **derives all eight safety clauses**, (N) and (Z) included, **from 52 lemma hypotheses** and proves them satisfiable and non-vacuous (**23 replayed theorems**, including a proof that ADR-003 Rev 1's key derivation falsifies (N)). (N) is proven symbolically. Progress (P) is stated and not proved. Its **85 replayed bridge theorems** connect all ten protocol modules, and ten Anneal units, to those lemmas. **165 of the 232 invariants** in `specs/invariants.md` are claimed by a gated row, and 189 are named by some `.lean` file.

Where [ADR-037](../decisions/adr/037-test-infrastructure.md) (unit tests, property-based tests, Cucumber BDD scenarios, and multi-node fault injection) exercises runtime behavior across sampled executions, an Anneal proof covers **every** legal input and caller-memory layout of the function it targets — with **zero code duplication** (`0` `.rs` files in `verification/`). A protocol module covers every interleaving **of its model**, and nothing connects the model to the shipped code.

## What this does and does not establish

[The Correctness Theorem](theorem.md) states what Kiseki must guarantee: clauses (T), (O), (D), (R), (I), (N), (A) and progress (P), under the failure model Ax-F. **The safety half of the theorem is mechanized** (its §8). `verification/theorem/` states the model, the failure model and every §4 line in Lean. It proves:

- **The derivation.** 52 safety lemmas imply T∧O∧D∧R∧I∧N∧A∧Z, plus (A)'s `π_adm` line, for every execution (`kiseki_safety`).
- **Satisfiability.** Some execution in F meets every lemma (`reference_satisfies_all`).
- **Non-vacuity.** That execution acks, reads, prunes with an audit gap, pins, splits and crypto-shreds, and an outsider sees a sealed payload it cannot tell apart from another (`witness`, `n_witness`).

(N) is proven in a symbolic model. Its computational soundness is an **assumption**, as are nonce uniqueness and the absence of timing channels. (P) is **stated, not proved**. Everything else is weaker in specific ways:

- **Anneal units** prove that a function meets its contract. Each supports some lemma of the theorem; none states a clause. A proven function is enforcement only where the shipped path calls it — `make kernel-coverage` reports 136 of 155 kernel functions referenced from production (19 orphaned, 19 allowlisted, 9 wrapper-only, 29 test-only; 2026-12-20), and several orphans guard rules that ship unenforced (see the unit table below).
- **Protocol modules** prove statements over their own models. **None is connected to the production code.** None references a `crates/` path, and no Anneal unit binds one to production Rust.
  - All ten modules are connected to the theorem: a bridge in `verification/theorem/` maps each module's model into the abstract one and proves an abstract lemma from the module's own theorems. Most bridges are conditional on hypotheses they state.
  - A module claims only the invariants its theorems support.
  - A bridge that contradicts the spec produces a spec finding (`specs/theorem-gaps.md`), never a weaker proof.
- **"165 of 232"** counts invariants whose ID a gated README row claims. 189 of 232 (2026-12-28) are named by some `.lean` file, and that count includes docstring mentions. Both are attribution figures, not proof depth and not enforcement. For protocol rows the attribution gate checks the module's own file, and the bridges are what check support.

Read every "proves" below as Specified-and-Proven. Whether a rule is **Enforced** is recorded in `specs/escalations/` and `specs/architecture/enforcement-map.md`, not here.

---

## Assurance pyramid

```
                    ┌────────────────────────────────────────┐
                    │   Mechanized Correctness Theorem       │  Safety clauses derived from the
                    │   (verification/theorem/*.lean)        │  lemmas; satisfiable, non-vacuous
                    ├────────────────────────────────────────┤
                    │   Lean 4 Distributed Protocol Proofs   │  Inductive invariants & crash
                    │   (verification/protocols/*.lean)      │  recovery; bridged to the lemmas
                    ├────────────────────────────────────────┤
                    │   Lean 4 + Anneal In-Place MIR Proofs  │  Exhaustive total correctness &
                    │   (28 units, 180 live Rust functions)  │  memory frame laws over 2^64+ inputs
                    ├────────────────────────────────────────┤
                    │   BDD & Multi-Node Integration         │  End-to-end Raft, gRPC, S3, NFS &
                    │   (kiseki-acceptance, Docker Compose)  │  FUSE cluster workflows (ADR-037)
                    ├────────────────────────────────────────┤
                    │   Property & Unit Tests                │  Randomized state-space & edge
                    │   (proptest, cargo nextest)            │  sampling per crate
                    └────────────────────────────────────────┘
```

Kiseki's formal verification suite operates at three layers:

1. **In-place compiled Rust MIR proofs (`verification/inplace_*/`)**: 28 Anneal units verifying **180 live production Rust functions** across 13 workspace crates (`kiseki-common`, `kiseki-block`, `kiseki-chunk`, `kiseki-log`, `kiseki-control`, `kiseki-crypto`, `kiseki-view`, `kiseki-audit`, `kiseki-advisory`, `kiseki-proto`, `kiseki-gateway`, `kiseki-fuse`, and `kiseki-client`), proving:
   - **Total termination (`¬ Diverges`)**: Every verified function terminates in a finite number of MIR steps.
   - **Absence of panics and UB (`WellFormed`)**: no division-by-zero faults, out-of-bounds accesses, misaligned pointer dereferences, or uninitialized reads occur for any valid input. **The trap-checked build is not the proven MIR.** Every receipt records `"overflow_checks": false` and `"panic": "unwind"`. Every workspace profile builds with `overflow-checks = true`, and release also uses `panic = "abort"` (`Cargo.toml`). So no shipped build is the MIR that was proven. What still carries over: where a contract pins an operation's result exactly (for example `endOff = off + len` in `SatisfiesEndSaturating`), a wrapped result would falsify the post, so that operation cannot wrap, and the checked build cannot trap there. Operations whose results no contract pins rest on the hand audit of 2026-12-11, which covered the 21 kernels of that date. Functions appended since were not part of it. See D37 in `specs/implementation/enforcement-parity.md`.
   - **Exact relational postconditions (`Behavior` & `SatisfiesPost`)**: Return values and mutated `CallerMemory` allocations satisfy declarative specifications authored directly from `specs/invariants.md` and Kiseki's ADRs.
2. **Mechanized distributed protocol & crash-recovery proofs (`verification/protocols/`)**: 10 Lean 4 modules (plus an `AllProtocols` aggregator) whose **81 replayed theorems** (`verify.sh` `REPLAY_DECLS`) prove properties of abstract models — decoupled ack and durability, out-of-order refcount convergence, hydrator compaction-gap handling, shard drain, slab compaction, key/envelope separation, native-gateway semantics, advisory isolation, boot order and composition overlay. All ten are bridged to the theorem's lemmas (`verification/theorem/Bridge*.lean`). The models are not bound to production code.
3. **The mechanized theorem (`verification/theorem/`)**: the abstract model, the failure model and every clause line of [the theorem](theorem.md) in Lean. `kiseki_safety` derives the safety clauses (T)(O)(D)(R)(I)(N)(A)(Z) from 52 lemma hypotheses, each generated from its `invariants.md` row; `reference_satisfies_all` shows them jointly satisfiable, and the witnesses show them non-vacuous. Progress (P) is stated, not proved. The theorem's §8 lists what is proven, assumed and stated.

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

In parallel, `./verification/verify.sh` compiles the 10 protocol modules and the `AllProtocols` aggregator in `verification/protocols/` with `-DwarningAsError=true`, audits `#print axioms` across the 189 theorems listed in `REPLAY_DECLS` (81 protocol, 23 theorem, 85 bridge) (`0 sorryAx`, constructive axioms `⊆ {propext, Quot.sound}`), and replays their transitive declaration cone through `nanoda_bin`. The 45 theorem modules in `verification/theorem/` go through the same compile, axiom audit and replay; their 106 theorems are the `Kiseki.Theorem.*` entries of `REPLAY_DECLS`. The eleven `Bridge*Kernel.lean` modules restate Anneal unit predicates, because no one Lean environment can import two units' `Spec` modules. `verify.sh` therefore compiles each unit's `Spec.lean` on its own and has Lean prove every restatement equal to the unit's definition by `rfl`, one environment per (unit, bridge) pair. That makes the link from an Anneal unit to a kernel bridge a Lean check, not a text comparison.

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

## Coverage: 165 of 232 invariants claimed

`python3 verification/invariant-attribution.py --coverage` computes two figures:

- **165 of 232 invariants are claimed** by a README row, and the attribution gate checks every such claim.
- **188 of 232 are named** (2026-12-28) by some `.lean` file outside `verification/theorem/`.

Lemma hypotheses are excluded by rule, because naming an ID as a hypothesis assumes the invariant rather than proving it.

**The 67 unclaimed invariants:**

- 6 are of the family `I-Acc`, rights inside a tenant, added on 2026-12-26 (`I-Acc2` to `I-Acc5` are claimed by unit 27). Two of them, `I-Acc1` and `I-Acc7`, are lemma hypotheses of clause (Z).
- 9 are deliberately not mechanized. `verification/README.md` gives the reason for each.
- 1 is named only as a lemma hypothesis (theorem gap G34; the others, `I-V5`, `I-L16` and `I-L17`, are claimed since 2026-12-23, -24 and -25).
- 1 was added in Phase 23e (G39a): `I-K21`, named only as a lemma hypothesis.
- 3 were added on 2026-12-19 with no Lean model yet: `I-O10`, `I-Auth6` and `I-K22`.
- 47 are supported by no module or unit theorem. Four of them, `I-A3`, `I-Auth1`, `I-L15` and `I-D2`, were dropped in Phase 24 step 2, when checking each Anneal unit's claims against the Lean lemmas showed the kernel does not support them. No invariant of the `I-TQ` or `I-DI` families is claimed.

**Neither figure measures proof depth, and the per-family figure is the least stable of all.** **No protocol module is bound to production Rust.** Each one's share is Specified-and-Proven, never Enforced.

### Layer 1: 28 In-Place Anneal MIR Units (`180` live production functions)

Each unit proves functions that live in production crates. Whether the
shipped path **calls** them is a separate question, answered by
`make kernel-coverage` and the escalations. Rows below that guard rules
which ship unenforced are marked. The unenforced rules are I-D5 (B1),
I-SF3 (B4) and I-T2, from
[escalation 2026-12-11](https://github.com/witlox/kiseki/blob/main/specs/escalations/2026-12-11-proven-rules-not-enforced.md).

| # | Unit | Profile | Live Production Module | Invariants & ADRs | Proved Guarantees |
|---|---|---|---|---|---|
| 1 | `inplace_shard_inline_threshold` | Profile v2 | `crates/kiseki-log/src/shard_inline_threshold.rs` | `I-SF1`, [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | Output within `[floor, ceiling]`; exact `avail / proj` in interior; `proj = 0` division-by-zero freedom. |
| 2 | `inplace_pool_capacity_thresholds` | Profile v2 | `crates/kiseki-chunk/src/device.rs` | `I-C5`, `I-D3`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md) | NVMe `(75,85,92,97)` & HDD `(85,92,97,99)` constructors; 5-state `PoolHealth` (`Healthy`, `Warning`, `Critical`, `ReadOnly`, `Full`); client vs internal compaction/repair write admission; SMART wear (`>90%`) & bad-sector (`>100`) auto-evacuation. |
| 3 | `inplace_format_versioning` | Profile v2 | `crates/kiseki-common/src/versioning.rs` | `I-CP3`, [ADR-004](../decisions/adr/004-schema-versioning-and-upgrade.md) | `Compatible` iff `r = w`; `ForwardCompatible` iff `w < r`; fail-closed `Incompatible` iff `r < w` with unswapped `{ reader, writer }` fields. |
| 4 | `inplace_time_and_skew_kernel` | Profile v1 | `crates/kiseki-common/src/time_kernel.rs` | `I-T5`, `I-T6`, `I-T7` | Joint 3-fn HLC lexicographic monotonicity & `(u64::MAX, u32::MAX)` exhaustion; symmetric overflow-free `|local - remote|` skew distance; 3-band classification & write refusal above `hard_limit_ms`. |
| 5 | `inplace_block_extent_kernel` | Profile v1 | `crates/kiseki-block/src/extent_kernel.rs` | `I-C7`, [ADR-029](../decisions/adr/029-raw-block-device-allocator.md) | Overflow-immune `Extent` bounds, saturating exclusive end, exact `off_a + len_a = off_b` adjacency, bidirectional merge guard, and interval-union start offset. |
| 6 | `inplace_log_shard_kernel` | Profile v1 | `crates/kiseki-log/src/shard_kernel.rs` | `I-O6`, `F-O6`, `I-L4`, `I-L16`, `I-A4`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md) | 7-state `ShardState` write gate (`Maintenance`, `Election`, `QuorumLost`, `Retiring` read-only) & split/merge busy mutex; multi-view + audit GC watermark floor & stalled consumer detection; split admitted only on a `Healthy` shard; an intent enters the log once, and a batch in the order of its sequences. |
| 7 | `inplace_node_drain_kernel` | Profile v1 | `crates/kiseki-control/src/node_drain_kernel.rs` | `I-N1`..`I-N7`, `I-SF3`, `I-SF4`, [ADR-035](../decisions/adr/035-node-lifecycle-drain.md) | 5-state node lifecycle transition matrix (`Evicted` terminal absorbency), RF-floor drain gate, voter/leader eligibility, caught-up learner promotion gate, and `max(1, N/10)` migration cap. **Not enforced:** `can_promote_caught_up_learner` has no production caller; drain promotes learners with no catch-up wait (I-SF3, escalation 2026-12-11 B4). |
| 8 | `inplace_client_ffi_kernel` | Profile v2 (FFI) | `crates/kiseki-client/src/ffi_kernel.rs` | [ADR-043](../decisions/adr/043-system-library-ffi.md) FFI boundary contract (no invariant ID) | `unsafe extern "C"` non-null pointer validation, `(ptr, len)` slice validation (`NULL` rejected iff `len > 0`), and `u64` out-pointer read-after-write exactness + universal disjointness frame law wired across all 8 C-ABI exports. |
| 9 | `inplace_block_alloc_kernel` | Profile v1 | `crates/kiseki-block/src/block_alloc_kernel.rs` | `I-C7`, `I-C8`, [ADR-029](../decisions/adr/029-raw-block-device-allocator.md) | Power-of-two block size (`b & (b - 1) == 0`), extent alignment, overflow-free free-range containment, allocation split conservation, and dual-superblock validation. |
| 10 | `inplace_crush_placement_kernel` | Profile v1 | `crates/kiseki-chunk/src/crush_placement_kernel.rs` | `I-C3`, `I-C4`, `I-C6`, `I-D1`..`I-D5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-048](../decisions/adr/048-slab-ec-compactor.md) | Distinct-device fragment feasibility, injective removed-device index lifting, 3-band write size routing (`Inline` / `Slab` / `DirectChunk`), prospective EC immutability, and 4-state device lifecycle (`RemoveDevice` iff `Removed`). **Not enforced:** `can_remove_device_state` is reached only through a dead wrapper, and shipped `RemoveDevice` can delete a device holding live chunks (I-D5, escalation 2026-12-11 B1; ADR-050 accepted, not built). **Open documentation defect:** the "4-state device lifecycle" abstracts a lifecycle that I-D2 specifies as five states (`Healthy`, `Degraded`, `Evacuating`, `Failed`, `Removed`), which ADR-050 rev 2 adopts; which state the kernel collapses or omits is not recorded here. (The `I-C9` citation this row once carried was removed 2026-12-15; `specs/invariants.md` §"Catalogue notes".) |
| 11 | `inplace_inline_budget_kernel` | Profile v1 | `crates/kiseki-common/src/inline_budget_kernel.rs` | `I-L7`, `I-L9`, `I-SF2`, `I-SF7`, [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | System-disk hard/soft metadata budget breach detection (`FLOOR = 128 B` override), reason-code classification, and sliding-window Raft inline MiB/s throughput guard. |
| 12 | `inplace_shard_topology_kernel` | Profile v1 | `crates/kiseki-control/src/shard_topology_kernel.rs` | `I-L10`, `I-L11`, `I-L12`, `I-L15`, `I-SF4`, [ADR-033](../decisions/adr/033-initial-shard-topology.md) | Overflow-free initial shard formula `max(4, ceil(1.5 * N))`, tenant shard request floor, ratio-floor check, deterministic lowest-`(count, NodeId)` leader tie-break, `[start, end)` key routing, and `[2h, 24h]` exponential backoff. |
| 13 | `inplace_split_merge_kernel` | Profile v1 | `crates/kiseki-log/src/split_merge_kernel.rs` | `I-L6`, `I-L8`, `I-L13`, `I-O1`, `I-O2`, `I-O5`, [ADR-034](../decisions/adr/034-shard-merge.md), [ADR-040](../decisions/adr/040-persistent-metadata-stores.md) | 3D hard shard ceiling split trigger, unpruned-log replay admission (`gc_watermark <= 1`), cross-shard `EXDEV`, `< 25%` 24h adjacent merge admission with post-merge ratio floor, and total-order `(HLC, shard_id, seq)` merge comparator. |
| 14 | `inplace_tenant_policy_kernel` | Profile v1 | `crates/kiseki-control/src/tenant_policy_kernel.rs` | `I-T1`..`I-T4c`, `I-X1`, `I-K9`, `I-K14`, `I-O3`, `I-C2b` | Exact 128-bit `TenantId` equality (`hi` + `lo`), `AccessRequest` lifecycle & TTL expiry, hierarchical quota containment & overflow-free write admission, `max(view_pref, compliance_floor)` staleness, compliance compression veto, `[60s, 3600s]` key-cache TTL, and retention-hold GC veto. **Not enforced:** no write path calls the quota check (`check_quota_consumption` has no caller; I-T2), and namespace retention holds do not block physical GC (I-C2b, escalation 2026-12-11 B2; ADR-051 accepted, not built). |
| 15 | `inplace_key_epoch_dedup_kernel` | Profile v1 | `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` | `I-K1`..`I-K8`, `I-K10`..`I-K12`, `I-X2`, `I-CP2`, [ADR-044](../decisions/adr/044-convergent-encryption-for-dedup.md) | Rotation epoch window `[min_retained, current]`, overflow-checked epoch increment, atomic DEK re-wrap completion gate, compliance-gated crypto-shredding, `DedupPolicy` ceiling enforcement, and `Closed/Open/HalfOpen` KMS circuit breaker. **Not enforced:** crypto-shred has no production caller (`shred_tenant`, `check_shred_allowed`; escalation 2026-12-15 #6). |
| 16 | `inplace_view_pin_kernel` | Profile v1 | `crates/kiseki-common/src/view_pin_kernel.rs` | `I-V1`..`I-V4`, `I-CS2`, `I-CS3` | Positive MVCC pin TTL clamp, overflow-free pin expiry & sequence protection (`!expired ∧ seq <= pinned_seq`), what a pin keeps of the chunks that lost their last reference since (`!expired ∧ pinned_at < dropped_at`), bounded-staleness read check, monotonic view watermark progression, and `Building -> Ready` lifecycle transition. |
| 17 | `inplace_audit_policy_kernel` | Profile v1 | `crates/kiseki-audit/src/audit_policy_kernel.rs` | `I-A1`..`I-A6` | Strictly increasing audit sequence numbers, coherent tenant export inclusion (matching tenant events + system events affecting tenant), cluster-admin tenant-data exclusion, audit watermark GC gate, and safety-valve gap marker & backpressure throttle. The proof is about these functions; the shipped audit log is in memory and lost on restart (escalation 2026-12-15 #4), so theorem clause (A)'s requirement that the log satisfy (D) is not met. |
| 18 | `inplace_advisory_telemetry_budget_kernel` | Profile v1 | `crates/kiseki-advisory/src/telemetry_budget_kernel.rs` | `I-WA5`, `I-WA8`, `I-WA15`, `I-WA16`, `I-WA17`, [ADR-020](../decisions/adr/020-workflow-advisory.md), [ADR-021](../decisions/adr/021-advisory-architecture.md) | `k >= 5` telemetry anonymity floor, covert-channel payload size & retry-delay bucketing, batched audit flush trigger, prefetch-tuple (`<= 16384`) & `4 KiB` hint payload caps, and token-bucket declare/hint rate admission. |
| 19 | `inplace_advisory_workflow_policy_kernel` | Profile v1 | `crates/kiseki-common/src/advisory_policy_kernel.rs` | `I-WA1`..`I-WA4`, `I-WA6`, `I-WA7`, `I-WA9`..`I-WA14`, `I-WA18` | Hierarchical `org >= proj >= workload` hint budget containment, `Enabled -> Draining -> Disabled` opt-out transitions & declare/hint gates, strictly monotonic phase-advance & bounded ring eviction, capability-subset clamp, and uniform `SCOPE_NOT_FOUND` anti-oracle mapping. |
| 20 | `inplace_client_cache_kernel` | Profile v1 | `crates/kiseki-client/src/client_cache_kernel.rs` | `I-CC1`..`I-CC12`, `I-O4`, [ADR-031](../decisions/adr/031-client-side-cache.md) | L1/L2 chunk read admission (key cache valid, epoch current, unrevoked, not disconnected), 30s metadata freshness, 5s disconnect & `Shredded`/`Unreachable` cache wipe, `2 * poll_ms` shred detection bound, L1/L2 capacity checks, compliance `CacheMode` veto, and staging bounds. **Not enforced:** the disconnect and shred wipe predicates are reached only through `DisconnectDetector` and `check_key_health_and_wipe`, which have no production caller (I-CC6, I-CC12). |
| 21 | `inplace_spiffe_san_kernel` | Profile v1 | `crates/kiseki-common/src/spiffe_san_kernel.rs` | `I-Auth1`..`I-Auth4`, `I-K13`, `I-B1`, `I-B3` (**both UNDEFINED** — see `specs/invariants.md` §"Catalogue notes"), `I-NG4`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md) | ASCII & lowercase classification, hex nibble decoding, RFC 3986 unreserved & percent-decoded byte admission (rejecting `%2F`/`%5C`/`%00`/control smuggling and uppercase unreserved evasion), unique tenant SAN count (`count == 1`), and `[1, 256]` idempotency key length. |
| 22 | `inplace_pnfs_security_kernel` | Profile v1 | `crates/kiseki-gateway/src/pnfs_security_kernel.rs` | `I-PN1`..`I-PN8`, [ADR-038](../decisions/adr/038-pnfs-layout-and-ds-subprotocol.md) | Dual-opt-in NFS plaintext gate (`allow_plaintext_nfs && KISEKI_INSECURE_NFS`) + single-tenant restriction + halved `60s` layout TTL (`<= 300s` cap), 8-op DS allowlist (`NFS4ERR_NOTSUPP` default), constant-time `fh4` MAC + strict expiry (`now < expiry`), active-node layout eligibility, and segment range coverage. |
| 23 | `inplace_native_gateway_kernel` | Profile v1 | `crates/kiseki-proto/src/native_gateway_kernel.rs` | `I-NG1`..`I-NG17`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md), [ADR-047](../decisions/adr/047-decoupled-write-ack.md) | Trusted-compute dual opt-in + transport gate, `sync_apply` POSIX vs async write classification, stream-count cap, fenced-write evaluation order (`lease -> epoch -> write`), active-node lease gate, workflow-ref write policy, `Open -> Data -> Finalized` stream FSM, monotonic non-zero inode allocation, node-bindings consistency, and CXI pre-decode DoS bounds. |
| 24 | `inplace_fuse_safety_kernel` | Profile v1 | `crates/kiseki-fuse/src/fuse_safety_kernel.rs` | `I-FUSE-1`..`I-FUSE-8`, [ADR-043](../decisions/adr/043-system-library-ffi.md) | Exactly-once `ReplySlot` CAS finalization, `EIO` + metric fallback on unconsumed drop, bridge panic/cancel isolation -> `EIO` + guaranteed `in_flight` slot release, `ZeroOnCancel` drop zeroization, non-blocking `EAGAIN` slot backpressure, underflow-free pending counter release, session exit classification, and bounded watchdog remount vs lazy unmount (`MNT_DETACH`). |
| 25 | `inplace_reclaim_fence_kernel` | Profile v1 | `crates/kiseki-chunk/src/reclaim_fence_kernel.rs` | `I-C2b`, [ADR-051](../decisions/adr/051-chunk-namespace-attribution-for-retention-holds.md) | No reclaim on a node while a retention hold is in the replicated state or the node is behind its leader |
| 26 | `inplace_shard_range_kernel` | Profile v1 | `crates/kiseki-common/src/shard_range_kernel.rs` | `I-L14`, `I-L17`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md) | The order of two 256-bit keys, and whether a key is in a shard's range |
| 27 | `inplace_rights_kernel` | Profile v1 | `crates/kiseki-common/src/rights_kernel.rs` | `I-Acc2`, `I-Acc3`, `I-Acc4`, `I-Acc5`, [ADR-059](../decisions/adr/059-identities-and-rights-inside-a-tenant.md) | Who may do what inside a tenant: an entry, a list, a policy, and the right by office. Every surface asks it, which tests show and not the unit |
| 28 | `inplace_audit_retention_kernel` | Profile v1 | `crates/kiseki-audit/src/audit_retention_kernel.rs` | `I-A8`, [ADR-009](../decisions/adr/009-audit-log-sharding.md) | When a record leaves the audit log: how a horizon moves, whether a retention has ended, and that nothing leaves under a hold or unconfirmed |

### Layer 2: 10 Mechanized Lean 4 Distributed Protocol & Crash-Recovery Modules (`81` replayed theorems)

Every row is a theorem about an abstract model. No row is bound to
production code, so no row is evidence that the shipped system behaves
this way. `SlabCompactorTiering` models ADR-048 as it stood before its
rev 2, which changes the design; the module does not model rev 2.

The Invariants column lists only:

- IDs that a bridge to the theorem supports;
- P and C IDs a module states and no bridge can support while (P) is
  unproved.

The theorem names per row are in `verification/README.md`; the replayed set is `REPLAY_DECLS` in
`verification/verify.sh`.

| # | Module (`verification/protocols/`) | Invariants & ADRs | Mechanized Guarantees |
|---|---|---|---|
| 1 | `DecoupledAckRaft.lean` | `I-L3`, `I-L5`, `I-CS1`, `I-NG2`, `I-NG16`, [ADR-047](../decisions/adr/047-decoupled-write-ack.md) | Pigeonhole quorum intersection (`univ.length < |qW| + |qR| -> qW ∩ qR ≠ ∅`); zero lost acknowledged writes across arbitrary leader-election quorums; append-only committed Raft log immutability; inductive invariance of all-or-nothing multi-chunk composition visibility; immediate `posixAppliedSeq = committedLog.length` visibility on `syncPosix = true` commits. |
| 2 | `ChunkRefcountConvergence.lean` | `I-C2`, GH `#241` | Immutable payload digest once created; mutual exclusion (`liveRefcount = 0 ∨ pendingDecrements = 0`) and signed balance conservation (`liveRefcount + decs = pendingDecrements + adds`); order-independent convergence to `(pendingDecrements = 0, liveRefcount = adds - decs)` across arbitrary out-of-order `DecrementChunkRefcount` / `ChunkAndDelta` arrivals; exact commutativity of `[decRef, createOrDedup d]` and `[createOrDedup d, decRef]`; GC eligibility iff `adds = decs ∧ retentionHolds = 0` **in the model** — shipped GC does not consult namespace retention holds (I-C2b, escalation 2026-12-11 B2). |
| 3 | `HydratorCompactionGap.lean` | `I-CP1`, `I-CP5`, `I-CP5b`, `I-V2`, `I-X3`, [ADR-040](../decisions/adr/040-persistent-metadata-stores.md) | Empty `read_deltas` responses never trigger false compaction-gap halts even when `shardTip > lastAppliedSeq` (`I-CP5b`); positive gap evidence (`first.seq > lastAppliedSeq + 1` or `logPrunedError`) immediately halts while preserving `(derivedState, lastAppliedSeq)` (`I-CP5`); contiguous batch commits preserve exact `replayPrefix fullLog lastAppliedSeq` equivalence (`I-CP1`, `I-V1`, `I-V2`, `I-X3`); halting one shard never interferes with sibling shards (`I-CP4`); transient errors promote to permanent skip at `maxRetries` (`I-CP6`). **Limit:** `replayPrefix` reads an immutable `fullLog`, so the model cannot express pruning. Its `I-V1`/`I-X3` claims are about the pre-2026-12-15 wording (rebuild from the log); the amended invariants rebuild from the shard base plus the retained deltas (theorem §7 G1, §8), which this module does not state. |
| 4 | `TopologyDrainAndMerge.lean` | `I-N3`, `I-SF3`, `I-O1`, `I-PN5`, `I-PN9`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md), [ADR-035](../decisions/adr/035-node-lifecycle-drain.md), [ADR-038](../decisions/adr/038-pnfs-layout-and-ds-subprotocol.md) | `AddLearner -> CatchUp -> PromoteVoter -> RemoveVoter` preserves `activeVoters >= RF` at every step (peaking at `RF + 1`); node eviction completion implies every shard reached `drainingVoterRemoved` with `activeVoters >= RF`; key-range split partitions `[lo, hi)` into `[lo, mid) ⊔ [mid, hi)` with zero gap and zero overlap; HLC merge of sorted shard delta streams preserves total `SortedByHlc` causal order; inline small-object store GC below `gcWatermark` preserves 100% of live deltas; `TopologyEventBus` normal delivery and lag-overflow flush both guarantee immediate eviction of affected pNFS layouts. The shipped drain does not wait for catch-up before promotion (escalation 2026-12-11 B4). |
| 5 | `SlabCompactorTiering.lean` | `I-SE1`, `I-SE3`, `I-SE4`, `I-SE6`, [ADR-048](../decisions/adr/048-slab-ec-compactor.md) | Cold flip implies the slab is durable (`I-SE1`) and the hot copy durable (`I-SE2`); eviction implies cold and durable (`I-SE4`); a slab is deletable only when its head is unreferenced (`I-SE3`). Models the design before ADR-048 rev 2. |
| 6 | `KeyEnvelopeSeparation.lean` | `I-K1`, `I-K2`, `I-K4`, `I-K7`, `I-K8`, `I-K19`, `I-L7`, `I-T3` | Plaintext never persists and persisted data is sealed and authenticated (`I-K1`/`I-K7`); the internal wire never carries plaintext, over an `isInternal` predicate, with the client-edge exemption recorded (`I-K2`); splicing into another envelope fails (`I-K17`); compaction carries payloads opaquely (`I-L7`); enforcement is payload-independent (`I-K4`); tenants cannot read other tenants' keys (`I-T3`/`I-K19`); the emitted log has no key material (`I-K8`); release zeroizes (`I-CC2`). The model's internal wire is encrypted; the shipped Raft transport is plaintext (escalation 2026-12-15 #3). |
| 7 | `NativeGatewaySemantics.lean` | `I-NG3`, `I-NG4`, `I-NG7`, `I-NG8`, `I-NG15`, `I-NG20`, `I-NG23`, `I-NG25`, [ADR-042](../decisions/adr/042-native-gateway-data-service.md) | Unfsynced writes not visible (`I-NG3`); cross-shard rename is `EXDEV` (`I-NG4`); POSIX handles pinned to open-time mode (`I-NG6b`); object reads independent of a later mode flip (`I-NG6a`); a node that does not lead forwards the append (`I-NG8`); topology events strictly increase the version (`I-NG13`); handle tokens invalid as DEK tickets (`I-NG15`); topology leaks no foreign shard (`I-NG20`); concurrent acquire rejected (`I-NG10`); no application data before attestation (`I-NG25`). |
| 8 | `AdvisoryIsolation.lean` | `I-WA2`, `I-WA11` | Advisory failure never blocks, delays or reorders the data path (`I-WA2`); a workflow has exactly one workload and an invalid certificate denies every operation (`I-WA3`); re-registration is rejected (`I-WA4`); a hint is overridden on retention hold (`I-WA9`); admitted requests carry only admissible fields (`I-WA11`). |
| 9 | `BootOrderAndPlacement.lean` | `I-CP-Move`, [ADR-049](../decisions/adr/049-cluster-device-inventory-and-metadata-placement.md), [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | Freshness bound is refresh plus tolerance (`I-DI1`); opening a catalog store first at boot is rejected, Raft log exempt (`I-DI3`); Strict without a matching device fails to start (`I-DI5`); distinct derivations stay distinguishable (`I-DI13`); no move while the prior path is non-empty (`I-CP-Move`); no metadata device raises a persistent error and over-hard-limit refuses inline writes (`I-SF8`). |
| 10 | `CompositionOverlayAndCache.lean` | `I-CP9`, `I-CC8`, `I-L9`, `I-PN2`, [ADR-040](../decisions/adr/040-persistent-metadata-stores.md) | Read-after-write sees the write (`I-CP9`); double spawn for the same shard refused (`I-CP2`); scrub wipes every orphan (`I-CC8`) — the shipped orphan scrub has no caller; threshold changes apply prospectively (`I-L9`); writable shared mmap is `ENOTSUP` (`I-O8`); DS crash recovery is a no-op (`I-PN2`). |

---

## C-FFI memory safety and frame contracts (`ADR-043`)

`kiseki-client` exposes 8 `unsafe extern "C"` entrypoints (`kiseki_open`, `kiseki_close`, `kiseki_read`, `kiseki_write`, `kiseki_stat`, `kiseki_stage`, `kiseki_release`, `kiseki_cache_stats`) in `crates/kiseki-client/src/ffi.rs`, all delegating pointer and buffer validation/writes through `crates/kiseki-client/src/ffi_kernel.rs`. Under Anneal Profile v2 (`inplace_client_ffi_kernel`), three `extern "C"` boundary primitives are formally verified over `CallerMemory`:

1. **`kiseki_ffi_check_nonnull(ptr: *const u8)`**: Proved over arbitrary raw pointers (`PtrAddr.null` or live/dangling address) to return `KisekiStatus::InvalidArgument` iff `ptr == NULL` and `KisekiStatus::Ok` otherwise, leaving `CallerMemory` strictly unchanged (`cmOut = cmIn`).
2. **`kiseki_ffi_check_slice_ptr(ptr: *const u8, len: usize)`**: Proved to reject `(NULL, len > 0)` with `KisekiStatus::InvalidArgument`, admit zero-length `(NULL, 0)` slices without UB, and leave `CallerMemory` strictly unchanged (`cmOut = cmIn`).
3. **`kiseki_ffi_write_u64_out(value: u64, out_ptr: *mut u64)`**:
   - **Caller safety obligation (`SpecsV2.safety`)**: `out_ptr` is either C `NULL` or points to 8 in-bounds, 8-byte-aligned (`alignLog2 = 3`) bytes of a live, mutable allocation in `CallerMemory`.
   - **Null isolation**: When `out_ptr` is `NULL`, returns `KisekiStatus::InvalidArgument` with `cmOut = cmIn`.
   - **Read-after-write exactness**: When `out_ptr` is non-null, returning `KisekiStatus::Ok` guarantees `loadIndirectV2 (entryMemoryWithCaller cmOut) u64Ty ⟨aid, offset⟩ = .ok (some (.scalar value))`.
   - **Universal disjointness frame law**: Every typed place `(rTy, rPlace)` in a distinct allocation (`aid ≠ rPlace.allocId`) or non-overlapping byte range (`offset + 8 ≤ rPlace.offset` or `rPlace.offset + size ≤ offset`) retains its exact pre-call `loadIndirectV2` value.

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
# Full gate: zero-duplication check + 28 Anneal MIR units + Receipt v3 taint audit + 10 Lean 4 protocol modules + the theorem and its bridges
make verify-lean

# Protocol-only gate: compile the 10 protocol modules + aggregator and the 45 theorem modules, axiom audit, nanoda_bin replay of the 189 theorems
./verification/verify.sh --protocols-only

# Single Anneal MIR unit
cargo anneal verify \
  --request verification/inplace_fuse_safety_kernel/request.json \
  --receipt-out verification/receipts/inplace_fuse_safety_kernel.receipt.json
```

### CI gate

GitHub Actions runs `./verification/verify.sh` automatically via [`.github/workflows/formal-verification.yml`](https://github.com/witlox/kiseki/blob/main/.github/workflows/formal-verification.yml) on every push to `main`, every pull request against `main`, and manual dispatch caching `cargo-anneal` and its SHA-256-locked Lean 4.35.0 toolchain across runs.

### Adding a new verified invariant

1. **Maintain zero duplication**: Point `request.json` directly at a `core`/`alloc`-only module in `crates/` (`selected_unit`), or place pure decision functions in a leaf `*_kernel.rs` submodule inside the owning production crate (`crate` Profile v1 `lean-miri`) called directly by production code.
2. **Author `Spec.lean` from `specs/` first**: State the requirement from `specs/invariants.md` or the governing ADR as a declarative `Prop` over `Nat` / `CallerMemory`, and prove a constructive non-vacuity witness theorem before writing `Proof.lean`.
3. **Prove `Expected.claim` without `sorry`**: Discharge termination, well-formedness, and the relational postcondition using only standard Lean axioms.
4. **Register in `verification/batch.json` (or `verification/protocols/AllProtocols.lean`)**: Run `make verify-lean` and confirm all receipts report `"taint_reasons": []`.
