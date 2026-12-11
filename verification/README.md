# Kiseki Formal Verification Suite (`anneal.rs` + Lean 4)

This directory contains an end-to-end, untainted formal verification suite for Kiseki built with Google's [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`), which captures compiled Rust MIR via `rustc` and replays total-correctness proofs inside a standalone, sandboxed Lean 4 kernel (`linux_bwrap`, ExecSeal Tier 1).

No existing files in the Kiseki repository were modified to build or run this suite.

---

## 1. Feasibility Assessment: `anneal.rs` on Kiseki

### What Anneal Stage 0 Alpha Can and Cannot Verify Directly Today

Anneal (`0.2.0-alpha.17`) enforces a fail-closed Stage 0 admission boundary:

1. **Direct `--manifest-path` on existing Kiseki `Cargo.toml` crates is rejected today** because:
   - Anneal refuses external crate dependencies (`serde`, `thiserror`, `tokio`, `tonic`, `openraft`, `redb`, `libc`, `aws-lc-rs`, `zeroize`, `tracing`) — only `core` and `alloc` are modeled in `Trusted.MirSemantics`.
   - Anneal's Cargo manifest preflight rejects workspace `[profile.*]`, `[lints]`, and ancestor `rust-toolchain.toml` overrides so verification cannot diverge from Anneal's pinned `rustc` (`nightly-2026-04-04`) and MIR semantics.
   - Async executors, OS/network I/O (`io_uring`, gRPC, sockets), atomics/locks, trait objects with external vtables, and closures capturing external state lie outside Stage 0 MIR semantics.

2. **Two zero-touch verification patterns work cleanly on Kiseki today** and are implemented end-to-end in this folder:
   - **Pattern A — Direct In-Place Verification (`"kind": "selected_unit"`) on Untouched Production Source Files:**
     Using Anneal's `request.json` schema (`anneal_request` v1), any self-contained module in `crates/` (`core`/`alloc`-only) can be compiled and verified **directly in place** without touching `Cargo.toml` or editing a single line of production Rust. Units 1–3 verify untouched production code in `crates/kiseki-log/src/shard_inline_threshold.rs`, `crates/kiseki-chunk/src/device.rs`, and `crates/kiseki-common/src/versioning.rs`.
   - **Pattern B — Whole-Crate Verification (`"kind": "crate"`, `[OK] CRATE VERIFIED`) on Zero-Dependency Domain & FFI Kernels:**
     For pure decision predicates embedded inside larger `serde`/`tokio`-dependent modules — or where we verify spec-compliant fixes and `unsafe extern "C"` raw-pointer FFI patterns — standalone zero-dependency kernel crates achieve Anneal's strongest whole-crate verdicts:
     - **Profile v1 (`Trusted.MirSemantics.CrateTheorem`)**: pure scalar & fieldless-enum domain logic backed by Anneal's **`lean-miri` semantic equivalence bridge** (Unit 4).
     - **Profile v2 (`Trusted.MirSemantics.CrateTheoremV2`)**: references, ADTs, `CallerMemory`, and `unsafe extern "C"` raw-pointer dereference stores with explicit caller safety preconditions (`SpecsV2.safety`) and disjointness frame laws (Unit 5).

---

## 2. Spec-First Methodology (Avoiding "Echo Specs")

A formal proof is only meaningful if the Lean specification expresses **what the system must guarantee according to its architecture & domain specs**, not an operational translation of what the Rust `if`/`match` branches currently happen to compute.

Every `Spec.lean` in this suite follows four rules:

1. **Derived strictly from `specs/` and `ADR-*`:** Specifications are authored from `specs/invariants.md`, `specs/ubiquitous-language.md`, `specs/architecture/enforcement-map.md`, `specs/features/*.feature`, and `specs/architecture/adr/*.md`.
2. **Relational & bidirectional (`↔`), never operational:** Instead of copying sequential `if/else` control flow or modular `BitVec` arithmetic into `Spec.lean`, predicates state mathematical properties over unbounded `Nat` and bidirectional regime equivalences (e.g., `SatisfiesIC5`, `SatisfiesADR004`, `SatisfiesIT5`, `SatisfiesFfiOutPtrSpec`).
3. **Constructive non-vacuity witnesses:** Every specification module proves a machine-checked witness theorem (`default_adr030_config_satisfies_pre`, `adr024_device_classes_ordered`, `adr004_rolling_upgrade_examples`, `it5_nonvacuity_witnesses`, `ffi_safety_pre_nonvacuous`) demonstrating that its preconditions and invariants are non-empty on concrete Kiseki parameters.
4. **Discrepancies are proven, not papered over:** Where Kiseki's current Rust code diverges from `specs/`, we do **not** weaken the Lean spec to match the code. Instead, `kernel_unsafe_ffi_and_extent/Spec.lean` keeps the faithful domain specification and proves machine-checked counterexample theorems demonstrating each divergence.

---

## 3. Verified Validation Suite Summary

All 5 units pass standalone Lean 4 kernel replay (`[6/6]`) inside `linux_bwrap` with **`0 sorry`**, **`taint_reasons: []`**, and only Lean's standard propositional/quotient axioms (`[propext]` / `[Quot.sound, propext]`).

| # | Unit Directory | Mode & Profile | Rust Target(s) | Kiseki Specs / ADRs Verified | Verdict & Kernel Replay |
|---|----------------|----------------|----------------|------------------------------|-------------------------|
| 1 | `inplace_shard_inline_threshold/` | In-Place `selected_unit` (Profile v2) | Untouched `crates/kiseki-log/src/shard_inline_threshold.rs` (`compute_shard_inline_threshold`) | **`I-SF1`**, **`ADR-030 §3`**, `small-file-placement.feature`: `[floor, ceiling]` envelope, exact interior `avail / proj` quotient, floor/ceiling saturation, `proj = 0` division-by-zero safety under `floor ≤ ceiling` | `[SCOPED] VERIFIED` (1 body, `0 sorry`, `[propext]`) |
| 2 | `inplace_pool_capacity_thresholds/` | In-Place `selected_unit` (Profile v2) | Untouched `crates/kiseki-chunk/src/device.rs` (`CapacityThresholds::nvme`, `::hdd`, `::health`) | **`I-C5`**, `device-management.feature`, **`ADR-024`**: NVMe `(75, 85, 97)` & HDD `(85, 92, 99)` constructors + bidirectional `PoolHealth` regime equivalences (`Healthy`, `Warning`, `Critical`, `Full`) | `[SCOPED] VERIFIED` (3 bodies, `0 sorry`, `[propext]`) |
| 3 | `inplace_format_versioning/` | In-Place `selected_unit` (Profile v2) | Untouched `crates/kiseki-common/src/versioning.rs` (`check_version`) | **`I-CP3`**, **`ADR-004`**: Rolling-upgrade wire-format negotiation (`Compatible` iff `r = w`, `ForwardCompatible` iff `w < r`, fail-closed `Incompatible` iff `r < w`) + unswapped `{ reader, writer }` payload fidelity | `[SCOPED] VERIFIED` (1 body, `0 sorry`, `[propext]`) |
| 4 | `kernel_core_invariants/` | Whole-Crate `crate` (**Profile v1**, `lean-miri`-bridged `CrateTheorem`) | `lib.rs` (6 bodies extracted from `time.rs`, `watermark.rs`, `shard.rs`, `node_lifecycle.rs`) | **`I-T5`** (joint 3-fn HLC strict lexicographic monotonicity, wall-clock dominance, `(u64::MAX, u32::MAX)` exhaustion), **`I-L4` & `I-A4`** (multi-view + audit GC watermark protection), **`I-O6` / `F-O6` / `ADR-033` / `ADR-034`** (7-state `ShardLifecycleState` write admission), **`I-N4`** (node drain `RF` floor) | `[OK] CRATE VERIFIED` (6/6 bodies, `0 sorry`, `[propext]`) |
| 5 | `kernel_unsafe_ffi_and_extent/` | Whole-Crate `crate` (**Profile v2**, `CrateTheoremV2` + `foreign_entry_contracts`) | `lib.rs` (`unsafe extern "C" fn kiseki_ffi_write_u64_out`, `extent_is_adjacent_before_checked`, `should_auto_evacuate_spec_id3` + enum discriminants) | **`crates/kiseki-client/src/ffi.rs` C-FFI out-pointer pattern** (`NULL` -> `InvalidArgument` + unchanged `CallerMemory`; valid aligned live mutable buffer -> `Ok` + read-after-write exactness + universal disjointness frame law), overflow-immune **`Extent`** adjacency over `u64^3`, strict **`I-D3`** auto-evacuation (`wear > 90` or `sectors > 100`), plus **4 discrepancy theorems** | `[OK] CRATE VERIFIED` (5/5 bodies, `0 sorry`, `[Quot.sound, propext]`) |

---

## 4. Formalized Spec-vs-Code Discrepancies

Applying the spec-first methodology uncovered **four concrete discrepancies** between Kiseki's specifications (`specs/`) and its current Rust implementation (`crates/`). All four are formally mechanized in `kernel_unsafe_ffi_and_extent/Spec.lean`:

### Discrepancy 1 — `I-D3` SMART Wear Off-by-One (`> 90%` in Spec vs `>= 90%` in Code)
- **Specification:**
  - `specs/invariants.md` (`I-D3`, line 179): *"Auto-evacuation triggers on SMART wear > 90% (SSD) or reallocated sectors > 100 (HDD)."*
  - `specs/architecture/enforcement-map.md` (line 119): *"I-D3: Auto-evacuation on SMART wear > 90% or reallocated sectors > 100."*
  - `specs/architecture/adr/024-device-management-and-capacity.md` (line 202): *"SMART wear_level_pct > 90% (SSD approaching endurance limit)."*
- **Current Rust Code (`crates/kiseki-chunk/src/device.rs:171-180`):**
  ```rust
  if let Some(wear) = self.smart_wear_pct {
      if wear >= 90 { // <-- triggers prematurely at wear == 90%
          return true;
      }
  }
  ```
  *(Note: `reallocated_sectors > 100` on line 177 correctly uses strict `>`, making `wear >= 90` an asymmetric off-by-one.)*
- **Lean Counterexample Theorem:** `Spec.discrepancy_1_id3_smart_wear_at_90` (`kernel_unsafe_ffi_and_extent/Spec.lean:127-135`), paired with whole-crate verification of the spec-faithful `should_auto_evacuate_spec_id3`.

### Discrepancy 2 — `ADR-024` 5-State Pool Capacity Machine (`ReadOnly` Tier Omitted in `PoolHealth`)
- **Specification (`specs/architecture/adr/024-device-management-and-capacity.md`, lines 99-154):**
  Defines a **5-state** capacity model (`Healthy -> Warning -> Critical -> ReadOnly -> Full`) with an explicit `ReadOnly` band (`[92%, 95%)` on NVMe, `[97%, 99%)` on HDD) that drains in-flight writes and rejects external writes while preserving headroom for internal compaction and tiering before `Full` (`ENOSPC`).
- **Current Rust Code (`crates/kiseki-chunk/src/device.rs:43-52, 68-108`) & `device-management.feature`:**
  Implements a **4-state** `PoolHealth` enum (`Healthy`, `Warning`, `Critical`, `Full`) with NVMe thresholds `(75, 85, 97)` and HDD thresholds `(85, 92, 99)`, collapsing `[critical_pct, full_pct)` into `Critical`.
- **Lean Counterexample Theorem:** `Spec.discrepancy_2_adr024_nvme_93_readonly_collapsed` (`kernel_unsafe_ffi_and_extent/Spec.lean:142-148`).

### Discrepancy 3 — `Extent::end` / `Extent::is_adjacent_before` Unchecked `u64` Addition Overflow
- **Domain Requirement (`crates/kiseki-block/src/extent.rs:26-45`):**
  Two block extents `[off_a, off_a + len_a)` and `[off_b, off_b + len_b)` are adjacent iff `off_a + len_a = off_b` in exact natural-number arithmetic.
- **Current Rust Code (`crates/kiseki-block/src/extent.rs:27, 33`):**
  `pub fn end(&self) -> u64 { self.offset + self.length }` and `self.end() == other.offset` use unchecked `+` on `u64`.
  - Under Kiseki's workspace release profile (`overflow-checks = true`, `panic = "abort"` in root `Cargo.toml:150-156`), calling `end()` or `is_adjacent_before()` on `(offset = u64::MAX, length = 1)` **aborts the process**.
  - Under wrapping 64-bit arithmetic, `(u64::MAX + 1) mod 2^64 == 0`, producing a **false-positive adjacency** with an extent at offset `0` and corrupting `Extent::merge`.
- **Lean Counterexample Theorem & Verified Fix:** `Spec.discrepancy_3_extent_wrapping_false_positive` (`kernel_unsafe_ffi_and_extent/Spec.lean:155-165`), paired with whole-crate verification of overflow-free `extent_is_adjacent_before_checked` (`off_a <= off_b && (off_b - off_a) == len_a`) over all `(u64, u64, u64)`.

### Discrepancy 4 — `compute_shard_inline_threshold` Unvalidated Inverted Bounds (`floor_bytes > ceiling_bytes`)
- **Specification (`specs/invariants.md` `I-SF1`, `ADR-030 §3`):**
  The inline threshold must always lie within `[INLINE_FLOOR, INLINE_CEILING]` (in particular, `result <= ceiling_bytes`).
- **Current Rust Code (`crates/kiseki-log/src/shard_inline_threshold.rs:46`):**
  `raw.min(ceiling_bytes).max(floor_bytes)` does not assert or validate `floor_bytes <= ceiling_bytes`. If a caller passes inverted bounds (e.g. `floor_bytes = 1024, ceiling_bytes = 512`), `.max(floor_bytes)` overrides `.min(ceiling_bytes)` and returns `1024 > ceiling_bytes`.
- **Lean Counterexample Theorem & Precondition Contract:** `Spec.discrepancy_4_isf1_inverted_bounds` (`kernel_unsafe_ffi_and_extent/Spec.lean:171-179`); Unit 1 (`inplace_shard_inline_threshold/Spec.lean`) therefore states `floor_bytes <= ceiling_bytes` as an explicit `validConfigPre` precondition proven inhabited by ADR-030's `(128, 65536)` defaults.

---

## 5. Directory Layout

```text
validation/
├── README.md                                  # Architecture, findings, discrepancies & usage guide
├── batch.json                                 # Anneal batch manifest (schema_version 1, all 5 units)
├── verify.sh                                  # One-command batch verification script
├── inplace_shard_inline_threshold/            # Unit 1: In-place I-SF1 / ADR-030 verification
│   ├── request.json                           # Targets ../../crates/kiseki-log/src/shard_inline_threshold.rs
│   ├── Spec.lean
│   └── Proof.lean
├── inplace_pool_capacity_thresholds/          # Unit 2: In-place I-C5 / ADR-024 verification
│   ├── request.json                           # Targets ../../crates/kiseki-chunk/src/device.rs
│   ├── Spec.lean
│   └── Proof.lean
├── inplace_format_versioning/                 # Unit 3: In-place I-CP3 / ADR-004 verification
│   ├── request.json                           # Targets ../../crates/kiseki-common/src/versioning.rs
│   ├── Spec.lean
│   └── Proof.lean
├── kernel_core_invariants/                    # Unit 4: Whole-crate Profile v1 (lean-miri CrateTheorem)
│   ├── lib.rs                                 # I-T5 (HLC), I-L4/I-A4 (GC), I-O6 (Shard), I-N4 (Drain)
│   ├── request.json
│   ├── Spec.lean
│   └── Proof.lean
├── kernel_unsafe_ffi_and_extent/              # Unit 5: Whole-crate Profile v2 (CrateTheoremV2 + FFI)
│   ├── lib.rs                                 # unsafe extern "C" out-ptr, checked Extent, I-D3
│   ├── request.json
│   ├── Spec.lean                              # FFI memory/frame contract + 4 discrepancy theorems
│   └── Proof.lean
└── receipts/                                  # Machine-verifiable Anneal Receipt v3 JSON artifacts
    ├── inplace_shard_inline_threshold.receipt.json
    ├── inplace_pool_capacity_thresholds.receipt.json
    ├── inplace_format_versioning.receipt.json
    ├── kernel_core_invariants.receipt.json
    └── kernel_unsafe_ffi_and_extent.receipt.json
```

---

## 6. Reproducing Verification Locally

### Prerequisites

1. Linux x86_64 with `bwrap` (`bubblewrap`) enabled for Anneal's ExecSeal Tier 1 sandbox.
2. Install `cargo-anneal` (`v0.2.0-alpha.17`) and provision its pinned `rustc` + Lean 4 toolchain:
   ```bash
   cargo install --git https://github.com/google/anneal --tag v0.2.0-alpha.17 cargo-anneal
   cargo anneal setup
   ```

### Run All 5 Verification Units (Batch Mode)

```bash
./validation/verify.sh
```

Or run an individual verification unit directly:

```bash
cargo anneal verify \
  --request validation/inplace_shard_inline_threshold/request.json \
  --receipt-out validation/receipts/inplace_shard_inline_threshold.receipt.json
```

Every run regenerates the cryptographically hashed Receipt v3 JSON files under `validation/receipts/`, recording the MIR digest, `Spec.lean` SHA-256 commitment, standalone kernel replay declaration count, `0 sorry` audit, and empty `taint_reasons: []`.
