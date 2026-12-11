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
import Anneal.MirSymExec.V2.Soundness.TermSteps

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp Anneal.MirSymExec.V2

private abbrev u8Ty : MirTy := .int .i8 false
private abbrev u32Ty : MirTy := .int .i32 false

private abbrev poolHealthEnumTy : EnumTy := {
  id := 3241064386,
  discrWidth := .isize,
  discrSigned := true,
  tagRepr := .scalar .i8 false,
  discriminants := [0, 1, 2, 3, 4]
}

private theorem cases_bool_ft {P : Prop} (b : Bool)
    (hF : b = false → P) (hT : b = true → P) : P :=
  bool_cases_eq b hT hF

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

private theorem checkValV2_poolHealth_inv {v : Val}
    (h : checkValV2 v Captured.ty_0 = true) :
    ∃ idx : Nat, idx < 5 ∧ v = .enumVal poolHealthEnumTy idx := by
  cases v with
  | enumVal ety idx =>
    dsimp only [Captured.ty_0, checkValV2] at h
    let ⟨_, ⟨⟨i, hLt⟩, hEq⟩⟩ := checkVal_enum_iff.mp h
    exact ⟨i, hLt, hEq⟩
  | optionVal o => cases o <;> cases h
  | boxPtr _ o => cases o <;> cases h
  | bool _ | scalar _ | char _ | ordering _ | unit | ptr _ | slicePtr _ _
  | tuple _ | array _ | bytes _ | rangeTo _ | rangeFrom _ | range _ _
  | vec _ _ _ | adtVal _ _ | dynPtr _ _ | dynMeta _ =>
    cases h

private theorem checkValV2_ref_thresh_inv {v : Val}
    (h : checkValV2 v (.ref .shared Captured.ty_1) = true) :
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

/-! ## 1. `PoolHealth::accepts_client_placements` (`body_0`) & `accepts_internal_writes` (`body_1`) -/

private theorem gate_variant_runs (defId : DefId) (body : Body) (bb0 bbT bb3 : BasicBlock)
    (idx tgt : Nat) (expected : Bool) (cm : CallerMemory)
    (hCM : validCallerMemory cm = true)
    (hBody : Trusted.MirSemantics.getElem? Captured.program.bodies defId = some body)
    (hLocals : body.locals = [.bool, Captured.ty_0, .int .isize true])
    (hInitLoc : initLocalsLoop body [.enumVal poolHealthEnumTy idx] 0 body.locals =
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none])
    (hBB0 : Trusted.MirSemantics.getElem? body.basicBlocks 0 = some bb0)
    (hNop : Trusted.MirSemantics.getElem? bb0.statements 0 = some .nop)
    (hDiscrStmt : Trusted.MirSemantics.getElem? bb0.statements 1 =
      some (.assign ⟨2, []⟩ (.discriminant ⟨1, []⟩)))
    (hRvDiscr : evalRvalueV2 body.locals
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]
      (entryMemoryWithCaller cm) (.int .isize true) (.discriminant ⟨1, []⟩) body.vtables =
      .ok (.scalar ⟨.isize, true, BitVec.ofNat 128 idx⟩,
        [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none],
        entryMemoryWithCaller cm))
    (hChkDiscr : checkValV2 (.scalar ⟨.isize, true, BitVec.ofNat 128 idx⟩) (.int .isize true) = true)
    (_hEnd0 : Trusted.MirSemantics.getElem? bb0.statements 2 = none ∧ Nat.beq 2 bb0.statements.length = true)
    (hSw : evalStepV2 (entryProgForBody Captured.program defId)
      (stateV2 (frameV2 defId 0 2
        [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)),
         .immediate (some (.scalar ⟨.isize, true, BitVec.ofNat 128 idx⟩))])
        cm (entryMemoryWithCaller cm)) =
      .step (stateV2 (frameV2 defId tgt 0
        [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none])
        cm (entryMemoryWithCaller cm)))
    (hBBT : Trusted.MirSemantics.getElem? body.basicBlocks tgt = some bbT)
    (hAssignT : Trusted.MirSemantics.getElem? bbT.statements 0 =
      some (.assign ⟨0, []⟩ (.use (.constant ⟨.bool, .scalar (BitVec.ofNat 128 (if expected then 1 else 0))⟩))))
    (hRvT : evalRvalueV2 body.locals
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]
      (entryMemoryWithCaller cm) .bool
      (.use (.constant ⟨.bool, .scalar (BitVec.ofNat 128 (if expected then 1 else 0))⟩)) body.vtables =
      .ok (.bool expected,
        [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none],
        entryMemoryWithCaller cm))
    (hEndT : Trusted.MirSemantics.getElem? bbT.statements 1 = none ∧ Nat.beq 1 bbT.statements.length = true)
    (hGotoT : bbT.terminator = .goto 3)
    (hBB3 : Trusted.MirSemantics.getElem? body.basicBlocks 3 = some bb3)
    (hEnd3 : Trusted.MirSemantics.getElem? bb3.statements 0 = none ∧ Nat.beq 0 bb3.statements.length = true)
    (hRet3 : bb3.terminator = .return_)
    (hClean3 : bb3.cleanup = false) :
    RunsV2 (entryProgForBody Captured.program defId)
      (fun o => o = .returned ⟨.bool expected, cm⟩)
      (stateV2 (frameV2 defId 0 0
        (initLocalsLoop body [.enumVal poolHealthEnumTy idx] 0 body.locals))
        cm (entryMemoryWithCaller cm)) := by
  let p := entryProgForBody Captured.program defId
  let mem := entryMemoryWithCaller cm
  rw [hInitLoc]
  have s0 : evalStepV2 p (stateV2 (frameV2 defId 0 0
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) =
    .step (stateV2 (frameV2 defId 0 1
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) :=
    evalStepV2_nop hBody hBB0 hNop
  have hLoc2 : placeStaticTyV2 body.locals ⟨2, []⟩ = some (.int .isize true) := by
    rw [hLocals]; rfl
  have s1 : evalStepV2 p (stateV2 (frameV2 defId 0 1
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) =
    .step (stateV2 (frameV2 defId 0 2
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)),
       .immediate (some (.scalar ⟨.isize, true, BitVec.ofNat 128 idx⟩))]) cm mem) :=
    evalStepV2_assign_local hBody hBB0 hDiscrStmt hLoc2 hRvDiscr
      (writePlaceDestV2_immediate_ok hChkDiscr rfl rfl)
  have hLoc0 : placeStaticTyV2 body.locals ⟨0, []⟩ = some .bool := by
    rw [hLocals]; rfl
  have hRet0 : Trusted.MirSemantics.getElem? body.locals 0 = some .bool := by
    rw [hLocals]; rfl
  have hChkExp : checkValV2 (.bool expected) .bool = true := by cases expected <;> rfl
  have s3 : evalStepV2 p (stateV2 (frameV2 defId tgt 0
      [.immediate none, .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) =
    .step (stateV2 (frameV2 defId tgt 1
      [.immediate (some (.bool expected)), .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) :=
    evalStepV2_assign_local hBody hBBT hAssignT hLoc0 hRvT
      (writePlaceDestV2_immediate_ok hChkExp rfl rfl)
  have s4 : evalStepV2 p (stateV2 (frameV2 defId tgt 1
      [.immediate (some (.bool expected)), .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) =
    .step (stateV2 (frameV2 defId 3 0
      [.immediate (some (.bool expected)), .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) :=
    evalStepV2_goto hBody hBBT hEndT.1 hEndT.2 hGotoT
  have s5 : evalStepV2 p (stateV2 (frameV2 defId 3 0
      [.immediate (some (.bool expected)), .immediate (some (.enumVal poolHealthEnumTy idx)), .immediate none]) cm mem) =
    .done (.returned ⟨.bool expected, cm⟩) :=
    evalStepV2_return_entry_any hCM hBody hBB3 hEnd3.1 hEnd3.2 hRet3 hClean3 hRet0 rfl rfl rfl rfl rfl
  exact runsV2_step s0 (runsV2_step s1 (runsV2_step hSw (runsV2_step s3 (runsV2_step s4 (runsV2_done s5 rfl)))))

private theorem client_placements_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_0 q →
      WellFormedV2 (entryProgForBody Captured.program 0) q) ∧
    Spec.healthGateContract Captured.program 0 Captured.body_0
      Spec.clientAdmitIdentity Spec.SatisfiesClientPlacementGate := by
  have hCore : ∀ q : Query, ValidEntryArgsV2 Captured.body_0 q →
      WellFormedV2 (entryProgForBody Captured.program 0) q ∧
      match q.args with
      | [.enumVal _ variantIdx] =>
        let ep := entryProgForBody Captured.program 0
        WellFormedV2 ep q ∧ (¬ DivergesV2 ep q) ∧
        ∃ admits : Bool,
          Spec.SatisfiesClientPlacementGate variantIdx admits ∧
          BehaviorV2 ep q (.returned ⟨.bool admits, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool admits, q.callerMem⟩)
      | _ => False := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatchV2_cons hValid.2.1
    have hr1 : r0 = [] := checkArgsMatchV2_nil hm0
    let ⟨idx, hLt5, hv0⟩ := checkValV2_poolHealth_inv hc0
    have hArgs : q.args = [.enumVal poolHealthEnumTy idx] := by rw [hr0, hr1, hv0]
    let ctx : BodyCtx := ⟨Captured.program, 0, Captured.body_0⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit ⊢
    dsimp only
    let admits : Bool := decide (idx = 0 ∨ idx = 1)
    have hRuns : RunsV2 (entryProgForBody Captured.program 0)
        (fun o => o = .returned ⟨.bool admits, q.callerMem⟩)
        (stateV2 (frameV2 0 0 0
          (initLocalsLoop Captured.body_0 [.enumVal poolHealthEnumTy idx] 0 Captured.body_0.locals))
          q.callerMem (entryMemoryWithCaller q.callerMem)) := by
      cases idx with
      | zero =>
        exact gate_variant_runs 0 Captured.body_0 _ _ _ 0 2 true q.callerMem hCM
          rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
          (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
          rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
      | succ i1 =>
        cases i1 with
        | zero =>
          exact gate_variant_runs 0 Captured.body_0 _ _ _ 1 2 true q.callerMem hCM
            rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
            (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
            rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
        | succ i2 =>
          cases i2 with
          | zero =>
            exact gate_variant_runs 0 Captured.body_0 _ _ _ 2 1 false q.callerMem hCM
              rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
              (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
              rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
          | succ i3 =>
            cases i3 with
            | zero =>
              exact gate_variant_runs 0 Captured.body_0 _ _ _ 3 1 false q.callerMem hCM
                rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
                (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
                rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
            | succ i4 =>
              cases i4 with
              | zero =>
                exact gate_variant_runs 0 Captured.body_0 _ _ _ 4 1 false q.callerMem hCM
                  rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
                  (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
                  rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
              | succ n =>
                exact False.elim (Nat.not_lt_zero n (Nat.lt_of_add_lt_add_right hLt5))
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    have hSat : Spec.SatisfiesClientPlacementGate idx admits :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hWf, hWf, hTerm, admits, hSat, hBeh, hPost _ rfl⟩
  exact ⟨fun q hV => (hCore q hV).1, by decide, fun q hV => (hCore q hV).2⟩

private theorem internal_writes_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_1 q →
      WellFormedV2 (entryProgForBody Captured.program 1) q) ∧
    Spec.healthGateContract Captured.program 1 Captured.body_1
      Spec.internalAdmitIdentity Spec.SatisfiesInternalWriteGate := by
  have hCore : ∀ q : Query, ValidEntryArgsV2 Captured.body_1 q →
      WellFormedV2 (entryProgForBody Captured.program 1) q ∧
      match q.args with
      | [.enumVal _ variantIdx] =>
        let ep := entryProgForBody Captured.program 1
        WellFormedV2 ep q ∧ (¬ DivergesV2 ep q) ∧
        ∃ admits : Bool,
          Spec.SatisfiesInternalWriteGate variantIdx admits ∧
          BehaviorV2 ep q (.returned ⟨.bool admits, q.callerMem⟩) ∧
          SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool admits, q.callerMem⟩)
      | _ => False := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatchV2_cons hValid.2.1
    have hr1 : r0 = [] := checkArgsMatchV2_nil hm0
    let ⟨idx, hLt5, hv0⟩ := checkValV2_poolHealth_inv hc0
    have hArgs : q.args = [.enumVal poolHealthEnumTy idx] := by rw [hr0, hr1, hv0]
    let ctx : BodyCtx := ⟨Captured.program, 1, Captured.body_1⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit ⊢
    dsimp only
    let admits : Bool := decide (idx = 0 ∨ idx = 1 ∨ idx = 2)
    have hRuns : RunsV2 (entryProgForBody Captured.program 1)
        (fun o => o = .returned ⟨.bool admits, q.callerMem⟩)
        (stateV2 (frameV2 1 0 0
          (initLocalsLoop Captured.body_1 [.enumVal poolHealthEnumTy idx] 0 Captured.body_1.locals))
          q.callerMem (entryMemoryWithCaller q.callerMem)) := by
      cases idx with
      | zero =>
        exact gate_variant_runs 1 Captured.body_1 _ _ _ 0 2 true q.callerMem hCM
          rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
          (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
          rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
      | succ i1 =>
        cases i1 with
        | zero =>
          exact gate_variant_runs 1 Captured.body_1 _ _ _ 1 2 true q.callerMem hCM
            rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
            (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
            rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
        | succ i2 =>
          cases i2 with
          | zero =>
            exact gate_variant_runs 1 Captured.body_1 _ _ _ 2 2 true q.callerMem hCM
              rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
              (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
              rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
          | succ i3 =>
            cases i3 with
            | zero =>
              exact gate_variant_runs 1 Captured.body_1 _ _ _ 3 1 false q.callerMem hCM
                rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
                (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
                rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
            | succ i4 =>
              cases i4 with
              | zero =>
                exact gate_variant_runs 1 Captured.body_1 _ _ _ 4 1 false q.callerMem hCM
                  rfl rfl rfl rfl rfl rfl rfl (by decide) ⟨rfl, rfl⟩
                  (by rw [evalStepV2_term rfl rfl rfl rfl]; rfl)
                  rfl rfl rfl ⟨rfl, rfl⟩ rfl rfl ⟨rfl, rfl⟩ rfl rfl
              | succ n =>
                exact False.elim (Nat.not_lt_zero n (Nat.lt_of_add_lt_add_right hLt5))
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    have hSat : Spec.SatisfiesInternalWriteGate idx admits :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hWf, hWf, hTerm, admits, hSat, hBeh, hPost _ rfl⟩
  exact ⟨fun q hV => (hCore q hV).1, by decide, fun q hV => (hCore q hV).2⟩

/-! ## 2. `CapacityThresholds::nvme()` (`body_2`) & `hdd()` (`body_3`) -/

private theorem nvme_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_2 q →
      WellFormedV2 (entryProgForBody Captured.program 2) q) ∧
    Spec.constructorContract Captured.program 2 Captured.body_2 Spec.nvmeIdentity 75 85 92 97 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_2 q →
      WellFormedV2 (entryProgForBody Captured.program 2) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 2) q) ∧
      ∃ vWarn vCrit vRo vFull : Val,
        Spec.IsU8Val vWarn 75 ∧
        Spec.IsU8Val vCrit 85 ∧
        Spec.IsU8Val vRo 92 ∧
        Spec.IsU8Val vFull 97 ∧
        BehaviorV2 (entryProgForBody Captured.program 2) q
          (.returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩) ∧
        SatisfiesPostV2 (entryProgForBody Captured.program 2) q
          (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hArgs : q.args = [] := checkArgsMatchV2_nil hValid.2.1
    let ctx : BodyCtx := ⟨Captured.program, 2, Captured.body_2⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 2
    let s75 := mkU8 75
    let s85 := mkU8 85
    let s92 := mkU8 92
    let s97 := mkU8 97
    let retVal : Val := .tuple [.scalar s75, .scalar s85, .scalar s92, .scalar s97]
    have hChkRet : checkValV2 retVal Captured.ty_1 = true := by decide
    have s_0_0 : evalStepV2 p (stateV2 (frameV2 2 0 0 [.immediate none]) cm mem) =
        .step (stateV2 (frameV2 2 0 1 [.immediate (some retVal)]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkRet rfl rfl)
    have s_0_ret : evalStepV2 p (stateV2 (frameV2 2 0 1 [.immediate (some retVal)]) cm mem) =
        .done (.returned ⟨retVal, cm⟩) :=
      evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
    have hRuns : RunsV2 p (fun o => o = .returned ⟨retVal, cm⟩)
        (stateV2 (frameV2 2 0 0 (initLocalsLoop Captured.body_2 [] 0 Captured.body_2.locals)) cm mem) :=
      runsV2_step s_0_0 (runsV2_done s_0_ret rfl)
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, .scalar s75, .scalar s85, .scalar s92, .scalar s97, ?_, ?_, ?_, ?_, hBeh, hPost _ rfl⟩
    · exact ⟨s75, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s85, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s92, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s97, rfl, rfl, rfl, by decide, by decide⟩
  exact ⟨fun q hV => (hRun q hV).1, by decide, hRun⟩

private theorem hdd_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_3 q →
      WellFormedV2 (entryProgForBody Captured.program 3) q) ∧
    Spec.constructorContract Captured.program 3 Captured.body_3 Spec.hddIdentity 85 92 97 99 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_3 q →
      WellFormedV2 (entryProgForBody Captured.program 3) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 3) q) ∧
      ∃ vWarn vCrit vRo vFull : Val,
        Spec.IsU8Val vWarn 85 ∧
        Spec.IsU8Val vCrit 92 ∧
        Spec.IsU8Val vRo 97 ∧
        Spec.IsU8Val vFull 99 ∧
        BehaviorV2 (entryProgForBody Captured.program 3) q
          (.returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩) ∧
        SatisfiesPostV2 (entryProgForBody Captured.program 3) q
          (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hArgs : q.args = [] := checkArgsMatchV2_nil hValid.2.1
    let ctx : BodyCtx := ⟨Captured.program, 3, Captured.body_3⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 3
    let s85 := mkU8 85
    let s92 := mkU8 92
    let s97 := mkU8 97
    let s99 := mkU8 99
    let retVal : Val := .tuple [.scalar s85, .scalar s92, .scalar s97, .scalar s99]
    have hChkRet : checkValV2 retVal Captured.ty_1 = true := by decide
    have s_0_0 : evalStepV2 p (stateV2 (frameV2 3 0 0 [.immediate none]) cm mem) =
        .step (stateV2 (frameV2 3 0 1 [.immediate (some retVal)]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok hChkRet rfl rfl)
    have s_0_ret : evalStepV2 p (stateV2 (frameV2 3 0 1 [.immediate (some retVal)]) cm mem) =
        .done (.returned ⟨retVal, cm⟩) :=
      evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
    have hRuns : RunsV2 p (fun o => o = .returned ⟨retVal, cm⟩)
        (stateV2 (frameV2 3 0 0 (initLocalsLoop Captured.body_3 [] 0 Captured.body_3.locals)) cm mem) :=
      runsV2_step s_0_0 (runsV2_done s_0_ret rfl)
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, .scalar s85, .scalar s92, .scalar s97, .scalar s99, ?_, ?_, ?_, ?_, hBeh, hPost _ rfl⟩
    · exact ⟨s85, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s92, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s97, rfl, rfl, rfl, by decide, by decide⟩
    · exact ⟨s99, rfl, rfl, rfl, by decide, by decide⟩
  exact ⟨fun q hV => (hRun q hV).1, by decide, hRun⟩

/-! ## 3. `CapacityThresholds::health(&self, used_pct)` (`body_4`) -/

private theorem list_drop_four_of_le {α : Type} :
    ∀ (off : Nat) (xs : List α),
      off + 4 ≤ xs.length →
      ∃ b0 b1 b2 b3 rest, xs.drop off = b0 :: b1 :: b2 :: b3 :: rest
  | 0, b0 :: b1 :: b2 :: b3 :: rest, _ => ⟨b0, b1, b2, b3, rest, rfl⟩
  | 0, [], h => False.elim (by cases h)
  | 0, [_], h => False.elim (by cases Nat.le_of_succ_le_succ h)
  | 0, [_, _], h => False.elim (by cases Nat.le_of_succ_le_succ (Nat.le_of_succ_le_succ h))
  | 0, [_, _, _], h =>
    False.elim (by cases Nat.le_of_succ_le_succ (Nat.le_of_succ_le_succ (Nat.le_of_succ_le_succ h)))
  | off + 1, [], h => False.elim (by rw [Nat.succ_add] at h; cases h)
  | off + 1, _ :: xs, h => by
    dsimp only [List.drop]
    have h' : off + 4 ≤ xs.length := by
      rw [Nat.succ_add] at h
      exact Nat.le_of_succ_le_succ h
    exact list_drop_four_of_le off xs h'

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

private theorem decodeValV2_thresh_quad (b0 b1 b2 b3 : AllocByte) :
    decodeValV2 profileV2TargetEndian Captured.ty_1 [b0, b1, b2, b3] =
      match b0, b1, b2, b3 with
      | .init x0 _, .init x1 _, .init x2 _, .init x3 _ =>
        .ok (some (.tuple [.scalar (mkU8 x0.toNat), .scalar (mkU8 x1.toNat),
                           .scalar (mkU8 x2.toNat), .scalar (mkU8 x3.toNat)]))
      | _, _, _, _ => .ok none := by
  have hLay1 : layoutOfTyV2 Captured.ty_1 = some ⟨4, 0⟩ := rfl
  have hLU8 : layoutOfTyV2 u8Ty = some ⟨1, 0⟩ := rfl
  have hLen4 : (!([b0, b1, b2, b3] : List AllocByte).length.beq 4) = false := rfl
  unfold decodeValV2
  rw [hLay1]
  dsimp only
  rw [hLen4, ite_bool_false rfl]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  rw [hLU8]; dsimp only [List.drop, List.take]
  unfold decodeStructFieldsV2
  cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;>
    (repeat (first | rw [decodeValV2_u8_uninit] | rw [decodeValV2_u8_init]))

private theorem refValid_thresh_fields {cm : CallerMemory} {pv : PtrVal}
    (hCM : validCallerMemory cm = true)
    (hRef : refValidInMem (entryMemoryWithCaller cm) .shared Captured.ty_1 (.ptr pv) = .ok ()) :
    ∃ (aid : AllocId) (a : Allocation) (sW sC sR sF : ScalarVal),
      pv.allocId = some aid ∧
      findAllocation aid (entryMemoryWithCaller cm).allocations = some a ∧
      a.live = true ∧
      isInBounds a pv.offsetBytes.toNat 4 = true ∧
      isAligned a pv.offsetBytes.toNat 0 = true ∧
      Nat.blt (pv.offsetBytes.toNat + 0) (Nat.pow 2 64) = true ∧
      Nat.blt (pv.offsetBytes.toNat + 1) (Nat.pow 2 64) = true ∧
      Nat.blt (pv.offsetBytes.toNat + 2) (Nat.pow 2 64) = true ∧
      Nat.blt (pv.offsetBytes.toNat + 3) (Nat.pow 2 64) = true ∧
      sW.width = .i8 ∧ sW.signed = false ∧ sW.wf = true ∧ truncateBits .i8 sW.bits = sW.bits ∧
      sC.width = .i8 ∧ sC.signed = false ∧ sC.wf = true ∧ truncateBits .i8 sC.bits = sC.bits ∧
      sR.width = .i8 ∧ sR.signed = false ∧ sR.wf = true ∧ truncateBits .i8 sR.bits = sR.bits ∧
      sF.width = .i8 ∧ sF.signed = false ∧ sF.wf = true ∧ truncateBits .i8 sF.bits = sF.bits ∧
      loadIndirectV2 (entryMemoryWithCaller cm) Captured.ty_1 ⟨aid, pv.offsetBytes.toNat⟩ =
        .ok (some (.tuple [.scalar sW, .scalar sC, .scalar sR, .scalar sF])) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 0⟩ =
        .ok (some (.scalar sW)) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 1⟩ =
        .ok (some (.scalar sC)) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 2⟩ =
        .ok (some (.scalar sR)) ∧
      loadIndirectV2 (entryMemoryWithCaller cm) u8Ty ⟨aid, pv.offsetBytes.toNat + 3⟩ =
        .ok (some (.scalar sF)) := by
  let mem := entryMemoryWithCaller cm
  rw [V2Memory.Internal.refValidInMem_ptr_eq mem .shared Captured.ty_1 pv rfl rfl] at hRef
  unfold V2Memory.Internal.refPtrBody at hRef
  have hSup : (!isSupportedV2PointeeTy Captured.ty_1 && !isOwnedDataTyV2 Captured.ty_1) = false := rfl
  have hLay1 : layoutOfTyV2 Captured.ty_1 = some ⟨4, 0⟩ := rfl
  have hLU8 : layoutOfTyV2 u8Ty = some ⟨1, 0⟩ := rfl
  rw [hSup, ite_bool_false rfl, hLay1] at hRef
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
        cases hBnd : isInBounds a pv.offsetBytes.toNat 4 with
        | false => rw [hBnd] at hRef; cases hRef
        | true =>
          rw [hBnd] at hRef
          have hAln : isAligned a pv.offsetBytes.toNat 0 = true :=
            isAligned_zero a pv.offsetBytes.toNat
          rw [hAln] at hRef
          dsimp only [Mutability.beq] at hRef
          have hBytesLt64 : a.bytes.length < Nat.pow 2 64 :=
            entryMemoryWithCaller_bytes_lt cm hCM hFind
          have hOff4Le : pv.offsetBytes.toNat + 4 ≤ a.bytes.length :=
            Nat.le_of_ble_eq_true hBnd
          let ⟨b0, b1, b2, b3, rest, hDrop⟩ := list_drop_four_of_le pv.offsetBytes.toNat a.bytes hOff4Le
          rw [hDrop] at hRef
          dsimp only [List.take] at hRef
          rw [decodeValV2_thresh_quad b0 b1 b2 b3] at hRef
          cases b0 with
          | uninit => cases hRef
          | init x0 p0 =>
            cases b1 with
            | uninit => cases hRef
            | init x1 p1 =>
              cases b2 with
              | uninit => cases hRef
              | init x2 p2 =>
                cases b3 with
                | uninit => cases hRef
                | init x3 p3 =>
                  let sW := mkU8 x0.toNat
                  let sC := mkU8 x1.toNat
                  let sR := mkU8 x2.toNat
                  let sF := mkU8 x3.toNat
                  have hBlt0 : Nat.blt (pv.offsetBytes.toNat + 0) (Nat.pow 2 64) = true :=
                    blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff4Le) hBytesLt64)
                  have hBlt1 : Nat.blt (pv.offsetBytes.toNat + 1) (Nat.pow 2 64) = true :=
                    blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff4Le) hBytesLt64)
                  have hBlt2 : Nat.blt (pv.offsetBytes.toNat + 2) (Nat.pow 2 64) = true :=
                    blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff4Le) hBytesLt64)
                  have hBlt3 : Nat.blt (pv.offsetBytes.toNat + 3) (Nat.pow 2 64) = true :=
                    blt_true_of_lt (Nat.lt_of_le_of_lt (Nat.le_trans (Nat.add_le_add_left (by decide) _) hOff4Le) hBytesLt64)
                  have hBnd0 : isInBounds a (pv.offsetBytes.toNat + 0) 1 = true :=
                    Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff4Le)
                  have hBnd1 : isInBounds a (pv.offsetBytes.toNat + 1) 1 = true :=
                    Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff4Le)
                  have hBnd2 : isInBounds a (pv.offsetBytes.toNat + 2) 1 = true :=
                    Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff4Le)
                  have hBnd3 : isInBounds a (pv.offsetBytes.toNat + 3) 1 = true :=
                    Nat.ble_eq_true_of_le (Nat.le_trans (by rw [Nat.add_assoc]; exact Nat.add_le_add_left (by decide) _) hOff4Le)
                  have hDrop1 : a.bytes.drop (pv.offsetBytes.toNat + 1) = .init x1 p1 :: .init x2 p2 :: .init x3 p3 :: rest := by
                    rw [← V2Memory.Internal.list_drop_drop, hDrop]; rfl
                  have hDrop2 : a.bytes.drop (pv.offsetBytes.toNat + 2) = .init x2 p2 :: .init x3 p3 :: rest := by
                    rw [← V2Memory.Internal.list_drop_drop, hDrop]; rfl
                  have hDrop3 : a.bytes.drop (pv.offsetBytes.toNat + 3) = .init x3 p3 :: rest := by
                    rw [← V2Memory.Internal.list_drop_drop, hDrop]; rfl
                  have hLdAll : loadIndirectV2 mem Captured.ty_1 ⟨aid, pv.offsetBytes.toNat⟩ =
                      .ok (some (.tuple [.scalar sW, .scalar sC, .scalar sR, .scalar sF])) := by
                    unfold loadIndirectV2
                    rw [hLay1]; dsimp only
                    rw [readBytes_ok_of_alloc hFind hLive hBnd hAln, hDrop]
                    dsimp only [List.take]
                    exact decodeValV2_thresh_quad (.init x0 p0) (.init x1 p1) (.init x2 p2) (.init x3 p3)
                  have hLd0 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 0⟩ =
                      .ok (some (.scalar sW)) := by
                    unfold loadIndirectV2
                    rw [hLU8]; dsimp only
                    rw [readBytes_ok_of_alloc hFind hLive hBnd0 (isAligned_zero a _), Nat.add_zero, hDrop]
                    dsimp only [List.take]
                    exact decodeValV2_u8_init x0 p0
                  have hLd1 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 1⟩ =
                      .ok (some (.scalar sC)) := by
                    unfold loadIndirectV2
                    rw [hLU8]; dsimp only
                    rw [readBytes_ok_of_alloc hFind hLive hBnd1 (isAligned_zero a _), hDrop1]
                    dsimp only [List.take]
                    exact decodeValV2_u8_init x1 p1
                  have hLd2 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 2⟩ =
                      .ok (some (.scalar sR)) := by
                    unfold loadIndirectV2
                    rw [hLU8]; dsimp only
                    rw [readBytes_ok_of_alloc hFind hLive hBnd2 (isAligned_zero a _), hDrop2]
                    dsimp only [List.take]
                    exact decodeValV2_u8_init x2 p2
                  have hLd3 : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + 3⟩ =
                      .ok (some (.scalar sF)) := by
                    unfold loadIndirectV2
                    rw [hLU8]; dsimp only
                    rw [readBytes_ok_of_alloc hFind hLive hBnd3 (isAligned_zero a _), hDrop3]
                    dsimp only [List.take]
                    exact decodeValV2_u8_init x3 p3
                  exact ⟨aid, a, sW, sC, sR, sF,
                    (by first | rfl | exact hAid),
                    (by first | rfl | exact hFind),
                    (by first | rfl | exact hLive),
                    (by first | rfl | exact hBnd),
                    hAln,
                    hBlt0, hBlt1, hBlt2, hBlt3,
                    rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                    rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                    rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                    rfl, rfl, scalarWf_truncateBits .i8 false _, truncateBits_idem .i8 _,
                    hLdAll, hLd0, hLd1, hLd2, hLd3⟩

private theorem evalRvalueV2_deref_thresh_field {locals : List LocalSlot}
    {mem : MemoryState} {pv : PtrVal} {aid : AllocId} {a : Allocation}
    {k : Nat} {sk : ScalarVal}
    (hSlot1 : Trusted.MirSemantics.getElem? locals 1 = some (.immediate (some (.ptr pv))))
    (hProj : projectMemoryLayoutV2 Captured.ty_1 [.field k u8Ty] = .ok (u8Ty, k))
    (hAid : pv.allocId = some aid)
    (hFind : findAllocation aid mem.allocations = some a)
    (hLive : a.live = true)
    (hBnd : isInBounds a pv.offsetBytes.toNat 4 = true)
    (hAln : isAligned a pv.offsetBytes.toNat 0 = true)
    (hBlt : Nat.blt (pv.offsetBytes.toNat + k) (Nat.pow 2 64) = true)
    (hLd : loadIndirectV2 mem u8Ty ⟨aid, pv.offsetBytes.toNat + k⟩ = .ok (some (.scalar sk))) :
    evalRvalueV2 Captured.body_4.locals locals mem u8Ty
      (.use (.copy ⟨1, [.deref, .field k u8Ty]⟩)) [] = .ok (.scalar sk, locals, mem) := by
  unfold evalRvalueV2 evalOperandToSlotV2 readPlaceV2
  dsimp only
  have hB1 : Trusted.MirSemantics.getElem? Captured.body_4.locals 1 = some (.ref .shared Captured.ty_1) := rfl
  rw [hB1, hSlot1]
  dsimp only [List.isEmpty, resolveIndexProjsV2, consResolvedProjV2, readDerefProjectedV2]
  have hUns : isUnsizedTy Captured.ty_1 = false := rfl
  have hLay : layoutOfTyV2 Captured.ty_1 = some ⟨4, 0⟩ := rfl
  rw [hUns, ite_bool_false rfl, hLay]
  dsimp only
  rw [hProj]
  dsimp only [layoutOfTyV2, layoutOfTy]
  rw [hAid]
  dsimp only
  rw [hFind]
  dsimp only
  rw [hAln, hLive, hBnd, hBlt, hLd]
  rfl

private theorem tier_satisfies_IC5AndADR024 (warn crit ro full used : Nat)
    (hWC : warn ≤ crit) (hCR : crit ≤ ro) (hRF : ro ≤ full) :
    let v :=
      if full ≤ used then 4
      else if ro ≤ used then 3
      else if crit ≤ used then 2
      else if warn ≤ used then 1
      else 0
    Spec.SatisfiesIC5AndADR024 warn crit ro full used v := by
  dsimp only
  have hWR : warn ≤ ro := Nat.le_trans hWC hCR
  have hWF : warn ≤ full := Nat.le_trans hWR hRF
  have hCF : crit ≤ full := Nat.le_trans hCR hRF
  cases Decidable.em (full ≤ used) with
  | inl hFU =>
    rw [ite_prop_true hFU]
    have hNotLtF : ¬ (used < full) := Nat.not_lt_of_ge hFU
    have hNotLtR : ¬ (used < ro) := Nat.not_lt_of_ge (Nat.le_trans hRF hFU)
    have hNotLtC : ¬ (used < crit) := Nat.not_lt_of_ge (Nat.le_trans hCF hFU)
    have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge (Nat.le_trans hWF hFU)
    refine ⟨by decide, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
    · exact ⟨fun h => (by cases h with | inl h => cases h | inr h => cases h), fun h => absurd h hNotLtC⟩
    · exact ⟨fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
             fun h => absurd h hNotLtR⟩
    · exact ⟨fun _ => hFU, fun _ => rfl⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtF⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtR⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtC⟩
    · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
  | inr hNotFU =>
    rw [ite_prop_false hNotFU]
    have hLtF : used < full := Nat.lt_of_not_le hNotFU
    cases Decidable.em (ro ≤ used) with
    | inl hRU =>
      rw [ite_prop_true hRU]
      have hNotLtR : ¬ (used < ro) := Nat.not_lt_of_ge hRU
      have hNotLtC : ¬ (used < crit) := Nat.not_lt_of_ge (Nat.le_trans hCR hRU)
      have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge (Nat.le_trans hWR hRU)
      refine ⟨by decide, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
      · exact ⟨fun h => (by cases h with | inl h => cases h | inr h => cases h), fun h => absurd h hNotLtC⟩
      · exact ⟨fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
               fun h => absurd h hNotLtR⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
      · exact ⟨fun _ => ⟨hRU, hLtF⟩, fun _ => rfl⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtR⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtC⟩
      · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
    | inr hNotRU =>
      rw [ite_prop_false hNotRU]
      have hLtR : used < ro := Nat.lt_of_not_le hNotRU
      cases Decidable.em (crit ≤ used) with
      | inl hCU =>
        rw [ite_prop_true hCU]
        have hNotLtC : ¬ (used < crit) := Nat.not_lt_of_ge hCU
        have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge (Nat.le_trans hWC hCU)
        refine ⟨by decide, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
        · exact ⟨fun h => (by cases h with | inl h => cases h | inr h => cases h), fun h => absurd h hNotLtC⟩
        · exact ⟨fun _ => hLtR, fun _ => Or.inr (Or.inr rfl)⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotRU⟩
        · exact ⟨fun _ => ⟨hCU, hLtR⟩, fun _ => rfl⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h.2 hNotLtC⟩
        · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
      | inr hNotCU =>
        rw [ite_prop_false hNotCU]
        have hLtC : used < crit := Nat.lt_of_not_le hNotCU
        cases Decidable.em (warn ≤ used) with
        | inl hWU =>
          rw [ite_prop_true hWU]
          have hNotLtW : ¬ (used < warn) := Nat.not_lt_of_ge hWU
          refine ⟨by decide, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
          · exact ⟨fun _ => hLtC, fun _ => Or.inr rfl⟩
          · exact ⟨fun _ => hLtR, fun _ => Or.inr (Or.inl rfl)⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotRU⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotCU⟩
          · exact ⟨fun _ => ⟨hWU, hLtC⟩, fun _ => rfl⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h hNotLtW⟩
        | inr hNotWU =>
          rw [ite_prop_false hNotWU]
          have hLtW : used < warn := Nat.lt_of_not_le hNotWU
          refine ⟨by decide, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
          · exact ⟨fun _ => hLtC, fun _ => Or.inl rfl⟩
          · exact ⟨fun _ => hLtR, fun _ => Or.inl rfl⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h hNotFU⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotRU⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotCU⟩
          · exact ⟨fun h => (by cases h), fun h => absurd h.1 hNotWU⟩
          · exact ⟨fun _ => hLtW, fun _ => rfl⟩

private theorem health_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_4 q →
      WellFormedV2 (entryProgForBody Captured.program 4) q) ∧
    Spec.healthContract Captured.program 4 Captured.body_4 Captured.ty_1 := by
  have hRun : ∀ q : Query, ValidEntryArgsV2 Captured.body_4 q →
      WellFormedV2 (entryProgForBody Captured.program 4) q ∧
      (¬ DivergesV2 (entryProgForBody Captured.program 4) q) ∧
      ∀ (pv : PtrVal) (aid : AllocId) (sWarn sCrit sRo sFull sUsed : ScalarVal),
        q.args = [.ptr pv, .scalar sUsed] →
        pv.allocId = some aid →
        loadIndirectV2 (entryMemoryWithCaller q.callerMem) Captured.ty_1
          ⟨aid, pv.offsetBytes.toNat⟩ =
          .ok (some (.tuple [.scalar sWarn, .scalar sCrit, .scalar sRo, .scalar sFull])) →
        sWarn.bits.toNat ≤ sCrit.bits.toNat →
        sCrit.bits.toNat ≤ sRo.bits.toNat →
        sRo.bits.toNat ≤ sFull.bits.toNat →
        ∃ variantIdx : Nat,
          Spec.SatisfiesIC5AndADR024
            sWarn.bits.toNat sCrit.bits.toNat sRo.bits.toNat sFull.bits.toNat
            sUsed.bits.toNat variantIdx ∧
          BehaviorV2 (entryProgForBody Captured.program 4) q
            (.returned ⟨.enumVal poolHealthEnumTy variantIdx, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody Captured.program 4) q
            (fun out => out = .returned ⟨.enumVal poolHealthEnumTy variantIdx, q.callerMem⟩) := by
    intro q hValid
    have hCM : validCallerMemory q.callerMem = true := hValid.1
    have hMatch : checkArgsMatchV2 q.args [.ref .shared Captured.ty_1, u8Ty] = true := hValid.2.1
    let ⟨vRef, r1, hr0, hcRef, hm1⟩ := checkArgsMatchV2_cons hMatch
    let ⟨vUsed, r2, hr1, hcUsed, hm2⟩ := checkArgsMatchV2_cons hm1
    have hr2 : r2 = [] := checkArgsMatchV2_nil hm2
    let ⟨pv0, hvRef, _⟩ := checkValV2_ref_thresh_inv hcRef
    let ⟨sU, hvUsed, hwU, hsU, hwfU, htU⟩ := checkValV2_u8_inv hcUsed
    have hArgs : q.args = [.ptr pv0, .scalar sU] := by rw [hr0, hr1, hr2, hvRef, hvUsed]
    have hRefs := hValid.2.2.1
    rw [hArgs] at hRefs
    dsimp only [Captured.body_4, List.drop, List.take, refsValidInMemList,
      refsValidInMem, refsValidInMemWithVTables, refValidInMemWithVTables] at hRefs
    have hRefOk : refValidInMem (entryMemoryWithCaller q.callerMem) .shared Captured.ty_1 (.ptr pv0) = .ok () := by
      cases hR : refValidInMem (entryMemoryWithCaller q.callerMem) .shared Captured.ty_1 (.ptr pv0) with
      | error _ => rw [hR] at hRefs; cases hRefs
      | ok u => cases u; rfl
    let ⟨aid0, a0, sW, sC, sR, sF, hAid0, hFind0, hLive0, hBnd0, hAln0,
      hBlt0, hBlt1, hBlt2, hBlt3,
      hwW, hsW, hwfW, htW, hwC, hsC, hwfC, htC,
      hwR, hsR, hwfR, htR, hwF, hsF, hwfF, htF,
      hLdAll0, hLd0, hLd1, hLd2, hLd3⟩ := refValid_thresh_fields hCM hRefOk
    let ctx : BodyCtx := ⟨Captured.program, 4, Captured.body_4⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 4
    have hChkU : checkValV2 (.scalar sU) u8Ty = true := checkVal_of_u8 hwU hsU hwfU
    have hChkW : checkValV2 (.scalar sW) u8Ty = true := checkVal_of_u8 hwW hsW hwfW
    have hChkC : checkValV2 (.scalar sC) u8Ty = true := checkVal_of_u8 hwC hsC hwfC
    have hChkR : checkValV2 (.scalar sR) u8Ty = true := checkVal_of_u8 hwR hsR hwfR
    have hChkF : checkValV2 (.scalar sF) u8Ty = true := checkVal_of_u8 hwF hsF hwfF
    let bFull := decide (sF.bits.toNat ≤ sU.bits.toNat)
    let bRo := decide (sR.bits.toNat ≤ sU.bits.toNat)
    let bCrit := decide (sC.bits.toNat ≤ sU.bits.toNat)
    let bWarn := decide (sW.bits.toNat ≤ sU.bits.toNat)
    let chosenIdx : Nat :=
      if sF.bits.toNat ≤ sU.bits.toNat then 4
      else if sR.bits.toNat ≤ sU.bits.toNat then 3
      else if sC.bits.toNat ≤ sU.bits.toNat then 2
      else if sW.bits.toNat ≤ sU.bits.toNat then 1
      else 0
    -- Reusable tail runners from cleanup blocks bb12, bb11, bb10, bb9:
    have hTail12 : ∀ (idx : Nat), checkValV2 (.enumVal poolHealthEnumTy idx) Captured.ty_0 = true →
        RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy idx, cm⟩)
          (stateV2 (frameV2 4 12 0
            [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
      intro idx hChkE
      have s12_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 12) (i := 0)
        (l := [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s12_ret : evalStepV2 p (stateV2 (frameV2 4 12 1
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
        .done (.returned ⟨.enumVal poolHealthEnumTy idx, cm⟩) :=
        evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
      let _ := hChkE
      exact runsV2_step s12_0 (runsV2_done s12_ret rfl)
    have hTail11 : ∀ (idx : Nat), checkValV2 (.enumVal poolHealthEnumTy idx) Captured.ty_0 = true →
        RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy idx, cm⟩)
          (stateV2 (frameV2 4 11 0
            [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
      intro idx hChkE
      have s11_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 11) (i := 0)
        (l := [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s11_g : evalStepV2 p (stateV2 (frameV2 4 11 1
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
        .step (stateV2 (frameV2 4 12 0
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
        evalStepV2_goto rfl rfl rfl rfl rfl
      exact runsV2_step s11_0 (runsV2_step s11_g (hTail12 idx hChkE))
    have hTail10 : ∀ (idx : Nat), checkValV2 (.enumVal poolHealthEnumTy idx) Captured.ty_0 = true →
        RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy idx, cm⟩)
          (stateV2 (frameV2 4 10 0
            [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
      intro idx hChkE
      have s10_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 10) (i := 0)
        (l := [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s10_g : evalStepV2 p (stateV2 (frameV2 4 10 1
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
        .step (stateV2 (frameV2 4 11 0
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
        evalStepV2_goto rfl rfl rfl rfl rfl
      exact runsV2_step s10_0 (runsV2_step s10_g (hTail11 idx hChkE))
    have hTail9 : ∀ (idx : Nat), checkValV2 (.enumVal poolHealthEnumTy idx) Captured.ty_0 = true →
        RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy idx, cm⟩)
          (stateV2 (frameV2 4 9 0
            [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) := by
      intro idx hChkE
      have s9_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 9) (i := 0)
        (l := [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead])
        rfl rfl rfl rfl rfl rfl rfl
      have s9_g : evalStepV2 p (stateV2 (frameV2 4 9 1
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
        .step (stateV2 (frameV2 4 10 0
          [.immediate (some (.enumVal poolHealthEnumTy idx)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
           .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
        evalStepV2_goto rfl rfl rfl rfl rfl
      exact runsV2_step s9_0 (runsV2_step s9_g (hTail10 idx hChkE))
    -- bb0 (statements 0..5)
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 4 0 2
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 4 0 3
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkU rfl rfl)
    have s_0_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 0) (i := 3)
      (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_4 : evalStepV2 p (stateV2 (frameV2 4 0 4
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 4 0 5
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sF)), .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl
        (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt3 hLd3)
        (writePlaceDestV2_immediate_ok hChkF rfl rfl)
    have s_0_5 : evalStepV2 p (stateV2 (frameV2 4 0 5
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sF)), .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
      .step (stateV2 (frameV2 4 0 6
        [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
         .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
      evalStepV2_assign_local rfl rfl rfl rfl
        (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sF hwU hsU htU hwF hsF htF))
        (writePlaceDestV2_immediate_ok rfl rfl rfl)
    have hRuns : RunsV2 p (fun o => o = .returned ⟨.enumVal poolHealthEnumTy chosenIdx, cm⟩)
        (stateV2 (frameV2 4 0 0 (initLocalsLoop Captured.body_4 [.ptr pv0, .scalar sU] 0 Captured.body_4.locals)) cm mem) := by
      unfold chosenIdx
      cases Decidable.em (sF.bits.toNat ≤ sU.bits.toNat) with
      | inl hFU =>
        rw [ite_prop_true hFU]
        have hbF : bFull = true := decide_eq_true hFU
        have s_0_term : evalStepV2 p (stateV2 (frameV2 4 0 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 1 0
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
          rw [hbF, evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 : evalStepV2 p (stateV2 (frameV2 4 1 2
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 1 3
            [.immediate (some (.enumVal poolHealthEnumTy 4)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
        have s_1_g : evalStepV2 p (stateV2 (frameV2 4 1 3
            [.immediate (some (.enumVal poolHealthEnumTy 4)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 12 0
            [.immediate (some (.enumVal poolHealthEnumTy 4)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_goto rfl rfl rfl rfl rfl
        exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
          (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
          (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_g
          (hTail12 4 (by decide))))))))))))
      | inr hNotFU =>
        rw [ite_prop_false hNotFU]
        have hbF : bFull = false := decide_eq_false hNotFU
        have s_0_term : evalStepV2 p (stateV2 (frameV2 4 0 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate (some (.bool bFull)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 2 0
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
          rw [hbF, evalStepV2_term rfl rfl rfl rfl]; rfl
        have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 2) (i := 0)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 2) (i := 1)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 2) (i := 2)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 2) (i := 3)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_4 : evalStepV2 p (stateV2 (frameV2 4 2 4
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 2 5
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkU rfl rfl)
        have s_2_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 2) (i := 5)
          (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead, .dead, .dead, .dead])
          rfl rfl rfl rfl rfl rfl rfl
        have s_2_6 : evalStepV2 p (stateV2 (frameV2 4 2 6
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 2 7
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sR)), .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl
            (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt2 hLd2)
            (writePlaceDestV2_immediate_ok hChkR rfl rfl)
        have s_2_7 : evalStepV2 p (stateV2 (frameV2 4 2 7
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sR)), .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
          .step (stateV2 (frameV2 4 2 8
            [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
             .immediate none, .dead, .dead, .immediate (some (.bool bRo)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
          evalStepV2_assign_local rfl rfl rfl rfl
            (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sR hwU hsU htU hwR hsR htR))
            (writePlaceDestV2_immediate_ok rfl rfl rfl)
        cases Decidable.em (sR.bits.toNat ≤ sU.bits.toNat) with
        | inl hRU =>
          rw [ite_prop_true hRU]
          have hbR : bRo = true := decide_eq_true hRU
          have s_2_term : evalStepV2 p (stateV2 (frameV2 4 2 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate (some (.bool bRo)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 3 0
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
            rw [hbR, evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 3) (i := 0)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 3) (i := 1)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_2 : evalStepV2 p (stateV2 (frameV2 4 3 2
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 3 3
              [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
          have s_3_g : evalStepV2 p (stateV2 (frameV2 4 3 3
              [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 11 0
              [.immediate (some (.enumVal poolHealthEnumTy 3)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
            evalStepV2_goto rfl rfl rfl rfl rfl
          exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
            (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
            (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
            (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
            (runsV2_step s_2_term (runsV2_step s_3_0 (runsV2_step s_3_1 (runsV2_step s_3_2
            (runsV2_step s_3_g (hTail11 3 (by decide)))))))))))))))))))))
        | inr hNotRU =>
          rw [ite_prop_false hNotRU]
          have hbR : bRo = false := decide_eq_false hNotRU
          have s_2_term : evalStepV2 p (stateV2 (frameV2 4 2 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate (some (.bool bRo)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 4 0
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead]) cm mem) := by
            rw [hbR, evalStepV2_term rfl rfl rfl rfl]; rfl
          have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 4) (i := 0)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 4) (i := 1)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 4) (i := 2)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 4) (i := 3)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_4 : evalStepV2 p (stateV2 (frameV2 4 4 4
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 4 5
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkU rfl rfl)
          have s_4_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 4) (i := 5)
            (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead, .dead, .dead, .dead])
            rfl rfl rfl rfl rfl rfl rfl
          have s_4_6 : evalStepV2 p (stateV2 (frameV2 4 4 6
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate none, .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 4 7
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sC)), .dead, .dead, .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl
              (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt1 hLd1)
              (writePlaceDestV2_immediate_ok hChkC rfl rfl)
          have s_4_7 : evalStepV2 p (stateV2 (frameV2 4 4 7
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sC)), .dead, .dead, .dead]) cm mem) =
            .step (stateV2 (frameV2 4 4 8
              [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
               .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) :=
            evalStepV2_assign_local rfl rfl rfl rfl
              (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sC hwU hsU htU hwC hsC htC))
              (writePlaceDestV2_immediate_ok rfl rfl rfl)
          cases Decidable.em (sC.bits.toNat ≤ sU.bits.toNat) with
          | inl hCU =>
            rw [ite_prop_true hCU]
            have hbC : bCrit = true := decide_eq_true hCU
            have s_4_term : evalStepV2 p (stateV2 (frameV2 4 4 8
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 4 5 0
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) := by
              rw [hbC, evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_5_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 5) (i := 0)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_5_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 5) (i := 1)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_5_2 : evalStepV2 p (stateV2 (frameV2 4 5 2
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 4 5 3
                [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
            have s_5_g : evalStepV2 p (stateV2 (frameV2 4 5 3
                [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 4 10 0
                [.immediate (some (.enumVal poolHealthEnumTy 2)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead]) cm mem) :=
              evalStepV2_goto rfl rfl rfl rfl rfl
            exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
              (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
              (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
              (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
              (runsV2_step s_2_term (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2
              (runsV2_step s_4_3 (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6
              (runsV2_step s_4_7 (runsV2_step s_4_term (runsV2_step s_5_0 (runsV2_step s_5_1
              (runsV2_step s_5_2 (runsV2_step s_5_g (hTail10 2 (by decide))))))))))))))))))))))))))))))
          | inr hNotCU =>
            rw [ite_prop_false hNotCU]
            have hbC : bCrit = false := decide_eq_false hNotCU
            have s_4_term : evalStepV2 p (stateV2 (frameV2 4 4 8
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bCrit)), .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) =
              .step (stateV2 (frameV2 4 6 0
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead]) cm mem) := by
              rw [hbC, evalStepV2_term rfl rfl rfl rfl]; rfl
            have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 6) (i := 0)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 6) (i := 1)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 6) (i := 2)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 6) (i := 3)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_4 : evalStepV2 p (stateV2 (frameV2 4 6 4
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead]) cm mem) =
              .step (stateV2 (frameV2 4 6 5
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkU rfl rfl)
            have s_6_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 4) (b := 6) (i := 5)
              (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                     .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .dead])
              rfl rfl rfl rfl rfl rfl rfl
            have s_6_6 : evalStepV2 p (stateV2 (frameV2 4 6 6
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate none]) cm mem) =
              .step (stateV2 (frameV2 4 6 7
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sW))]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl
                (evalRvalueV2_deref_thresh_field rfl rfl hAid0 hFind0 hLive0 hBnd0 hAln0 hBlt0 hLd0)
                (writePlaceDestV2_immediate_ok hChkW rfl rfl)
            have s_6_7 : evalStepV2 p (stateV2 (frameV2 4 6 7
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate (some (.scalar sU)), .immediate (some (.scalar sW))]) cm mem) =
              .step (stateV2 (frameV2 4 6 8
                [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                 .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) :=
              evalStepV2_assign_local rfl rfl rfl rfl
                (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl (ge_u8_eq sU sW hwU hsU htU hwW hsW htW))
                (writePlaceDestV2_immediate_ok rfl rfl rfl)
            cases Decidable.em (sW.bits.toNat ≤ sU.bits.toNat) with
            | inl hWU =>
              rw [ite_prop_true hWU]
              have hbW : bWarn = true := decide_eq_true hWU
              have s_6_term : evalStepV2 p (stateV2 (frameV2 4 6 8
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) =
                .step (stateV2 (frameV2 4 7 0
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none]) cm mem) := by
                rw [hbW, evalStepV2_term rfl rfl rfl rfl]; rfl
              have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 7) (i := 0)
                (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                       .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none])
                rfl rfl rfl rfl rfl rfl rfl
              have s_7_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 7) (i := 1)
                (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                       .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead])
                rfl rfl rfl rfl rfl rfl rfl
              have s_7_2 : evalStepV2 p (stateV2 (frameV2 4 7 2
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
                .step (stateV2 (frameV2 4 7 3
                  [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
                evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
              have s_7_g : evalStepV2 p (stateV2 (frameV2 4 7 3
                  [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
                .step (stateV2 (frameV2 4 9 0
                  [.immediate (some (.enumVal poolHealthEnumTy 1)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
                evalStepV2_goto rfl rfl rfl rfl rfl
              exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
                (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
                (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
                (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
                (runsV2_step s_2_term (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2
                (runsV2_step s_4_3 (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6
                (runsV2_step s_4_7 (runsV2_step s_4_term (runsV2_step s_6_0 (runsV2_step s_6_1
                (runsV2_step s_6_2 (runsV2_step s_6_3 (runsV2_step s_6_4 (runsV2_step s_6_5
                (runsV2_step s_6_6 (runsV2_step s_6_7 (runsV2_step s_6_term
                (runsV2_step s_7_0 (runsV2_step s_7_1 (runsV2_step s_7_2 (runsV2_step s_7_g
                (hTail9 1 (by decide)))))))))))))))))))))))))))))))))))))))
            | inr hNotWU =>
              rw [ite_prop_false hNotWU]
              have hbW : bWarn = false := decide_eq_false hNotWU
              have s_6_term : evalStepV2 p (stateV2 (frameV2 4 6 8
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate (some (.bool bWarn)), .immediate none, .immediate none]) cm mem) =
                .step (stateV2 (frameV2 4 8 0
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none]) cm mem) := by
                rw [hbW, evalStepV2_term rfl rfl rfl rfl]; rfl
              have s_8_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 8) (i := 0)
                (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                       .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .immediate none])
                rfl rfl rfl rfl rfl rfl rfl
              have s_8_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 4) (b := 8) (i := 1)
                (l := [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                       .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .immediate none, .dead])
                rfl rfl rfl rfl rfl rfl rfl
              have s_8_2 : evalStepV2 p (stateV2 (frameV2 4 8 2
                  [.immediate none, .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
                .step (stateV2 (frameV2 4 8 3
                  [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
                evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok (by decide) rfl rfl)
              have s_8_g : evalStepV2 p (stateV2 (frameV2 4 8 3
                  [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) =
                .step (stateV2 (frameV2 4 9 0
                  [.immediate (some (.enumVal poolHealthEnumTy 0)), .immediate (some (.ptr pv0)), .immediate (some (.scalar sU)),
                   .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead]) cm mem) :=
                evalStepV2_goto rfl rfl rfl rfl rfl
              exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_3
                (runsV2_step s_0_4 (runsV2_step s_0_5 (runsV2_step s_0_term
                (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
                (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
                (runsV2_step s_2_term (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2
                (runsV2_step s_4_3 (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6
                (runsV2_step s_4_7 (runsV2_step s_4_term (runsV2_step s_6_0 (runsV2_step s_6_1
                (runsV2_step s_6_2 (runsV2_step s_6_3 (runsV2_step s_6_4 (runsV2_step s_6_5
                (runsV2_step s_6_6 (runsV2_step s_6_7 (runsV2_step s_6_term
                (runsV2_step s_8_0 (runsV2_step s_8_1 (runsV2_step s_8_2 (runsV2_step s_8_g
                (hTail9 0 (by decide)))))))))))))))))))))))))))))))))))))))
    let ⟨_, hExec⟩ := execProgV2_of_runsV2 hInit hRuns
    let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExec
    refine ⟨hWf, hTerm, ?_⟩
    intro pv aid sWarn sCrit sRo sFull sUsed hArgsEq hAidEq hLdEq hWC hCR hRF
    rw [hArgs] at hArgsEq
    have hPvEq : pv0 = pv := by injection (List.cons.inj hArgsEq).1
    have hSuEq : sU = sUsed := by injection (List.cons.inj (List.cons.inj hArgsEq).2).1
    subst hPvEq; subst hSuEq
    rw [hAid0] at hAidEq
    have hAidInj : aid0 = aid := Option.some.inj hAidEq
    subst hAidInj
    rw [hLdAll0] at hLdEq
    have hTupEq : [Val.scalar sW, Val.scalar sC, Val.scalar sR, Val.scalar sF] =
        [Val.scalar sWarn, Val.scalar sCrit, Val.scalar sRo, Val.scalar sFull] := by
      injection Option.some.inj (Except.ok.inj hLdEq)
    have hWInj : sW = sWarn := by injection (List.cons.inj hTupEq).1
    have hCInj : sC = sCrit := by injection (List.cons.inj (List.cons.inj hTupEq).2).1
    have hRInj : sR = sRo := by injection (List.cons.inj (List.cons.inj (List.cons.inj hTupEq).2).2).1
    have hFInj : sF = sFull := by
      injection (List.cons.inj (List.cons.inj (List.cons.inj (List.cons.inj hTupEq).2).2).2).1
    subst hWInj; subst hCInj; subst hRInj; subst hFInj
    exact ⟨chosenIdx,
      tier_satisfies_IC5AndADR024
        sW.bits.toNat sC.bits.toNat sR.bits.toNat sF.bits.toNat sU.bits.toNat hWC hCR hRF,
      hBeh, hPost _ rfl⟩
  exact ⟨fun q hV => (hRun q hV).1, by decide, hRun⟩

/-! ## 4. `should_auto_evacuate_flags` (`I-D3`, `body_5`) -/

private theorem auto_evacuate_verified :
    (∀ q : Query, ValidEntryArgsV2 Captured.body_5 q →
      WellFormedV2 (entryProgForBody Captured.program 5) q) ∧
    Spec.autoEvacContract Captured.program 5 Captured.body_5 := by
  have hCore : ∀ (q : Query),
      ValidEntryArgsV2 Captured.body_5 q →
      WellFormedV2 (entryProgForBody Captured.program 5) q ∧
      match q.args with
      | [.bool hasWear, .scalar sWear, .bool hasSectors, .scalar sSectors] =>
        let ep := entryProgForBody Captured.program 5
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
    let ctx : BodyCtx := ⟨Captured.program, 5, Captured.body_5⟩
    have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid rfl
    rw [hArgs] at hInit
    let cm := q.callerMem
    let mem0 := entryMemoryWithCaller cm
    let p := entryProgForBody Captured.program 5
    let secOutcome : Bool := if hasSec then decide (100 < bSec.toNat) else false
    have hFromBb4 : ∀ (d7 : LocalSlot),
        deallocateLocal mem0 d7 = .ok mem0 →
        RunsV2 p (fun o => o = .returned ⟨.bool secOutcome, cm⟩)
          (stateV2 (frameV2 5 4 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
      intro d7 hFree7
      have s_4_0 : evalStepV2 p (stateV2 (frameV2 5 4 0
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 5 4 1
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
      have s_4_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 4) (i := 1)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, d7, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl hFree7
      have s_4_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 4) (i := 2)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 4) (i := 3)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 4) (i := 4)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_5 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 4) (i := 5)
        (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
        rfl rfl rfl rfl rfl rfl rfl
      have s_4_6 : evalStepV2 p (stateV2 (frameV2 5 4 6
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) =
        .step (stateV2 (frameV2 5 4 7
          [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
           .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
           .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) :=
        evalStepV2_assign_local rfl rfl rfl rfl rfl
          (writePlaceDestV2_immediate_ok (by cases hasSec <;> rfl) rfl rfl)
      have hFromBb8 : ∀ (d12 : LocalSlot),
          deallocateLocal mem0 d12 = .ok mem0 →
          RunsV2 p (fun o => o = .returned ⟨.bool false, cm⟩)
            (stateV2 (frameV2 5 8 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) := by
        intro d12 hFree12
        have s_8_0 : evalStepV2 p (stateV2 (frameV2 5 8 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 8 1
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
        have s_8_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 8) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, d12, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl hFree12
        have s_8_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 8) (i := 2)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_8_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 8) (i := 3)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_8_4 : evalStepV2 p (stateV2 (frameV2 5 8 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 8 5
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
        have s_8_term : evalStepV2 p (stateV2 (frameV2 5 8 5
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 9 0
            [.immediate (some (.bool false)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_goto rfl rfl rfl rfl rfl
        have s_9_ret : evalStepV2 p (stateV2 (frameV2 5 9 0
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
        have s_4_term : evalStepV2 p (stateV2 (frameV2 5 4 7
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 8 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
          (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
          (hFromBb8 .dead rfl))))))))
      · intro hHasS
        have s_4_term : evalStepV2 p (stateV2 (frameV2 5 4 7
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate (some (.bool hasSec)), .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 5 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_5_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 5) (i := 0)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_5_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 5) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_5_2 : evalStepV2 p (stateV2 (frameV2 5 5 2
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 5 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkS rfl rfl)
        let cmpSec := decide (100 < bSec.toNat)
        have hRvSec : evalRvalueV2 Captured.body_5.locals
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]
            mem0 .bool (.binaryOp .gt (.move ⟨13, []⟩) (.constant ⟨u32Ty, .scalar (BitVec.ofNat 128 100)⟩)) Captured.body_5.vtables =
          .ok (.bool cmpSec,
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none], mem0) :=
          evalRvalueV2_binOp_ok (fun h => by cases h) rfl (evalPrim_const_u32_100 _ _ _)
            (evalBinOp_gt_uint hLtS (by decide))
        have s_5_3 : evalStepV2 p (stateV2 (frameV2 5 5 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sS)), .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 5 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvSec
            (writePlaceDestV2_immediate_ok (by cases cmpSec <;> rfl) rfl rfl)
        cases hCS : cmpSec with
        | false =>
          have hOut : secOutcome = false := by dsimp only [secOutcome]; rw [hHasS]; exact hCS
          rw [hOut]
          have s_5_term : evalStepV2 p (stateV2 (frameV2 5 5 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 7 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) := by
            rw [hCS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_7_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 7) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_7_term : evalStepV2 p (stateV2 (frameV2 5 7 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 8 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) :=
            evalStepV2_goto rfl rfl rfl rfl rfl
          exact runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
            (runsV2_step s_4_4 (runsV2_step s_4_5 (runsV2_step s_4_6 (runsV2_step s_4_term
            (runsV2_step s_5_0 (runsV2_step s_5_1 (runsV2_step s_5_2 (runsV2_step s_5_3
            (runsV2_step s_5_term (runsV2_step s_7_0 (runsV2_step s_7_term
            (hFromBb8 (.immediate none) rfl)))))))))))))))
        | true =>
          have hOut : secOutcome = true := by dsimp only [secOutcome]; rw [hHasS]; exact hCS
          rw [hOut]
          have s_5_term : evalStepV2 p (stateV2 (frameV2 5 5 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate (some (.bool cmpSec)), .immediate none, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 6 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none]) cm mem0) := by
            rw [hCS]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_6_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 6) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_1 : evalStepV2 p (stateV2 (frameV2 5 6 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 6 2
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none]) cm mem0) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
          have s_6_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 6) (i := 2)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 6) (i := 3)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .immediate none, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 6) (i := 4)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .dead, .dead, .dead, .dead, .immediate none, .immediate (some .unit), .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_6_term : evalStepV2 p (stateV2 (frameV2 5 6 5
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
            evalStepV2_goto rfl rfl rfl rfl rfl
          have s_9_ret : evalStepV2 p (stateV2 (frameV2 5 9 0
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
    have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 0) (i := 0)
      (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 0) (i := 1)
      (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
      rfl rfl rfl rfl rfl rfl rfl
    have s_0_2 : evalStepV2 p (stateV2 (frameV2 5 0 2
        [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
         .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
         .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
      .step (stateV2 (frameV2 5 0 3
        [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
         .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
         .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
      evalStepV2_assign_local rfl rfl rfl rfl rfl
        (writePlaceDestV2_immediate_ok (by cases hasWear <;> rfl) rfl rfl)
    let evac : Bool :=
      if hasWear && decide (90 < bWear.toNat) then true else secOutcome
    have hRuns : RunsV2 p (fun o => o = .returned ⟨.bool evac, cm⟩)
        (stateV2 (frameV2 5 0 0 (initLocalsLoop Captured.body_5 [.bool hasWear, .scalar sW, .bool hasSec, .scalar sS] 0 Captured.body_5.locals)) cm mem0) := by
      apply cases_bool_ft hasWear
      · intro hHasW
        have hEv : evac = secOutcome := by dsimp only [evac]; rw [hHasW]; rfl
        rw [hEv]
        have s_0_term : evalStepV2 p (stateV2 (frameV2 5 0 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 4 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
          (hFromBb4 .dead rfl))))
      · intro hHasW
        have s_0_term : evalStepV2 p (stateV2 (frameV2 5 0 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate (some (.bool hasWear)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 1 0
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
          rw [hHasW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
        have s_1_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 1) (i := 0)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 1) (i := 1)
          (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                 .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                 .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
          rfl rfl rfl rfl rfl rfl rfl
        have s_1_2 : evalStepV2 p (stateV2 (frameV2 5 1 2
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 1 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok hChkW rfl rfl)
        let cmpW := decide (90 < bWear.toNat)
        have hRvW : evalRvalueV2 Captured.body_5.locals
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]
            mem0 .bool (.binaryOp .gt (.move ⟨8, []⟩) (.constant ⟨u8Ty, .scalar (BitVec.ofNat 128 90)⟩)) Captured.body_5.vtables =
          .ok (.bool cmpW,
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none], mem0) :=
          evalRvalueV2_binOp_ok (fun h => by cases h) rfl (evalPrim_const_u8_90 _ _ _)
            (evalBinOp_gt_uint hLtW (by decide))
        have s_1_3 : evalStepV2 p (stateV2 (frameV2 5 1 3
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate none, .immediate (some (.scalar sW)), .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
          .step (stateV2 (frameV2 5 1 4
            [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
             .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
             .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
          evalStepV2_assign_local rfl rfl rfl rfl hRvW
            (writePlaceDestV2_immediate_ok (by cases cmpW <;> rfl) rfl rfl)
        cases hCW : cmpW with
        | false =>
          have hEv : evac = secOutcome := by dsimp only [evac, cmpW] at hCW ⊢; rw [hHasW, hCW]; rfl
          rw [hEv]
          have s_1_term : evalStepV2 p (stateV2 (frameV2 5 1 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 3 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [hCW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 3) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_3_term : evalStepV2 p (stateV2 (frameV2 5 3 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 4 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
            evalStepV2_goto rfl rfl rfl rfl rfl
          exact runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
            (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_3
            (runsV2_step s_1_term (runsV2_step s_3_0 (runsV2_step s_3_term
            (hFromBb4 (.immediate none) rfl)))))))))))
        | true =>
          have hEv : evac = true := by dsimp only [evac, cmpW] at hCW ⊢; rw [hHasW, hCW]; rfl
          rw [hEv]
          have s_1_term : evalStepV2 p (stateV2 (frameV2 5 1 4
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate (some (.bool cmpW)), .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 2 0
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) := by
            rw [hCW]; exact Anneal.MirSymExec.V2.evalStepV2_switchInt_bool rfl rfl rfl rfl rfl rfl rfl
          have s_2_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 2) (i := 0)
            (l := [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_1 : evalStepV2 p (stateV2 (frameV2 5 2 1
              [.immediate none, .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 2 2
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
            evalStepV2_assign_local rfl rfl rfl rfl rfl (writePlaceDestV2_immediate_ok rfl rfl rfl)
          have s_2_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 2) (i := 2)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 2) (i := 3)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_4 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem0) (defId := 5) (b := 2) (i := 4)
            (l := [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
                   .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
                   .immediate (some .unit), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none])
            rfl rfl rfl rfl rfl rfl rfl
          have s_2_term : evalStepV2 p (stateV2 (frameV2 5 2 5
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) =
            .step (stateV2 (frameV2 5 9 0
              [.immediate (some (.bool true)), .immediate (some (.bool hasWear)), .immediate (some (.scalar sW)),
               .immediate (some (.bool hasSec)), .immediate (some (.scalar sS)),
               .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead, .immediate none]) cm mem0) :=
            evalStepV2_goto rfl rfl rfl rfl rfl
          have s_9_ret : evalStepV2 p (stateV2 (frameV2 5 9 0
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
  exact ⟨fun q hV => (hCore q hV).1, by decide, fun q hV => (hCore q hV).2⟩

/-! ## 5. Top-Level Unit Verification (`Expected.claim` = `UnitTheoremV2`) -/

public theorem verify : Expected.claim := by
  have h0 := client_placements_verified
  have h1 := internal_writes_verified
  have h2 := nvme_verified
  have h3 := hdd_verified
  have h4 := health_verified
  have h5 := auto_evacuate_verified
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, rfl, fun q hV _ => h0.1 q hV⟩
    | succ d1 =>
      cases d1 with
      | zero =>
        have hEq : Captured.body_1 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, rfl, fun q hV _ => h1.1 q hV⟩
      | succ d2 =>
        cases d2 with
        | zero =>
          have hEq : Captured.body_2 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, rfl, fun q hV _ => h2.1 q hV⟩
        | succ d3 =>
          cases d3 with
          | zero =>
            have hEq : Captured.body_3 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, rfl, fun q hV _ => h3.1 q hV⟩
          | succ d4 =>
            cases d4 with
            | zero =>
              have hEq : Captured.body_4 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, rfl, fun q hV _ => h4.1 q hV⟩
            | succ d5 =>
              cases d5 with
              | zero =>
                have hEq : Captured.body_5 = body := Option.some.inj hFound
                subst hEq; exact ⟨hFound, rfl, fun q hV _ => h5.1 q hV⟩
              | succ _ => cases hFound
  · exact ⟨⟨2, Captured.body_2, rfl, by decide,
            h2.2,
            ⟨3, Captured.body_3, rfl, h3.2⟩,
            ⟨4, Captured.body_4, rfl, h4.2⟩⟩,
           ⟨0, Captured.body_0, rfl, h0.2⟩,
           ⟨1, Captured.body_1, rfl, h1.2⟩,
           ⟨5, Captured.body_5, rfl, h5.2⟩⟩

end Proof
