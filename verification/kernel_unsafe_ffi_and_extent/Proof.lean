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

private abbrev u64Ty : MirTy := .int .i64 false
private abbrev u32Ty : MirTy := .int .i32 false
private abbrev u8Ty : MirTy := .int .i8 false
private abbrev rawMutU64Ty : MirTy := .rawPtr .mut u64Ty

private theorem cases_bool_ft {P : Prop} (b : Bool)
    (hF : b = false → P) (hT : b = true → P) : P :=
  bool_cases_eq b hT hF

private theorem evalRvalueV2_binOp_ok {bodyLocals : List MirTy}
    {locals locals1 locals2 : List LocalSlot} {mem mem1 mem2 : MemoryState}
    {dstTy : MirTy} {op : BinOp} {lhs rhs : Operand} {lVal rVal res : Val}
    {vtables : List VTableDesc}
    (hNotOff : op ≠ .offset)
    (hL : evalPrimitiveOperandV2 bodyLocals locals mem lhs = .ok (lVal, locals1, mem1))
    (hR : evalPrimitiveOperandV2 bodyLocals locals1 mem1 rhs = .ok (rVal, locals2, mem2))
    (hOp : evalBinOp op lVal rVal = .ok res) :
    evalRvalueV2 bodyLocals locals mem dstTy (.binaryOp op lhs rhs) vtables =
      .ok (res, locals2, mem2) := by
  cases op <;> first
    | exact absurd rfl hNotOff
    | (
        unfold evalRvalueV2
        dsimp only
        rw [hL]
        dsimp only
        rw [hR]
        dsimp only
        rw [hOp]
      )

private theorem evalPrim_const_u32_100 (bodyLocals : List MirTy)
    (locals : List LocalSlot) (mem : MemoryState) :
    evalPrimitiveOperandV2 bodyLocals locals mem
      (.constant ⟨u32Ty, .scalar (BitVec.ofNat 128 100)⟩) =
      .ok (.scalar ⟨.i32, false, BitVec.ofNat 128 100⟩, locals, mem) := by
  unfold evalPrimitiveOperandV2 evalOperandToSlotV2 evalConstLit
  dsimp only [u32Ty, isPrimitiveReadableTy]
  rw [truncateBits_ofNat_lt_width (by decide)]
  rfl

private theorem evalPrim_const_u8_90 (bodyLocals : List MirTy)
    (locals : List LocalSlot) (mem : MemoryState) :
    evalPrimitiveOperandV2 bodyLocals locals mem
      (.constant ⟨u8Ty, .scalar (BitVec.ofNat 128 90)⟩) =
      .ok (.scalar ⟨.i8, false, BitVec.ofNat 128 90⟩, locals, mem) := by
  unfold evalPrimitiveOperandV2 evalOperandToSlotV2 evalConstLit
  dsimp only [u8Ty, isPrimitiveReadableTy]
  rw [truncateBits_ofNat_lt_width (by decide)]
  rfl

/-! ## 1. Argument & Value Inversion Helpers -/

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

private theorem checkValV2_bool_inv {v : Val} (h : checkValV2 v .bool = true) :
    ∃ b : Bool, v = .bool b := by
  cases v with
  | bool b => exact ⟨b, rfl⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | scalar _ | char _ | ordering _ | unit | enumVal _ _ | ptr _ | slicePtr _ _
  | tuple _ | array _ | bytes _ | rangeTo _ | rangeFrom _ | range _ _
  | vec _ _ _ | adtVal _ _ | dynPtr _ _ | dynMeta _ =>
    cases h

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

/-! ## 2. Unsigned Scalar Comparison & Subtraction Helpers -/

private theorem evalBinOp_lt_uint {w : IntWidth} {b1 b2 : BitVec 128}
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    evalBinOp .lt (.scalar ⟨w, false, b1⟩) (.scalar ⟨w, false, b2⟩) =
      .ok (.bool (decide (b1.toNat < b2.toNat))) := by
  rw [(evalBinOp_cmp_eq w false b1 b2).2.2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  apply congrArg (fun x => Except.ok (Val.bool x))
  cases hD : decide (b1.toNat < b2.toNat) with
  | true => exact decide_eq_true (Int.ofNat_lt.mpr (of_decide_eq_true hD))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hD) (Int.ofNat_lt.mp h))

private theorem evalBinOp_gt_uint {w : IntWidth} {b1 b2 : BitVec 128}
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    evalBinOp .gt (.scalar ⟨w, false, b1⟩) (.scalar ⟨w, false, b2⟩) =
      .ok (.bool (decide (b2.toNat < b1.toNat))) := by
  rw [(evalBinOp_cmp_eq w false b1 b2).2.2.2.2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  apply congrArg (fun x => Except.ok (Val.bool x))
  cases hD : decide (b2.toNat < b1.toNat) with
  | true => exact decide_eq_true (Int.ofNat_lt.mpr (of_decide_eq_true hD))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hD) (Int.ofNat_lt.mp h))

private theorem evalBinOp_eq_uint {w : IntWidth} {b1 b2 : BitVec 128}
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    evalBinOp .eq (.scalar ⟨w, false, b1⟩) (.scalar ⟨w, false, b2⟩) =
      .ok (.bool (decide (b1.toNat = b2.toNat))) := by
  rw [(evalBinOp_cmp_eq w false b1 b2).1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  apply congrArg (fun x => Except.ok (Val.bool x))
  cases hD : decide (b1.toNat = b2.toNat) with
  | true =>
    have hEq : b1.toNat = b2.toNat := of_decide_eq_true hD
    rw [hEq]
    exact beq_self_eq_true _
  | false =>
    have hNe : b1.toNat ≠ b2.toNat := of_decide_eq_false hD
    cases hB : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) with
    | false => rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (eq_of_beq hB)))

private theorem evalBinOp_sub_uint_of_le {w : IntWidth} {b1 b2 : BitVec 128}
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w)
    (hLe : b2.toNat ≤ b1.toNat) :
    evalBinOp .sub (.scalar ⟨w, false, b1⟩) (.scalar ⟨w, false, b2⟩) =
      .ok (.scalar ⟨w, false, BitVec.ofNat 128 (b1.toNat - b2.toNat)⟩) := by
  rw [evalBinOp_sub_unsigned_eq w h1 h2]
  apply congrArg Except.ok
  apply congrArg (fun bv => Val.scalar ⟨w, false, bv⟩)
  apply congrArg (BitVec.ofNat 128)
  have hMLe : b2.toNat ≤ intWidthModulus w := Nat.le_of_lt h2
  have hRearr : b1.toNat + (intWidthModulus w - b2.toNat) =
      intWidthModulus w + (b1.toNat - b2.toNat) := by
    have hA : (b1.toNat - b2.toNat) + b2.toNat = b1.toNat := Nat.sub_add_cancel hLe
    have hB : (intWidthModulus w - b2.toNat) + b2.toNat = intWidthModulus w :=
      Nat.sub_add_cancel hMLe
    have hS1 : (b1.toNat + (intWidthModulus w - b2.toNat)) + b2.toNat =
        b1.toNat + intWidthModulus w := by
      rw [Nat.add_assoc, hB]
    have hS2 : (intWidthModulus w + (b1.toNat - b2.toNat)) + b2.toNat =
        b1.toNat + intWidthModulus w := by
      rw [Nat.add_assoc, hA, Nat.add_comm]
    exact Nat.add_right_cancel (hS1.trans hS2.symm)
  have hDiffLt : b1.toNat - b2.toNat < intWidthModulus w :=
    Nat.lt_of_le_of_lt (Nat.sub_le _ _) h1
  change (b1.toNat + (intWidthModulus w - b2.toNat)) % intWidthModulus w =
    b1.toNat - b2.toNat
  rw [hRearr, Nat.add_mod_left, Nat.mod_eq_of_lt hDiffLt]

/-! ## 3. `extractCallerMemory` Lookup Equivalence After `replaceAllocation` -/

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

/-! ## 4. Verification of `body_0`: `unsafe extern "C" fn kiseki_ffi_write_u64_out` -/

private theorem ffi_write_u64_proof :
    BodyVerifiedV2 Captured.program 0 Captured.body_0 Spec.FfiOutPtrSafetyPre ∧
    Spec.FfiWriteContract Captured.program := by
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
          Spec.SatisfiesFfiOutPtrSpec q.callerMem ptr sVal retVal cmOut ∧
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
    let ⟨bVal, hv2, hTrVal, _⟩ := checkValV2_uint_inv hc2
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
    -- Common prefix in `bb0`: statements 0..3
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
    -- Split on caller safety precondition: Null vs Live Mutable Out-Pointer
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
      let errVal : Val := .enumVal Spec.ffiStatusEnumTy 1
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
      have hSat : Spec.SatisfiesFfiOutPtrSpec cm ptr sVal errVal cm := by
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
      -- Dereference write `(*_1) = move _8` at `bb3` stmt 7:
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
      let okVal : Val := .enumVal Spec.ffiStatusEnumTy 0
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
      have hSat : Spec.SatisfiesFfiOutPtrSpec cm ptr sVal okVal cmOut := by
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
  refine ⟨⟨rfl, rfl, fun q hV hS => (hCore q hV (hS rfl)).1⟩,
          ⟨by decide, rfl, rfl, fun q hV hS => (hCore q hV hS).2⟩⟩

/-! ## 5. Verification of `body_1`: `extent_is_adjacent_before_checked` -/

private theorem extent_checked_proof :
    BodyVerifiedV2 Captured.program 1 Captured.body_1 (fun _ => True) ∧
    Spec.ExtentCheckedContract Captured.program := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_1 q →
      WellFormedV2 (entryProgForBody Captured.program 1) q ∧
      match q.args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB] =>
        let ep := entryProgForBody Captured.program 1
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ adj : Bool,
          Spec.SatisfiesExtentAdjacency
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat adj ∧
          BehaviorV2 ep q (.returned ⟨.bool adj, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool adj, q.callerMem⟩)
      | _ => False := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [u64Ty, u64Ty, u64Ty] = true := hValid.2.1
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatchV2_cons hm2
    have hr4 : r3 = [] := checkArgsMatchV2_nil hm3
    let ⟨bOffA, hv1, _, hLtA⟩ := checkValV2_uint_inv hc1
    let ⟨bLenA, hv2, _, hLtL⟩ := checkValV2_uint_inv hc2
    let ⟨bOffB, hv3, _, hLtB⟩ := checkValV2_uint_inv hc3
    let sA : ScalarVal := ⟨.i64, false, bOffA⟩
    let sL : ScalarVal := ⟨.i64, false, bLenA⟩
    let sB : ScalarVal := ⟨.i64, false, bOffB⟩
    have hChkA : checkValV2 (.scalar sA) u64Ty = true := hv1 ▸ hc1
    have hChkL : checkValV2 (.scalar sL) u64Ty = true := hv2 ▸ hc2
    have hChkB : checkValV2 (.scalar sB) u64Ty = true := hv3 ▸ hc3
    have hArgs : q.args = [.scalar sA, .scalar sL, .scalar sB] := by
      rw [hr1, hr2, hr3, hr4, hv1, hv2, hv3]
    let ctx : BodyCtx := ⟨Captured.program, 1, Captured.body_1⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 1
    -- `body_1.locals` (13 locals; local 8 is `never` without storage markers -> `.immediate none`):
    let cmpLt := decide (bOffB.toNat < bOffA.toNat)
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
             .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
             .immediate (some (.scalar sB)), .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 2)
      (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
             .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_3 : evalStepV2 p (stateV2 (frameV2 1 0 3
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
      .step (stateV2 (frameV2 1 0 4
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkB rfl rfl)
    have s_0_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 0) (i := 4)
      (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
             .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .dead, .immediate none, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_5 : evalStepV2 p (stateV2 (frameV2 1 0 5
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
      .step (stateV2 (frameV2 1 0 6
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .immediate none, .dead, .dead, .dead, .dead]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkA rfl rfl)
    have hRvLt : evalRvalueV2 Captured.body_1.locals
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .immediate none, .dead, .dead, .dead, .dead]
        mem0 .bool (.binaryOp .lt (.move ⟨6, []⟩) (.move ⟨7, []⟩)) Captured.body_1.vtables =
      .ok (.bool cmpLt,
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead], mem0) :=
      evalRvalueV2_binOp_ok (fun h => by cases h) rfl rfl (evalBinOp_lt_uint hLtB hLtA)
    have s_0_6 : evalStepV2 p (stateV2 (frameV2 1 0 6
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
      .step (stateV2 (frameV2 1 0 7
        [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
         .immediate (some (.scalar sB)), .immediate (some .unit), .immediate (some (.bool cmpLt)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl hRvLt
        (writePlaceDestV2_immediate_ok (by cases cmpLt <;> rfl) rfl rfl)
    cases Decidable.em (bOffB.toNat < bOffA.toNat) with
    | inl hBLtA =>
      have hCmpT : cmpLt = true := decide_eq_true hBLtA
      have s_0_term : evalStepV2 p (stateV2 (frameV2 1 0 7
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate (some (.bool cmpLt)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 1 0
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) := by
        rw [hCmpT]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 1) (i := 0)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_1_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 1) (i := 1)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_1_2 : evalStepV2 p (stateV2 (frameV2 1 1 2
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 1 3
          [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_1_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 1) (i := 3)
        (l := [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_1_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 1) (i := 4)
        (l := [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_1_term : evalStepV2 p (stateV2 (frameV2 1 1 5
          [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 3 0
          [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_3_ret : evalStepV2 p (stateV2 (frameV2 1 3 0
          [.immediate (some (.bool false)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .done (.returned ⟨.bool false, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨.bool false, cm⟩)
          (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.scalar sA, .scalar sL, .scalar sB] 0 Captured.body_1.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_6 (runsV2_step s_0_term
          (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_3
          (runsV2_step s_1_4 (runsV2_step s_1_term (runsV2_done s_3_ret rfl))))))))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesExtentAdjacency bOffA.toNat bLenA.toNat bOffB.toNat false :=
        ⟨fun h => (by cases h), fun hEq =>
          False.elim (Nat.not_lt_of_ge (Nat.le_add_right bOffA.toNat bLenA.toNat) (hEq ▸ hBLtA))⟩
      exact ⟨hWf, hTerm, false, hSat, hBeh, hPost _ rfl⟩
    | inr hNotBLtA =>
      have hALeB : bOffA.toNat ≤ bOffB.toNat := Nat.le_of_not_lt hNotBLtA
      have hCmpF : cmpLt = false := decide_eq_false hNotBLtA
      have s_0_term : evalStepV2 p (stateV2 (frameV2 1 0 7
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate (some (.bool cmpLt)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 0
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) := by
        rw [hCmpF]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
      have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 0)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 1)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_2 : evalStepV2 p (stateV2 (frameV2 1 2 2
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 3
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_2_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 3)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 4)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 5)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_6 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 6)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_7 : evalStepV2 p (stateV2 (frameV2 1 2 7
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 8
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .dead, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkB rfl rfl)
      have s_2_8 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 8)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_9 : evalStepV2 p (stateV2 (frameV2 1 2 9
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .immediate none, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 10
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkA rfl rfl)
      let bDiff := BitVec.ofNat 128 (bOffB.toNat - bOffA.toNat)
      let sDiff : ScalarVal := ⟨.i64, false, bDiff⟩
      have hDiffToNat : bDiff.toNat = bOffB.toNat - bOffA.toNat := by
        have h128 : bOffB.toNat - bOffA.toNat < Nat.pow 2 128 :=
          Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hLtB) (by decide)
        exact Nat.mod_eq_of_lt h128
      have hLtDiff : bDiff.toNat < intWidthModulus .i64 := by
        rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hLtB
      have hChkDiff : checkValV2 (.scalar sDiff) u64Ty = true :=
        checkVal_scalar_of_toNat_lt hLtDiff
      have hRvSub : evalRvalueV2 Captured.body_1.locals
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .dead]
          mem0 u64Ty (.binaryOp .sub (.move ⟨10, []⟩) (.move ⟨11, []⟩)) Captured.body_1.vtables =
        .ok (.scalar sDiff,
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate none, .immediate none, .dead], mem0) :=
        evalRvalueV2_binOp_ok (fun h => by cases h) rfl rfl (evalBinOp_sub_uint_of_le hLtB hLtA hALeB)
      have s_2_10 : evalStepV2 p (stateV2 (frameV2 1 2 10
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sB)), .immediate (some (.scalar sA)), .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 2 11
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .immediate none, .immediate none, .dead]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl hRvSub (writePlaceDestV2_immediate_ok hChkDiff rfl rfl)
      have s_2_11 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 11)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .immediate none, .immediate none, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_12 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 12)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_13 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 13)
        (l := [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_14 : evalStepV2 p (stateV2 (frameV2 1 2 14
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .dead, .dead, .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 1 2 15
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .dead, .dead, .immediate (some (.scalar sL))]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkL rfl rfl)
      let adj := decide (bDiff.toNat = bLenA.toNat)
      have hRvEq : evalRvalueV2 Captured.body_1.locals
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .dead, .dead, .immediate (some (.scalar sL))]
          mem0 .bool (.binaryOp .eq (.move ⟨9, []⟩) (.move ⟨12, []⟩)) Captured.body_1.vtables =
        .ok (.bool adj,
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .immediate none], mem0) :=
        evalRvalueV2_binOp_ok (fun h => by cases h) rfl rfl (evalBinOp_eq_uint hLtDiff hLtL)
      have s_2_15 : evalStepV2 p (stateV2 (frameV2 1 2 15
          [.immediate none, .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate (some (.scalar sDiff)), .dead, .dead, .immediate (some (.scalar sL))]) cm mem0) =
        .step (stateV2 (frameV2 1 2 16
          [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .immediate none]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl hRvEq
          (writePlaceDestV2_immediate_ok (by cases adj <;> rfl) rfl rfl)
      have s_2_16 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 16)
        (l := [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_17 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 1) (b := 2) (i := 17)
        (l := [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
               .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s_2_term : evalStepV2 p (stateV2 (frameV2 1 2 18
          [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .step (stateV2 (frameV2 1 3 0
          [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) := by
        rw [evalStepV2_term rfl rfl rfl rfl]; rfl
      have s_3_ret : evalStepV2 p (stateV2 (frameV2 1 3 0
          [.immediate (some (.bool adj)), .immediate (some (.scalar sA)), .immediate (some (.scalar sL)),
           .immediate (some (.scalar sB)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem0) =
        .done (.returned ⟨.bool adj, cm⟩) :=
        evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      have hRuns : RunsV2 p (fun o => o = .returned ⟨.bool adj, cm⟩)
          (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [.scalar sA, .scalar sL, .scalar sB] 0 Captured.body_1.locals)) cm mem0) :=
        runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_6 (runsV2_step s_0_term
          (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
          (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
          (runsV2_step s_2_8 (runsV2_step s_2_9 (runsV2_step s_2_10 (runsV2_step s_2_11
          (runsV2_step s_2_12 (runsV2_step s_2_13 (runsV2_step s_2_14 (runsV2_step s_2_15
          (runsV2_step s_2_16 (runsV2_step s_2_17 (runsV2_step s_2_term
          (runsV2_done s_3_ret rfl)))))))))))))))))))))))))))
      let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
      let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
      refine ⟨hWf, ?_⟩
      rw [hArgs]; dsimp only
      have hSat : Spec.SatisfiesExtentAdjacency bOffA.toNat bLenA.toNat bOffB.toNat adj := by
        dsimp only [Spec.SatisfiesExtentAdjacency, adj]
        constructor
        · intro hT
          have hDEq : bOffB.toNat - bOffA.toNat = bLenA.toNat :=
            hDiffToNat ▸ of_decide_eq_true hT
          rw [← hDEq, Nat.add_comm, Nat.sub_add_cancel hALeB]
        · intro hSum
          apply decide_eq_true
          rw [hDiffToNat, ← hSum, Nat.add_comm, Nat.add_sub_cancel]
      exact ⟨hWf, hTerm, adj, hSat, hBeh, hPost _ rfl⟩
  exact ⟨⟨rfl, rfl, fun q hV _ => (hCore q hV).1⟩,
         ⟨by decide, fun q hV => (hCore q hV).2⟩⟩

/-! ## 6. Verification of `body_2`: `should_auto_evacuate_spec_id3` -/

private theorem auto_evacuate_id3_proof :
    BodyVerifiedV2 Captured.program 2 Captured.body_2 (fun _ => True) ∧
    Spec.AutoEvacuateID3Contract Captured.program := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_2 q →
      WellFormedV2 (entryProgForBody Captured.program 2) q ∧
      match q.args with
      | [.bool hasWear, .scalar sWear, .bool hasSectors, .scalar sSectors] =>
        let ep := entryProgForBody Captured.program 2
        WellFormedV2 ep q ∧
        (¬ DivergesV2 ep q) ∧
        ∃ evac : Bool,
          Spec.SatisfiesID3 hasWear sWear.bits.toNat hasSectors sSectors.bits.toNat evac ∧
          BehaviorV2 ep q (.returned ⟨.bool evac, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool evac, q.callerMem⟩)
      | _ => False := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [.bool, u8Ty, .bool, u32Ty] = true := hValid.2.1
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatchV2_cons hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatchV2_cons hm3
    have hr5 : r4 = [] := checkArgsMatchV2_nil hm4
    let ⟨hasWear, hv1⟩ := checkValV2_bool_inv hc1
    let ⟨bWear, hv2, _, hLtW⟩ := checkValV2_uint_inv hc2
    let ⟨hasSec, hv3⟩ := checkValV2_bool_inv hc3
    let ⟨bSec, hv4, _, hLtS⟩ := checkValV2_uint_inv hc4
    let sW : ScalarVal := ⟨.i8, false, bWear⟩
    let sS : ScalarVal := ⟨.i32, false, bSec⟩
    have hChkW : checkValV2 (.scalar sW) u8Ty = true := hv2 ▸ hc2
    have hChkS : checkValV2 (.scalar sS) u32Ty = true := hv4 ▸ hc4
    have hArgs : q.args = [.bool hasWear, .scalar sW, .bool hasSec, .scalar sS] := by
      rw [hr1, hr2, hr3, hr4, hr5, hv1, hv2, hv3, hv4]
    let ctx : BodyCtx := ⟨Captured.program, 2, Captured.body_2⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 2
    -- `body_2.locals` (15 locals; locals 9 and 14 are `never` without storage markers -> `.immediate none`):
    let secOutcome : Bool := if hasSec then decide (100 < bSec.toNat) else false
    -- Continuation helper from `bb4` stmt 0 (where `_5` is live, `_6` is `.immediate none`, `_7` is `d7` (`.dead` or `.immediate none`)):
    have hFromBb4 : ∀ (d7 : LocalSlot),
        deallocateLocal mem0 d7 = .ok mem0 →
        RunsV2 p (fun o => o = .returned ⟨.bool secOutcome, cm⟩)
          (stateV2 (frameV2 2 4 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
      intro d7 hFree7
      have s_4_0 : evalStepV2 p (stateV2 (frameV2 2 4 0
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 2 4 1
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_4_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 1)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl hFree7
      have s_4_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 2)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 3)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 4)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 4) (i := 5)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_6 : evalStepV2 p (stateV2 (frameV2 2 4 6
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 2 4 7
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by cases hasSec <;> rfl) rfl rfl)
      -- Helper from `bb8` (returns `false`):
      have hFromBb8 : ∀ (d12 : LocalSlot),
          deallocateLocal mem0 d12 = .ok mem0 →
          RunsV2 p (fun o => o = .returned ⟨.bool false, cm⟩)
            (stateV2 (frameV2 2 8 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) := by
        intro d12 hFree12
        have s_8_0 : evalStepV2 p (stateV2 (frameV2 2 8 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 8 1
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
        have s_8_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 8) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl hFree12
        have s_8_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 8) (i := 2)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_8_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 8) (i := 3)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_8_4 : evalStepV2 p (stateV2 (frameV2 2 8 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 8 5
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
        have s_8_term : evalStepV2 p (stateV2 (frameV2 2 8 5
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 9 0
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
          rw [evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 0
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .done (.returned ⟨.bool false, cm⟩) :=
          evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_8_0 (runsV2_step s_8_1 (runsV2_step s_8_2 (runsV2_step s_8_3
          (runsV2_step s_8_4 (runsV2_step s_8_term (runsV2_done s_9_ret rfl))))))
      apply cases_bool_ft hasSec
      · intro hHasS
        have hOut : secOutcome = false := by dsimp only [secOutcome]; rw [hHasS]; rfl
        rw [hOut]
        have s_4_term : evalStepV2 p (stateV2 (frameV2 2 4 7
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 8 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
          (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
          (hFromBb8 .dead rfl))))))))
      · intro hHasS
        have s_4_term : evalStepV2 p (stateV2 (frameV2 2 4 7
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 5 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_5_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 5) (i := 0)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_5_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 5) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_5_2 : evalStepV2 p (stateV2 (frameV2 2 5 2
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 5 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkS rfl rfl)
        let cmpSec := decide (100 < bSec.toNat)
        have hRvSec : evalRvalueV2 Captured.body_2.locals
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]
            mem0 .bool (.binaryOp .gt (.move ⟨13, []⟩) (.constant ⟨u32Ty, .scalar (BitVec.ofNat 128 100)⟩)) Captured.body_2.vtables =
          .ok (.bool cmpSec,
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none], mem0) :=
          evalRvalueV2_binOp_ok (fun h => by cases h) rfl (evalPrim_const_u32_100 _ _ _)
            (evalBinOp_gt_uint hLtS (by decide))
        have s_5_3 : evalStepV2 p (stateV2 (frameV2 2 5 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 5 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvSec
            (writePlaceDestV2_immediate_ok (by cases cmpSec <;> rfl) rfl rfl)
        cases hCS : cmpSec with
        | false =>
          have hOut : secOutcome = false := by dsimp only [secOutcome]; rw [hHasS]; exact hCS
          rw [hOut]
          have s_5_term : evalStepV2 p (stateV2 (frameV2 2 5 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 7 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) := by
            rw [hCS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 7) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_7_term : evalStepV2 p (stateV2 (frameV2 2 7 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 8 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          exact runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
            (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
            (runsV2_step s_5_0 (runsV2_step s_5_1 (runsV2_step s_5_2 (runsV2_step s_5_3
            (runsV2_step s_5_term (runsV2_step s_7_0 (runsV2_step s_7_term
            (hFromBb8 (.immediate none) rfl)))))))))))))))
        | true =>
          have hOut : secOutcome = true := by dsimp only [secOutcome]; rw [hHasS]; exact hCS
          rw [hOut]
          have s_5_term : evalStepV2 p (stateV2 (frameV2 2 5 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 6 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) := by
            rw [hCS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 6) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_1 : evalStepV2 p (stateV2 (frameV2 2 6 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 6 2
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
          have s_6_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 6) (i := 2)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 6) (i := 3)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 6) (i := 4)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_term : evalStepV2 p (stateV2 (frameV2 2 6 5
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .done (.returned ⟨.bool true, cm⟩) :=
            evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
          exact runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
            (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
            (runsV2_step s_5_0 (runsV2_step s_5_1 (runsV2_step s_5_2 (runsV2_step s_5_3
            (runsV2_step s_5_term (runsV2_step s_6_0 (runsV2_step s_6_1 (runsV2_step s_6_2
            (runsV2_step s_6_3 (runsV2_step s_6_4 (runsV2_step s_6_term
            (runsV2_done s_9_ret rfl)))))))))))))))))))
    -- Now step from `bb0` entry:
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 2 0 2
        [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
         .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
         .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
      .step (stateV2 (frameV2 2 0 3
        [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
         .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
         .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok (by cases hasWear <;> rfl) rfl rfl)
    let evac : Bool :=
      if hasWear && decide (90 < bWear.toNat) then true else secOutcome
    have hRuns : RunsV2 p (fun o => o = .returned ⟨.bool evac, cm⟩)
        (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.bool hasWear, .scalar sW, .bool hasSec, .scalar sS] 0 Captured.body_2.locals)) cm mem0) := by
      apply cases_bool_ft hasWear
      · intro hHasW
        have hEv : evac = secOutcome := by dsimp only [evac]; rw [hHasW]; rfl
        rw [hEv]
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 4 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
          (hFromBb4 .dead rfl))))
      · intro hHasW
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 1 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_1_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 : evalStepV2 p (stateV2 (frameV2 2 1 2
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 1 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkW rfl rfl)
        let cmpW := decide (90 < bWear.toNat)
        have hRvW : evalRvalueV2 Captured.body_2.locals
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]
            mem0 .bool (.binaryOp .gt (.move ⟨8, []⟩) (.constant ⟨u8Ty, .scalar (BitVec.ofNat 128 90)⟩)) Captured.body_2.vtables =
          .ok (.bool cmpW,
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none], mem0) :=
          evalRvalueV2_binOp_ok (fun h => by cases h) rfl (evalPrim_const_u8_90 _ _ _)
            (evalBinOp_gt_uint hLtW (by decide))
        have s_1_3 : evalStepV2 p (stateV2 (frameV2 2 1 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 2 1 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvW
            (writePlaceDestV2_immediate_ok (by cases cmpW <;> rfl) rfl rfl)
        cases hCW : cmpW with
        | false =>
          have hEv : evac = secOutcome := by dsimp only [evac, cmpW] at hCW ⊢; rw [hHasW, hCW]; rfl
          rw [hEv]
          have s_1_term : evalStepV2 p (stateV2 (frameV2 2 1 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 3 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [hCW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 3) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_term : evalStepV2 p (stateV2 (frameV2 2 3 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 4 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
            (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_3
            (runsV2_step s_1_term (runsV2_step s_3_0 (runsV2_step s_3_term
            (hFromBb4 (.immediate none) rfl)))))))))))
        | true =>
          have hEv : evac = true := by dsimp only [evac, cmpW] at hCW ⊢; rw [hHasW, hCW]; rfl
          rw [hEv]
          have s_1_term : evalStepV2 p (stateV2 (frameV2 2 1 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 2 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [hCW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 2) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_1 : evalStepV2 p (stateV2 (frameV2 2 2 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 2 2
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
          have s_2_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 2) (i := 2)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 2) (i := 3)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 2) (b := 2) (i := 4)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_term : evalStepV2 p (stateV2 (frameV2 2 2 5
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 2 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .done (.returned ⟨.bool true, cm⟩) :=
            evalStepV2_return_entry_any hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
          exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
            (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_3
            (runsV2_step s_1_term (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2
            (runsV2_step s_2_3 (runsV2_step s_2_4 (runsV2_step s_2_term
            (runsV2_done s_9_ret rfl)))))))))))))))
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, ?_⟩
    rw [hArgs]; dsimp only
    have hSat : Spec.SatisfiesID3 hasWear bWear.toNat hasSec bSec.toNat evac := by
      unfold Spec.SatisfiesID3
      dsimp only [evac, secOutcome]
      cases hasWear with
      | false =>
        cases hasSec with
        | false =>
          rw [ite_bool_false (Bool.false_and _), ite_bool_false rfl]
          exact ⟨fun h => (by cases h),
                 fun h => by cases h with | inl h1 => cases h1.1 | inr h2 => cases h2.1⟩
        | true =>
          rw [ite_bool_false (Bool.false_and _), ite_bool_true rfl]
          exact ⟨fun h => Or.inr ⟨rfl, of_decide_eq_true h⟩,
                 fun h => by cases h with | inl h1 => cases h1.1 | inr h2 => exact decide_eq_true h2.2⟩
      | true =>
        cases hDW : decide (90 < bWear.toNat) with
        | true =>
          rw [ite_bool_true (rfl : (true && true) = true)]
          exact ⟨fun _ => Or.inl ⟨rfl, of_decide_eq_true hDW⟩, fun _ => rfl⟩
        | false =>
          have hNotW : ¬ (90 < bWear.toNat) := of_decide_eq_false hDW
          cases hasSec with
          | false =>
            rw [ite_bool_false (rfl : (true && false) = false), ite_bool_false rfl]
            exact ⟨fun h => (by cases h),
                   fun h => by cases h with | inl h1 => exact False.elim (hNotW h1.2) | inr h2 => cases h2.1⟩
          | true =>
            rw [ite_bool_false (rfl : (true && false) = false), ite_bool_true rfl]
            exact ⟨fun h => Or.inr ⟨rfl, of_decide_eq_true h⟩,
                   fun h => by cases h with
                     | inl h1 => exact False.elim (hNotW h1.2)
                     | inr h2 => exact decide_eq_true h2.2⟩
    exact ⟨hWf, hTerm, evac, hSat, hBeh, hPost _ rfl⟩
  exact ⟨⟨rfl, rfl, fun q hV _ => (hCore q hV).1⟩,
         ⟨by decide, fun q hV => (hCore q hV).2⟩⟩

/-! ## 7. Top-Level Whole-Crate Verification (`Expected.claim` = `CrateTheoremV2`) -/

public theorem verify : Expected.claim := by
  have h0 := ffi_write_u64_proof
  have h1 := extent_checked_proof
  have h2 := auto_evacuate_id3_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, ⟨h0.2, h1.2, h2.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq
    have hIdBeq : stringBeq Captured.body_0.identity Spec.idFfiWrite = true := by decide
    refine ⟨rfl, rfl, fun q hV hS => ?_⟩
    have hSafeQ : Spec.FfiOutPtrSafetyPre q := by
      have hU := hS rfl
      dsimp only [Spec.specs, Spec.safety] at hU
      rw [hIdBeq, ite_prop_true rfl] at hU
      exact hU
    exact h0.1.2.2 q hV (fun _ => hSafeQ)
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq
      exact ⟨rfl, rfl, fun q hV _ => h1.1.2.2 q hV (fun _ => trivial)⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq
        exact ⟨rfl, rfl, fun q hV _ => h2.1.2.2 q hV (fun _ => trivial)⟩
      | succ _ => cases hFound

end Proof
