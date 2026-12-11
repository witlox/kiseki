/-
  Declarative in-place Profile v2 specification (`SelectedUnitsTheoremV2` + `SpecsV2`)
  for `crates/kiseki-client/src/ffi_kernel.rs` (`ADR-043` System Library & C-FFI Policy),
  covering all three `unsafe extern "C"` boundary entry points wired across the 8
  `libkiseki_client` C-FFI exports (`kiseki_open`, `kiseki_close`, `kiseki_read`,
  `kiseki_write`, `kiseki_stat`, `kiseki_stage`, `kiseki_release`, `kiseki_cache_stats`):
  1. `kiseki_ffi_write_u64_out(out_ptr: *mut u64, value: u64) -> KisekiStatus`:
     `NULL -> InvalidArgument (4) ∧ cmOut = cmIn`; valid aligned mutable 8-byte
     allocation -> `Ok (0)`, `loadIndirectV2` reads back `Some value`, and every
     disjoint region in `CallerMemory` is preserved (universal frame law).
  2. `kiseki_ffi_check_nonnull(ptr: *const u8) -> KisekiStatus`:
     mandatory handle / C-string / struct pointer gate (`NULL -> InvalidArgument (4)`,
     live in-bounds/one-past-end pointer -> `Ok (0)`, `cmOut = cmIn` in all cases).
  3. `kiseki_ffi_check_slice_ptr(buf: *const u8, len: u64) -> KisekiStatus`:
     byte-slice `(buf, len)` boundary (`len = 0 -> Ok (0)` even on `NULL`;
     `len > 0 ∧ NULL -> InvalidArgument (4)`; `len > 0 ∧ live in-bounds [off, off+len) -> Ok (0)`,
     with `cmOut = cmIn` in all cases).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idFfiWrite : String := "rust-path-v1::kiseki_ffi_write_u64_out"
def idFfiNonnull : String := "rust-path-v1::kiseki_ffi_check_nonnull"
def idFfiSlice : String := "rust-path-v1::kiseki_ffi_check_slice_ptr"

abbrev u8Ty : MirTy := .int .i8 false
abbrev u64Ty : MirTy := .int .i64 false

/-- Explicit caller safety precondition for `unsafe extern "C" fn kiseki_ffi_write_u64_out`. -/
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

/-- Explicit caller safety precondition for `unsafe extern "C" fn kiseki_ffi_check_nonnull`. -/
noncomputable def FfiNonnullSafetyPre (q : Query) : Prop :=
  match q.args with
  | [.ptr p] =>
    (p.allocId = none ∧ p.offsetBytes.toNat = 0) ∨
    (∃ (aid : AllocId) (alloc : Allocation),
      p.allocId = some aid ∧
      findAllocation aid q.callerMem.allocations = some alloc ∧
      alloc.live = true ∧
      p.offsetBytes.toNat ≤ alloc.bytes.length)
  | _ => False

/-- Explicit caller safety precondition for `unsafe extern "C" fn kiseki_ffi_check_slice_ptr`. -/
noncomputable def FfiSliceSafetyPre (q : Query) : Prop :=
  match q.args with
  | [.ptr p, .scalar sLen] =>
    (sLen.bits.toNat = 0 ∧
      (p.allocId = none ∨
       ∃ (aid : AllocId) (alloc : Allocation),
         p.allocId = some aid ∧
         findAllocation aid q.callerMem.allocations = some alloc)) ∨
    (0 < sLen.bits.toNat ∧ p.allocId = none ∧ p.offsetBytes.toNat = 0) ∨
    (0 < sLen.bits.toNat ∧
      ∃ (aid : AllocId) (alloc : Allocation),
        p.allocId = some aid ∧
        findAllocation aid q.callerMem.allocations = some alloc ∧
        alloc.live = true ∧
        isInBounds alloc p.offsetBytes.toNat sLen.bits.toNat = true)
  | _ => False

/-- Non-vacuity witnesses across all 3 Profile v2 C-FFI pointer & slice preconditions. -/
theorem ffi_safety_pre_nonvacuous :
    let v0 : Val := .scalar ⟨.i64, false, BitVec.ofNat 128 0⟩
    let v4 : Val := .scalar ⟨.i64, false, BitVec.ofNat 128 4⟩
    let v42 : Val := .scalar ⟨.i64, false, BitVec.ofNat 128 42⟩
    let buf : Allocation := {
      allocId := 1,
      alignLog2 := 3,
      mutability := .mut,
      bytes := [.uninit, .uninit, .uninit, .uninit, .uninit, .uninit, .uninit, .uninit],
      live := true
    }
    FfiOutPtrSafetyPre { args := [.ptr ⟨none, 0, .isize⟩, v42], callerMem := ⟨[]⟩ } ∧
    FfiOutPtrSafetyPre { args := [.ptr ⟨some 1, 0, .isize⟩, v42], callerMem := ⟨[buf]⟩ } ∧
    FfiNonnullSafetyPre { args := [.ptr ⟨none, 0, .isize⟩], callerMem := ⟨[]⟩ } ∧
    FfiNonnullSafetyPre { args := [.ptr ⟨some 1, 0, .isize⟩], callerMem := ⟨[buf]⟩ } ∧
    FfiSliceSafetyPre { args := [.ptr ⟨none, 0, .isize⟩, v0], callerMem := ⟨[]⟩ } ∧
    FfiSliceSafetyPre { args := [.ptr ⟨none, 0, .isize⟩, v4], callerMem := ⟨[]⟩ } ∧
    FfiSliceSafetyPre { args := [.ptr ⟨some 1, 0, .isize⟩, v4], callerMem := ⟨[buf]⟩ } := by
  dsimp only [FfiOutPtrSafetyPre, FfiNonnullSafetyPre, FfiSliceSafetyPre]
  refine ⟨Or.inl ⟨rfl, rfl⟩,
          Or.inr ⟨1, _, rfl, rfl, rfl, rfl, rfl, rfl⟩,
          Or.inl ⟨rfl, rfl⟩,
          Or.inr ⟨1, _, rfl, rfl, rfl, by decide⟩,
          Or.inl ⟨rfl, Or.inl rfl⟩,
          Or.inr (Or.inl ⟨by decide, rfl, rfl⟩),
          Or.inr (Or.inr ⟨by decide, 1, _, rfl, rfl, rfl, rfl⟩)⟩

noncomputable def safety (identity : String) (q : Query) : Prop :=
  if stringBeq identity idFfiWrite then FfiOutPtrSafetyPre q
  else if stringBeq identity idFfiNonnull then FfiNonnullSafetyPre q
  else if stringBeq identity idFfiSlice then FfiSliceSafetyPre q
  else True

/-- Declarative memory & status specification for `kiseki_ffi_write_u64_out` over
    `KisekiStatus` (`0 = Ok`, `4 = InvalidArgument`). -/
noncomputable def SatisfiesFfiOutPtrSpec
    (ety : EnumTy) (cmIn : CallerMemory) (p : PtrVal) (sVal : ScalarVal)
    (retVal : Val) (cmOut : CallerMemory) : Prop :=
  (p.allocId = none →
    retVal = .enumVal ety 4 ∧
    cmOut = cmIn) ∧
  (∀ aid : AllocId, p.allocId = some aid →
    retVal = .enumVal ety 0 ∧
    loadIndirectV2 (entryMemoryWithCaller cmOut) u64Ty ⟨aid, p.offsetBytes.toNat⟩ =
      .ok (some (.scalar sVal)) ∧
    (∀ (rTy : MirTy) (rLay : LayoutData) (rPlace : MemPlace),
      layoutOfTyV2 rTy = some rLay →
      (aid ≠ rPlace.allocId ∨
       p.offsetBytes.toNat + 8 ≤ rPlace.offset ∨
       rPlace.offset + rLay.size ≤ p.offsetBytes.toNat) →
      loadIndirectV2 (entryMemoryWithCaller cmOut) rTy rPlace =
        loadIndirectV2 (entryMemoryWithCaller cmIn) rTy rPlace))

/-- Declarative read-only pointer check specification for `kiseki_ffi_check_nonnull`. -/
noncomputable def SatisfiesFfiNonnullSpec
    (ety : EnumTy) (cmIn : CallerMemory) (p : PtrVal)
    (retVal : Val) (cmOut : CallerMemory) : Prop :=
  cmOut = cmIn ∧
  (p.allocId = none → retVal = .enumVal ety 4) ∧
  (∀ aid : AllocId, p.allocId = some aid → retVal = .enumVal ety 0)

/-- Declarative read-only `(buf, len)` slice check specification for `kiseki_ffi_check_slice_ptr`. -/
noncomputable def SatisfiesFfiSliceSpec
    (ety : EnumTy) (cmIn : CallerMemory) (p : PtrVal) (len : Nat)
    (retVal : Val) (cmOut : CallerMemory) : Prop :=
  cmOut = cmIn ∧
  (len = 0 → retVal = .enumVal ety 0) ∧
  (0 < len ∧ p.allocId = none → retVal = .enumVal ety 4) ∧
  (0 < len → ∀ aid : AllocId, p.allocId = some aid → retVal = .enumVal ety 0)

noncomputable def WriteU64Contract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFfiWrite ∧
    body.isUnsafe = true ∧
    body.abi = .c false ∧
    match Trusted.MirSemantics.getElem? body.locals 0 with
    | some (.enum ety) =>
      ∀ (q : Query),
        ValidEntryArgsV2 body q →
        FfiOutPtrSafetyPre q →
        match q.args with
        | [.ptr ptr, .scalar sVal] =>
          let ep := entryProgForBody p defId
          WellFormedV2 ep q ∧
          (¬ DivergesV2 ep q) ∧
          ∃ (retVal : Val) (cmOut : CallerMemory),
            SatisfiesFfiOutPtrSpec ety q.callerMem ptr sVal retVal cmOut ∧
            BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
            SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
        | _ => False
    | _ => False

noncomputable def CheckNonnullContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFfiNonnull ∧
    body.isUnsafe = true ∧
    body.abi = .c false ∧
    match Trusted.MirSemantics.getElem? body.locals 0 with
    | some (.enum ety) =>
      ∀ (q : Query),
        ValidEntryArgsV2 body q →
        FfiNonnullSafetyPre q →
        match q.args with
        | [.ptr ptr] =>
          let ep := entryProgForBody p defId
          WellFormedV2 ep q ∧
          (¬ DivergesV2 ep q) ∧
          ∃ (retVal : Val) (cmOut : CallerMemory),
            SatisfiesFfiNonnullSpec ety q.callerMem ptr retVal cmOut ∧
            BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
            SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
        | _ => False
    | _ => False

noncomputable def CheckSliceContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFfiSlice ∧
    body.isUnsafe = true ∧
    body.abi = .c false ∧
    match Trusted.MirSemantics.getElem? body.locals 0 with
    | some (.enum ety) =>
      ∀ (q : Query),
        ValidEntryArgsV2 body q →
        FfiSliceSafetyPre q →
        match q.args with
        | [.ptr ptr, .scalar sLen] =>
          let ep := entryProgForBody p defId
          WellFormedV2 ep q ∧
          (¬ DivergesV2 ep q) ∧
          ∃ (retVal : Val) (cmOut : CallerMemory),
            SatisfiesFfiSliceSpec ety q.callerMem ptr sLen.bits.toNat retVal cmOut ∧
            BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
            SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
        | _ => False
    | _ => False

noncomputable def property (p : Program) : Prop :=
  WriteU64Contract p ∧
  CheckNonnullContract p ∧
  CheckSliceContract p

noncomputable def specs : SpecsV2 := ⟨safety, property⟩

end Spec

end
