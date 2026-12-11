module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Init.Data.BitVec.Lemmas
import Spec
public import Expected
import Anneal.MirWp
import Anneal.MirWp.V2Memory.RefValidCore
import Anneal.MirWp.V2StepShield
import Anneal.MirWp.ProofErgonomics

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

private abbrev u8Ty : MirTy := .int .i8 false

private abbrev poolHealthEnumTy : EnumTy := {
  id := 3241064386,
  discrWidth := .isize,
  discrSigned := true,
  tagRepr := .scalar .i8 false,
  discriminants := [0, 1, 2, 3]
}

private noncomputable def mkU8 (n : Nat) : ScalarVal :=
  ⟨.i8, false, truncateBits .i8 (BitVec.ofNat 128 n)⟩

private theorem checkVal_of_u8 {sv : ScalarVal}
    (hw : sv.width = .i8) (hs : sv.signed = false) (hwf : sv.wf = true) :
    checkValV2 (.scalar sv) u8Ty = true := by
  cases sv with
  | mk w s bits =>
    dsimp only at hw hs
    subst hw; subst hs
    dsimp only [u8Ty, checkValV2, checkVal, Val.ty?, MirTy.beq, IntWidth.beq]
    rw [hwf]
    rfl

private theorem checkValV2_u8_inv {v : Val} (h : checkValV2 v u8Ty = true) :
    ∃ sv : ScalarVal,
      v = .scalar sv ∧
      sv.width = .i8 ∧
      sv.signed = false ∧
      sv.wf = true ∧
      truncateBits .i8 sv.bits = sv.bits := by
  cases v with
  | scalar sv =>
    cases sv with
    | mk w s bits =>
      dsimp only [u8Ty, checkValV2, checkVal, Val.ty?] at h
      cases hwf : ScalarVal.wf ⟨w, s, bits⟩ with
      | false => rw [hwf] at h; cases h
      | true =>
        rw [hwf] at h
        cases w with
        | i16 | i32 | i64 | i128 | isize => cases s <;> cases h
        | i8 =>
          cases s with
          | true => cases h
          | false =>
            exact ⟨⟨.i8, false, bits⟩, rfl, rfl, rfl, hwf, eq_of_beq hwf⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | bool _ | char _ | ordering _ | unit | enumVal _ _ | ptr _ | slicePtr _ _
  | tuple _ | array _ | bytes _ | rangeTo _ | rangeFrom _ | range _ _
  | vec _ _ _ | adtVal _ _ | dynPtr _ _ | dynMeta _ =>
    cases h

private theorem checkValV2_ref_thresh_inv {v : Val}
    (h : checkValV2 v (.ref .shared Captured.ty_0) = true) :
    ∃ pv : PtrVal, v = .ptr pv ∧ pv.width = .isize := by
  cases v with
  | ptr pv =>
    dsimp only [checkValV2] at h
    cases hw : pv.width with
    | i8 | i16 | i32 | i64 | i128 => rw [hw] at h; cases h
    | isize => exact ⟨pv, rfl, hw⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | bool _ | scalar _ | char _ | ordering _ | unit | enumVal _ _ | slicePtr _ _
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

private theorem decodeScalar_u8 {sv : ScalarVal}
    (hw : sv.width = .i8) (hs : sv.signed = false)
    (hTrunc : truncateBits .i8 sv.bits = sv.bits) :
    decodeScalar sv = Int.ofNat sv.bits.toNat := by
  cases sv with
  | mk w s bits =>
    dsimp only at hw hs hTrunc
    subst hw; subst hs
    unfold decodeScalar
    dsimp only
    rw [ite_bool_false rfl, hTrunc]

private theorem ge_u8_eq (a b : ScalarVal)
    (hwa : a.width = .i8) (hsa : a.signed = false) (hta : truncateBits .i8 a.bits = a.bits)
    (hwb : b.width = .i8) (hsb : b.signed = false) (htb : truncateBits .i8 b.bits = b.bits) :
    evalBinOp .ge (.scalar a) (.scalar b) =
      .ok (.bool (decide (b.bits.toNat ≤ a.bits.toNat))) := by
  unfold evalBinOp
  dsimp only
  rw [hwa, hsa, hwb, hsb]
  rw [decodeScalar_u8 hwa hsa hta, decodeScalar_u8 hwb hsb htb]
  have hDecEq : decide (Int.ofNat a.bits.toNat ≥ Int.ofNat b.bits.toNat) =
      decide (b.bits.toNat ≤ a.bits.toNat) := by
    cases Decidable.em (b.bits.toNat ≤ a.bits.toNat) with
    | inl hLe =>
      have hGeI : Int.ofNat a.bits.toNat ≥ Int.ofNat b.bits.toNat := Int.ofNat_le.mpr hLe
      rw [decide_eq_true hGeI, decide_eq_true hLe]
    | inr hNotLe =>
      have hNotGeI : ¬ (Int.ofNat a.bits.toNat ≥ Int.ofNat b.bits.toNat) := fun hI =>
        hNotLe (Int.ofNat_le.mp hI)
      rw [decide_eq_false hNotGeI, decide_eq_false hNotLe]
  rw [hDecEq]
  rfl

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

/-- Verify `CapacityThresholds::nvme()` (`body_0`). -/
private theorem nvme_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_0 q →
      WellFormedV2 (entryProgForBody Captured.program 0) q) ∧
    Spec.constructorContract Captured.program 0 Captured.body_0 Spec.nvmeIdentity 75 85 97 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_0 q →
      WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 0) q) ∧
      ∃ vWarn vCrit vFull : Val,
        Spec.IsU8Val vWarn 75 ∧
        Spec.IsU8Val vCrit 85 ∧
        Spec.IsU8Val vFull 97 ∧
        BehaviorV2 (entryProgForBody Captured.program 0) q
          (.returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩) ∧
        SatisfiesPostV2 (entryProgForBody Captured.program 0) q
          (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hArgs : q.args = [] := checkArgsMatchV2_nil hValid.2.1
    let ctx : BodyCtx := ⟨Captured.program, 0, Captured.body_0⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 0
    let s75 := mkU8 75
    let s85 := mkU8 85
    let s97 := mkU8 97
    let retVal : Val := .tuple [.scalar s75, .scalar s85, .scalar s97]
    have hChkRet : checkValV2 retVal Captured.ty_0 = true := by decide
    have s_0_0 : evalStepV2 p (stateV2 (frameV2 0 0 0 [.immediate none]) cm mem) =
        .step (stateV2 (frameV2 0 0 1 [.immediate (some retVal)]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkRet rfl rfl)
    have s_0_ret : evalStepV2 p (stateV2 (frameV2 0 0 1 [.immediate (some retVal)]) cm mem) =
        .done (.returned ⟨retVal, cm⟩) :=
      evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
    have hRuns : RunsV2 p (fun o => o = .returned ⟨retVal, cm⟩)
        (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0 [] 0 Captured.body_0.locals)) cm mem) :=
      runsV2_step s_0_0 (runsV2_done s_0_ret rfl)
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, .scalar s75, .scalar s85, .scalar s97, ?_, ?_, ?_, hBeh, hPost _ rfl⟩
    · exact ⟨s75, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s85, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s97, rfl, rfl, rfl, by decide, by decide⟩
  exact ⟨fun q hV => (hRun q hV).1, rfl, hRun⟩

/-- Verify `CapacityThresholds::hdd()` (`body_1`). -/
private theorem hdd_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_1 q →
      WellFormedV2 (entryProgForBody Captured.program 1) q) ∧
    Spec.constructorContract Captured.program 1 Captured.body_1 Spec.hddIdentity 85 92 99 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_1 q →
      WellFormedV2 (entryProgForBody Captured.program 1) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 1) q) ∧
      ∃ vWarn vCrit vFull : Val,
        Spec.IsU8Val vWarn 85 ∧
        Spec.IsU8Val vCrit 92 ∧
        Spec.IsU8Val vFull 99 ∧
        BehaviorV2 (entryProgForBody Captured.program 1) q
          (.returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩) ∧
        SatisfiesPostV2 (entryProgForBody Captured.program 1) q
          (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hArgs : q.args = [] := checkArgsMatchV2_nil hValid.2.1
    let ctx : BodyCtx := ⟨Captured.program, 1, Captured.body_1⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 1
    let s85 := mkU8 85
    let s92 := mkU8 92
    let s99 := mkU8 99
    let retVal : Val := .tuple [.scalar s85, .scalar s92, .scalar s99]
    have hChkRet : checkValV2 retVal Captured.ty_0 = true := by decide
    have s_0_0 : evalStepV2 p (stateV2 (frameV2 1 0 0 [.immediate none]) cm mem) =
        .step (stateV2 (frameV2 1 0 1 [.immediate (some retVal)]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkRet rfl rfl)
    have s_0_ret : evalStepV2 p (stateV2 (frameV2 1 0 1 [.immediate (some retVal)]) cm mem) =
        .done (.returned ⟨retVal, cm⟩) :=
      evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
    have hRuns : RunsV2 p (fun o => o = .returned ⟨retVal, cm⟩)
        (stateV2 (frameV2 1 0 0 (initLocalsLoop Captured.body_1 [] 0 Captured.body_1.locals)) cm mem) :=
      runsV2_step s_0_0 (runsV2_done s_0_ret rfl)
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, .scalar s85, .scalar s92, .scalar s99, ?_, ?_, ?_, hBeh, hPost _ rfl⟩
    · exact ⟨s85, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s92, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s99, rfl, rfl, rfl, by decide, by decide⟩
  exact ⟨fun q hV => (hRun q hV).1, rfl, hRun⟩

private theorem list_drop_three_of_le {α : Type} :
    ∀ (off : Nat) (xs : List α),
      off + 3 ≤ xs.length →
      ∃ b0 b1 b2 rest, xs.drop off = b0 :: b1 :: b2 :: rest
  | 0, b0 :: b1 :: b2 :: rest, _ => ⟨b0, b1, b2, rest, rfl⟩
  | 0, [], h => False.elim (by cases h)
  | 0, [_], h => False.elim (by cases Nat.le_of_succ_le_succ h)
  | 0, [_, _], h => False.elim (by cases Nat.le_of_succ_le_succ (Nat.le_of_succ_le_succ h))
  | off + 1, [], h => False.elim (by rw [Nat.succ_add] at h; cases h)
  | off + 1, _ :: xs, h => by
    dsimp only [List.drop]
    have h' : off + 3 ≤ xs.length := by
      rw [Nat.succ_add] at h
      exact Nat.le_of_succ_le_succ h
    exact list_drop_three_of_le off xs h'

private theorem decodeValV2_u8_uninit :
    decodeValV2 profileV2TargetEndian u8Ty [.uninit] = .ok none := by
  unfold decodeValV2
  rfl

private theorem decodeValV2_u8_init (byte : UInt8) (optProv : Option AllocId) :
    decodeValV2 profileV2TargetEndian u8Ty [.init byte optProv] =
      .ok (some (.scalar (mkU8 byte.toNat))) := by
  unfold decodeValV2
  dsimp only [u8Ty, decodeVal, layoutOfTy, initBytes?, evalConstLit]
  have hByteLt : decodeUInt profileV2TargetEndian [byte] < Nat.pow 2 8 := by
    change byte.toNat + 0 < 256
    rw [Nat.add_zero]
    exact byte.toBitVec.isLt
  have hTrunc : truncateBits .i8 (BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte])) =
      BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte]) :=
    truncateBits_ofNat_of_lt .i8 hByteLt
  have hNeqFalse : (truncateBits .i8 (BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte])) !=
      BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte])) = false := by
    rw [hTrunc]
    exact bne_self_eq_false _
  change (match
    if (truncateBits .i8 (BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte])) !=
        BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte])) = true then
      Except.error FaultKind.unsupported
    else
      Except.ok (Val.scalar ⟨.i8, false,
        truncateBits .i8 (BitVec.ofNat 128 (decodeUInt profileV2TargetEndian [byte]))⟩) with
    | .ok v => Except.ok (some v)
    | .error k => Except.error k) = _
  rw [hNeqFalse, ite_bool_false rfl]
  dsimp only [mkU8]
  have hDecEq : decodeUInt profileV2TargetEndian [byte] = byte.toNat := Nat.add_zero byte.toNat
  rw [hDecEq]

private theorem decodeValV2_thresh_triple (b0 b1 b2 : AllocByte) :
    decodeValV2 profileV2TargetEndian Captured.ty_0 [b0, b1, b2] =
      match b0, b1, b2 with
      | .init x0 _, .init x1 _, .init x2 _ =>
        .ok (some (.tuple [.scalar (mkU8 x0.toNat), .scalar (mkU8 x1.toNat), .scalar (mkU8 x2.toNat)]))
      | _, _, _ => .ok none := by
  have hLay0 : layoutOfTyV2 Captured.ty_0 = some ⟨3, 0⟩ := rfl
  have hLU8 : layoutOfTyV2 u8Ty = some ⟨1, 0⟩ := rfl
  have hLen3 : (!([b0, b1, b2] : List AllocByte).length.beq 3) = false := rfl
  unfold decodeValV2
  rw [hLay0]
  dsimp only
  rw [hLen3, ite_bool_false rfl]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  cases b0 with
  | uninit =>
    rw [decodeValV2_u8_uninit]
    cases b1 with
    | uninit =>
      rw [decodeValV2_u8_uninit]
      cases b2 with
      | uninit => rw [decodeValV2_u8_uninit]
      | init x2 p2 => rw [decodeValV2_u8_init]
    | init x1 p1 =>
      rw [decodeValV2_u8_init]
      cases b2 with
      | uninit => rw [decodeValV2_u8_uninit]
      | init x2 p2 => rw [decodeValV2_u8_init]
  | init x0 p0 =>
    rw [decodeValV2_u8_init]
    cases b1 with
    | uninit =>
      rw [decodeValV2_u8_uninit]
      cases b2 with
      | uninit => rw [decodeValV2_u8_uninit]
      | init x2 p2 => rw [decodeValV2_u8_init]
    | init x1 p1 =>
      rw [decodeValV2_u8_init]
      cases b2 with
      | uninit => rw [decodeValV2_u8_uninit]
      | init x2 p2 => rw [decodeValV2_u8_init]

/-- Extract the three `u8` field scalars and field-read equalities from
    `refValidInMem mem .shared Captured.ty_0 (.ptr pv) = .ok ()`. -/
private theorem refValid_thresh_fields {cm : CallerMemory} {pv : PtrVal}
    (hCM : validCallerMemory cm = true)
    (hRef : refValidInMem (entryMemoryWithCaller cm) .shared Captured.ty_0 (.ptr pv) = .ok ()) :
    ∃ (aid : AllocId) (a : Allocation) (sW sC sF : ScalarVal),
      pv.allocId = some aid ∧
      findAllocation aid (entryMemoryWithCaller cm).allocations = some a ∧
      a.live = true ∧
      isInBounds a pv.offsetBytes.toNat 3 = true ∧
      isAligned a pv.offsetBytes.toNat 0 = true ∧
      Nat.blt (pv.offsetBytes.toNat + 0) (Nat.pow 2 64) = true ∧
      Nat.blt (pv.offsetBytes.toNat + 1) (Nat.pow 2 64) = true ∧
      Nat.blt (pv.offsetBytes.toNat + 2) (Nat.pow 2 64) = true ∧
      sW.width = .i8 ∧ sW.signed = false ∧ sW.wf = true ∧ truncateBits .i8 sW.bits = sW.bits ∧
      sC.width = .i8 ∧ sC.signed = false ∧ sC.wf = true ∧ truncateBits .i8 sC.bits = sC.bits ∧
      sF.width = .i8 ∧ sF.signed = false ∧ sF.wf = true ∧ truncateBits .i8 sF.bits = sF.bits ∧
      loadIndirectV2 (entryMemoryWithCaller cm) Captured.ty_0 ⟨aid, pv.offsetBytes.toNat⟩ =
        .ok (some (.tuple [.scalar sW, .scalar sC, .scalar sF])) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 0⟩ =
        .ok (some (.scalar sW)) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 1⟩ =
        .ok (some (.scalar sC)) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 2⟩ =
        .ok (some (.scalar sF)) := by
  let mem := entryMemoryWithCaller cm
  rw [V2Memory.Internal.refValidInMem_ptr_eq mem .shared Captured.ty_0 pv rfl rfl] at hRef
  unfold V2Memory.Internal.refPtrBody at hRef
  have hSup : (!isSupportedV2PointeeTy Captured.ty_0 && !isOwnedDataTyV2 Captured.ty_0) = false := rfl
  have hLay0 : layoutOfTyV2 Captured.ty_0 = some ⟨3, 0⟩ := rfl
  have hLU8 : layoutOfTyV2 u8Ty = some ⟨1, 0⟩ := rfl
  rw [hSup, ite_bool_false rfl, hLay0] at hRef
  dsimp only at hRef
  cases hAid : pv.allocId with
  | none =>
    rw [hAid] at hRef
    dsimp only at hRef
    cases hZ : Nat.beq pv.offsetBytes.toNat 0 <;> (rw [hZ] at hRef; cases hRef)
  | some aid =>
    rw [hAid] at hRef
    dsimp only at hRef
    cases hFind : findAllocation aid mem.allocations with
    | none => rw [hFind] at hRef; cases hRef
    | some a =>
      rw [hFind] at hRef
      dsimp only at hRef
      cases hLive : a.live with
      | false => rw [hLive] at hRef; cases hRef
      | true =>
        rw [hLive] at hRef
        cases hBnd : isInBounds a pv.offsetBytes.toNat 3 with
        | false => rw [hBnd] at hRef; cases hRef
        | true =>
          rw [hBnd] at hRef
          have hAln : isAligned a pv.offsetBytes.toNat 0 = true :=
            isAligned_zero a pv.offsetBytes.toNat
          rw [hAln] at hRef
          dsimp only [Mutability.beq] at hRef
          have hBytesLt64 : a.bytes.length < Nat.pow 2 64 :=
            entryMemoryWithCaller_bytes_lt cm hCM hFind
          have hOff3Le : pv.offsetBytes.toNat + 3 ≤ a.bytes.length :=
            Nat.le_of_ble_eq_true hBnd
          let ⟨b0, b1, b2, rest, hDrop⟩ := list_drop_three_of_le pv.offsetBytes.toNat a.bytes hOff3Le
          rw [hDrop] at hRef
          dsimp only [List.take] at hRef
          rw [decodeValV2_thresh_triple b0 b1 b2] at hRef
          cases b0 with
          | uninit => cases hRef
          | init x0 p0 =>
            cases b1 with
            | uninit => cases hRef
            | init x1 p1 =>
              cases b2 with
              | uninit => cases hRef
              | init x2 p2 =>
                let sW := mkU8 x0.toNat
                let sC := mkU8 x1.toNat
                let sF := mkU8 x2.toNat
                have hBlt0 : Nat.blt (pv.offsetBytes.toNat + 0) (Nat.pow 2 64) = true :=
                  blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff3Le) hBytesLt64)
                have hBlt1 : Nat.blt (pv.offsetBytes.toNat + 1) (Nat.pow 2 64) = true :=
                  blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff3Le) hBytesLt64)
                have hBlt2 : Nat.blt (pv.offsetBytes.toNat + 2) (Nat.pow 2 64) = true :=
                  blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff3Le) hBytesLt64)
                have hBnd0 : isInBounds a (pv.offsetBytes.toNat + 0) 1 = true :=
                  Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff3Le)
                have hBnd1 : isInBounds a (pv.offsetBytes.toNat + 1) 1 = true :=
                  Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff3Le)
                have hBnd2 : isInBounds a (pv.offsetBytes.toNat + 2) 1 = true :=
                  Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff3Le)
                have hDrop1 : a.bytes.drop (pv.offsetBytes.toNat + 1) = .init x1 p1 :: .init x2 p2 :: rest := by
                  rw [← V2Memory.Internal.list_drop_drop, hDrop]
                  rfl
                have hDrop2 : a.bytes.drop (pv.offsetBytes.toNat + 2) = .init x2 p2 :: rest := by
                  rw [← V2Memory.Internal.list_drop_drop, hDrop]
                  rfl
                have hLdAll : loadIndirectV2 mem Captured.ty_0 ⟨aid, pv.offsetBytes.toNat⟩ =
                    .ok (some (.tuple [.scalar sW, .scalar sC, .scalar sF])) := by
                  unfold loadIndirectV2
                  rw [hLay0]
                  dsimp only
                  rw [readBytes_ok_of_alloc hFind hLive hBnd hAln, hDrop]
                  dsimp only [List.take]
                  exact decodeValV2_thresh_triple (.init x0 p0) (.init x1 p1) (.init x2 p2)
                have hLd0 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 0⟩ =
                    .ok (some (.scalar sW)) := by
                  unfold loadIndirectV2
                  rw [hLU8]
                  dsimp only
                  rw [readBytes_ok_of_alloc hFind hLive hBnd0 (isAligned_zero a _), Nat.add_zero, hDrop]
                  dsimp only [List.take]
                  exact decodeValV2_u8_init x0 p0
                have hLd1 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 1⟩ =
                    .ok (some (.scalar sC)) := by
                  unfold loadIndirectV2
                  rw [hLU8]
                  dsimp only
                  rw [readBytes_ok_of_alloc hFind hLive hBnd1 (isAligned_zero a _), hDrop1]
                  dsimp only [List.take]
                  exact decodeValV2_u8_init x1 p1
                have hLd2 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 2⟩ =
                    .ok (some (.scalar sF)) := by
                  unfold loadIndirectV2
                  rw [hLU8]
                  dsimp only
                  rw [readBytes_ok_of_alloc hFind hLive hBnd2 (isAligned_zero a _), hDrop2]
                  dsimp only [List.take]
                  exact decodeValV2_u8_init x2 p2
                exact ⟨aid, a, sW, sC, sF,
                  (by first | rfl | exact hAid),
                  (by first | rfl | exact hFind),
                  (by first | rfl | exact hLive),
                  (by first | rfl | exact hBnd),
                  hAln,
                  hBlt0, hBlt1, hBlt2,
                  rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                  rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                  rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                  hLdAll, hLd0, hLd1, hLd2⟩

/-- Helper evaluating `Rvalue.use (.copy ⟨1, [.deref, .field k u8Ty]⟩)` on `Captured.body_2`. -/
private theorem evalRvalueV2_deref_thresh_field {locals : List LocalSlot}
    {mem : MemoryState} {pv : PtrVal} {aid : AllocId} {a : Allocation}
    {k : Nat} {sk : ScalarVal}
    (hSlot1 : Trusted.MirSemantics.getElem? locals 1 = some (.immediate (some (.ptr pv))))
    (hProj : projectMemoryLayoutV2 Captured.ty_0 [.field k u8Ty] = .ok (u8Ty, k))
    (hAid : pv.allocId = some aid)
    (hFind : findAllocation aid mem.allocations = some a)
    (hLive : a.live = true)
    (hBnd : isInBounds a pv.offsetBytes.toNat 3 = true)
    (hAln : isAligned a pv.offsetBytes.toNat 0 = true)
    (hBlt : Nat.blt (pv.offsetBytes.toNat + k) (Nat.pow 2 64) = true)
    (hLd : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + k⟩ = .ok (some (.scalar sk))) :
    evalRvalueV2 Captured.body_2.locals locals mem u8Ty
      (.use (.copy ⟨1, [.deref, .field k u8Ty]⟩)) [] = .ok (.scalar sk, locals, mem) := by
  unfold evalRvalueV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  have hB1 : Trusted.MirSemantics.getElem? Captured.body_2.locals 1 = some (.ref .shared Captured.ty_0) := rfl
  rw [hB1, hSlot1]
  dsimp only [List.isEmpty, resolveIndexProjsV2, consResolvedProjV2, readDerefProjectedV2]
  have hUns : isUnsizedTy Captured.ty_0 = false := rfl
  have hLay : layoutOfTyV2 Captured.ty_0 = some ⟨3, 0⟩ := rfl
  rw [hUns, ite_bool_false rfl, hLay]
  dsimp only
  rw [hProj]
  dsimp only [layoutOfTyV2, layoutOfTy]
  rw [hAid]
  dsimp only
  rw [hFind]
  dsimp only
  rw [hAln, hLive, hBnd, hBlt]
  rw [hLd]
  rfl

/-- Pure domain theorem (`DomainProof`) bridging the 4-branch threshold comparison
    to the declarative bidirectional `Spec.SatisfiesIC5` specification under
    ordered thresholds `warn ≤ crit ∧ crit ≤ full`. -/
private theorem tier_satisfies_IC5 (warn crit full used : Nat)
    (hWC : warn ≤ crit) (hCF : crit ≤ full) :
    let v :=
      if full ≤ used then 3
      else if crit ≤ used then 2
      else if warn ≤ used then 1
      else 0
    Spec.SatisfiesIC5 warn crit full used v := by
  dsimp only
  have hWF : warn ≤ full := Nat.le_trans hWC hCF
  cases Decidable.em (full ≤ used) with
  | inl hFU =>
    rw [ite_prop_true hFU]
    have hNotLtC : ¬ (used < crit) := Nat.not_lt_of_ge (Nat.le_trans hCF hFU)
    have hNotLtF : ¬ (used < full) := Nat.not_lt_of_ge hFU
    have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge (Nat.le_trans hWF hFU)
    refine ⟨by decide, ?_, ?_, ?_, ?_, ?_⟩
    · constructor
      · intro h; cases h with | inl h0 => cases h0 | inr h1 => cases h1
      · intro h; exact absurd h hNotLtC
    · exact ⟨fun _ => hFU, fun _ => rfl⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtF⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtC⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
  | inr hNotFU =>
    rw [ite_prop_false hNotFU]
    have hLtF : used < full := Nat.lt_of_not_le hNotFU
    cases Decidable.em (crit ≤ used) with
    | inl hCU =>
      rw [ite_prop_true hCU]
      have hNotLtC : ¬ (used < crit) := Nat.not_lt_of_ge hCU
      have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge (Nat.le_trans hWC hCU)
      refine ⟨by decide, ?_, ?_, ?_, ?_, ?_⟩
      · constructor
        · intro h; cases h with | inl h0 => cases h0 | inr h1 => cases h1
        · intro h; exact absurd h hNotLtC
      · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
      · exact ⟨fun _ => ⟨hCU, hLtF⟩, fun _ => rfl⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtC⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
    | inr hNotCU =>
      rw [ite_prop_false hNotCU]
      have hLtC : used < crit := Nat.lt_of_not_le hNotCU
      cases Decidable.em (warn ≤ used) with
      | inl hWU =>
        rw [ite_prop_true hWU]
        have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge hWU
        refine ⟨by decide, ?_, ?_, ?_, ?_, ?_⟩
        · exact ⟨fun _ => hLtC, fun _ => Or.inr rfl⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotCU⟩
        · exact ⟨fun _ => ⟨hWU, hLtC⟩, fun _ => rfl⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
      | inr hNotWU =>
        rw [ite_prop_false hNotWU]
        have hLtW : used < warn := Nat.lt_of_not_le hNotWU
        refine ⟨by decide, ?_, ?_, ?_, ?_, ?_⟩
        · exact ⟨fun _ => hLtC, fun _ => Or.inl rfl⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotCU⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotWU⟩
        · exact ⟨fun _ => hLtW, fun _ => rfl⟩

/-- Verify `CapacityThresholds::health(&self, used_pct: u8) -> PoolHealth` (`body_2`). -/
private theorem health_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_2 q →
      WellFormedV2 (entryProgForBody Captured.program 2) q) ∧
    Spec.healthContract Captured.program 2 Captured.body_2 Captured.ty_0 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_2 q →
      WellFormedV2 (entryProgForBody Captured.program 2) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 2) q) ∧
      ∀ (pv : PtrVal) (aid : AllocId) (sWarn sCrit sFull sUsed : ScalarVal),
        q.args = [.ptr pv, .scalar sUsed] →
        pv.allocId = some aid →
        loadIndirectV2 (entryMemoryWithCaller q.callerMem) Captured.ty_0
          ⟨aid, pv.offsetBytes.toNat⟩ =
          .ok (some (.tuple [.scalar sWarn, .scalar sCrit, .scalar sFull])) →
        sWarn.bits.toNat ≤ sCrit.bits.toNat →
        sCrit.bits.toNat ≤ sFull.bits.toNat →
        ∃ variantIdx : Nat,
          Spec.SatisfiesIC5
            sWarn.bits.toNat sCrit.bits.toNat sFull.bits.toNat
            sUsed.bits.toNat variantIdx ∧
          BehaviorV2 (entryProgForBody Captured.program 2) q
            (.returned ⟨.enumVal poolHealthEnumTy variantIdx, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody Captured.program 2) q
            (fun out => out = .returned ⟨.enumVal poolHealthEnumTy variantIdx, q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [.ref .shared Captured.ty_0, u8Ty] = true := hValid.2.1
    let ⟨vRef, r1, hr0, hcRef, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨vUsed, r2, hr1, hcUsed, hm2⟩ := checkArgsMatchV2_cons hm1
    have hr2 : r2 = [] := checkArgsMatchV2_nil hm2
    let ⟨pv0, hvRef, _⟩ := checkValV2_ref_thresh_inv hcRef
    let ⟨sU, hvUsed, hwU, hsU, hwfU, htU⟩ := checkValV2_u8_inv hcUsed
    have hArgs : q.args = [.ptr pv0, .scalar sU] := by rw [hr0, hr1, hr2, hvRef, hvUsed]
    have hRefs := hValid.2.2.1
    rw [hArgs] at hRefs
    dsimp only [Captured.body_2, List.drop, List.take, refsValidInMemList,
      refsValidInMem, refsValidInMemWithVTables, refValidInMemWithVTables] at hRefs
    have hRefOk : refValidInMem (entryMemoryWithCaller q.callerMem) .shared Captured.ty_0 (.ptr pv0) = .ok () := by
      cases hR : refValidInMem (entryMemoryWithCaller q.callerMem) .shared Captured.ty_0 (.ptr pv0) with
      | error _ => rw [hR] at hRefs; cases hRefs
      | ok u => cases u; rfl
    let ⟨aid0, a0, sW, sC, sF, hAid0, hFind0, hLive0, hBnd0, hAln0,
      hBlt0, hBlt1, hBlt2,
      hwW, hsW, hwfW, htW, hwC, hsC, hwfC, htC, hwF, hsF, hwfF, htF,
      hLdAll0, hLd0, hLd1, hLd2⟩ := refValid_thresh_fields hCM hRefOk
    let ctx : BodyCtx := ⟨Captured.program, 2, Captured.body_2⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 2
    have hChkU : checkValV2 (.scalar sU) u8Ty = true := checkVal_of_u8 hwU hsU hwfU
    have hChkW : checkValV2 (.scalar sW) u8Ty = true := checkVal_of_u8 hwW hsW hwfW
    have hChkC : checkValV2 (.scalar sC) u8Ty = true := checkVal_of_u8 hwC hsC hwfC
    have hChkF : checkValV2 (.scalar sF) u8Ty = true := checkVal_of_u8 hwF hsF hwfF
    let bFull := decide (sF.bits.toNat ≤ sU.bits.toNat)
    let bCrit := decide (sC.bits.toNat ≤ sU.bits.toNat)
    let bWarn := decide (sW.bits.toNat ≤ sU.bits.toNat)
    let chosenIdx : Nat :=
      if sF.bits.toNat ≤ sU.bits.toNat then 3
      else if sC.bits.toNat ≤ sU.bits.toNat then 2
      else if sW.bits.toNat ≤ sU.bits.toNat then 1
      else 0
    -- bb0 (statements 0..5)
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 2 0 2
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 2 0 3
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkU rfl rfl)
    have s_0_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 0) (i := 3)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_4 : evalStepV2 p (stateV2 (frameV2 2 0 4
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 2 0 5
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sF)), .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl
        (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt2 hLd2)
        (writePlaceDestV2_immediate_ok hChkF rfl rfl)
    have s_0_5 : evalStepV2 p (stateV2 (frameV2 2 0 5
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sF)), .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 2 0 6
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl
        (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sF hwU hsU htU hwF hsF htF))
        (writePlaceDestV2_immediate_ok rfl rfl rfl)
    -- Branch on `sF <= sU`
    have hRuns : RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy chosenIdx, cm⟩)
        (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [.ptr pv0, .scalar sU] 0 Captured.body_2.locals)) cm mem) := by
      unfold chosenIdx
      cases Decidable.em (sF.bits.toNat ≤ sU.bits.toNat) with
      | inl hFU =>
        rw [ite_prop_true hFU]
        have hbF : bFull = true := decide_eq_true hFU
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 1 0
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
          rw [hbF, evalStepV2_term rfl rfl rfl rfl]
          rfl
        have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 : evalStepV2 p (stateV2 (frameV2 2 1 2
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 1 3
            [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_1_term : evalStepV2 p (stateV2 (frameV2 2 1 3
            [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 9 0
            [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
          rw [evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_9_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 9) (i := 0)
          (l := [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 1
            [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .done (.returned ⟨.enumVal poolHealthEnumTy 3, cm⟩) :=
          evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
          (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_term
          (runsV2_step s_9_0 (runsV2_done s_9_ret rfl))))))))))))
      | inr hNotFU =>
        rw [ite_prop_false hNotFU]
        have hbF : bFull = false := decide_eq_false hNotFU
        have s_0_term : evalStepV2 p (stateV2 (frameV2 2 0 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 2 0
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
          rw [hbF, evalStepV2_term rfl rfl rfl rfl]
          rfl
        have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 2) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 2) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 2) (i := 2)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 2) (i := 3)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_4 : evalStepV2 p (stateV2 (frameV2 2 2 4
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 2 5
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl
            (writePlaceDestV2_immediate_ok hChkU rfl rfl)
        have s_2_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 2) (i := 5)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_6 : evalStepV2 p (stateV2 (frameV2 2 2 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate none, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 2 7
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sC)), .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl
            (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt1 hLd1)
            (writePlaceDestV2_immediate_ok hChkC rfl rfl)
        have s_2_7 : evalStepV2 p (stateV2 (frameV2 2 2 7
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sC)), .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 2 2 8
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl
            (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sC hwU hsU htU hwC hsC htC))
            (writePlaceDestV2_immediate_ok rfl rfl rfl)
        cases Decidable.em (sC.bits.toNat ≤ sU.bits.toNat) with
        | inl hCU =>
          rw [ite_prop_true hCU]
          have hbC : bCrit = true := decide_eq_true hCU
          have s_2_term : evalStepV2 p (stateV2 (frameV2 2 2 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 3 0
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) := by
            rw [hbC, evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 3) (i := 0)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 3) (i := 1)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_2 : evalStepV2 p (stateV2 (frameV2 2 3 2
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 3 3
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl
              (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
          have s_3_term : evalStepV2 p (stateV2 (frameV2 2 3 3
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 8 0
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_8_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 8) (i := 0)
            (l := [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_8_term : evalStepV2 p (stateV2 (frameV2 2 8 1
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 9 0
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
            rw [evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_9_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 9) (i := 0)
            (l := [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 1
              [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .done (.returned ⟨.enumVal poolHealthEnumTy 2, cm⟩) :=
            evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
          exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
            (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
            (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
            (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
            (runsV2_step s_2_term
            (runsV2_step s_3_0 (runsV2_step s_3_1 (runsV2_step s_3_2 (runsV2_step s_3_term
            (runsV2_step s_8_0 (runsV2_step s_8_term
            (runsV2_step s_9_0 (runsV2_done s_9_ret rfl)))))))))))))))))))))))
        | inr hNotCU =>
          rw [ite_prop_false hNotCU]
          have hbC : bCrit = false := decide_eq_false hNotCU
          have s_2_term : evalStepV2 p (stateV2 (frameV2 2 2 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 4 0
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) := by
            rw [hbC, evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 4) (i := 0)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 4) (i := 1)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 4) (i := 2)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 4) (i := 3)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_4 : evalStepV2 p (stateV2 (frameV2 2 4 4
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead]) cm mem) =
            .step (stateV2 (frameV2 2 4 5
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl
              (writePlaceDestV2_immediate_ok hChkU rfl rfl)
          have s_4_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 2) (b := 4) (i := 5)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_6 : evalStepV2 p (stateV2 (frameV2 2 4 6
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate none]) cm mem) =
            .step (stateV2 (frameV2 2 4 7
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sW))]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl
              (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt0 hLd0)
              (writePlaceDestV2_immediate_ok hChkW rfl rfl)
          have s_4_7 : evalStepV2 p (stateV2 (frameV2 2 4 7
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sW))]) cm mem) =
            .step (stateV2 (frameV2 2 4 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl
              (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sW hwU hsU htU hwW hsW htW))
              (writePlaceDestV2_immediate_ok rfl rfl rfl)
          cases Decidable.em (sW.bits.toNat ≤ sU.bits.toNat) with
          | inl hWU =>
            rw [ite_prop_true hWU]
            have hbW : bWarn = true := decide_eq_true hWU
            have s_4_term : evalStepV2 p (stateV2 (frameV2 2 4 8
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) =
              .step (stateV2 (frameV2 2 5 0
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none]) cm mem) := by
              rw [hbW, evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_5_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 5) (i := 0)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none])
              rfl rfl rfl rfl rfl rfl rfl
            have s_5_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 5) (i := 1)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_5_2 : evalStepV2 p (stateV2 (frameV2 2 5 2
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 5 3
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl rfl
                (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
            have s_5_term : evalStepV2 p (stateV2 (frameV2 2 5 3
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 7 0
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 7) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_7_term : evalStepV2 p (stateV2 (frameV2 2 7 1
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 8 0
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_8_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 8) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_8_term : evalStepV2 p (stateV2 (frameV2 2 8 1
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 9 0
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_9_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 9) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 1
                [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .done (.returned ⟨.enumVal poolHealthEnumTy 1, cm⟩) :=
              evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
            exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
              (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
              (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
              (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
              (runsV2_step s_2_term
              (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
              (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_7
              (runsV2_step s_4_term
              (runsV2_step s_5_0 (runsV2_step s_5_1 (runsV2_step s_5_2 (runsV2_step s_5_term
              (runsV2_step s_7_0 (runsV2_step s_7_term
              (runsV2_step s_8_0 (runsV2_step s_8_term
              (runsV2_step s_9_0 (runsV2_done s_9_ret rfl))))))))))))))))))))))))))))))))))
          | inr hNotWU =>
            rw [ite_prop_false hNotWU]
            have hbW : bWarn = false := decide_eq_false hNotWU
            have s_4_term : evalStepV2 p (stateV2 (frameV2 2 4 8
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) =
              .step (stateV2 (frameV2 2 6 0
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none]) cm mem) := by
              rw [hbW, evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 6) (i := 0)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 6) (i := 1)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_2 : evalStepV2 p (stateV2 (frameV2 2 6 2
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 6 3
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl rfl
                (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
            have s_6_term : evalStepV2 p (stateV2 (frameV2 2 6 3
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 7 0
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 7) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_7_term : evalStepV2 p (stateV2 (frameV2 2 7 1
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 8 0
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_8_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 8) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_8_term : evalStepV2 p (stateV2 (frameV2 2 8 1
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 2 9 0
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
              rw [evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_9_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 2) (b := 9) (i := 0)
              (l := [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_9_ret : evalStepV2 p (stateV2 (frameV2 2 9 1
                [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .done (.returned ⟨.enumVal poolHealthEnumTy 0, cm⟩) :=
              evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
            exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
              (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
              (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
              (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
              (runsV2_step s_2_term
              (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
              (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_7
              (runsV2_step s_4_term
              (runsV2_step s_6_0 (runsV2_step s_6_1 (runsV2_step s_6_2 (runsV2_step s_6_term
              (runsV2_step s_7_0 (runsV2_step s_7_term
              (runsV2_step s_8_0 (runsV2_step s_8_term
              (runsV2_step s_9_0 (runsV2_done s_9_ret rfl))))))))))))))))))))))))))))))))))
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, ?_⟩
    intro pv aid sWarn sCrit sFull sUsed hArgsEq hAidEq hLdEq hWC hCF
    rw [hArgs] at hArgsEq
    have hPvEq : pv0 = pv := by injection (List.cons.inj hArgsEq).1
    have hSuEq : sU = sUsed := by injection (List.cons.inj (List.cons.inj hArgsEq).2).1
    subst hPvEq; subst hSuEq
    rw [hAid0] at hAidEq
    have hAidInj : aid0 = aid := Option.some.inj hAidEq
    subst hAidInj
    rw [hLdAll0] at hLdEq
    have hTupEq : [Val.scalar sW, Val.scalar sC, Val.scalar sF] =
        [Val.scalar sWarn, Val.scalar sCrit, Val.scalar sFull] := by
      injection Option.some.inj (Except.ok.inj hLdEq)
    have hWInj : sW = sWarn := by injection (List.cons.inj hTupEq).1
    have hCInj : sC = sCrit := by injection (List.cons.inj (List.cons.inj hTupEq).2).1
    have hFInj : sF = sFull := by injection (List.cons.inj (List.cons.inj (List.cons.inj hTupEq).2).2).1
    subst hWInj; subst hCInj; subst hFInj
    exact ⟨chosenIdx,
      tier_satisfies_IC5 sW.bits.toNat sC.bits.toNat sF.bits.toNat sU.bits.toNat hWC hCF,
      hBeh, hPost _ rfl⟩
  exact ⟨fun q hV => (hRun q hV).1, rfl, hRun⟩

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      exact ⟨hFound, rfl, fun q hV _ => nvme_verified.1 q hV⟩
    | succ d1 =>
      cases d1 with
      | zero =>
        have hEq : Captured.body_1 = body := Option.some.inj hFound
        subst hEq
        exact ⟨hFound, rfl, fun q hV _ => hdd_verified.1 q hV⟩
      | succ d2 =>
        cases d2 with
        | zero =>
          have hEq : Captured.body_2 = body := Option.some.inj hFound
          subst hEq
          exact ⟨hFound, rfl, fun q hV _ => health_verified.1 q hV⟩
        | succ _ => cases hFound
  · exact ⟨nvme_verified.2, hdd_verified.2, health_verified.2⟩

end Proof
