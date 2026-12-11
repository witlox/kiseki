module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Init.Data.BitVec.Lemmas
import Spec
public import Expected
import Anneal.MirWp
import Anneal.MirWp.V2ReturnMem
import Anneal.MirWp.V2StepShield
import Anneal.MirWp.ProofErgonomics
import Anneal.MirSymExec.V2.MemLawsCodec
import Anneal.MirSymExec.V2.Soundness.TermSteps

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp Anneal.MirSymExec.V2

private abbrev u32Ty : MirTy := .int .i32 false
private abbrev i8Ty : MirTy := .int .i8 true
private abbrev refU32Ty : MirTy := .ref .shared u32Ty

private theorem checkValV2_u32_inv {v : Val} (h : checkValV2 v u32Ty = true) :
    ∃ sv : ScalarVal,
      v = .scalar sv ∧
      sv.width = .i32 ∧
      sv.signed = false ∧
      sv.wf = true ∧
      truncateBits .i32 sv.bits = sv.bits := by
  cases v with
  | scalar sv =>
    cases sv with
    | mk w s bits =>
      dsimp only [u32Ty, checkValV2, checkVal, Val.ty?] at h
      cases hwf : ScalarVal.wf ⟨w, s, bits⟩ with
      | false => rw [hwf] at h; cases h
      | true =>
        rw [hwf] at h
        cases w with
        | i8 | i16 | i64 | i128 | isize => cases s <;> cases h
        | i32 =>
          cases s with
          | true => cases h
          | false =>
            exact ⟨⟨.i32, false, bits⟩, rfl, rfl, rfl, hwf, eq_of_beq hwf⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | bool _ | char _ | ordering _ | unit | enumVal _ _ | ptr _ | slicePtr _ _
  | tuple _ | array _ | bytes _ | rangeTo _ | rangeFrom _ | range _ _
  | vec _ _ _ | adtVal _ _ | dynPtr _ _ | dynMeta _ =>
    cases h

private theorem checkArgsMatchV2_nil {args : List Val}
    (h : checkArgsMatchV2 args [] = true) : args = [] := by
  cases args with
  | nil => rfl
  | cons _ _ => cases h

private theorem checkArgsMatchV2_cons {args : List Val} {t : MirTy} {ts : List MirTy}
    (h : checkArgsMatchV2 args (t :: ts) = true) :
    ∃ v vs, args = v :: vs ∧ checkValV2 v t = true ∧ checkArgsMatchV2 vs ts = true := by
  cases args with
  | nil => cases h
  | cons v vs =>
    dsimp only [checkArgsMatchV2] at h
    cases hv : checkValV2 v t with
    | false => rw [hv] at h; cases h
    | true => rw [hv] at h; exact ⟨v, vs, rfl, hv, h⟩

private theorem decodeScalar_u32 {sv : ScalarVal}
    (hw : sv.width = .i32) (hs : sv.signed = false)
    (hTrunc : truncateBits .i32 sv.bits = sv.bits) :
    decodeScalar sv = Int.ofNat sv.bits.toNat := by
  cases sv with
  | mk w s bits =>
    dsimp only at hw hs hTrunc
    subst hw; subst hs
    unfold decodeScalar
    dsimp only
    rw [ite_bool_false rfl, hTrunc]

private theorem list_take_all {α : Type} : ∀ (xs : List α), xs.take xs.length = xs
  | [] => rfl
  | x :: xs => congrArg (x :: ·) (list_take_all xs)

private theorem mem_append_or {α : Type} {x : α} :
    ∀ {l1 l2 : List α}, x ∈ l1 ++ l2 → x ∈ l1 ∨ x ∈ l2
  | [], _, h => Or.inr h
  | _ :: _, _, .head _ => Or.inl (.head _)
  | _ :: _, _, .tail _ h =>
    match mem_append_or h with
    | .inl h1 => Or.inl (.tail _ h1)
    | .inr h2 => Or.inr h2

private theorem checkValV2_adt_v1 {s1 s2 : ScalarVal}
    (h1 : checkValV2 (.scalar s1) u32Ty = true)
    (h2 : checkValV2 (.scalar s2) u32Ty = true) :
    checkValV2 (.adtVal 1 (.tuple [.scalar s1, .scalar s2])) Captured.ty_3 = true := by
  dsimp only [u32Ty, checkValV2] at h1 h2
  dsimp only [Captured.ty_3, Captured.ty_1, checkValV2, checkValV2Nth, checkValV2List]
  rw [h1, h2]
  rfl

private theorem checkValV2_adt_v2 {s1 s2 : ScalarVal}
    (h1 : checkValV2 (.scalar s1) u32Ty = true)
    (h2 : checkValV2 (.scalar s2) u32Ty = true) :
    checkValV2 (.adtVal 2 (.tuple [.scalar s1, .scalar s2])) Captured.ty_3 = true := by
  dsimp only [u32Ty, checkValV2] at h1 h2
  dsimp only [Captured.ty_3, Captured.ty_2, checkValV2, checkValV2Nth, checkValV2List]
  rw [h1, h2]
  rfl

private theorem evalRvalueV2_agg_v1 {locals l1 l2 : List LocalSlot} {mem : MemoryState}
    {s1 s2 : ScalarVal}
    (hSlot8 : Trusted.MirSemantics.getElem? locals 8 = some (.immediate (some (.scalar s1))))
    (hSet8 : setElem? locals 8 (.immediate none) = some l1)
    (hSlot9 : Trusted.MirSemantics.getElem? l1 9 = some (.immediate (some (.scalar s2))))
    (hSet9 : setElem? l1 9 (.immediate none) = some l2)
    (hChk1 : checkValV2 (.scalar s1) u32Ty = true)
    (hChk2 : checkValV2 (.scalar s2) u32Ty = true) :
    evalRvalueV2 Captured.body_0.locals locals mem Captured.ty_3
      (.aggregateAdtEnum Captured.ty_3 1 [.move ⟨8, []⟩, .move ⟨9, []⟩]) [] =
      .ok (.adtVal 1 (.tuple [.scalar s1, .scalar s2]), l2, mem) := by
  unfold evalRvalueV2
  dsimp only
  have hVar : adtVariantsV2 Captured.ty_3 = some [Captured.ty_0, Captured.ty_1, Captured.ty_2] := rfl
  have hLay : layoutOfTyV2 Captured.ty_3 = some ⟨12, 2⟩ := rfl
  rw [hVar, hLay]
  dsimp only [Trusted.MirSemantics.getElem?, Captured.ty_1]
  have hBeq : (!MirTy.beq Captured.ty_3 Captured.ty_3) = false := rfl
  rw [hBeq, ite_bool_false rfl]
  unfold evalArgOperandsV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  have hB8 : Trusted.MirSemantics.getElem? Captured.body_0.locals 8 = some u32Ty := rfl
  have hB9 : Trusted.MirSemantics.getElem? Captured.body_0.locals 9 = some u32Ty := rfl
  have hSup : (!isSupportedV2LocalTy u32Ty) = false := rfl
  rw [hB8, hSlot8]
  dsimp only [liveUninitSlot]
  rw [hSup, ite_bool_false rfl, ite_bool_true rfl, hSet8]
  dsimp only
  unfold evalArgOperandsV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  rw [hB9, hSlot9]
  dsimp only [liveUninitSlot]
  rw [hSup, ite_bool_false rfl, ite_bool_true rfl, hSet9]
  dsimp only
  unfold evalArgOperandsV2
  dsimp only [argValues, u32Ty]
  have hCond : (!typedArgsMatchV2 [(MirTy.int IntWidth.i32 false, .scalar s1), (MirTy.int IntWidth.i32 false, .scalar s2)]
        [MirTy.int IntWidth.i32 false, MirTy.int IntWidth.i32 false] ||
      !checkValV2List [.scalar s1, .scalar s2]
        [MirTy.int IntWidth.i32 false, MirTy.int IntWidth.i32 false]) = false := by
    dsimp only [u32Ty, checkValV2] at hChk1 hChk2
    dsimp only [typedArgsMatchV2, MirTy.beq, IntWidth.beq, checkValV2List, checkValV2]
    rw [hChk1, hChk2]
    rfl
  exact ite_eq_right_iff.mpr (fun h => by rw [hCond] at h; cases h)

private theorem evalRvalueV2_agg_v2 {locals l1 l2 : List LocalSlot} {mem : MemoryState}
    {s1 s2 : ScalarVal}
    (hSlot10 : Trusted.MirSemantics.getElem? locals 10 = some (.immediate (some (.scalar s1))))
    (hSet10 : setElem? locals 10 (.immediate none) = some l1)
    (hSlot11 : Trusted.MirSemantics.getElem? l1 11 = some (.immediate (some (.scalar s2))))
    (hSet11 : setElem? l1 11 (.immediate none) = some l2)
    (hChk1 : checkValV2 (.scalar s1) u32Ty = true)
    (hChk2 : checkValV2 (.scalar s2) u32Ty = true) :
    evalRvalueV2 Captured.body_0.locals locals mem Captured.ty_3
      (.aggregateAdtEnum Captured.ty_3 2 [.move ⟨10, []⟩, .move ⟨11, []⟩]) [] =
      .ok (.adtVal 2 (.tuple [.scalar s1, .scalar s2]), l2, mem) := by
  unfold evalRvalueV2
  dsimp only
  have hVar : adtVariantsV2 Captured.ty_3 = some [Captured.ty_0, Captured.ty_1, Captured.ty_2] := rfl
  have hLay : layoutOfTyV2 Captured.ty_3 = some ⟨12, 2⟩ := rfl
  rw [hVar, hLay]
  dsimp only [Trusted.MirSemantics.getElem?, Captured.ty_2]
  have hBeq : (!MirTy.beq Captured.ty_3 Captured.ty_3) = false := rfl
  rw [hBeq, ite_bool_false rfl]
  unfold evalArgOperandsV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  have hB10 : Trusted.MirSemantics.getElem? Captured.body_0.locals 10 = some u32Ty := rfl
  have hB11 : Trusted.MirSemantics.getElem? Captured.body_0.locals 11 = some u32Ty := rfl
  have hSup : (!isSupportedV2LocalTy u32Ty) = false := rfl
  rw [hB10, hSlot10]
  dsimp only [liveUninitSlot]
  rw [hSup, ite_bool_false rfl, ite_bool_true rfl, hSet10]
  dsimp only
  unfold evalArgOperandsV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  rw [hB11, hSlot11]
  dsimp only [liveUninitSlot]
  rw [hSup, ite_bool_false rfl, ite_bool_true rfl, hSet11]
  dsimp only
  unfold evalArgOperandsV2
  dsimp only [argValues, u32Ty]
  have hCond : (!typedArgsMatchV2 [(MirTy.int IntWidth.i32 false, .scalar s1), (MirTy.int IntWidth.i32 false, .scalar s2)]
        [MirTy.int IntWidth.i32 false, MirTy.int IntWidth.i32 false] ||
      !checkValV2List [.scalar s1, .scalar s2]
        [MirTy.int IntWidth.i32 false, MirTy.int IntWidth.i32 false]) = false := by
    dsimp only [u32Ty, checkValV2] at hChk1 hChk2
    dsimp only [typedArgsMatchV2, MirTy.beq, IntWidth.beq, checkValV2List, checkValV2]
    rw [hChk1, hChk2]
    rfl
  exact ite_eq_right_iff.mpr (fun h => by rw [hCond] at h; cases h)

/-- Stack-allocation helper for `_dst = &_src` on a `u32` immediate local when `mem = ⟨nid, allocs⟩`
    and `nid` is fresh with respect to `allocs`. -/
private theorem evalRvalueV2_ref_u32_fresh {locals locals1 : List LocalSlot}
    {allocs : List Allocation} {nid : AllocId} {srcLid : LocalId}
    {sv : ScalarVal} {bs : List AllocByte}
    (hFresh : ∀ a, a ∈ allocs → a.allocId ≠ nid)
    (hBTy : Trusted.MirSemantics.getElem? Captured.body_0.locals srcLid = some u32Ty)
    (hSlot : Trusted.MirSemantics.getElem? locals srcLid = some (.immediate (some (.scalar sv))))
    (hEnc : encodeValV2 profileV2TargetEndian u32Ty (.scalar sv) = .ok bs)
    (hLen : bs.length = 4)
    (hDec : decodeValV2 profileV2TargetEndian u32Ty bs = .ok (some (.scalar sv)))
    (hSet : setElem? locals srcLid (.indirect ⟨nid, 0⟩) = some locals1) :
    let alloc : Allocation := {
      allocId := nid, alignLog2 := 2, mutability := .mut, bytes := bs, live := true
    }
    let mem' : MemoryState := ⟨nid + 1, allocs ++ [alloc]⟩
    let ptr : PtrVal := ⟨some nid, 0, .isize⟩
    evalRvalueV2 Captured.body_0.locals locals ⟨nid, allocs⟩ refU32Ty
      (.ref .shared ⟨srcLid, []⟩) [] = .ok (.ptr ptr, locals1, mem') ∧
    refValidInMem mem' .shared u32Ty (.ptr ptr) = .ok () := by
  dsimp only
  let uninitAlloc : Allocation := {
    allocId := nid, alignLog2 := 2, mutability := .mut,
    bytes := [.uninit, .uninit, .uninit, .uninit], live := true
  }
  let initAlloc : Allocation := {
    allocId := nid, alignLog2 := 2, mutability := .mut, bytes := bs, live := true
  }
  have hLU32 : layoutOfTyV2 u32Ty = some ⟨4, 2⟩ := rfl
  have hFindUninit : findAllocation nid (allocs ++ [uninitAlloc]) = some uninitAlloc :=
    findAllocation_append_single_fresh (x := uninitAlloc) hFresh
  have hBndUninit : isInBounds uninitAlloc 0 bs.length = true := by
    unfold isInBounds; rw [hLen]; rfl
  have hAlnUninit : isAligned uninitAlloc 0 2 = true := rfl
  have hLenZeroFalse : Nat.beq bs.length 0 = false := by rw [hLen]; rfl
  have hStore : storeIndirectV2 ⟨nid + 1, allocs ++ [uninitAlloc]⟩ u32Ty ⟨nid, 0⟩ (.scalar sv) =
      .ok ⟨nid + 1, allocs ++ [initAlloc]⟩ := by
    unfold storeIndirectV2
    rw [hLU32]
    dsimp only
    rw [hEnc]
    dsimp only
    rw [writeBytes_ok_of_alloc hFindUninit rfl rfl hBndUninit hAlnUninit]
    rw [hLenZeroFalse, ite_bool_false rfl]
    have hBytesEq : uninitAlloc.bytes.take 0 ++ bs ++ uninitAlloc.bytes.drop (0 + bs.length) = bs := by
      rw [hLen]
      dsimp only [uninitAlloc, List.take, List.drop, List.nil_append]
      exact List.append_nil bs
    rw [hBytesEq]
    dsimp only
    rw [replaceAllocation_append_fresh (u := uninitAlloc) (a' := initAlloc) rfl allocs hFresh]
  have hFindInit : findAllocation nid (allocs ++ [initAlloc]) = some initAlloc :=
    findAllocation_append_single_fresh (x := initAlloc) hFresh
  have hRefValid : refValidInMem ⟨nid + 1, allocs ++ [initAlloc]⟩ .shared u32Ty
      (.ptr ⟨some nid, 0, .isize⟩) = .ok () := by
    unfold refValidInMem
    dsimp only [u32Ty]
    have hSup : (!isSupportedV2PointeeTy u32Ty && !isOwnedDataTyV2 u32Ty) = false := rfl
    have hLU32' : layoutOfTyV2 (.int .i32 false) = some ⟨4, 2⟩ := rfl
    have hU0 : (0 : UInt64).toNat = 0 := rfl
    rw [hSup, ite_bool_false rfl, hLU32']
    dsimp only
    rw [hFindInit]
    dsimp only
    rw [hU0]
    have hBnd4 : isInBounds initAlloc 0 4 = true := by unfold isInBounds; rw [hLen]; decide
    have hAln2 : isAligned initAlloc 0 2 = true := rfl
    rw [hBnd4, hAln2]
    dsimp only [Mutability.beq, List.drop]
    have hTake4 : bs.take 4 = bs := by
      rw [← hLen]
      exact list_take_all bs
    rw [hTake4, hDec]
    rfl
  refine ⟨?_, hRefValid⟩
  unfold evalRvalueV2 evalRefRvalueV2 promoteLocalToMemory
  dsimp only
  rw [hBTy, hSlot]
  dsimp only
  rw [hLU32]
  dsimp only [allocateStack, MemoryState.reserveAllocId, List.replicate]
  rw [hStore]
  dsimp only
  rw [hSet]
  dsimp only
  have hBeqRef : (!MirTy.beq refU32Ty (.ref .shared u32Ty)) = false := rfl
  have hOfNat0 : UInt64.ofNat 0 = (0 : UInt64) := rfl
  rw [hBeqRef, ite_eq_right_iff.mpr (fun h => by cases h), hOfNat0, hRefValid]

private theorem loadIndirectV2_u32_of_find {mem : MemoryState} {aid : AllocId}
    {alloc : Allocation} {bs : List AllocByte} {sv : ScalarVal}
    (hFind : findAllocation aid mem.allocations = some alloc)
    (hLive : alloc.live = true)
    (hAlign : alloc.alignLog2 = 2)
    (hBytes : alloc.bytes = bs)
    (hLen : bs.length = 4)
    (hDec : decodeValV2 profileV2TargetEndian u32Ty bs = .ok (some (.scalar sv))) :
    loadIndirectV2 mem u32Ty ⟨aid, 0⟩ = .ok (some (.scalar sv)) := by
  unfold loadIndirectV2
  have hLU32 : layoutOfTyV2 u32Ty = some ⟨4, 2⟩ := rfl
  rw [hLU32]
  dsimp only
  have hBnd : isInBounds alloc 0 4 = true := by
    unfold isInBounds; rw [hBytes, hLen]; decide
  have hAln : isAligned alloc 0 2 = true := by
    unfold isAligned; rw [hAlign]; rfl
  rw [readBytes_ok_of_alloc hFind hLive hBnd hAln, hBytes]
  dsimp only [List.drop]
  have hTake4 : bs.take 4 = bs := by rw [← hLen]; exact list_take_all bs
  rw [hTake4]
  exact hDec

private theorem evalRvalueV2_copy_indirect_u32 {locals : List LocalSlot}
    {mem : MemoryState} {lid : LocalId} {aid : AllocId} {sv : ScalarVal}
    (hBTy : Trusted.MirSemantics.getElem? Captured.body_0.locals lid = some u32Ty)
    (hSlot : Trusted.MirSemantics.getElem? locals lid = some (.indirect ⟨aid, 0⟩))
    (hLd : loadIndirectV2 mem u32Ty ⟨aid, 0⟩ = .ok (some (.scalar sv))) :
    evalRvalueV2 Captured.body_0.locals locals mem u32Ty
      (.use (.copy ⟨lid, []⟩)) [] = .ok (.scalar sv, locals, mem) := by
  unfold evalRvalueV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  rw [hBTy, hSlot]
  dsimp only
  have hSup : (!isSupportedV2LocalTy u32Ty) = false := rfl
  rw [hSup, ite_bool_false rfl, hLd]
  rfl

private theorem writePlaceV2_ordering_local {locals l2 : List LocalSlot}
    {mem : MemoryState} {ord : OrderingVal}
    (hSlot : Trusted.MirSemantics.getElem? locals 3 = some (.immediate none))
    (hSet : setElem? locals 3 (.immediate (some (.ordering ord))) = some l2) :
    writePlaceV2 Captured.body_0.locals locals mem ⟨3, []⟩ .ordering (.ordering ord) =
      .ok (l2, mem) := by
  unfold writePlaceV2 resolvePlaceDestV2
  have hB3 : Trusted.MirSemantics.getElem? Captured.body_0.locals 3 = some .ordering := rfl
  rw [hB3]
  dsimp only
  exact writePlaceDestV2_immediate_ok rfl hSlot hSet

/-- Branch 1 (`ord = .less`, `bb1` stmt 3 -> `bb3` -> `bb6` -> `return_`),
    parameterized over opaque `mem2` for `O(1)` WHNF reduction. -/
private theorem runs_from_bb1_less (cm : CallerMemory) (mem2 : MemoryState)
    (nid : AllocId) (ptr2 : PtrVal) (s1 s2 : ScalarVal)
    (hChk1 : checkValV2 (.scalar s1) u32Ty = true)
    (hChk2 : checkValV2 (.scalar s2) u32Ty = true)
    (hLd1 : loadIndirectV2 mem2 u32Ty ⟨nid, 0⟩ = .ok (some (.scalar s1)))
    (hLd2 : loadIndirectV2 mem2 u32Ty ⟨nid + 1, 0⟩ = .ok (some (.scalar s2)))
    (hRetMem : ∀ retV : Val,
      extractReturnMemoryV2 cm mem2
        [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead] = cm) :
    let retV : Val := .adtVal 2 (.tuple [.scalar s1, .scalar s2])
    RunsV2 (entryProgForBody Captured.program 0) (fun o => o = .returned ⟨retV, cm⟩)
      (stateV2 (frameV2 0 1 3
        [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
  dsimp only
  let p := entryProgForBody Captured.program 0
  let dLess : ScalarVal := ⟨.i8, true, truncateBits .i8 (BitVec.ofNat 128 255)⟩
  let retV : Val := .adtVal 2 (.tuple [.scalar s1, .scalar s2])
  have s_1_3 : evalStepV2 p (stateV2 (frameV2 0 1 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dLess)), .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
  have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dLess)), .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 3 0
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    Anneal.MirSymExec.V2.evalStepV2_switchInt_scalar rfl rfl rfl rfl rfl rfl
      (evalSwitchBranches_cons_match (by decide) (by decide))
  have s_3_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 3) (i := 0)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_1 : evalStepV2 p (stateV2 (frameV2 0 3 1
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate none, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 3 2
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate (some (.scalar s1)), .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_copy_indirect_u32 rfl rfl hLd1)
      (writePlaceDestV2_immediate_ok hChk1 rfl rfl)
  have s_3_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 3) (i := 2)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate (some (.scalar s1)), .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_3 : evalStepV2 p (stateV2 (frameV2 0 3 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate (some (.scalar s1)), .immediate none]) cm mem2) =
    .step (stateV2 (frameV2 0 3 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate (some (.scalar s1)), .immediate (some (.scalar s2))]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_copy_indirect_u32 rfl rfl hLd2)
      (writePlaceDestV2_immediate_ok hChk2 rfl rfl)
  have s_3_4 : evalStepV2 p (stateV2 (frameV2 0 3 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate (some (.scalar s1)), .immediate (some (.scalar s2))]) cm mem2) =
    .step (stateV2 (frameV2 0 3 5
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate none, .immediate none]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_agg_v2 rfl rfl rfl rfl hChk1 hChk2)
      (writePlaceDestV2_immediate_ok (checkValV2_adt_v2 hChk1 hChk2) rfl rfl)
  have s_3_5 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 3) (i := 5)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate none, .immediate none])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_6 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 3) (i := 6)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .immediate none, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_term : evalStepV2 p (stateV2 (frameV2 0 3 7
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 6 0
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
    rw [evalStepV2_term rfl rfl rfl rfl]; rfl
  have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 0)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 1)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .less)), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_ret : evalStepV2 p (stateV2 (frameV2 0 6 2
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .done (.returned ⟨retV, cm⟩) := by
    rw [evalStepV2_term rfl rfl rfl rfl]
    rw [evalTerminatorV2_return_ok rfl rfl rfl rfl rfl rfl rfl, hRetMem retV]
  exact runsV2_step s_1_3 (runsV2_step s_1_term
    (runsV2_step s_3_0 (runsV2_step s_3_1 (runsV2_step s_3_2 (runsV2_step s_3_3
    (runsV2_step s_3_4 (runsV2_step s_3_5 (runsV2_step s_3_6 (runsV2_step s_3_term
    (runsV2_step s_6_0 (runsV2_step s_6_1 (runsV2_done s_6_ret rfl))))))))))))

/-- Branch 2 (`ord = .equal`, `bb1` stmt 3 -> `bb5` -> `bb6` -> `return_`). -/
private theorem runs_from_bb1_equal (cm : CallerMemory) (mem2 : MemoryState)
    (nid : AllocId) (ptr2 : PtrVal)
    (hRetMem : ∀ retV : Val,
      extractReturnMemoryV2 cm mem2
        [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead] = cm) :
    let retV : Val := .adtVal 0 (.tuple [])
    RunsV2 (entryProgForBody Captured.program 0) (fun o => o = .returned ⟨retV, cm⟩)
      (stateV2 (frameV2 0 1 3
        [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
  dsimp only
  let p := entryProgForBody Captured.program 0
  let dEq : ScalarVal := ⟨.i8, true, truncateBits .i8 (BitVec.ofNat 128 0)⟩
  let retV : Val := .adtVal 0 (.tuple [])
  have s_1_3 : evalStepV2 p (stateV2 (frameV2 0 1 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dEq)), .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
  have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dEq)), .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 5 0
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    Anneal.MirSymExec.V2.evalStepV2_switchInt_scalar rfl rfl rfl rfl rfl rfl
      (by rw [evalSwitchBranches_cons_miss (by decide) (by decide)]
          exact evalSwitchBranches_cons_match (by decide) (by decide))
  have s_5_0 : evalStepV2 p (stateV2 (frameV2 0 5 0
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 5 1
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
  have s_5_term : evalStepV2 p (stateV2 (frameV2 0 5 1
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 6 0
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
    rw [evalStepV2_term rfl rfl rfl rfl]; rfl
  have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 0)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .equal)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 1)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .equal)), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_ret : evalStepV2 p (stateV2 (frameV2 0 6 2
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .done (.returned ⟨retV, cm⟩) := by
    rw [evalStepV2_term rfl rfl rfl rfl]
    rw [evalTerminatorV2_return_ok rfl rfl rfl rfl rfl rfl rfl, hRetMem retV]
  exact runsV2_step s_1_3 (runsV2_step s_1_term
    (runsV2_step s_5_0 (runsV2_step s_5_term
    (runsV2_step s_6_0 (runsV2_step s_6_1 (runsV2_done s_6_ret rfl))))))

/-- Branch 3 (`ord = .greater`, `bb1` stmt 3 -> `bb4` -> `bb6` -> `return_`). -/
private theorem runs_from_bb1_greater (cm : CallerMemory) (mem2 : MemoryState)
    (nid : AllocId) (ptr2 : PtrVal) (s1 s2 : ScalarVal)
    (hChk1 : checkValV2 (.scalar s1) u32Ty = true)
    (hChk2 : checkValV2 (.scalar s2) u32Ty = true)
    (hLd1 : loadIndirectV2 mem2 u32Ty ⟨nid, 0⟩ = .ok (some (.scalar s1)))
    (hLd2 : loadIndirectV2 mem2 u32Ty ⟨nid + 1, 0⟩ = .ok (some (.scalar s2)))
    (hRetMem : ∀ retV : Val,
      extractReturnMemoryV2 cm mem2
        [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead] = cm) :
    let retV : Val := .adtVal 1 (.tuple [.scalar s1, .scalar s2])
    RunsV2 (entryProgForBody Captured.program 0) (fun o => o = .returned ⟨retV, cm⟩)
      (stateV2 (frameV2 0 1 3
        [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
  dsimp only
  let p := entryProgForBody Captured.program 0
  let dGt : ScalarVal := ⟨.i8, true, truncateBits .i8 (BitVec.ofNat 128 1)⟩
  let retV : Val := .adtVal 1 (.tuple [.scalar s1, .scalar s2])
  have s_1_3 : evalStepV2 p (stateV2 (frameV2 0 1 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dGt)), .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
  have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate (some (.scalar dGt)), .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 4 0
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    Anneal.MirSymExec.V2.evalStepV2_switchInt_scalar rfl rfl rfl rfl rfl rfl
      (by rw [evalSwitchBranches_cons_miss (by decide) (by decide),
              evalSwitchBranches_cons_miss (by decide) (by decide)]
          exact evalSwitchBranches_cons_match (by decide) (by decide))
  have s_4_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 4) (i := 0)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_1 : evalStepV2 p (stateV2 (frameV2 0 4 1
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 4 2
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate (some (.scalar s1)), .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_copy_indirect_u32 rfl rfl hLd1)
      (writePlaceDestV2_immediate_ok hChk1 rfl rfl)
  have s_4_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 4) (i := 2)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate (some (.scalar s1)), .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_3 : evalStepV2 p (stateV2 (frameV2 0 4 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate (some (.scalar s1)), .immediate none, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 4 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)), .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_copy_indirect_u32 rfl rfl hLd2)
      (writePlaceDestV2_immediate_ok hChk2 rfl rfl)
  have s_4_4 : evalStepV2 p (stateV2 (frameV2 0 4 4
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)), .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 4 5
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_agg_v1 rfl rfl rfl rfl hChk1 hChk2)
      (writePlaceDestV2_immediate_ok (checkValV2_adt_v1 hChk1 hChk2) rfl rfl)
  have s_4_5 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 4) (i := 5)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate none, .immediate none, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_6 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 4) (i := 6)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .immediate none, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_term : evalStepV2 p (stateV2 (frameV2 0 4 7
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 6 0
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
    rw [evalStepV2_term rfl rfl rfl rfl]; rfl
  have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 0)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 6) (i := 1)
    (l := [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering .greater)), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_6_ret : evalStepV2 p (stateV2 (frameV2 0 6 2
      [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .done (.returned ⟨retV, cm⟩) := by
    rw [evalStepV2_term rfl rfl rfl rfl]
    rw [evalTerminatorV2_return_ok rfl rfl rfl rfl rfl rfl rfl, hRetMem retV]
  exact runsV2_step s_1_3 (runsV2_step s_1_term
    (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
    (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
    (runsV2_step s_6_0 (runsV2_step s_6_1 (runsV2_done s_6_ret rfl))))))))))))

/-- Pure domain theorem (`DomainProof`) bridging trichotomous comparison outcomes to
    the declarative `Spec.SatisfiesADR004` specification. -/
private theorem cmp_satisfies_ADR004 (s1 s2 : ScalarVal) :
    let r := s1.bits.toNat
    let w := s2.bits.toNat
    (r < w → Spec.SatisfiesADR004 s1 s2 (.adtVal 2 (.tuple [.scalar s1, .scalar s2]))) ∧
    (r = w → Spec.SatisfiesADR004 s1 s2 (.adtVal 0 (.tuple []))) ∧
    (w < r → Spec.SatisfiesADR004 s1 s2 (.adtVal 1 (.tuple [.scalar s1, .scalar s2]))) := by
  dsimp only
  refine ⟨?_, ?_, ?_⟩
  · intro hLt
    have hNe : s1.bits.toNat ≠ s2.bits.toNat := Nat.ne_of_lt hLt
    have hNotGt : ¬ (s2.bits.toNat < s1.bits.toNat) := Nat.not_lt_of_ge (Nat.le_of_lt hLt)
    refine ⟨⟨fun _ => ⟨_, rfl⟩, fun _ => hLt⟩,
            ⟨fun h => absurd h hNe, fun h => (by cases h)⟩,
            ⟨fun h => absurd h hNotGt, fun ⟨_, h⟩ => (by cases h)⟩,
            fun _ _ _ hEq => by cases hEq; rfl⟩
  · intro hEq
    have hNotLt : ¬ (s1.bits.toNat < s2.bits.toNat) := by rw [hEq]; exact Nat.lt_irrefl _
    have hNotGt : ¬ (s2.bits.toNat < s1.bits.toNat) := by rw [hEq]; exact Nat.lt_irrefl _
    refine ⟨⟨fun h => absurd h hNotLt, fun ⟨_, h⟩ => (by cases h)⟩,
            ⟨fun _ => rfl, fun _ => hEq⟩,
            ⟨fun h => absurd h hNotGt, fun ⟨_, h⟩ => (by cases h)⟩,
            fun idx _ hIdx hV => by
              cases hV
              cases hIdx with | inl h => cases h | inr h => cases h⟩
  · intro hGt
    have hNe : s1.bits.toNat ≠ s2.bits.toNat := Nat.ne_of_gt hGt
    have hNotLt : ¬ (s1.bits.toNat < s2.bits.toNat) := Nat.not_lt_of_ge (Nat.le_of_lt hGt)
    refine ⟨⟨fun h => absurd h hNotLt, fun ⟨_, h⟩ => (by cases h)⟩,
            ⟨fun h => absurd h hNe, fun h => (by cases h)⟩,
            ⟨fun _ => ⟨_, rfl⟩, fun _ => hGt⟩,
            fun _ _ _ hEq => by cases hEq; rfl⟩

private theorem checkVersion_run (q : Query)
    (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
    match q.args with
    | [.scalar sReader, .scalar sWriter] =>
      WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 0) q) ∧
      ∃ retVal : Val,
        Spec.SatisfiesADR004 sReader sWriter retVal ∧
        BehaviorV2 (entryProgForBody Captured.program 0) q
          (.returned ⟨retVal, q.callerMem⟩) ∧
        SatisfiesPostV2 (entryProgForBody Captured.program 0) q
          (fun out => out = .returned ⟨retVal, q.callerMem⟩)
    | _ => False := by
  have hCM : validCallerMemory q.callerMem = true := hValid.1
  have hMatch : checkArgsMatchV2 q.args [u32Ty, u32Ty] = true := hValid.2.1
  let ⟨v1, r1, hr0, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
  let ⟨v2, r2, hr1, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
  have hr2 : r2 = [] := checkArgsMatchV2_nil hm2
  let ⟨s1, hv1, hw1, hs1, _, ht1⟩ := checkValV2_u32_inv hc1
  let ⟨s2, hv2, hw2, hs2, _, ht2⟩ := checkValV2_u32_inv hc2
  have hChk1 : checkValV2 (.scalar s1) u32Ty = true := hv1 ▸ hc1
  have hChk2 : checkValV2 (.scalar s2) u32Ty = true := hv2 ▸ hc2
  have hArgs : q.args = [.scalar s1, .scalar s2] := by rw [hr0, hr1, hr2, hv1, hv2]
  let ctx : BodyCtx := ⟨Captured.program, 0, Captured.body_0⟩
  have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
  rw [hArgs] at hInit
  let cm := q.callerMem
  let mem0 := entryMemoryWithCaller cm
  let nid := mem0.nextAllocId
  let p := entryProgForBody Captured.program 0
  let ⟨bs1, hEnc1, hLen1, hDec1⟩ := decodeValV2_encodeValV2_int hChk1
  let ⟨bs2, hEnc2, hLen2, hDec2⟩ := decodeValV2_encodeValV2_int hChk2
  let alloc1 : Allocation := {
    allocId := nid, alignLog2 := 2, mutability := .mut, bytes := bs1, live := true
  }
  let alloc2 : Allocation := {
    allocId := nid + 1, alignLog2 := 2, mutability := .mut, bytes := bs2, live := true
  }
  let mem1 : MemoryState := ⟨nid + 1, cm.allocations ++ [alloc1]⟩
  let mem2 : MemoryState := ⟨nid + 2, (cm.allocations ++ [alloc1]) ++ [alloc2]⟩
  let ptr1 : PtrVal := ⟨some nid, 0, .isize⟩
  let ptr2 : PtrVal := ⟨some (nid + 1), 0, .isize⟩
  have hFresh1 : ∀ a, a ∈ cm.allocations → a.allocId ≠ nid :=
    fun a ha => Nat.ne_of_lt (entry_allocId_lt cm a ha)
  have hFresh2 : ∀ a, a ∈ cm.allocations ++ [alloc1] → a.allocId ≠ nid + 1 := by
    intro a ha
    cases mem_append_or ha with
    | inl hInCm => exact Nat.ne_of_lt (entry_allocId_lt_add cm 1 a hInCm)
    | inr hIn1 =>
      cases hIn1 with
      | head _ => exact Nat.ne_of_lt (Nat.lt_succ_self nid)
      | tail _ hNil => cases hNil
  have hFind1_in_mem2 : findAllocation nid mem2.allocations = some alloc1 := by
    have hF1 : findAllocation nid (cm.allocations ++ [alloc1]) = some alloc1 :=
      findAllocation_append_single_fresh (x := alloc1) hFresh1
    exact (findAllocation_append_left hF1).trans rfl
  have hFind2_in_mem2 : findAllocation (nid + 1) mem2.allocations = some alloc2 :=
    findAllocation_append_single_fresh (x := alloc2) hFresh2
  have hLd1 : loadIndirectV2 mem2 u32Ty ⟨nid, 0⟩ = .ok (some (.scalar s1)) :=
    loadIndirectV2_u32_of_find hFind1_in_mem2 rfl rfl rfl hLen1 hDec1
  have hLd2 : loadIndirectV2 mem2 u32Ty ⟨nid + 1, 0⟩ = .ok (some (.scalar s2)) :=
    loadIndirectV2_u32_of_find hFind2_in_mem2 rfl rfl rfl hLen2 hDec2
  have hChkPtr1 : checkValV2 (.ptr ptr1) refU32Ty = true := rfl
  have hChkPtr2 : checkValV2 (.ptr ptr2) refU32Ty = true := rfl
  have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 0) (i := 0)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 0) (i := 1)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate none, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have hRefStep1 := evalRvalueV2_ref_u32_fresh (srcLid := 1)
    (locals := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
                .immediate none, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    hFresh1 rfl rfl hEnc1 hLen1 hDec1 rfl
  have s_0_2 : evalStepV2 p (stateV2 (frameV2 0 0 2
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate none, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
    .step (stateV2 (frameV2 0 0 3
      [.immediate none, .indirect ⟨nid, 0⟩, .immediate (some (.scalar s2)),
       .immediate none, .immediate (some (.ptr ptr1)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem1) :=
    evalStepV2_assign_local rfl rfl rfl rfl hRefStep1.1
      (writePlaceDestV2_immediate_ok hChkPtr1 rfl rfl)
  have s_0_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem1) (defId := 0) (b := 0) (i := 3)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .immediate (some (.scalar s2)),
           .immediate none, .immediate (some (.ptr ptr1)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_0_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem1) (defId := 0) (b := 0) (i := 4)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .immediate (some (.scalar s2)),
           .immediate none, .immediate (some (.ptr ptr1)), .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have hRefStep2 := evalRvalueV2_ref_u32_fresh (srcLid := 2)
    (locals := [.immediate none, .indirect ⟨nid, 0⟩, .immediate (some (.scalar s2)),
                .immediate none, .immediate (some (.ptr ptr1)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
    hFresh2 rfl rfl hEnc2 hLen2 hDec2 rfl
  have s_0_5 : evalStepV2 p (stateV2 (frameV2 0 0 5
      [.immediate none, .indirect ⟨nid, 0⟩, .immediate (some (.scalar s2)),
       .immediate none, .immediate (some (.ptr ptr1)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem1) =
    .step (stateV2 (frameV2 0 0 6
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate none, .immediate (some (.ptr ptr1)), .immediate none, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl hRefStep2.1
      (writePlaceDestV2_immediate_ok hChkPtr2 rfl rfl)
  have s_0_6 : evalStepV2 p (stateV2 (frameV2 0 0 6
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate none, .immediate (some (.ptr ptr1)), .immediate none, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 0 7
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate none, .immediate (some (.ptr ptr1)), .immediate (some (.ptr ptr2)), .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_ref_deref_ok rfl rfl rfl hRefStep2.2)
      (writePlaceDestV2_immediate_ok hChkPtr2 rfl rfl)
  have hRetMem : ∀ retV : Val,
      extractReturnMemoryV2 cm mem2
        [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead] = cm := by
    intro retV
    have hMem2Eq : mem2 = ⟨nid + 2, cm.allocations ++ [alloc1, alloc2]⟩ := by
      unfold mem2
      rw [List.append_assoc]
      rfl
    rw [hMem2Eq, extractReturnMemoryV2_append hCM]
    have hF1 : natNotElem alloc1.allocId
        (frameLocalAllocIds [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
          .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) = false := by
      dsimp only [alloc1, frameLocalAllocIds, natNotElem]
      rw [Nat.beq_refl]
      rfl
    have hF2 : natNotElem alloc2.allocId
        (frameLocalAllocIds [.immediate (some retV), .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
          .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) = false := by
      dsimp only [alloc2, frameLocalAllocIds, natNotElem]
      cases Nat.beq (nid + 1) nid <;> rw [Nat.beq_refl] <;> rfl
    rw [calleeLiveAllocations_cons_frame hF1, calleeLiveAllocations_cons_frame hF2]
    dsimp only [calleeLiveAllocations]
    rw [List.append_nil]
  let ord : OrderingVal := cmpOrderingOfInt (Int.ofNat s1.bits.toNat) (Int.ofNat s2.bits.toNat)
  have hCmpCall : execCoreCallWithMemOutcome mem2 (.refIntOrdCmp .i32 false)
      [(refU32Ty, .ptr ptr1), (refU32Ty, .ptr ptr2)] .ordering =
      .ok (.ordering ord) mem2 := by
    unfold execCoreCallWithMemOutcome execCoreContractOpOutcome execCoreContractOpInfallible
    dsimp only [IntWidth.beq, MirTy.beq, loadIntRefV2, ptr1, ptr2]
    have hU0 : (0 : UInt64).toNat = 0 := rfl
    rw [hU0, hLd1, hLd2]
    dsimp only [evalBinOp, BinOp.isShift]
    rw [hw1, hs1, hw2, hs2, decodeScalar_u32 hw1 hs1 ht1, decodeScalar_u32 hw2 hs2 ht2]
    rfl
  have s_0_term : evalStepV2 p (stateV2 (frameV2 0 0 7
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate none, .immediate (some (.ptr ptr1)), .immediate (some (.ptr ptr2)), .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 1 0
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering ord)), .immediate none, .immediate none, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl hCmpCall
      (writePlaceV2_ordering_local rfl rfl)
  have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 1) (i := 0)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering ord)), .immediate none, .immediate none, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem2) (defId := 0) (b := 1) (i := 1)
    (l := [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
           .immediate (some (.ordering ord)), .immediate none, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_2 : evalStepV2 p (stateV2 (frameV2 0 1 2
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering ord)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) =
    .step (stateV2 (frameV2 0 1 3
      [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
       .immediate (some (.ordering ord)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) :=
    (evalStepV2_stmt rfl rfl rfl).trans evalStatementV2_nop
  let chosenRet : Val :=
    if s1.bits.toNat < s2.bits.toNat then .adtVal 2 (.tuple [.scalar s1, .scalar s2])
    else if s1.bits.toNat = s2.bits.toNat then .adtVal 0 (.tuple [])
    else .adtVal 1 (.tuple [.scalar s1, .scalar s2])
  have hTail : RunsV2 p (fun o => o = .returned ⟨chosenRet, cm⟩)
      (stateV2 (frameV2 0 1 3
        [.immediate none, .indirect ⟨nid, 0⟩, .indirect ⟨nid + 1, 0⟩,
         .immediate (some (.ordering ord)), .dead, .dead, .immediate (some (.ptr ptr2)), .immediate none, .dead, .dead, .dead, .dead]) cm mem2) := by
    unfold chosenRet
    cases Decidable.em (s1.bits.toNat < s2.bits.toNat) with
    | inl hLt =>
      rw [ite_prop_true hLt]
      have hLtI : Int.ofNat s1.bits.toNat < Int.ofNat s2.bits.toNat := Int.ofNat_lt.mpr hLt
      have hOrd : ord = .less := by
        unfold ord cmpOrderingOfInt; rw [decide_eq_true hLtI]; rfl
      rw [hOrd]
      exact runs_from_bb1_less cm mem2 nid ptr2 s1 s2 hChk1 hChk2 hLd1 hLd2 hRetMem
    | inr hNotLt =>
      rw [ite_prop_false hNotLt]
      have hNotLtI : ¬ (Int.ofNat s1.bits.toNat < Int.ofNat s2.bits.toNat) := fun h =>
        hNotLt (Int.ofNat_lt.mp h)
      cases Decidable.em (s1.bits.toNat = s2.bits.toNat) with
      | inl hEq =>
        rw [ite_prop_true hEq]
        have hOrd : ord = .equal := by
          unfold ord cmpOrderingOfInt; rw [decide_eq_false hNotLtI, hEq, decide_eq_true rfl]; rfl
        rw [hOrd]
        exact runs_from_bb1_equal cm mem2 nid ptr2 hRetMem
      | inr hNe =>
        rw [ite_prop_false hNe]
        have hNeI : ¬ (Int.ofNat s1.bits.toNat = Int.ofNat s2.bits.toNat) :=
          fun h => hNe (Int.ofNat.inj h)
        have hOrd : ord = .greater := by
          unfold ord cmpOrderingOfInt; rw [decide_eq_false hNotLtI, decide_eq_false hNeI]; rfl
        rw [hOrd]
        exact runs_from_bb1_greater cm mem2 nid ptr2 s1 s2 hChk1 hChk2 hLd1 hLd2 hRetMem
  have hRuns : RunsV2 p (fun o => o = .returned ⟨chosenRet, cm⟩)
      (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [.scalar s1, .scalar s2] 0 Captured.body_0.locals)) cm mem0) :=
    runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
      (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_6 (runsV2_step s_0_term
      (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 hTail))))))))))
  let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
  let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
  refine ⟨hWf, ?_⟩
  rw [hArgs]
  dsimp only
  have hDom := cmp_satisfies_ADR004 s1 s2
  have hSat : Spec.SatisfiesADR004 s1 s2 chosenRet := by
    unfold chosenRet
    cases Decidable.em (s1.bits.toNat < s2.bits.toNat) with
    | inl hLt =>
      rw [ite_prop_true hLt]; exact hDom.1 hLt
    | inr hNotLt =>
      rw [ite_prop_false hNotLt]
      cases Decidable.em (s1.bits.toNat = s2.bits.toNat) with
      | inl hEq =>
        rw [ite_prop_true hEq]; exact hDom.2.1 hEq
      | inr hNe =>
        rw [ite_prop_false hNe]
        have hGe : s2.bits.toNat ≤ s1.bits.toNat := Nat.le_of_not_lt hNotLt
        have hGt : s2.bits.toNat < s1.bits.toNat := Nat.lt_of_le_of_ne hGe (Ne.symm hNe)
        exact hDom.2.2 hGt
  exact ⟨hWf, hTerm, chosenRet, hSat, hBeh, hPost _ rfl⟩

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      exact ⟨hFound, rfl, fun q hV _ => (checkVersion_run q hV).1⟩
    | succ _ => cases hFound
  · exact ⟨rfl, fun q hV => (checkVersion_run q hV).2⟩

end Proof
