# Kiseki Formal Verification Suite (`anneal.rs` + Lean 4)

This directory contains Kiseki's machine-checked formal verification suite built with Google's [**Anneal**](https://github.com/google/anneal) (`cargo-anneal v0.2.0-alpha.17`), which captures compiled Rust MIR via `rustc` and replays total-correctness proofs inside a standalone, sandboxed Lean 4 kernel (`linux_bwrap`, ExecSeal Tier 1).

For the full architectural overview, spec-first methodology, memory/FFI contracts, and trust boundary documentation, see [`docs/architecture/formal-verification.md`](../docs/architecture/formal-verification.md).

---

## Verified Units Summary

All 5 units (16 MIR callable bodies) pass standalone Lean 4 kernel replay (`[6/6]`) with **`0 sorry`**, **`taint_reasons: []`**, and only Lean's standard propositional/quotient axioms (`[propext]` / `[Quot.sound, propext]`).

| # | Unit Directory | Mode & Profile | Rust Target(s) | Kiseki Specs / ADRs Verified | Verdict & Kernel Replay |
|---|----------------|----------------|----------------|------------------------------|-------------------------|
| 1 | `inplace_shard_inline_threshold/` | In-Place `selected_unit` (Profile v2) | `crates/kiseki-log/src/shard_inline_threshold.rs` (`compute_shard_inline_threshold`) | **`I-SF1`**, **`ADR-030 §3`**, `small-file-placement.feature`: `[floor, ceiling]` envelope, exact interior `avail / proj` quotient, floor/ceiling saturation, `proj = 0` division-by-zero safety | `[SCOPED] VERIFIED` (1 body, `0 sorry`, `[propext]`) |
| 2 | `inplace_pool_capacity_thresholds/` | In-Place `selected_unit` (Profile v2) | `crates/kiseki-chunk/src/device.rs` (`CapacityThresholds::nvme`, `::hdd`, `::health`) | **`I-C5`**, `device-management.feature`, **`ADR-024`**: NVMe `(75, 85, 97)` & HDD `(85, 92, 99)` constructors + bidirectional `PoolHealth` regime equivalences (`Healthy`, `Warning`, `Critical`, `Full`) | `[SCOPED] VERIFIED` (3 bodies, `0 sorry`, `[propext]`) |
| 3 | `inplace_format_versioning/` | In-Place `selected_unit` (Profile v2) | `crates/kiseki-common/src/versioning.rs` (`check_version`) | **`I-CP3`**, **`ADR-004`**: Rolling-upgrade wire-format negotiation (`Compatible` iff `r = w`, `ForwardCompatible` iff `w < r`, fail-closed `Incompatible` iff `r < w`) + unswapped `{ reader, writer }` payload fidelity | `[SCOPED] VERIFIED` (1 body, `0 sorry`, `[propext]`) |
| 4 | `kernel_core_invariants/` | Whole-Crate `crate` (**Profile v1**, `lean-miri`-bridged `CrateTheorem`) | `lib.rs` (6 bodies covering HLC, GC watermarks, shard lifecycle, node drain) | **`I-T5`** (joint 3-fn HLC strict lexicographic monotonicity, wall-clock dominance, `(u64::MAX, u32::MAX)` exhaustion), **`I-L4` & `I-A4`** (multi-view + audit GC watermark protection), **`I-O6` / `F-O6` / `ADR-033` / `ADR-034`** (7-state `ShardLifecycleState` write admission), **`I-N4`** (node drain `RF` floor) | `[OK] CRATE VERIFIED` (6/6 bodies, `0 sorry`, `[propext]`) |
| 5 | `kernel_unsafe_ffi_and_extent/` | Whole-Crate `crate` (**Profile v2**, `CrateTheoremV2` + `foreign_entry_contracts`) | `lib.rs` (`unsafe extern "C" fn kiseki_ffi_write_u64_out`, `extent_is_adjacent_before_checked`, `should_auto_evacuate_spec_id3`) | **`ADR-043` C-FFI out-pointer contract** (`NULL` -> `InvalidArgument` + unchanged `CallerMemory`; valid aligned live mutable buffer -> `Ok` + read-after-write exactness + universal disjointness frame law), overflow-immune **`Extent`** adjacency over `u64^3` (**`ADR-029`**), strict **`I-D3`** auto-evacuation (`wear > 90` or `sectors > 100`) | `[OK] CRATE VERIFIED` (5/5 bodies, `0 sorry`, `[Quot.sound, propext]`) |

---

## Directory Layout

```text
verification/
├── README.md                                  # Quickstart & suite overview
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
│   ├── Spec.lean
│   └── Proof.lean
└── receipts/                                  # Machine-verifiable Anneal Receipt v3 JSON artifacts
    ├── inplace_shard_inline_threshold.receipt.json
    ├── inplace_pool_capacity_thresholds.receipt.json
    ├── inplace_format_versioning.receipt.json
    ├── kernel_core_invariants.receipt.json
    └── kernel_unsafe_ffi_and_extent.receipt.json
```

---

## Reproducing Verification Locally

### Prerequisites

1. Linux x86_64 with `bwrap` (`bubblewrap`) enabled for Anneal's ExecSeal Tier 1 sandbox.
2. Install `cargo-anneal` (`v0.2.0-alpha.17`) and provision its pinned `rustc` + Lean 4 toolchain:
   ```bash
   cargo install --git https://github.com/google/anneal --tag v0.2.0-alpha.17 cargo-anneal
   cargo anneal setup
   ```

### Run All 5 Verification Units (Batch Mode)

```bash
./verification/verify.sh
```

Or run an individual verification unit directly:

```bash
cargo anneal verify \
  --request verification/inplace_shard_inline_threshold/request.json \
  --receipt-out verification/receipts/inplace_shard_inline_threshold.receipt.json
```

Every run regenerates the cryptographically hashed Receipt v3 JSON files under `verification/receipts/`, recording the MIR digest, `Spec.lean` SHA-256 commitment, standalone kernel replay declaration count, `0 sorry` audit, and empty `taint_reasons: []`.
