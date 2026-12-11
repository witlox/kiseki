# Formal Verification (Lean 4)

Kiseki uses [**Anneal**](https://github.com/google/anneal) (`cargo-anneal`) and the **Lean 4** theorem prover to mathematically prove total correctness, arithmetic overflow freedom, and memory safety of core domain invariants and C-FFI pointer boundaries in the `verification/` suite.

Where [ADR-037](../decisions/adr/037-test-infrastructure.md) (unit tests, property-based tests, Cucumber BDD scenarios, and cluster fault injection) validates runtime behavior across sampled executions, Lean 4 verification proves that critical decision functions and `unsafe extern "C"` pointer operations satisfy their specifications across **every** legal input and caller-memory configuration.

---

## Assurance pyramid

```
                    ┌──────────────────────────────┐
                    │   Lean 4 + Anneal (MIR)      │  Exhaustive mathematical proof
                    │   Total correctness & frame  │  over all 2^64+ inputs & memory
                    ├──────────────────────────────┤
                    │   BDD & Multi-Node Integration│  End-to-end protocol & Raft
                    │   (kiseki-acceptance, Docker)│  cluster workflows (ADR-037)
                    ├──────────────────────────────┤
                    │   Property & Unit Tests      │  Randomized state-space & edge
                    │   (proptest, cargo test)     │  sampling per crate
                    └──────────────────────────────┘
```

Formal verification targets the **deterministic decision and boundary kernels** whose correctness underpins data durability, garbage-collection safety, rolling upgrades, capacity admission, causal ordering, and C-FFI memory safety:

- **Total termination (`¬ Diverges`)**: Every verified function terminates in a finite number of MIR steps without infinite loops or recursion divergence.
- **Absence of panics, arithmetic traps, and UB (`WellFormed`)**: No integer overflow traps (`overflow-checks = true`, `panic = "abort"`), division-by-zero faults, out-of-bounds slices, misaligned dereferences, or uninitialized reads occur for any valid input.
- **Exact relational postconditions (`Behavior` & `SatisfiesPost`)**: Return values and mutated caller allocations satisfy declarative domain invariants authored directly from `specs/invariants.md` and Kiseki's ADRs.

---

## Verification pipeline (`rustc` MIR to Lean 4 kernel)

Anneal verifies compiled Rust **Mid-level Intermediate Representation (MIR)** rather than source-level syntax macros or hand-transcribed models:

```
  Production Rust (.rs)             Declarative Spec (Spec.lean)
           │                                     │
           ▼                                     ▼
   Pinned rustc Frontend               Preflight Audit [4/6]
   captures typed MIR                  hashes Spec.lean (SHA-256)
           │                                     │
           ▼                                     │
     Captured.lean                               │
  (Trusted.MirAst value)                         │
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

Each run executes six fail-closed phases inside a `bubblewrap` (`linux_bwrap`, ExecSeal Tier 1) sandbox with network access disabled:

1. **Input staging**: Resolves the `request.json` manifest (`selected_unit` or whole-`crate` scope) and pins all source digests.
2. **MIR capture**: Compiles the Rust target with Anneal's pinned `rustc` toolchain and lowers every required callable body into a pure Lean syntax tree (`Captured.lean`).
3. **Toolchain lock admission**: Verifies cryptographic hashes of the pinned Lean 4 toolchain, `Trusted.MirSemantics`, and proof libraries.
4. **Specification preflight**: Type-checks `Spec.lean` in isolation and records its SHA-256 digest before `Proof.lean` is inspected, ensuring a proof cannot silently alter its target theorem.
5. **Proof elaboration**: Elaborates `Proof.lean` against `Expected.claim`, discharging `Trusted.MirSemantics.CrateTheorem` (Profile v1) or `Trusted.MirSemantics.CrateTheoremV2` / `SelectedUnitsTheoremV2` (Profile v2).
6. **Standalone kernel replay & receipt emission**: Replays all compiled `.olean` declarations from scratch in a minimal standalone Lean kernel checker, verifying **`0 sorry`** and auditing the exact foundational axiom footprint (`[propext]` / `[Quot.sound, propext]`), then writes a machine-verifiable Receipt v3 JSON file under `verification/receipts/`.

---

## Spec-first methodology (avoiding "echo specs")

A formal proof only adds assurance if `Spec.lean` expresses **what Kiseki's architecture requires**, not an operational copy of how the Rust `if` / `match` branches are written. Every specification in `verification/` follows three engineering rules:

### 1. Declarative, bidirectional (`↔`) laws over unbounded `Nat`

Rust implementations operate on bounded machine integers (`u8`, `u32`, `u64`) using sequential control flow and saturating or checked arithmetic. By contrast, `Spec.lean` states mathematical equivalences over unbounded natural numbers (`Nat`).

For example, pool capacity classification (`I-C5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md)) is specified as simultaneous regime equivalences rather than an `if/else if` cascade:

```lean
def SatisfiesIC5 (warn crit full used variantIdx : Nat) : Prop :=
  variantIdx < 4 ∧
  -- Write-admission boundary: new placements accepted iff strictly below critical.
  ((variantIdx = 0 ∨ variantIdx = 1) ↔ used < crit) ∧
  -- ENOSPC boundary: pool reports Full iff at or above full threshold.
  (variantIdx = 3 ↔ full ≤ used) ∧
  -- Critical placement-rejection window [crit, full).
  (variantIdx = 2 ↔ (crit ≤ used ∧ used < full)) ∧
  -- Warning alert window [warn, crit).
  (variantIdx = 1 ↔ (warn ≤ used ∧ used < crit)) ∧
  -- Healthy operating window [0, warn).
  (variantIdx = 0 ↔ used < warn)
```

### 2. Multi-function relational contracts

Where a domain invariant spans multiple operations, `Spec.lean` relates them jointly. For `I-T5` (Hybrid Logical Clock `tick`), `HlcClusterContract` binds validity, physical wall-clock advancement, and logical counter rollover into one relational law (`SatisfiesIT5`):

- Clock exhaustion occurs **if and only if** `(phys = u64::MAX ∧ logical = u32::MAX ∧ now ≤ phys)`.
- Every valid tick strictly advances `(phys, logical)` in lexicographic order: `phys < phys' ∨ (phys = phys' ∧ logical < logical')`.
- Neither wall-clock time nor physical HLC time ever regresses: `now ≤ phys' ∧ phys ≤ phys'`.

### 3. Constructive non-vacuity witnesses

An overly restrictive precondition (`P → Q` where `P` is unsatisfiable) would make a theorem vacuously true. Every `Spec.lean` module therefore includes a machine-checked witness theorem proving its preconditions and relational predicates are inhabited by concrete Kiseki domain values:

| Specification Module | Non-Vacuity Theorem | Concrete Witness |
|---|---|---|
| `inplace_shard_inline_threshold/Spec.lean` | `default_adr030_config_satisfies_pre` | [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) defaults (`100 MiB` budget, `1000` files, `128 B .. 64 KiB`) |
| `inplace_pool_capacity_thresholds/Spec.lean` | `adr024_device_classes_ordered` | [ADR-024](../decisions/adr/024-device-management-and-capacity.md) NVMe `(75, 85, 97)` and HDD `(85, 92, 99)` thresholds |
| `inplace_format_versioning/Spec.lean` | `adr004_rolling_upgrade_examples` | [ADR-004](../decisions/adr/004-schema-versioning-and-upgrade.md) rolling upgrade pairs `(1, 1)`, `(2, 1)`, and `(1, 2)` |
| `kernel_core_invariants/Spec.lean` | `it5_nonvacuity_witnesses` | Wall-clock jump, drift increment, `u32::MAX` rollover, ceiling saturation |
| `kernel_unsafe_ffi_and_extent/Spec.lean` | `ffi_safety_pre_nonvacuous` | Both C `NULL` and an 8-byte-aligned live mutable `CallerMemory` buffer |

---

## Two verification patterns in Kiseki

Anneal's Stage 0 admission gate restricts verified units to `core` and `alloc` (rejecting external Cargo dependencies such as `tokio`, `tonic`, `serde`, `openraft`, and `redb`). Kiseki bridges this boundary cleanly using two complementary patterns:

### Pattern A: Direct in-place verification (`selected_unit`)

Self-contained modules inside production crates (`core`/`alloc`-only) are verified **directly in place** on the untouched source files under `crates/`. A `request.json` manifest points `rustc` at the production `.rs` file and names the target callable(s), requiring zero `Cargo.toml` changes or conditional compilation attributes:

- `crates/kiseki-log/src/shard_inline_threshold.rs` (`compute_shard_inline_threshold`)
- `crates/kiseki-chunk/src/device.rs` (`CapacityThresholds::nvme`, `CapacityThresholds::hdd`, `CapacityThresholds::health`)
- `crates/kiseki-common/src/versioning.rs` (`check_version`)

### Pattern B: Whole-crate invariant & FFI kernels (`crate`)

For pure decision logic embedded inside larger `serde`- or `tokio`-dependent modules, and for `unsafe extern "C"` raw-pointer FFI contracts ([ADR-043](../decisions/adr/043-system-library-ffi.md)), standalone zero-dependency kernel crates in `verification/` achieve whole-crate verification (`[OK] CRATE VERIFIED`, proving **every** required MIR body in the crate):

1. **Profile v1 (`Trusted.MirSemantics.CrateTheorem`)**: Used by `kernel_core_invariants` for pure scalar and fieldless-enum decision kernels. Profile v1 theorems connect directly to Anneal's **`lean-miri` semantic equivalence bridge**, executing exhaustive symbolic evaluation trees (`symProgExecTree_entry_eq_behavior`) over MIR.
2. **Profile v2 (`Trusted.MirSemantics.CrateTheoremV2`)**: Used by `kernel_unsafe_ffi_and_extent` (and the three in-place units) to model typed byte-level `CallerMemory`, references (`&self`), algebraic data types (`enum` payloads), and `unsafe extern "C"` raw-pointer dereferences (`*mut u64`) with explicit caller safety preconditions (`SpecsV2.safety`) and memory non-interference frame laws.

---

## What is verified

All 5 units (16 MIR callable bodies) pass standalone kernel replay with `0 sorry` and empty `taint_reasons: []`:

| Unit | Scope & Profile | Target Functions | Invariants & ADRs | Proved Guarantees |
|---|---|---|---|---|
| `inplace_shard_inline_threshold` | In-Place `selected_unit` (Profile v2) | `compute_shard_inline_threshold` (`kiseki-log`) | `I-SF1`, [ADR-030](../decisions/adr/030-dynamic-small-file-placement.md) | Output always stays within `[floor, ceiling]` when `floor ≤ ceiling`; equals exact `avail / proj` in interior; saturates at bounds; `proj = 0` never divides by zero. |
| `inplace_pool_capacity_thresholds` | In-Place `selected_unit` (Profile v2) | `CapacityThresholds::{nvme, hdd, health}` (`kiseki-chunk`) | `I-C5`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md) | Exact NVMe `(75, 85, 97)` & HDD `(85, 92, 99)` constructors; `&self` memory load safety; bidirectional `PoolHealth` (`Healthy`, `Warning`, `Critical`, `Full`) equivalences across all `u8` usage percentages. |
| `inplace_format_versioning` | In-Place `selected_unit` (Profile v2) | `check_version` (`kiseki-common`) | `I-CP3`, [ADR-004](../decisions/adr/004-schema-versioning-and-upgrade.md) | `Compatible` iff `reader = writer`; `ForwardCompatible` iff `writer < reader`; fail-closed `Incompatible` iff `reader < writer`; diagnostic `{ reader, writer }` fields never transpose arguments. |
| `kernel_core_invariants` | Whole-Crate `crate` (**Profile v1**, `lean-miri`) | `hlc_tick_valid`, `hlc_tick_phys`, `hlc_tick_logical`, `is_delta_gc_eligible`, `shard_accepts_writes`, `can_drain_node` | `I-T5`, `I-L4`, `I-A4`, `I-O6`, `F-O6`, `I-N4`, [ADR-033](../decisions/adr/033-initial-shard-topology.md), [ADR-034](../decisions/adr/034-shard-merge.md), [ADR-035](../decisions/adr/035-node-lifecycle-drain.md) | Joint HLC lexicographic monotonicity, wall-clock non-regression, and ceiling detection; GC blocked unless `seq` is strictly below all consumer views **and** the audit watermark; `Maintenance`, `Election`, `QuorumLost`, and `Retiring` shards reject writes; node drain blocked when surviving candidates `< RF`. |
| `kernel_unsafe_ffi_and_extent` | Whole-Crate `crate` (**Profile v2**, FFI) | `kiseki_ffi_write_u64_out`, `extent_is_adjacent_before_checked`, `should_auto_evacuate_spec_id3` | `I-D3`, [ADR-024](../decisions/adr/024-device-management-and-capacity.md), [ADR-029](../decisions/adr/029-raw-block-device-allocator.md), [ADR-043](../decisions/adr/043-system-library-ffi.md) | `unsafe extern "C"` out-pointer rejects `NULL` with `InvalidArgument` and untouched `CallerMemory`; valid aligned mutable pointer writes little-endian `u64`, satisfies read-after-write exactness (`loadIndirectV2`), and preserves **every** disjoint allocation/byte range (frame law); extent adjacency `off_a + len_a = off_b` holds over unbounded `Nat` across `u64^3` without overflow; strict `I-D3` SMART wear/sector thresholds. |

---

## C-FFI memory safety and frame contract (`ADR-043`)

`kiseki-client` exposes a C ABI (`crates/kiseki-client/src/ffi.rs`) where C and Python callers pass raw output pointers (`*mut u64`, `*mut KisekiClient`). In Profile v2, `kernel_unsafe_ffi_and_extent` formalizes the two-sided contract required at every `unsafe extern "C"` boundary:

1. **Caller safety obligation (`SpecsV2.safety` — `FfiOutPtrSafetyPre`)**: The raw pointer `out_ptr` is either C `NULL` (`allocId = none ∧ offsetBytes = 0`) or points to 8 in-bounds, 8-byte-aligned (`alignLog2 = 3`) bytes of a live, mutable allocation in `CallerMemory`.
2. **Callee guarantee (`SpecsV2.property` — `SatisfiesFfiOutPtrSpec`)**:
   - **Null isolation**: When `out_ptr` is `NULL`, the function returns `KisekiFfiStatus::InvalidArgument` and `cmOut = cmIn` (zero caller-memory mutation).
   - **Read-after-write exactness**: When `out_ptr` is non-null, returning `KisekiFfiStatus::Ok` guarantees `loadIndirectV2 (entryMemoryWithCaller cmOut) u64Ty ⟨aid, offset⟩ = .ok (some (.scalar value))`.
   - **Universal disjointness frame law**: For every typed memory place `(rTy, rPlace)` in `CallerMemory` that lies in a different allocation (`aid ≠ rPlace.allocId`) or a non-overlapping byte range (`offset + 8 ≤ rPlace.offset` or `rPlace.offset + size ≤ offset`), `loadIndirectV2` after the call is identical to `loadIndirectV2` before the call.

---

## Trusted computing base and scope boundaries

Understanding what a formal proof assumes is as important as understanding what it proves:

- **In the Trusted Computing Base (TCB)**:
  - Anneal's pinned `rustc` frontend and MIR extractor (`Captured.lean` generation).
  - Anneal's mechanized MIR operational semantics (`Trusted.MirSemantics`, Stage 0 Alpha), including little-endian byte encoding and reference validity invariants at function entry/exit.
  - The standalone Lean 4 kernel (`0 sorry`, using only Lean's standard `propext` and `Quot.sound` axioms) and each unit's `Spec.lean` definitions.
- **Outside current Stage 0 MIR scope** (covered by [ADR-037](../decisions/adr/037-test-infrastructure.md) integration, BDD, and chaos suites):
  - Asynchronous `tokio` task scheduling, `openraft` network message interleavings, `redb` B-tree disk persistence, `aws-lc-rs` C cryptographic primitives, and kernel FUSE/socket syscalls.
  - Full Rust aliasing models (Stacked Borrows / Tree Borrows) for mixed reference-and-raw-pointer bodies.

---

## Running and extending the verification suite

### Directory layout

```
verification/
├── README.md                                  # Quickstart & unit overview
├── batch.json                                 # Batch manifest (schema_version 1, all 5 units)
├── verify.sh                                  # One-command batch verification runner
├── inplace_shard_inline_threshold/            # Unit 1: I-SF1 / ADR-030 (in-place)
├── inplace_pool_capacity_thresholds/          # Unit 2: I-C5 / ADR-024 (in-place)
├── inplace_format_versioning/                 # Unit 3: I-CP3 / ADR-004 (in-place)
├── kernel_core_invariants/                    # Unit 4: I-T5, I-L4/I-A4, I-O6, I-N4 (Profile v1 crate)
├── kernel_unsafe_ffi_and_extent/              # Unit 5: ADR-043 FFI, Extent, I-D3 (Profile v2 crate)
└── receipts/                                  # Cryptographic Receipt v3 JSON artifacts
```

### Reproducing locally

Install `cargo-anneal` (`v0.2.0-alpha.17`) on Linux x86_64 (requires `bwrap` / `bubblewrap` for ExecSeal Tier 1 containment) and provision the pinned toolchain once:

```bash
cargo install --git https://github.com/google/anneal --tag v0.2.0-alpha.17 cargo-anneal
cargo anneal setup
```

Run all 5 units in batch mode:

```bash
./verification/verify.sh
```

Or verify a single unit and regenerate its receipt:

```bash
cargo anneal verify \
  --request verification/inplace_shard_inline_threshold/request.json \
  --receipt-out verification/receipts/inplace_shard_inline_threshold.receipt.json
```

### Adding a new verified invariant

1. **Isolate a dependency-free boundary**: Prefer an untouched `core`/`alloc`-only module in `crates/` (Pattern A, `selected_unit`) so proofs track production Rust directly; extract a standalone kernel crate (Pattern B, `crate`) when surrounding crate dependencies pull external crates.
2. **Author `Spec.lean` from `specs/` first**: Express the invariant from `specs/invariants.md` or the governing ADR as a relational `Prop` over `Nat` / `CallerMemory`, and prove a constructive non-vacuity witness theorem before writing `Proof.lean`.
3. **Prove `Expected.claim` in `Proof.lean`**: Discharge termination, well-formedness, and the relational postcondition without `sorry` or custom axioms.
4. **Register in `verification/batch.json`**: Run `./verification/verify.sh` and confirm the emitted receipt in `verification/receipts/` reports `"taint_reasons": []`.
