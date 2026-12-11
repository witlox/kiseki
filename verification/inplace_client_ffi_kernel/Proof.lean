module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Spec
public import Expected
import Anneal.MirWp
import Anneal.MirWp.V2ReturnMem
import Anneal.MirWp.V2StepShield
import Anneal.MirWp.ProofErgonomics
import Anneal.MirSymExec.V2.MemLaws
import Anneal.MirSymExec.V2.MemLawsCodec
import Anneal.MirSymExec.V2.Soundness.TermSteps

namespace Proof

open Trusted.MirAst Trusted.MirSemantics
open Anneal.MirWp Anneal.MirSymExec.V2

private abbrev u8Ty : MirTy := .int .i8 false
private abbrev u64Ty : MirTy := .int .i64 false
private abbrev rawMutU64Ty : MirTy := .rawPtr .mut u64Ty
private abbrev rawConstU8Ty : MirTy := .rawPtr .shared u8Ty

private noncomputable def statusEnumTy : EnumTy :=
  match Captured.ty_0 with
  | .enum ety => ety
  | _ => { id := 0, discrWidth := .isize, discrSigned := true, tagRepr := .scalar .i32 false, discriminants := [] }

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

private theorem checkValV2_uint_inv {v : Val} {w : IntWidth}
    (h : checkValV2 v (.int w false) = true) :
    ∃ bits : BitVec 128,
      v = .scalar ⟨w, false, bits⟩ ∧
      truncateBits w bits = bits ∧
      bits.toNat < intWidthModulus w := by
  cases v with
  | scalar sv =>
    cases sv with
    | mk sw ss bits =>
      dsimp only [checkValV2, checkVal, Val.ty?] at h
      cases hwf : ScalarVal.wf ⟨sw, ss, bits⟩ with
      | false => rw [hwf] at h; cases h
      | true =>
        rw [hwf] at h
        change (IntWidth.beq sw w && (ss == false)) = true at h
        cases hIw : IntWidth.beq sw w with
        | false => rw [hIw] at h; cases h
        | true =>
          rw [hIw] at h
          have hW : w = sw := (IntWidth.beq_iff.mp hIw).symm
          have hS : ss = false := eq_of_beq h
          subst sw; subst ss
          have hTr : truncateBits w bits = bits := eq_of_beq hwf
          have hLt : bits.toNat < intWidthModulus w := by
            rw [← hTr, toNat_truncateBits]
            exact Nat.mod_lt _ (intWidth_modulus_pos w)
          exact ⟨bits, rfl, hTr, hLt⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | bool _ | char _ | ordering _ | unit | enumVal _ _ | ptr _ | slicePtr _ _
  | tuple _ | array _ | bytes _ | rangeTo _ | rangeFrom _ | range _ _
  | vec _ _ _ | adtVal _ _ | dynPtr _ _ | dynMeta _ =>
    cases h

private theorem checkValV2_rawMutU64_inv {v : Val}
    (h : checkValV2 v rawMutU64Ty = true) :
    ∃ p : PtrVal, v = .ptr p ∧ p.width = .isize := by
  have hIff := (checkValV2_rawPtr_sized_iff (reqMut := .mut) (pt := u64Ty) rfl rfl).mp h
  let ⟨p, hpEq, hpW⟩ := hIff
  exact ⟨p, hpEq, hpW⟩

private theorem checkValV2_rawConstU8_inv {v : Val}
    (h : checkValV2 v rawConstU8Ty = true) :
    ∃ p : PtrVal, v = .ptr p ∧ p.width = .isize := by
  have hIff := (checkValV2_rawPtr_sized_iff (reqMut := .shared) (pt := u8Ty) rfl rfl).mp h
  let ⟨p, hpEq, hpW⟩ := hIff
  exact ⟨p, hpEq, hpW⟩

private theorem one_le_entryMemoryWithCaller_nextAllocId (cm : CallerMemory) :
    1 ≤ (entryMemoryWithCaller cm).nextAllocId := by
  change 1 ≤ Nat.max entryMemory.nextAllocId (maxAllocAndProvId cm.allocations + 1)
  exact Nat.le_trans (Nat.succ_le_succ (Nat.zero_le _))
    (by
      change maxAllocAndProvId cm.allocations + 1 ≤
        if entryMemory.nextAllocId ≤ maxAllocAndProvId cm.allocations + 1 then
          maxAllocAndProvId cm.allocations + 1
        else entryMemory.nextAllocId
      cases Nat.lt_or_ge (maxAllocAndProvId cm.allocations + 1) entryMemory.nextAllocId with
      | inl hLt => rw [ite_prop_false (Nat.not_le_of_gt hLt)]; exact Nat.le_of_lt hLt
      | inr hGe => rw [ite_prop_true hGe]; exact Nat.le_refl _)

private theorem mem_append_or {α : Type} {x : α} :
    ∀ {l1 l2 : List α}, x ∈ l1 ++ l2 → x ∈ l1 ∨ x ∈ l2
  | [], _, h => Or.inr h
  | _ :: _, _, .head _ => Or.inl (.head _)
  | _ :: _, _, .tail _ h =>
    match mem_append_or h with
    | .inl h1 => Or.inl (.tail _ h1)
    | .inr h2 => Or.inr h2

private theorem findAllocation_none_of_forall_ne {qid : AllocId} :
    ∀ (ps : List Allocation),
      (∀ p, p ∈ ps → Nat.beq p.allocId qid = false) →
      findAllocation qid ps = none
  | [], _ => rfl
  | p :: ps, hNo => by
    rw [findAllocation_cons_ne_beq (hNo p (.head _))]
    exact findAllocation_none_of_forall_ne ps (fun x hx => hNo x (.tail _ hx))

private theorem findAllocation_skip_prefix {qid : AllocId} (tail : List Allocation) :
    ∀ (ps : List Allocation),
      (∀ p, p ∈ ps → Nat.beq p.allocId qid = false) →
      findAllocation qid (ps ++ tail) = findAllocation qid tail
  | [], _ => rfl
  | p :: ps, hNo => by
    dsimp only [List.cons_append]
    rw [findAllocation_cons_ne_beq (hNo p (.head _))]
    exact findAllocation_skip_prefix tail ps (fun x hx => hNo x (.tail _ hx))

private theorem getD_findAllocation_allocId (m : MemoryState) (a : Allocation) :
    ((findAllocation a.allocId m.allocations).getD a).allocId = a.allocId := by
  cases h : findAllocation a.allocId m.allocations with
  | none => rfl
  | some b => exact findAllocation_allocId_eq h

private theorem findAllocation_replace_isSome {a' : Allocation} {qid : AllocId} :
    ∀ (l : List Allocation),
      (findAllocation qid (replaceAllocation a' l)).isSome =
        (findAllocation qid l).isSome
  | [] => rfl
  | x :: xs => by
    cases hEq : Nat.beq x.allocId a'.allocId with
    | true =>
      rw [replaceAllocation_cons_eq hEq]
      have hIdEq : a'.allocId = x.allocId := (Nat.eq_of_beq_eq_true hEq).symm
      cases hQ : Nat.beq x.allocId qid with
      | true =>
        have hQ' : Nat.beq a'.allocId qid = true := by rw [hIdEq]; exact hQ
        rw [findAllocation_cons_eq hQ', findAllocation_cons_eq hQ]; rfl
      | false =>
        have hQ' : Nat.beq a'.allocId qid = false := by rw [hIdEq]; exact hQ
        rw [findAllocation_cons_ne_beq hQ', findAllocation_cons_ne_beq hQ]
    | false =>
      rw [replaceAllocation_cons_ne hEq]
      cases hQ : Nat.beq x.allocId qid with
      | true =>
        rw [findAllocation_cons_eq hQ, findAllocation_cons_eq hQ]
      | false =>
        rw [findAllocation_cons_ne_beq hQ, findAllocation_cons_ne_beq hQ]
        exact findAllocation_replace_isSome xs

private theorem findAllocation_extract_aux {m : MemoryState} {a' : Allocation}
    {orig0 : List Allocation} (hAllocs : m.allocations = replaceAllocation a' orig0)
    (qid : AllocId) :
    ∀ (pref suff : List Allocation),
      pref ++ suff = orig0 →
      (∀ p, p ∈ pref → Nat.beq p.allocId qid = false) →
      findAllocation qid (extractCallerAllocations m suff) =
        findAllocation qid m.allocations
  | pref, [], hCat, hNoPref => by
    rw [List.append_nil] at hCat
    subst hCat
    have hNoneOrig : findAllocation qid pref = none :=
      findAllocation_none_of_forall_ne pref hNoPref
    have hIsSome := findAllocation_replace_isSome (a' := a') (qid := qid) pref
    rw [← hAllocs, hNoneOrig] at hIsSome
    cases hF : findAllocation qid m.allocations with
    | none => rfl
    | some _ => rw [hF] at hIsSome; cases hIsSome
  | pref, a :: rest, hCat, hNoPref => by
    let b := (findAllocation a.allocId m.allocations).getD a
    have hBId : b.allocId = a.allocId := getD_findAllocation_allocId m a
    change findAllocation qid (b :: extractCallerAllocations m rest) =
      findAllocation qid m.allocations
    cases hHit : Nat.beq a.allocId qid with
    | true =>
      have hBHit : Nat.beq b.allocId qid = true := by rw [hBId]; exact hHit
      rw [findAllocation_cons_eq hBHit]
      have hAId : a.allocId = qid := Nat.eq_of_beq_eq_true hHit
      have hFindOrig : findAllocation qid orig0 = some a := by
        rw [← hCat, findAllocation_skip_prefix (a :: rest) pref hNoPref,
            findAllocation_cons_eq hHit]
      have hIsSome := findAllocation_replace_isSome (a' := a') (qid := qid) orig0
      rw [← hAllocs, hFindOrig] at hIsSome
      dsimp only [b]
      rw [hAId]
      cases hFM : findAllocation qid m.allocations with
      | none => rw [hFM] at hIsSome; cases hIsSome
      | some c => rfl
    | false =>
      have hBMiss : Nat.beq b.allocId qid = false := by rw [hBId]; exact hHit
      rw [findAllocation_cons_ne_beq hBMiss]
      have hCat' : (pref ++ [a]) ++ rest = orig0 := by
        rw [List.append_assoc]; exact hCat
      have hNoPref' : ∀ p, p ∈ pref ++ [a] → Nat.beq p.allocId qid = false := by
        intro p hp
        cases mem_append_or hp with
        | inl h1 => exact hNoPref p h1
        | inr h2 =>
          cases h2 with
          | head _ => exact hHit
          | tail _ hNil => cases hNil
      exact findAllocation_extract_aux hAllocs qid (pref ++ [a]) rest hCat' hNoPref'

private theorem loadIndirectV2_extractCallerMemory_of_store
    {cm : CallerMemory} {m1 : MemoryState} {wPlace : MemPlace} {wVal : Val}
    {bs : List AllocByte}
    (hEnc : encodeValV2 profileV2TargetEndian u64Ty wVal = .ok bs)
    (hLen : bs.length = 8)
    (hStore : storeIndirectV2 (entryMemoryWithCaller cm) u64Ty wPlace wVal = .ok m1) :
    ∀ (rTy : MirTy) (rPlace : MemPlace),
      loadIndirectV2 (entryMemoryWithCaller (extractCallerMemory cm m1)) rTy rPlace =
        loadIndirectV2 m1 rTy rPlace := by
  have hRepl : ∃ a' : Allocation, m1.allocations = replaceAllocation a' cm.allocations := by
    unfold storeIndirectV2 at hStore
    have hLU64 : layoutOfTyV2 u64Ty = some ⟨8, 3⟩ := rfl
    rw [hLU64] at hStore; dsimp only at hStore
    rw [hEnc] at hStore; dsimp only at hStore
    unfold writeBytes at hStore
    dsimp only [entryMemoryWithCaller] at hStore
    cases hF : findAllocation wPlace.allocId cm.allocations with
    | none => rw [hF] at hStore; cases hStore
    | some alloc =>
      rw [hF] at hStore; dsimp only at hStore
      have hNotZero : Nat.beq bs.length 0 = false := by rw [hLen]; rfl
      rw [hNotZero, ite_bool_false rfl] at hStore
      cases hG : (!alloc.live || !isInBounds alloc wPlace.offset bs.length ||
          !isAligned alloc wPlace.offset 3) with
      | true => rw [hG] at hStore; cases hStore
      | false =>
        rw [hG] at hStore
        cases hMut : alloc.mutability with
        | shared => rw [hMut] at hStore; cases hStore
        | «mut» =>
          rw [hMut] at hStore; cases hStore
          exact ⟨_, rfl⟩
  let ⟨a', hAllocs⟩ := hRepl
  intro rTy rPlace
  have hFindEq :
      findAllocation rPlace.allocId (extractCallerAllocations m1 cm.allocations) =
        findAllocation rPlace.allocId m1.allocations :=
    findAllocation_extract_aux hAllocs rPlace.allocId [] cm.allocations rfl
      (fun _ h => by cases h)
  unfold loadIndirectV2 readBytes
  dsimp only [entryMemoryWithCaller, extractCallerMemory]
  cases layoutOfTyV2 rTy with
  | none => rfl
  | some rLay =>
    dsimp only
    rw [hFindEq]

/-! ## 1. `kiseki_ffi_write_u64_out` (`body_0`) -/

private theorem ffi_write_u64_proof :
    (∀ (q : Query), ValidEntryArgsV2 Captured.body_0 q →
      Spec.FfiOutPtrSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 0) q) ∧
    Spec.WriteU64Contract Captured.program := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_0 q →
      Spec.FfiOutPtrSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      match q.args with
      | [.ptr ptr, .scalar sVal] =>
        let ep := entryProgForBody Captured.program 0
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ (retVal : Val) (cmOut : CallerMemory),
          Spec.SatisfiesFfiOutPtrSpec statusEnumTy q.callerMem ptr sVal retVal cmOut ∧
          BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
      | _ => False := by
    intro q hValid hSafe
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [rawMutU64Ty, u64Ty] = true := hValid.2.1
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
    have hr3 : r2 = [] := checkArgsMatchV2_nil hm2
    let ⟨ptr, hv1, hPtrW⟩ := checkValV2_rawMutU64_inv hc1
    let ⟨bVal, hv2, _, _⟩ := checkValV2_uint_inv hc2
    let sVal : ScalarVal := ⟨.i64, false, bVal⟩
    have hChkPtr : checkValV2 (.ptr ptr) rawMutU64Ty = true := hv1 ▸ hc1
    have hChkVal : checkValV2 (.scalar sVal) u64Ty = true := hv2 ▸ hc2
    have hArgs : q.args = [.ptr ptr, .scalar sVal] := by rw [hr1, hr2, hr3, hv1, hv2]
    unfold Spec.FfiOutPtrSafetyPre at hSafe
    rw [hArgs] at hSafe
    dsimp only at hSafe
    let ctx : BodyCtx := ⟨Captured.program, 0, Captured.body_0⟩
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 0
    have hMemCollapse :
        entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount)
          [.ptr ptr, .scalar sVal] = mem0 := by
      apply entryMemoryForArgsV2_eq_entryMemoryWithCaller
      cases hSafe with
      | inl hN =>
        dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
        rw [hN.1]
        exact one_le_entryMemoryWithCaller_nextAllocId cm
      | inr hV =>
        let ⟨aid, alloc, hAid, hF, _⟩ := hV
        have hMaxEq : maxValPtrAllocIdList [.ptr ptr, .scalar sVal] = aid := by
          dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
          rw [hAid]
          change Nat.max aid (Nat.max 0 0) = aid
          change (if aid ≤ 0 then 0 else aid) = aid
          cases aid <;> rfl
        rw [hMaxEq]
        exact entryMemoryWithCaller_nextAllocId_ge_succ hF
    have hInit : initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [.ptr ptr, .scalar sVal] 0 Captured.body_0.locals)) cm mem0) := by
      have hInit0 := ctx.initStateV2_ok_frameV2_forArgs rfl rfl hValid
      rw [hArgs] at hInit0
      change initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [.ptr ptr, .scalar sVal] 0 Captured.body_0.locals))
          cm (entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount) [.ptr ptr, .scalar sVal])) at hInit0
      rw [hMemCollapse] at hInit0
      exact hInit0
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .dead, .dead, .dead, .immediate none, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .immediate (some .unit), .dead, .dead, .immediate none, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 0) (i := 2)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_3 : evalStepV2 p (stateV2 (frameV2 0 0 3
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
         .immediate (some .unit), .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem0) =
      .step (stateV2 (frameV2 0 0 4
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
         .immediate (some .unit), .immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead, .dead]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkPtr rfl rfl)
    cases hSafe with
    | inl hNull =>
      let ⟨hAidNone, hOff0⟩ := hNull
      have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .mut u64Ty)
          [(rawMutU64Ty, .ptr ptr)] .bool = .ok (.bool true) mem0 := by
        unfold execCoreCallWithMemOutcome execCoreCallOp
        dsimp only [rawMutU64Ty, u64Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
          isUnsizedTy, isSupportedV2PointeeTy]
        rw [hPtrW, hAidNone, hOff0]
        rfl
      have s_0_term : evalStepV2 p (stateV2 (frameV2 0 0 4
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate (some (.bool true)), .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
        evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
          hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
      have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate (some (.bool true)), .immediate none, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 2 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
        Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 2) (i := 0)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      let errVal : Val := .enumVal statusEnumTy 4
      have s_2_1 : evalStepV2 p (stateV2 (frameV2 0 2 1
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 2 2
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_2_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 2) (i := 2)
        (l := [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 2) (i := 3)
        (l := [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .dead, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_term : evalStepV2 p (stateV2 (frameV2 0 2 4
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 4 0
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_4_ret : evalStepV2 p (stateV2 (frameV2 0 4 0
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem0) =
        .done (.returned ⟨errVal, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨errVal, cm⟩)
          (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [.ptr ptr, .scalar sVal] 0 Captured.body_0.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_term (runsV2_step s_1_term (runsV2_step s_2_0 (runsV2_step s_2_1
          (runsV2_step s_2_2 (runsV2_step s_2_3 (runsV2_step s_2_term
          (runsV2_done s_4_ret rfl)))))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesFfiOutPtrSpec statusEnumTy cm ptr sVal errVal cm := by
        refine ⟨fun _ => ⟨rfl, rfl⟩, fun aid hSome => ?_⟩
        rw [hAidNone] at hSome; cases hSome
      exact ⟨hWf, hTerm, errVal, cm, hSat, hBeh, hPost _ rfl⟩
    | inr hValidPtr =>
      let ⟨aid, alloc, hAidSome, hFind, hLive, hMut, hBnd8, hAln3⟩ := hValidPtr
      have hOffLeLen : Nat.ble ptr.offsetBytes.toNat alloc.bytes.length = true := by
        unfold isInBounds at hBnd8
        have hLe8 : ptr.offsetBytes.toNat + 8 ≤ alloc.bytes.length := Nat.le_of_ble_eq_true hBnd8
        exact Nat.ble_eq_true_of_le (Nat.le_trans (Nat.le_add_right _ 8) hLe8)
      have hFindCm : findAllocation aid cm.allocations = some alloc := hFind
      have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .mut u64Ty)
          [(rawMutU64Ty, .ptr ptr)] .bool = .ok (.bool false) mem0 := by
        unfold execCoreCallWithMemOutcome execCoreCallOp
        dsimp only [rawMutU64Ty, u64Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
          isUnsizedTy, isSupportedV2PointeeTy, mem0, entryMemoryWithCaller]
        rw [hPtrW, hAidSome]
        dsimp only
        rw [hFindCm]
        dsimp only
        rw [hOffLeLen]
        rfl
      have s_0_term : evalStepV2 p (stateV2 (frameV2 0 0 4
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate (some (.bool false)), .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
        evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
          hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
      have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate (some (.bool false)), .immediate none, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 3 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
        Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 3) (i := 0)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_1 : evalStepV2 p (stateV2 (frameV2 0 3 1
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 0 3 2
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_3_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 3) (i := 2)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .immediate none, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 3) (i := 3)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .immediate (some .unit), .dead, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 3) (i := 4)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .dead, .dead, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 0) (b := 3) (i := 5)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_6 : evalStepV2 p (stateV2 (frameV2 0 3 6
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 0 3 7
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.scalar sVal))]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok hChkVal rfl rfl)
      let ⟨bs, hEnc, hLen, hDec⟩ := decodeValV2_encodeValV2_int hChkVal
      let newBytes := alloc.bytes.take ptr.offsetBytes.toNat ++ bs ++
        alloc.bytes.drop (ptr.offsetBytes.toNat + bs.length)
      let newAlloc : Allocation := { alloc with bytes := newBytes }
      let mem1 : MemoryState := { mem0 with allocations := replaceAllocation newAlloc cm.allocations }
      have hBndBs : isInBounds alloc ptr.offsetBytes.toNat bs.length = true := by
        rw [hLen]; exact hBnd8
      have hStore : storeIndirectV2 mem0 u64Ty ⟨aid, ptr.offsetBytes.toNat⟩ (.scalar sVal) =
          .ok mem1 := by
        unfold storeIndirectV2
        have hLU64 : layoutOfTyV2 u64Ty = some ⟨8, 3⟩ := rfl
        rw [hLU64]; dsimp only
        rw [hEnc]; dsimp only
        have hFindM0 : findAllocation aid mem0.allocations = some alloc := hFind
        rw [writeBytes_ok_of_alloc hFindM0 hLive hMut hBndBs hAln3]
        have hNotZero : Nat.beq bs.length 0 = false := by rw [hLen]; rfl
        rw [hNotZero, ite_bool_false rfl]
        rfl
      have hWPDeref : writePlaceDestV2
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none]
          mem0 (.deref u64Ty ⟨8, 3⟩ ptr) u64Ty (.scalar sVal) =
        .ok ([.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
              .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none], mem1) := by
        unfold writePlaceDestV2
        rw [hChkVal, Bool.not_true, ite_bool_false rfl]
        dsimp only
        rw [hAidSome]; dsimp only
        have hFindM0 : findAllocation aid mem0.allocations = some alloc := hFind
        rw [hFindM0]; dsimp only
        rw [hLive, hMut]
        dsimp only [Mutability.beq, Nat.blt, Nat.ble]
        change (if false = true then _ else _) = _
        rw [ite_bool_false rfl, hStore]
      have s_3_7 : evalStepV2 p (stateV2 (frameV2 0 3 7
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.scalar sVal))]) cm mem0) =
        .step (stateV2 (frameV2 0 3 8
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none]) cm mem1) := by
        rw [evalStepV2_stmt rfl rfl rfl]
        unfold evalStatementV2
        dsimp only
        have hPTy : placeStaticTyV2 Captured.body_0.locals ⟨1, [.deref]⟩ = some u64Ty := rfl
        have hRes : resolvePlaceDestV2 Captured.body_0.locals
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.scalar sVal))]
            mem0 ⟨1, [.deref]⟩ u64Ty = .ok (.deref u64Ty ⟨8, 3⟩ ptr) := rfl
        have hRv : evalRvalueV2 Captured.body_0.locals
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.scalar sVal))]
            mem0 u64Ty (.use (.move ⟨8, []⟩)) Captured.body_0.vtables =
          .ok (.scalar sVal,
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none], mem0) := rfl
        have hHaz : checkAssignCopyHazardV2 Captured.body_0.locals
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
             .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.scalar sVal))]
            mem0 (.deref u64Ty ⟨8, 3⟩ ptr) u64Ty (.use (.move ⟨8, []⟩)) = .ok () := rfl
        rw [hPTy]; dsimp only
        rw [hRes]; dsimp only
        rw [hRv]; dsimp only
        rw [hWPDeref]; dsimp only
        rw [hHaz]
      have s_3_8 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem1) (defId := 0) (b := 3) (i := 8)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_3_9 : evalStepV2 p (stateV2 (frameV2 0 3 9
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead]) cm mem1) =
        .step (stateV2 (frameV2 0 3 10
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead]) cm mem1) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_3_10 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem1) (defId := 0) (b := 3) (i := 10)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
               .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead])
        rfl rfl rfl rfl rfl rfl rfl
      let okVal : Val := .enumVal statusEnumTy 0
      have s_3_11 : evalStepV2 p (stateV2 (frameV2 0 3 11
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem1) =
        .step (stateV2 (frameV2 0 3 12
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem1) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_3_term : evalStepV2 p (stateV2 (frameV2 0 3 12
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem1) =
        .step (stateV2 (frameV2 0 4 0
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem1) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      let cmOut := extractCallerMemory cm mem1
      have hScope1 : memInCallerScope cm mem1 :=
        memInCallerScope_storeIndirectV2 (memInCallerScope_entry cm) hStore
      have s_4_ret : evalStepV2 p (stateV2 (frameV2 0 4 0
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sVal)),
           .dead, .dead, .dead, .immediate none, .dead, .dead]) cm mem1) =
        .done (.returned ⟨okVal, cmOut⟩) :=
        evalStepV2_return_callerScope hScope1 rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨okVal, cmOut⟩)
          (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [.ptr ptr, .scalar sVal] 0 Captured.body_0.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_term (runsV2_step s_1_term (runsV2_step s_3_0 (runsV2_step s_3_1
          (runsV2_step s_3_2 (runsV2_step s_3_3 (runsV2_step s_3_4 (runsV2_step s_3_5
          (runsV2_step s_3_6 (runsV2_step s_3_7 (runsV2_step s_3_8 (runsV2_step s_3_9
          (runsV2_step s_3_10 (runsV2_step s_3_11 (runsV2_step s_3_term
          (runsV2_done s_4_ret rfl)))))))))))))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hLoadEq := loadIndirectV2_extractCallerMemory_of_store hEnc hLen hStore
      have hSat : Spec.SatisfiesFfiOutPtrSpec statusEnumTy cm ptr sVal okVal cmOut := by
        refine ⟨fun hNone => ?_, fun aid' hAid' => ?_⟩
        · rw [hAidSome] at hNone; cases hNone
        · have hAidEq : aid = aid' := Option.some.inj (hAidSome.symm.trans hAid')
          subst hAidEq
          refine ⟨rfl, ?_, ?_⟩
          · rw [hLoadEq, loadIndirectV2_storeIndirectV2_same (lay := ⟨8, 3⟩) rfl hEnc hLen hStore,
                hDec]
          · intro rTy rLay rPlace hRLay hDisj
            have hDisj' :
                (⟨aid, ptr.offsetBytes.toNat⟩ : MemPlace).allocId ≠ rPlace.allocId ∨
                (⟨aid, ptr.offsetBytes.toNat⟩ : MemPlace).offset + bs.length ≤ rPlace.offset ∨
                rPlace.offset + rLay.size ≤ (⟨aid, ptr.offsetBytes.toNat⟩ : MemPlace).offset := by
              rw [hLen]; exact hDisj
            rw [hLoadEq, loadIndirectV2_storeIndirectV2_disjoint hRLay hEnc hDisj' hStore]
      exact ⟨hWf, hTerm, okVal, cmOut, hSat, hBeh, hPost _ rfl⟩
  exact ⟨fun q hV hS => (hCore q hV hS).1,
         ⟨0, Captured.body_0, rfl, by decide, rfl, rfl, fun q hV hS => (hCore q hV hS).2⟩⟩

/-! ## 2. `kiseki_ffi_check_nonnull` (`body_1`) -/

private theorem ffi_check_nonnull_proof :
    (∀ (q : Query), ValidEntryArgsV2 Captured.body_1 q →
      Spec.FfiNonnullSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 1) q) ∧
    Spec.CheckNonnullContract Captured.program := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_1 q →
      Spec.FfiNonnullSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 1) q ∧
      match q.args with
      | [.ptr ptr] =>
        let ep := entryProgForBody Captured.program 1
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ (retVal : Val) (cmOut : CallerMemory),
          Spec.SatisfiesFfiNonnullSpec statusEnumTy q.callerMem ptr retVal cmOut ∧
          BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
      | _ => False := by
    intro q hValid hSafe
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [rawConstU8Ty] = true := hValid.2.1
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
    have hr2 : r1 = [] := checkArgsMatchV2_nil hm1
    let ⟨ptr, hv1, hPtrW⟩ := checkValV2_rawConstU8_inv hc1
    have hChkPtr : checkValV2 (.ptr ptr) rawConstU8Ty = true := hv1 ▸ hc1
    have hArgs : q.args = [.ptr ptr] := by rw [hr1, hr2, hv1]
    unfold Spec.FfiNonnullSafetyPre at hSafe
    rw [hArgs] at hSafe
    dsimp only at hSafe
    let ctx : BodyCtx := ⟨Captured.program, 1, Captured.body_1⟩
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 1
    have hMemCollapse :
        entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount)
          [.ptr ptr] = mem0 := by
      apply entryMemoryForArgsV2_eq_entryMemoryWithCaller
      cases hSafe with
      | inl hN =>
        dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
        rw [hN.1]
        exact one_le_entryMemoryWithCaller_nextAllocId cm
      | inr hV =>
        let ⟨aid, alloc, hAid, hF, _⟩ := hV
        have hMaxEq : maxValPtrAllocIdList [.ptr ptr] = aid := by
          dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
          rw [hAid]
          change Nat.max aid 0 = aid
          change (if aid ≤ 0 then 0 else aid) = aid
          cases aid <;> rfl
        rw [hMaxEq]
        exact entryMemoryWithCaller_nextAllocId_ge_succ hF
    have hInit : initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.ptr ptr] 0 Captured.body_1.locals)) cm mem0) := by
      have hInit0 := ctx.initStateV2_ok_frameV2_forArgs rfl rfl hValid
      rw [hArgs] at hInit0
      change initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.ptr ptr] 0 Captured.body_1.locals))
          cm (entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount) [.ptr ptr])) at hInit0
      rw [hMemCollapse] at hInit0
      exact hInit0
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 1 0 2
        [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate none]) cm mem0) =
      .step (stateV2 (frameV2 1 0 3
        [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate (some (.ptr ptr))]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkPtr rfl rfl)
    cases hSafe with
    | inl hNull =>
      let ⟨hAidNone, hOff0⟩ := hNull
      have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .shared u8Ty)
          [(rawConstU8Ty, .ptr ptr)] .bool = .ok (.bool true) mem0 := by
        unfold execCoreCallWithMemOutcome execCoreCallOp
        dsimp only [rawConstU8Ty, u8Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
          isUnsizedTy, isSupportedV2PointeeTy]
        rw [hPtrW, hAidNone, hOff0]
        rfl
      have s_0_term : evalStepV2 p (stateV2 (frameV2 1 0 3
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate (some (.ptr ptr))]) cm mem0) =
        .step (stateV2 (frameV2 1 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.bool true)), .immediate none]) cm mem0) :=
        evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
          hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
      have s_1_term : evalStepV2 p (stateV2 (frameV2 1 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.bool true)), .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 1 2 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate none]) cm mem0) :=
        Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 0)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      let errVal : Val := .enumVal statusEnumTy 4
      have s_2_1 : evalStepV2 p (stateV2 (frameV2 1 2 1
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 2
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_2_term : evalStepV2 p (stateV2 (frameV2 1 2 2
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 4 0
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 4) (i := 0)
        (l := [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate none, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_ret : evalStepV2 p (stateV2 (frameV2 1 4 1
          [.immediate (some errVal), .immediate (some (.ptr ptr)), .dead, .dead]) cm mem0) =
        .done (.returned ⟨errVal, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨errVal, cm⟩)
          (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.ptr ptr] 0 Captured.body_1.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
          (runsV2_step s_1_term (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_term
          (runsV2_step s_4_0 (runsV2_done s_4_ret rfl)))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesFfiNonnullSpec statusEnumTy cm ptr errVal cm := by
        refine ⟨rfl, fun _ => rfl, fun aid hSome => ?_⟩
        rw [hAidNone] at hSome; cases hSome
      exact ⟨hWf, hTerm, errVal, cm, hSat, hBeh, hPost _ rfl⟩
    | inr hValidPtr =>
      let ⟨aid, alloc, hAidSome, hFind, _hLive, hOffLe⟩ := hValidPtr
      have hOffBle : Nat.ble ptr.offsetBytes.toNat alloc.bytes.length = true :=
        Nat.ble_eq_true_of_le hOffLe
      have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .shared u8Ty)
          [(rawConstU8Ty, .ptr ptr)] .bool = .ok (.bool false) mem0 := by
        unfold execCoreCallWithMemOutcome execCoreCallOp
        dsimp only [rawConstU8Ty, u8Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
          isUnsizedTy, isSupportedV2PointeeTy, mem0, entryMemoryWithCaller]
        rw [hPtrW, hAidSome]; dsimp only
        rw [hFind]; dsimp only
        rw [hOffBle]; rfl
      have s_0_term : evalStepV2 p (stateV2 (frameV2 1 0 3
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate (some (.ptr ptr))]) cm mem0) =
        .step (stateV2 (frameV2 1 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.bool false)), .immediate none]) cm mem0) :=
        evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
          hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
      have s_1_term : evalStepV2 p (stateV2 (frameV2 1 1 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.bool false)), .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 1 3 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate none]) cm mem0) :=
        Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 3) (i := 0)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      let okVal : Val := .enumVal statusEnumTy 0
      have s_3_1 : evalStepV2 p (stateV2 (frameV2 1 3 1
          [.immediate none, .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 3 2
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_3_term : evalStepV2 p (stateV2 (frameV2 1 3 2
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 4 0
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate none, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 4) (i := 0)
        (l := [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate none, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_ret : evalStepV2 p (stateV2 (frameV2 1 4 1
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .dead, .dead]) cm mem0) =
        .done (.returned ⟨okVal, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨okVal, cm⟩)
          (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.ptr ptr] 0 Captured.body_1.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
          (runsV2_step s_1_term (runsV2_step s_3_0 (runsV2_step s_3_1 (runsV2_step s_3_term
          (runsV2_step s_4_0 (runsV2_done s_4_ret rfl)))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesFfiNonnullSpec statusEnumTy cm ptr okVal cm := by
        refine ⟨rfl, fun hNone => ?_, fun _ _ => rfl⟩
        rw [hAidSome] at hNone; cases hNone
      exact ⟨hWf, hTerm, okVal, cm, hSat, hBeh, hPost _ rfl⟩
  exact ⟨fun q hV hS => (hCore q hV hS).1,
         ⟨1, Captured.body_1, rfl, by decide, rfl, rfl, fun q hV hS => (hCore q hV hS).2⟩⟩

/-! ## 3. `kiseki_ffi_check_slice_ptr` (`body_2`) -/

private theorem ffi_check_slice_proof :
    (∀ (q : Query), ValidEntryArgsV2 Captured.body_2 q →
      Spec.FfiSliceSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 2) q) ∧
    Spec.CheckSliceContract Captured.program := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_2 q →
      Spec.FfiSliceSafetyPre q →
      WellFormedV2 (entryProgForBody Captured.program 2) q ∧
      match q.args with
      | [.ptr ptr, .scalar sLen] =>
        let ep := entryProgForBody Captured.program 2
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ (retVal : Val) (cmOut : CallerMemory),
          Spec.SatisfiesFfiSliceSpec statusEnumTy q.callerMem ptr sLen.bits.toNat retVal cmOut ∧
          BehaviorV2 ep q (.returned ⟨retVal, cmOut⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨retVal, cmOut⟩)
      | _ => False := by
    intro q hValid hSafe
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [rawConstU8Ty, u64Ty] = true := hValid.2.1
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
    have hr3 : r2 = [] := checkArgsMatchV2_nil hm2
    let ⟨ptr, hv1, hPtrW⟩ := checkValV2_rawConstU8_inv hc1
    let ⟨bLen, hv2, _, hLenLt⟩ := checkValV2_uint_inv hc2
    let sLen : ScalarVal := ⟨.i64, false, bLen⟩
    have hChkPtr : checkValV2 (.ptr ptr) rawConstU8Ty = true := hv1 ▸ hc1
    have hChkLen : checkValV2 (.scalar sLen) u64Ty = true := hv2 ▸ hc2
    have hArgs : q.args = [.ptr ptr, .scalar sLen] := by rw [hr1, hr2, hr3, hv1, hv2]
    unfold Spec.FfiSliceSafetyPre at hSafe
    rw [hArgs] at hSafe
    dsimp only at hSafe
    let ctx : BodyCtx := ⟨Captured.program, 2, Captured.body_2⟩
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 2
    have hPtrScoped :
        ptr.allocId = none ∨
        ∃ (aid : AllocId) (alloc : Allocation),
          ptr.allocId = some aid ∧ findAllocation aid cm.allocations = some alloc := by
      cases hSafe with
      | inl hZ => exact hZ.2
      | inr hPos =>
        cases hPos with
        | inl hN => exact Or.inl hN.2.1
        | inr hV =>
          let ⟨_, aid, alloc, hAid, hF, _⟩ := hV
          exact Or.inr ⟨aid, alloc, hAid, hF⟩
    have hMemCollapse :
        entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount)
          [.ptr ptr, .scalar sLen] = mem0 := by
      apply entryMemoryForArgsV2_eq_entryMemoryWithCaller
      cases hPtrScoped with
      | inl hN =>
        dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
        rw [hN]
        exact one_le_entryMemoryWithCaller_nextAllocId cm
      | inr hV =>
        let ⟨aid, _, hAid, hF⟩ := hV
        have hMaxEq : maxValPtrAllocIdList [.ptr ptr, .scalar sLen] = aid := by
          dsimp only [maxValPtrAllocIdList, maxValPtrAllocId]
          rw [hAid]
          change Nat.max aid (Nat.max 0 0) = aid
          change (if aid ≤ 0 then 0 else aid) = aid
          cases aid <;> rfl
        rw [hMaxEq]
        exact entryMemoryWithCaller_nextAllocId_ge_succ hF
    have hInit : initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr ptr, .scalar sLen] 0 Captured.body_2.locals)) cm mem0) := by
      have hInit0 := ctx.initStateV2_ok_frameV2_forArgs rfl rfl hValid
      rw [hArgs] at hInit0
      change initStateV2 ctx.entryProg q =
        .ok (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr ptr, .scalar sLen] 0 Captured.body_2.locals))
          cm (entryMemoryForArgsV2 cm ((ctx.body.locals.drop 1).take ctx.body.argumentCount) [.ptr ptr, .scalar sLen])) at hInit0
      rw [hMemCollapse] at hInit0
      exact hInit0
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 2 0 2
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
         .immediate none, .immediate none, .dead, .dead]) cm mem0) =
      .step (stateV2 (frameV2 2 0 3
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
         .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkLen rfl rfl)
    have hRvGt : evalRvalueV2 Captured.body_2.locals
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
         .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]
        mem0 .bool
        (.binaryOp .gt (.move ⟨4, []⟩) (.constant ⟨u64Ty, .scalar (BitVec.ofNat 128 0)⟩))
        Captured.body_2.vtables =
      .ok (.bool (decide (0 < bLen.toNat)),
        [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
         .immediate none, .immediate none, .dead, .dead],
        mem0) := by
      have hOp1 : evalPrimitiveOperandV2 Captured.body_2.locals
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]
          mem0 (.move ⟨4, []⟩) =
        .ok (.scalar sLen,
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate none, .dead, .dead], mem0) := rfl
      have hLZ : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hOp2 : evalPrimitiveOperandV2 Captured.body_2.locals
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate none, .dead, .dead]
          mem0 (.constant ⟨u64Ty, .scalar (BitVec.ofNat 128 0)⟩) =
        .ok (.scalar ⟨.i64, false, BitVec.ofNat 128 0⟩,
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate none, .dead, .dead], mem0) := by
        unfold evalPrimitiveOperandV2 evalOperandToSlotV2 evalConstLit
        dsimp only [u64Ty, isPrimitiveReadableTy]
        rw [truncateBits_of_toNat_lt hLZ]
        rfl
      unfold evalRvalueV2
      dsimp only
      rw [hOp1]; dsimp only
      rw [hOp2]; dsimp only
      rw [(evalBinOp_cmp_eq .i64 false bLen (BitVec.ofNat 128 0)).2.2.2.2.1,
          decodeScalar_unsigned_of_lt hLenLt, decodeScalar_unsigned_of_lt hLZ]
      dsimp only
      have hBvZ : (BitVec.ofNat 128 0).toNat = 0 := rfl
      rw [hBvZ]
      cases hCmp : decide (0 < bLen.toNat) with
      | true =>
        have hInt : decide (Int.ofNat 0 < Int.ofNat bLen.toNat) = true :=
          decide_eq_true (Int.ofNat_lt.mpr (of_decide_eq_true hCmp))
        rw [hInt]
      | false =>
        have hInt : decide (Int.ofNat 0 < Int.ofNat bLen.toNat) = false :=
          decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_lt.mp h))
        rw [hInt]
    let okVal : Val := .enumVal statusEnumTy 0
    let errVal : Val := .enumVal statusEnumTy 4
    cases hSafe with
    | inl hZeroCase =>
      let ⟨hLenZero, _⟩ := hZeroCase
      have hDecF : decide (0 < bLen.toNat) = false := by rw [hLenZero]; rfl
      have hRvGtF := hRvGt
      rw [hDecF] at hRvGtF
      have s_0_3 : evalStepV2 p (stateV2 (frameV2 2 0 3
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 2 0 4
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate (some (.bool false)), .immediate none, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl hRvGtF
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 4
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate (some (.bool false)), .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 2 5 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
        Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_5_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 5) (i := 0)
        (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
               .immediate none, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_5_term : evalStepV2 p (stateV2 (frameV2 2 5 1
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 2 6 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_6_0 : evalStepV2 p (stateV2 (frameV2 2 6 0
          [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 2 6 1
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
      have s_6_term : evalStepV2 p (stateV2 (frameV2 2 6 1
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 2 7 0
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .immediate none, .dead, .dead, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 0)
        (l := [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
               .immediate none, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_7_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 1)
        (l := [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
               .immediate none, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_7_ret : evalStepV2 p (stateV2 (frameV2 2 7 2
          [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
           .dead, .dead, .dead, .dead]) cm mem0) =
        .done (.returned ⟨okVal, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨okVal, cm⟩)
          (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr ptr, .scalar sLen] 0 Captured.body_2.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_term (runsV2_step s_5_0 (runsV2_step s_5_term (runsV2_step s_6_0
          (runsV2_step s_6_term (runsV2_step s_7_0 (runsV2_step s_7_1
          (runsV2_done s_7_ret rfl)))))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesFfiSliceSpec statusEnumTy cm ptr sLen.bits.toNat okVal cm := by
        refine ⟨rfl, fun _ => rfl, fun ⟨hPos, _⟩ => ?_, fun _ _ _ => rfl⟩
        change 0 < bLen.toNat at hPos
        rw [hLenZero] at hPos; cases hPos
      exact ⟨hWf, hTerm, okVal, cm, hSat, hBeh, hPost _ rfl⟩
    | inr hPosCases =>
      cases hPosCases with
      | inl hPosNull =>
        let ⟨hLenPos, hAidNone, hOff0⟩ := hPosNull
        have hDecT : decide (0 < bLen.toNat) = true := decide_eq_true hLenPos
        have hRvGtT := hRvGt
        rw [hDecT] at hRvGtT
        have s_0_3 : evalStepV2 p (stateV2 (frameV2 2 0 3
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 0 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate (some (.bool true)), .immediate none, .dead, .dead]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvGtT
            (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate (some (.bool true)), .immediate none, .dead, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 1 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
          Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .immediate none, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 2)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_3 : evalStepV2 p (stateV2 (frameV2 2 1 3
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 1 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate (some (.ptr ptr))]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok hChkPtr rfl rfl)
        have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .shared u8Ty)
            [(rawConstU8Ty, .ptr ptr)] .bool = .ok (.bool true) mem0 := by
          unfold execCoreCallWithMemOutcome execCoreCallOp
          dsimp only [rawConstU8Ty, u8Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
            isUnsizedTy, isSupportedV2PointeeTy]
          rw [hPtrW, hAidNone, hOff0]
          rfl
        have s_1_term : evalStepV2 p (stateV2 (frameV2 2 1 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate (some (.ptr ptr))]) cm mem0) =
          .step (stateV2 (frameV2 2 2 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate (some (.bool true)), .immediate none]) cm mem0) :=
          evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
            hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
        have s_2_term : evalStepV2 p (stateV2 (frameV2 2 2 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate (some (.bool true)), .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 3 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate none]) cm mem0) :=
          Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 3) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_3_1 : evalStepV2 p (stateV2 (frameV2 2 3 1
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 3 2
            [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_3_term : evalStepV2 p (stateV2 (frameV2 2 3 2
            [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 7 0
            [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) := by
          rw [evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 0)
          (l := [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_7_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 1)
          (l := [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_7_ret : evalStepV2 p (stateV2 (frameV2 2 7 2
            [.immediate (some errVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .dead, .dead, .dead, .dead]) cm mem0) =
          .done (.returned ⟨errVal, cm⟩) :=
          evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
        have hRuns : RunsV2 p (fun o => o = .returned ⟨errVal, cm⟩)
            (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr ptr, .scalar sLen] 0 Captured.body_2.locals)) cm mem0) :=
          runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
            (runsV2_step s_0_term (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2
            (runsV2_step s_1_3 (runsV2_step s_1_term (runsV2_step s_2_term (runsV2_step s_3_0
            (runsV2_step s_3_1 (runsV2_step s_3_term (runsV2_step s_7_0 (runsV2_step s_7_1
            (runsV2_done s_7_ret rfl))))))))))))))))
        let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
        let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
        refine ⟨hWf, ?_⟩
        rw [hArgs]; dsimp only
        have hSat : Spec.SatisfiesFfiSliceSpec statusEnumTy cm ptr sLen.bits.toNat errVal cm := by
          refine ⟨rfl, fun hZ => ?_, fun _ => rfl, fun _ aid hSome => ?_⟩
          · change bLen.toNat = 0 at hZ
            have hPos' : 0 < bLen.toNat := hLenPos
            rw [hZ] at hPos'; cases hPos'
          · rw [hAidNone] at hSome; cases hSome
        exact ⟨hWf, hTerm, errVal, cm, hSat, hBeh, hPost _ rfl⟩
      | inr hPosValid =>
        let ⟨hLenPos, aid, alloc, hAidSome, hFind, _hLive, hBnd⟩ := hPosValid
        have hDecT : decide (0 < bLen.toNat) = true := decide_eq_true hLenPos
        have hRvGtT := hRvGt
        rw [hDecT] at hRvGtT
        have hOffBle : Nat.ble ptr.offsetBytes.toNat alloc.bytes.length = true := by
          unfold isInBounds at hBnd
          have hLe : ptr.offsetBytes.toNat + bLen.toNat ≤ alloc.bytes.length :=
            Nat.le_of_ble_eq_true hBnd
          exact Nat.ble_eq_true_of_le (Nat.le_trans (Nat.le_add_right _ _) hLe)
        have s_0_3 : evalStepV2 p (stateV2 (frameV2 2 0 3
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .immediate (some (.scalar sLen)), .dead, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 0 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate (some (.bool true)), .immediate none, .dead, .dead]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvGtT
            (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate (some (.bool true)), .immediate none, .dead, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 1 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .immediate none, .dead, .dead]) cm mem0) :=
          Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .immediate none, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 2)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_3 : evalStepV2 p (stateV2 (frameV2 2 1 3
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 1 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate (some (.ptr ptr))]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok hChkPtr rfl rfl)
        have hIsNullCall : execCoreCallWithMemOutcome mem0 (.ptrIsNull .shared u8Ty)
            [(rawConstU8Ty, .ptr ptr)] .bool = .ok (.bool false) mem0 := by
          unfold execCoreCallWithMemOutcome execCoreCallOp
          dsimp only [rawConstU8Ty, u8Ty, Mutability.beq, MirTy.beq, IntWidth.beq,
            isUnsizedTy, isSupportedV2PointeeTy, mem0, entryMemoryWithCaller]
          rw [hPtrW, hAidSome]; dsimp only
          rw [hFind]; dsimp only
          rw [hOffBle]; rfl
        have s_1_term : evalStepV2 p (stateV2 (frameV2 2 1 4
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate (some (.ptr ptr))]) cm mem0) =
          .step (stateV2 (frameV2 2 2 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate (some (.bool false)), .immediate none]) cm mem0) :=
          evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl
            hIsNullCall (writePlaceV2_immOrPartial_ok (by decide) rfl (Or.inl ⟨none, rfl⟩) rfl)
        have s_2_term : evalStepV2 p (stateV2 (frameV2 2 2 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate (some (.bool false)), .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 4 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .immediate none]) cm mem0) :=
          Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_4_term : evalStepV2 p (stateV2 (frameV2 2 4 1
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 6 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) := by
          rw [evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_6_0 : evalStepV2 p (stateV2 (frameV2 2 6 0
            [.immediate none, .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 6 1
            [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_6_term : evalStepV2 p (stateV2 (frameV2 2 6 1
            [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) =
          .step (stateV2 (frameV2 2 7 0
            [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .immediate none, .dead, .immediate none, .dead]) cm mem0) := by
          rw [evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 0)
          (l := [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .immediate none, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_7_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 1)
          (l := [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
                 .immediate none, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_7_ret : evalStepV2 p (stateV2 (frameV2 2 7 2
            [.immediate (some okVal), .immediate (some (.ptr ptr)), .immediate (some (.scalar sLen)),
             .dead, .dead, .dead, .dead]) cm mem0) =
          .done (.returned ⟨okVal, cm⟩) :=
          evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
        have hRuns : RunsV2 p (fun o => o = .returned ⟨okVal, cm⟩)
            (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr ptr, .scalar sLen] 0 Captured.body_2.locals)) cm mem0) :=
          runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
            (runsV2_step s_0_term (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2
            (runsV2_step s_1_3 (runsV2_step s_1_term (runsV2_step s_2_term (runsV2_step s_4_0
            (runsV2_step s_4_term (runsV2_step s_6_0 (runsV2_step s_6_term (runsV2_step s_7_0
            (runsV2_step s_7_1 (runsV2_done s_7_ret rfl)))))))))))))))))
        let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
        let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
        refine ⟨hWf, ?_⟩
        rw [hArgs]; dsimp only
        have hSat : Spec.SatisfiesFfiSliceSpec statusEnumTy cm ptr sLen.bits.toNat okVal cm := by
          refine ⟨rfl, fun _ => rfl, fun ⟨_, hNone⟩ => ?_, fun _ _ _ => rfl⟩
          rw [hAidSome] at hNone; cases hNone
        exact ⟨hWf, hTerm, okVal, cm, hSat, hBeh, hPost _ rfl⟩
  exact ⟨fun q hV hS => (hCore q hV hS).1,
         ⟨2, Captured.body_2, rfl, by decide, rfl, rfl, fun q hV hS => (hCore q hV hS).2⟩⟩

/-! ## Top-Level UnitTheoremV2 (`3/3` `unsafe extern "C"` roots) -/

public theorem verify : Expected.claim := by
  have h0 := ffi_write_u64_proof
  have h1 := ffi_check_nonnull_proof
  have h2 := ffi_check_slice_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ⟨h0.2, h1.2, h2.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq
    have hB0 : stringBeq Captured.body_0.identity Spec.idFfiWrite = true := by decide
    refine ⟨hFound, rfl, fun q hV hS => ?_⟩
    have hSafeQ : Spec.FfiOutPtrSafetyPre q := by
      have hU := hS rfl
      dsimp only [Spec.specs, Spec.safety] at hU
      rw [hB0, ite_prop_true (P := true = true) rfl] at hU
      exact hU
    exact h0.1 q hV hSafeQ
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq
      have hB10 : stringBeq Captured.body_1.identity Spec.idFfiWrite = false := by decide
      have hB11 : stringBeq Captured.body_1.identity Spec.idFfiNonnull = true := by decide
      refine ⟨hFound, rfl, fun q hV hS => ?_⟩
      have hSafeQ : Spec.FfiNonnullSafetyPre q := by
        have hU := hS rfl
        dsimp only [Spec.specs, Spec.safety] at hU
        rw [hB10, ite_prop_false (P := false = true) (by decide),
            hB11, ite_prop_true (P := true = true) rfl] at hU
        exact hU
      exact h1.1 q hV hSafeQ
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq
        have hB20 : stringBeq Captured.body_2.identity Spec.idFfiWrite = false := by decide
        have hB21 : stringBeq Captured.body_2.identity Spec.idFfiNonnull = false := by decide
        have hB22 : stringBeq Captured.body_2.identity Spec.idFfiSlice = true := by decide
        refine ⟨hFound, rfl, fun q hV hS => ?_⟩
        have hSafeQ : Spec.FfiSliceSafetyPre q := by
          have hU := hS rfl
          dsimp only [Spec.specs, Spec.safety] at hU
          rw [hB20, ite_prop_false (P := false = true) (by decide),
              hB21, ite_prop_false (P := false = true) (by decide),
              hB22, ite_prop_true (P := true = true) rfl] at hU
          exact hU
        exact h2.1 q hV hSafeQ
      | succ _ => cases hFound

end Proof
