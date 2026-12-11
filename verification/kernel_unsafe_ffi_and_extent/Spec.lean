/-
  Declarative Profile v2 specification for `kiseki_kernel_unsafe_ffi_and_extent`:
  1. `unsafe extern "C" fn kiseki_ffi_write_u64_out` (`crates/kiseki-client/src/ffi.rs` pattern):
     - Explicit caller safety contract (`SpecsV2.safety`): `out_ptr` is either C `NULL`
       (`allocId = none ∧ offsetBytes = 0`) or points to 8 in-bounds, 8-byte-aligned bytes
       of a live mutable caller allocation.
     - Postcondition: `NULL` returns `KisekiFfiStatus::InvalidArgument` and leaves caller
       memory unchanged; valid `out_ptr` returns `KisekiFfiStatus::Ok`, writes `value` so
       `loadIndirectV2` reads back `Some value`, and preserves every disjoint memory region
       (frame / non-interference law).
  2. `extent_is_adjacent_before_checked` (hardened `crates/kiseki-block/src/extent.rs:26-34`):
     - Exact unbounded mathematical adjacency `off_a + len_a = off_b` over `Nat` across the
       entire `u64^3` domain, immune to `u64` addition overflow.
  3. `should_auto_evacuate_spec_id3` (`specs/invariants.md` I-D3, `enforcement-map.md`, `ADR-024`):
     - Strict `90 < wear_pct` (SSD) or `100 < reallocated_sectors` (HDD).
  4. Machine-checked counterexample / discrepancy theorems formalizing all 4 spec-vs-code
     divergences discovered in the Kiseki repository.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idFfiWrite : String := "rust-path-v1::kiseki_ffi_write_u64_out"
def idExtentChecked : String := "rust-path-v1::extent_is_adjacent_before_checked"
def idAutoEvacuate : String := "rust-path-v1::should_auto_evacuate_spec_id3"

abbrev u64Ty : MirTy := .int .i64 false

abbrev ffiStatusEnumTy : EnumTy :=
  { id := 4073858180,
    discrWidth := .isize,
    discrSigned := true,
    tagRepr := .scalar .i32 false,
    discriminants := [0, 4] }

/-- Explicit caller safety precondition for `unsafe extern "C" fn kiseki_ffi_write_u64_out`:
    `out_ptr` is either null (`allocId = none ∧ offsetBytes = 0`) or points to an in-bounds,
    8-byte-aligned (`alignLog2 = 3`), live, mutable allocation in `q.callerMem`. -/
noncomputable def FfiOutPtrSafetyPre (q : Query) : Prop :=
  match q.args with
  | [.ptr p, .scalar _] =>
    (p.allocId = none ∧ p.offsetBytes.toNat = 0) ∨
    (∃ (aid : AllocId) (alloc : Allocation),
      p.allocId = some aid ∧
      findAllocation aid q.callerMem.allocations = some alloc ∧
      alloc.live = true ∧
      alloc.mutability = .mut ∧
      isInBounds alloc p.offsetBytes.toNat 8 = true ∧
      isAligned alloc p.offsetBytes.toNat 3 = true)
  | _ => False

/-- Non-vacuity witness: both the null-pointer branch and the valid live mutable
    8-byte buffer branch of `FfiOutPtrSafetyPre` are constructively inhabited. -/
theorem ffi_safety_pre_nonvacuous :
    let v42 : Val := .scalar ⟨.i64, false, BitVec.ofNat 128 42⟩
    let buf : Allocation := {
      allocId := 1,
      alignLog2 := 3,
      mutability := .mut,
      bytes := [.uninit, .uninit, .uninit, .uninit, .uninit, .uninit, .uninit, .uninit],
      live := true
    }
    FfiOutPtrSafetyPre { args := [.ptr ⟨none, 0, .isize⟩, v42], callerMem := ⟨[]⟩ } ∧
    FfiOutPtrSafetyPre { args := [.ptr ⟨some 1, 0, .isize⟩, v42], callerMem := ⟨[buf]⟩ } := by
  dsimp only [FfiOutPtrSafetyPre]
  refine ⟨Or.inl ⟨rfl, rfl⟩, Or.inr ⟨1, _, rfl, rfl, rfl, rfl, rfl, rfl⟩⟩

noncomputable def safety (identity : String) (q : Query) : Prop :=
  if stringBeq identity idFfiWrite then FfiOutPtrSafetyPre q else True

/-- Declarative memory & status specification for `kiseki_ffi_write_u64_out`:
    - Variant `0` = `KisekiFfiStatus::Ok` (`0`)
    - Variant `1` = `KisekiFfiStatus::InvalidArgument` (`4`) -/
noncomputable def SatisfiesFfiOutPtrSpec
    (cmIn : CallerMemory) (p : PtrVal) (sVal : ScalarVal)
    (retVal : Val) (cmOut : CallerMemory) : Prop :=
  -- (A) Null pointer: rejected with `InvalidArgument` and zero memory mutation.
  (p.allocId = none →
    retVal = .enumVal ffiStatusEnumTy 1 ∧
    cmOut = cmIn) ∧
  -- (B) Non-null valid pointer: returns `Ok`, stores `sVal` at `(aid, offset)`,
  --     and preserves all disjoint typed loads (frame / non-interference law).
  (∀ aid : AllocId, p.allocId = some aid →
    retVal = .enumVal ffiStatusEnumTy 0 ∧
    loadIndirectV2 (entryMemoryWithCaller cmOut) u64Ty ⟨aid, p.offsetBytes.toNat⟩ =
      .ok (some (.scalar sVal)) ∧
    (∀ (rTy : MirTy) (rLay : LayoutData) (rPlace : MemPlace),
      layoutOfTyV2 rTy = some rLay →
      (aid ≠ rPlace.allocId ∨
       p.offsetBytes.toNat + 8 ≤ rPlace.offset ∨
       rPlace.offset + rLay.size ≤ p.offsetBytes.toNat) →
      loadIndirectV2 (entryMemoryWithCaller cmOut) rTy rPlace =
        loadIndirectV2 (entryMemoryWithCaller cmIn) rTy rPlace))

/-- Declarative unbounded mathematical specification for block extent adjacency:
    extent `[off_a, off_a + len_a)` immediately precedes `off_b` iff `off_a + len_a = off_b`
    in exact natural-number arithmetic (never wrapping modulo `2^64`). -/
def SatisfiesExtentAdjacency (offA lenA offB : Nat) (adj : Bool) : Prop :=
  adj = true ↔ offA + lenA = offB

/-- Declarative specification of `I-D3` (`specs/invariants.md`, `enforcement-map.md`, `ADR-024`):
    auto-evacuation triggers iff SMART wear is strictly `> 90%` OR reallocated sectors `> 100`. -/
def SatisfiesID3 (hasWear : Bool) (wearPct : Nat) (hasSectors : Bool) (sectors : Nat)
    (evac : Bool) : Prop :=
  evac = true ↔
    ((hasWear = true ∧ 90 < wearPct) ∨ (hasSectors = true ∧ 100 < sectors))

/-!
  ## Machine-Checked Spec-vs-Code Discrepancy Theorems

  Per the spec-first verification principle, we formalize the exact mathematical
  witnesses where Kiseki's current Rust implementation diverges from `specs/`.
-/

/-- Discrepancy 1 (`I-D3` vs `crates/kiseki-chunk/src/device.rs:173`):
    `specs/invariants.md` (I-D3), `specs/architecture/enforcement-map.md`, and `ADR-024`
    all specify `SMART wear > 90%` (strict `>`), whereas `ManagedDevice::should_auto_evacuate`
    implements `wear >= 90`. At `wear = 90%` (with 0 reallocated sectors), the production
    predicate returns `true`, violating `SatisfiesID3`. -/
theorem discrepancy_1_id3_smart_wear_at_90 :
    let codeImpl := decide (90 ≤ (90 : Nat))
    codeImpl = true ∧ ¬ SatisfiesID3 true 90 false 0 codeImpl := by
  refine ⟨rfl, ?_⟩
  intro hSat
  have hDisj := hSat.mp rfl
  cases hDisj with
  | inl hW => exact Nat.lt_irrefl 90 hW.2
  | inr hS => cases hS.1

/-- Discrepancy 2 (`ADR-024` 5-state capacity machine vs `crates/kiseki-chunk/src/device.rs:43-52, 95-108`):
    `ADR-024` specifies a distinct `ReadOnly` state (`[92%, 95%)` on NVMe, `[97%, 99%)` on HDD)
    between `Critical` and `Full` that rejects external writes while reserving headroom for internal
    compaction/tiering. `device.rs` omits `ReadOnly`, collapsing `93%` NVMe usage into the same
    `Critical` state as `90%`. -/
theorem discrepancy_2_adr024_nvme_93_readonly_collapsed :
    let usage : Nat := 93
    -- In ADR-024: Critical is `[90, 92)`, ReadOnly is `[92, 95)`, Full is `>= 95`.
    (92 ≤ usage ∧ usage < 95) ∧
    -- In `device.rs`: both `90` and `93` satisfy `critical (90) <= u && u < full (95)`.
    (90 ≤ 90 ∧ 90 < 95) ∧ (90 ≤ usage ∧ usage < 95) := by
  decide

/-- Discrepancy 3 (`Extent::end` / `Extent::is_adjacent_before` in `crates/kiseki-block/src/extent.rs:26-34`):
    `self.offset + self.length == other.offset` performs unchecked `u64` addition. At
    `(off_a = 2^64 - 1, len_a = 1, off_b = 0)`, 64-bit modular arithmetic wraps `(off_a + len_a) % 2^64`
    to `0 == off_b` (`true`, a false adjacency!), whereas exact `SatisfiesExtentAdjacency` requires `false`
    (and under `overflow-checks = true, panic = "abort"` in Kiseki's release profile, `Extent::end` aborts). -/
theorem discrepancy_3_extent_wrapping_false_positive :
    let u64Mod : Nat := 18446744073709551616
    let offA : Nat := 18446744073709551615
    let lenA : Nat := 1
    let offB : Nat := 0
    let wrappingImpl : Bool := decide (Nat.mod (offA + lenA) u64Mod = offB)
    wrappingImpl = true ∧ ¬ SatisfiesExtentAdjacency offA lenA offB wrappingImpl := by
  refine ⟨by decide, ?_⟩
  intro hSat
  have hEq := hSat.mp (by decide)
  exact absurd hEq (by decide)

/-- Discrepancy 4 (`compute_shard_inline_threshold` in `crates/kiseki-log/src/shard_inline_threshold.rs:46`):
    `raw.min(ceiling_bytes).max(floor_bytes)` assumes `floor_bytes <= ceiling_bytes` without
    validating configuration bounds. When `ceiling_bytes < floor_bytes` (e.g., `floor = 1024, ceiling = 512`),
    the returned value (`1024`) strictly exceeds `ceiling_bytes` (`512`), violating `I-SF1`'s upper bound. -/
theorem discrepancy_4_isf1_inverted_bounds :
    let raw : Nat := 256
    let floor : Nat := 1024
    let ceiling : Nat := 512
    let implOut : Nat := if (if raw ≤ ceiling then raw else ceiling) ≤ floor
                         then floor
                         else (if raw ≤ ceiling then raw else ceiling)
    ¬ (implOut ≤ ceiling) := by
  decide

/-! ## Crate-Wide Behavioral Contracts (`SpecsV2.property`) -/

noncomputable def FfiWriteContract (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    body.identity = idFfiWrite ∧
    body.isUnsafe = true ∧
    body.abi = .c false ∧
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      FfiOutPtrSafetyPre q →
      match q.args with
      | [.ptr ptr, .scalar sVal] =>
        let ep := entryProgForBody p 0
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ (retVal : Val) (cmOut : CallerMemory),
          SatisfiesFfiOutPtrSpec q.callerMem ptr sVal retVal cmOut ∧
          BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
      | _ => False

noncomputable def ExtentCheckedContract (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 1 with
  | none => False
  | some body =>
    body.identity = idExtentChecked ∧
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB] =>
        let ep := entryProgForBody p 1
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ adj : Bool,
          SatisfiesExtentAdjacency
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat adj ∧
          BehaviorV2 ep q (.returned ⟨.bool adj, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool adj, q.callerMem⟩)
      | _ => False

noncomputable def AutoEvacuateID3Contract (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 2 with
  | none => False
  | some body =>
    body.identity = idAutoEvacuate ∧
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.bool hasWear, .scalar sWear, .bool hasSectors, .scalar sSectors] =>
        let ep := entryProgForBody p 2
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ evac : Bool,
          SatisfiesID3 hasWear sWear.bits.toNat hasSectors sSectors.bits.toNat evac ∧
          BehaviorV2 ep q (.returned ⟨.bool evac, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool evac, q.callerMem⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  FfiWriteContract p ∧
  ExtentCheckedContract p ∧
  AutoEvacuateID3Contract p

noncomputable def specs : SpecsV2 := ⟨safety, property⟩

end Spec
