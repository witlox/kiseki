module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Init.Data.BitVec.Lemmas
import Spec
public import Expected
import Anneal.MirWp
import Anneal.MirWp.V2StepShield
import Anneal.MirWp.ProofErgonomics

namespace Proof

open Trusted.MirAst Trusted.MirSemantics Anneal.MirWp

private abbrev u64Ty : MirTy := .int .i64 false

private theorem checkValV2_u64_inv {v : Val} (h : checkValV2 v u64Ty = true) :
    ∃ sv : ScalarVal,
      v = .scalar sv ∧
      sv.width = .i64 ∧
      sv.signed = false ∧
      sv.wf = true ∧
      sv.bits.toNat < Nat.pow 2 64 ∧
      truncateBits .i64 sv.bits = sv.bits := by
  cases v with
  | scalar sv =>
    cases sv with
    | mk w s bits =>
      dsimp only [u64Ty, checkValV2, checkVal, Val.ty?] at h
      cases hwf : ScalarVal.wf ⟨w, s, bits⟩ with
      | false => rw [hwf] at h; cases h
      | true =>
        rw [hwf] at h
        cases w with
        | i8 | i16 | i32 | i128 | isize => cases s <;> cases h
        | i64 =>
          cases s with
          | true => cases h
          | false =>
            have hTrunc : truncateBits .i64 bits = bits := eq_of_beq hwf
            have hLt : bits.toNat < Nat.pow 2 64 := by
              rw [← hTrunc, toNat_truncateBits]
              exact Nat.mod_lt _ (by decide)
            exact ⟨⟨.i64, false, bits⟩, rfl, rfl, rfl, hwf, hLt, hTrunc⟩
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

private theorem checkVal_of_u64 {sv : ScalarVal}
    (hw : sv.width = .i64) (hs : sv.signed = false) (hwf : sv.wf = true) :
    checkVal (.scalar sv) u64Ty = true := by
  cases sv with
  | mk w s bits =>
    dsimp only at hw hs
    subst hw; subst hs
    dsimp only [u64Ty, checkVal, Val.ty?, MirTy.beq, IntWidth.beq]
    rw [hwf]
    rfl

private theorem decodeScalar_u64 {sv : ScalarVal}
    (hw : sv.width = .i64) (hs : sv.signed = false)
    (hTrunc : truncateBits .i64 sv.bits = sv.bits) :
    decodeScalar sv = Int.ofNat sv.bits.toNat := by
  cases sv with
  | mk w s bits =>
    dsimp only at hw hs hTrunc
    subst hw; subst hs
    unfold decodeScalar
    dsimp only
    rw [ite_bool_false rfl, hTrunc]

private noncomputable def mkU64 (n : Nat) : ScalarVal :=
  ⟨.i64, false, truncateBits .i64 (BitVec.ofNat 128 n)⟩

private theorem mkU64_eq_of_wf {sv : ScalarVal}
    (hw : sv.width = .i64) (hs : sv.signed = false)
    (hLt : sv.bits.toNat < Nat.pow 2 64)
    (hTrunc : truncateBits .i64 sv.bits = sv.bits) :
    mkU64 sv.bits.toNat = sv := by
  unfold mkU64
  rw [truncateBits_i64_ofNat_lt hLt]
  have hBits : BitVec.ofNat 128 sv.bits.toNat = sv.bits := by
    apply bitVec_eq_of_toNat_eq
    change Nat.mod sv.bits.toNat (Nat.pow 2 128) = sv.bits.toNat
    exact Nat.mod_eq_of_lt sv.bits.isLt
  rw [hBits]
  cases sv with
  | mk w s b =>
    dsimp only at hw hs
    subst hw; subst hs
    rfl

private theorem mkU64_props {n : Nat} (hLt : n < Nat.pow 2 64) :
    (mkU64 n).width = .i64 ∧
    (mkU64 n).signed = false ∧
    (mkU64 n).wf = true ∧
    (mkU64 n).bits.toNat = n ∧
    truncateBits .i64 (mkU64 n).bits = (mkU64 n).bits := by
  unfold mkU64
  refine ⟨rfl, rfl, scalarWf_truncateBits .i64 false (BitVec.ofNat 128 n), ?_, ?_⟩
  · rw [truncateBits_i64_ofNat_lt hLt]
    change Nat.mod n (Nat.pow 2 128) = n
    exact Nat.mod_eq_of_lt (Nat.lt_trans hLt (by decide))
  · exact truncateBits_idem .i64 _

private theorem cmpMax_u64_eq (m : MemoryState) (a b : ScalarVal)
    (hwa : a.width = .i64) (hsa : a.signed = false) (hta : truncateBits .i64 a.bits = a.bits) (hla : a.bits.toNat < Nat.pow 2 64)
    (hwb : b.width = .i64) (hsb : b.signed = false) (htb : truncateBits .i64 b.bits = b.bits) (hlb : b.bits.toNat < Nat.pow 2 64) :
    execCoreCallWithMemOutcome m (.cmpMax .i64 false)
      [(u64Ty, .scalar a), (u64Ty, .scalar b)] u64Ty =
      .ok (.scalar (mkU64 (if a.bits.toNat ≤ b.bits.toNat then b.bits.toNat else a.bits.toNat))) m := by
  unfold execCoreCallWithMemOutcome execCoreContractOpOutcome execCoreContractOpInfallible
  dsimp only
  rw [decodeScalar_u64 hwa hsa hta, decodeScalar_u64 hwb hsb htb]
  cases Decidable.em (a.bits.toNat ≤ b.bits.toNat) with
  | inl hLe =>
    have hNotLt : ¬ (Int.ofNat b.bits.toNat < Int.ofNat a.bits.toNat) := by
      intro hLt
      exact Nat.not_lt_of_ge hLe (Int.ofNat_lt.mp hLt)
    rw [decide_eq_false hNotLt, ite_prop_true hLe]
    rw [mkU64_eq_of_wf hwb hsb hlb htb]
    rfl
  | inr hLe =>
    have hLtNat : b.bits.toNat < a.bits.toNat := Nat.lt_of_not_le hLe
    have hLtInt : Int.ofNat b.bits.toNat < Int.ofNat a.bits.toNat := Int.ofNat_lt.mpr hLtNat
    rw [decide_eq_true hLtInt, ite_prop_false hLe]
    rw [mkU64_eq_of_wf hwa hsa hla hta]
    rfl

private theorem cmpMin_u64_eq (m : MemoryState) (a b : ScalarVal)
    (hwa : a.width = .i64) (hsa : a.signed = false) (hta : truncateBits .i64 a.bits = a.bits) (hla : a.bits.toNat < Nat.pow 2 64)
    (hwb : b.width = .i64) (hsb : b.signed = false) (htb : truncateBits .i64 b.bits = b.bits) (hlb : b.bits.toNat < Nat.pow 2 64) :
    execCoreCallWithMemOutcome m (.cmpMin .i64 false)
      [(u64Ty, .scalar a), (u64Ty, .scalar b)] u64Ty =
      .ok (.scalar (mkU64 (if a.bits.toNat ≤ b.bits.toNat then a.bits.toNat else b.bits.toNat))) m := by
  unfold execCoreCallWithMemOutcome execCoreContractOpOutcome execCoreContractOpInfallible
  dsimp only
  rw [decodeScalar_u64 hwa hsa hta, decodeScalar_u64 hwb hsb htb]
  cases Decidable.em (a.bits.toNat ≤ b.bits.toNat) with
  | inl hLe =>
    have hLeInt : Int.ofNat a.bits.toNat ≤ Int.ofNat b.bits.toNat := Int.ofNat_le.mpr hLe
    rw [decide_eq_true hLeInt, ite_prop_true hLe]
    rw [mkU64_eq_of_wf hwa hsa hla hta]
    rfl
  | inr hLe =>
    have hNotLeInt : ¬ (Int.ofNat a.bits.toNat ≤ Int.ofNat b.bits.toNat) := by
      intro hLeI
      exact hLe (Int.ofNat_le.mp hLeI)
    rw [decide_eq_false hNotLeInt, ite_prop_false hLe]
    rw [mkU64_eq_of_wf hwb hsb hlb htb]
    rfl

private theorem writePlaceV2_u64_local {bodyLocals : List MirTy} {locals l2 : List LocalSlot}
    {mem : MemoryState} {lid : LocalId} {sv : ScalarVal} {optOld : Option Val}
    (hTy : Trusted.MirSemantics.getElem? bodyLocals lid = some u64Ty)
    (hCheck : checkVal (.scalar sv) u64Ty = true)
    (hSlot : Trusted.MirSemantics.getElem? locals lid = some (.immediate optOld))
    (hSet : setElem? locals lid (.immediate (some (.scalar sv))) = some l2) :
    writePlaceV2 bodyLocals locals mem ⟨lid, []⟩ u64Ty (.scalar sv) = .ok (l2, mem) := by
  unfold writePlaceV2 resolvePlaceDestV2
  rw [hTy]
  dsimp only
  exact writePlaceDestV2_immediate_ok hCheck hSlot hSet

private theorem div_u64_eq (a d : ScalarVal)
    (hwa : a.width = .i64) (hsa : a.signed = false) (hta : truncateBits .i64 a.bits = a.bits) (hla : a.bits.toNat < Nat.pow 2 64)
    (hwd : d.width = .i64) (hsd : d.signed = false) (htd : truncateBits .i64 d.bits = d.bits)
    (hPos : 0 < d.bits.toNat) :
    evalBinOp .div (.scalar a) (.scalar d) =
      .ok (.scalar (mkU64 (a.bits.toNat / d.bits.toNat))) := by
  unfold evalBinOp
  dsimp only
  rw [hwa, hsa, hwd, hsd]
  rw [decodeScalar_u64 hwa hsa hta, decodeScalar_u64 hwd hsd htd]
  unfold evalArithOp
  have hNeZ : (Int.ofNat d.bits.toNat == 0) = false := by
    cases h : d.bits.toNat with
    | zero => rw [h] at hPos; exact absurd hPos (Nat.lt_irrefl 0)
    | succ _ => rfl
  rw [hNeZ]
  dsimp only [intTdiv, truncateScalar, mkU64]
  have hBv : bvOfInt 128 (Int.ofNat (Nat.div a.bits.toNat d.bits.toNat)) =
      BitVec.ofNat 128 (a.bits.toNat / d.bits.toNat) := by
    unfold bvOfInt intEmod
    dsimp only [Int.natAbs]
    apply bitVec_eq_of_toNat_eq
    exact Nat.mod_mod (a.bits.toNat / d.bits.toNat) (Nat.pow 2 128)
  rw [hBv]
  have hAndF : ∀ b : Bool, (b && false) = false := fun b => by cases b <;> rfl
  change (if ((decide (Int.ofNat (a.bits.toNat.div d.bits.toNat) < 0) ||
      decide (Int.ofNat (a.bits.toNat.div d.bits.toNat) ≥ 2 ^ 128) ||
      (truncateBits .i64 (BitVec.ofNat 128 (a.bits.toNat / d.bits.toNat)) !=
        BitVec.ofNat 128 (a.bits.toNat / d.bits.toNat))) && false) = true then
      Except.error FaultKind.undefined
    else
      Except.ok (Val.scalar (mkU64 (a.bits.toNat / d.bits.toNat)))) =
    Except.ok (Val.scalar (mkU64 (a.bits.toNat / d.bits.toNat)))
  rw [ite_bool_false (hAndF _)]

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

/-- Pure domain proof (`DomainProof`) bridging the computed scalar result to the
    declarative relational specification `Spec.SatisfiesISF1`. -/
private theorem clamp_satisfies_ISF1 (avail proj floor ceil : Nat)
    (hRange : floor ≤ ceil) :
    let denom := if proj ≤ 1 then 1 else proj
    let raw := avail / denom
    let cap := if raw ≤ ceil then raw else ceil
    let res := if cap ≤ floor then floor else cap
    Spec.SatisfiesISF1 avail proj floor ceil res := by
  dsimp only
  have hDenomEq : ∀ (hPos : 0 < proj), (if proj ≤ 1 then 1 else proj) = proj := by
    intro hPos
    cases proj with
    | zero => exact absurd hPos (Nat.lt_irrefl 0)
    | succ k =>
      cases k with
      | zero => rfl
      | succ m =>
        have hNotLe : ¬ (m + 1 + 1 ≤ 1) := fun h =>
          Nat.not_lt_zero m (Nat.lt_of_succ_le (Nat.le_of_succ_le_succ h))
        exact ite_prop_false hNotLe
  have hClampProps : ∀ (q : Nat),
      let cap := if q ≤ ceil then q else ceil
      let res := if cap ≤ floor then floor else cap
      floor ≤ res ∧
      res ≤ ceil ∧
      (floor ≤ q → q ≤ ceil → res = q) ∧
      (q ≤ floor → res = floor) ∧
      (ceil ≤ q → res = ceil) := by
    intro q
    dsimp only
    cases Decidable.em (q ≤ ceil) with
    | inl hQC =>
      rw [ite_prop_true hQC]
      cases Decidable.em (q ≤ floor) with
      | inl hQF =>
        rw [ite_prop_true hQF]
        refine ⟨Nat.le_refl floor, hRange, ?_, fun _ => rfl, ?_⟩
        · intro hFQ _
          exact Nat.le_antisymm hFQ hQF
        · intro hCQ
          have hQE : q = ceil := Nat.le_antisymm hQC hCQ
          have hCE : ceil = floor := Nat.le_antisymm (hQE ▸ hQF) hRange
          exact hCE.symm
      | inr hNotQF =>
        rw [ite_prop_false hNotQF]
        have hFQ : floor ≤ q := Nat.le_of_not_le hNotQF
        refine ⟨hFQ, hQC, fun _ _ => rfl, ?_, ?_⟩
        · intro hQF
          exact absurd hQF hNotQF
        · intro hCQ
          exact Nat.le_antisymm hQC hCQ
    | inr hNotQC =>
      rw [ite_prop_false hNotQC]
      have hCQ : ceil ≤ q := Nat.le_of_not_le hNotQC
      cases Decidable.em (ceil ≤ floor) with
      | inl hCF =>
        rw [ite_prop_true hCF]
        have hFC : floor = ceil := Nat.le_antisymm hRange hCF
        refine ⟨Nat.le_refl floor, hRange, ?_, ?_, fun _ => hFC⟩
        · intro _ hQC
          exact absurd hQC hNotQC
        · intro _
          rfl
      | inr hNotCF =>
        rw [ite_prop_false hNotCF]
        refine ⟨hRange, Nat.le_refl ceil, ?_, ?_, fun _ => rfl⟩
        · intro _ hQC
          exact absurd hQC hNotQC
        · intro hQF
          exact absurd (Nat.le_trans hCQ hQF) hNotCF
  have hMain := hClampProps (avail / (if proj ≤ 1 then 1 else proj))
  dsimp only at hMain
  refine ⟨hMain.1, hMain.2.1, ?_, ?_, ?_, ?_⟩
  · intro hPos hLo hHi
    have hP := hClampProps (avail / proj)
    dsimp only at hP
    rw [hDenomEq hPos]
    exact hP.2.2.1 hLo hHi
  · intro hPos hLo
    have hP := hClampProps (avail / proj)
    dsimp only at hP
    rw [hDenomEq hPos]
    exact hP.2.2.2.1 hLo
  · intro hPos hHi
    have hP := hClampProps (avail / proj)
    dsimp only at hP
    rw [hDenomEq hPos]
    exact hP.2.2.2.2 hHi
  · intro hZero
    subst hZero
    have hD1 : avail / (if 0 ≤ 1 then 1 else 0) = avail := Nat.div_one avail
    have hP := hClampProps avail
    dsimp only at hP
    rw [hD1]
    exact ⟨hP.2.2.1, hP.2.2.2.1, hP.2.2.2.2⟩

private theorem inlineThreshold_run (q : Query)
    (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
    (Spec.validConfigPre q →
      match q.args with
      | [.scalar sAvail, .scalar sProj, .scalar sFloor, .scalar sCeil] =>
        WellFormedV2 (entryProgForBody Captured.program 0) q ∧
        (¬ DivergesV2 (entryProgForBody Captured.program 0) q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧
          sOut.signed = false ∧
          sOut.wf = true ∧
          Spec.SatisfiesISF1
            sAvail.bits.toNat sProj.bits.toNat sFloor.bits.toNat sCeil.bits.toNat
            sOut.bits.toNat ∧
          BehaviorV2 (entryProgForBody Captured.program 0) q
            (.returned ⟨.scalar sOut, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody Captured.program 0) q
            (fun out => out = .returned ⟨.scalar sOut, q.callerMem⟩)
      | _ => False) := by
  have hCM : validCallerMemory q.callerMem = true := hValid.1
  have hMatch : checkArgsMatchV2 q.args [u64Ty, u64Ty, u64Ty, u64Ty] = true := hValid.2.1
  let ⟨v1, r1, hr0, hc1, hm1⟩ := checkArgsMatchV2_cons hMatch
  let ⟨v2, r2, hr1, hc2, hm2⟩ := checkArgsMatchV2_cons hm1
  let ⟨v3, r3, hr2, hc3, hm3⟩ := checkArgsMatchV2_cons hm2
  let ⟨v4, r4, hr3, hc4, hm4⟩ := checkArgsMatchV2_cons hm3
  have hr4 : r4 = [] := checkArgsMatchV2_nil hm4
  let ⟨s1, hv1, hw1, hs1, hwf1, hlt1, ht1⟩ := checkValV2_u64_inv hc1
  let ⟨s2, hv2, hw2, hs2, hwf2, hlt2, ht2⟩ := checkValV2_u64_inv hc2
  let ⟨s3, hv3, hw3, hs3, hwf3, hlt3, ht3⟩ := checkValV2_u64_inv hc3
  let ⟨s4, hv4, hw4, hs4, hwf4, hlt4, ht4⟩ := checkValV2_u64_inv hc4
  have hArgs : q.args = [.scalar s1, .scalar s2, .scalar s3, .scalar s4] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv1, hv2, hv3, hv4]
  let ctx : BodyCtx := ⟨Captured.program, 0, Captured.body_0⟩
  have hInit := ctx.initStateV2_ok_frameV2 rfl rfl hValid
  rw [hArgs] at hInit
  let cm := q.callerMem
  let mem := entryMemoryWithCaller cm
  let p := entryProgForBody Captured.program 0
  let oneSv : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 1⟩
  have hOneLt : oneSv.bits.toNat < Nat.pow 2 64 := by decide
  have hOneT : truncateBits .i64 oneSv.bits = oneSv.bits := by decide
  let denomNat := if s2.bits.toNat ≤ 1 then 1 else s2.bits.toNat
  let sDenom := mkU64 denomNat
  have hDenomLt : denomNat < Nat.pow 2 64 := by
    unfold denomNat
    cases Decidable.em (s2.bits.toNat ≤ 1) with
    | inl h => rw [ite_prop_true h]; decide
    | inr h => rw [ite_prop_false h]; exact hlt2
  have ⟨hDW, hDS, hDWf, hDToNat, hDT⟩ := mkU64_props hDenomLt
  have hDenomSBitsLt : sDenom.bits.toNat < Nat.pow 2 64 := hDToNat.symm ▸ hDenomLt
  have hDenomPos : 0 < sDenom.bits.toNat := by
    rw [hDToNat]
    unfold denomNat
    cases Decidable.em (s2.bits.toNat ≤ 1) with
    | inl h => rw [ite_prop_true h]; decide
    | inr h =>
      rw [ite_prop_false h]
      exact Nat.lt_trans Nat.zero_lt_one (Nat.lt_of_not_le h)
  let rawNat := s1.bits.toNat / denomNat
  let sRaw := mkU64 rawNat
  have hRawLt : rawNat < Nat.pow 2 64 :=
    Nat.lt_of_le_of_lt (Nat.div_le_self _ _) hlt1
  have ⟨hRW, hRS, hRWf, hRToNat, hRT⟩ := mkU64_props hRawLt
  have hRawSBitsLt : sRaw.bits.toNat < Nat.pow 2 64 := hRToNat.symm ▸ hRawLt
  let capNat := if rawNat ≤ s4.bits.toNat then rawNat else s4.bits.toNat
  let sCap := mkU64 capNat
  have hCapLt : capNat < Nat.pow 2 64 := by
    unfold capNat
    cases Decidable.em (rawNat ≤ s4.bits.toNat) with
    | inl h => rw [ite_prop_true h]; exact hRawLt
    | inr h => rw [ite_prop_false h]; exact hlt4
  have ⟨hCW, hCS, hCWf, hCToNat, hCT⟩ := mkU64_props hCapLt
  have hCapSBitsLt : sCap.bits.toNat < Nat.pow 2 64 := hCToNat.symm ▸ hCapLt
  let resNat := if capNat ≤ s3.bits.toNat then s3.bits.toNat else capNat
  let sRes := mkU64 resNat
  have hResLt : resNat < Nat.pow 2 64 := by
    unfold resNat
    cases Decidable.em (capNat ≤ s3.bits.toNat) with
    | inl h => rw [ite_prop_true h]; exact hlt3
    | inr h => rw [ite_prop_false h]; exact hCapLt
  have ⟨hResW, hResS, hResWf, hResToNat, _⟩ := mkU64_props hResLt
  have hChk1 : checkVal (.scalar s1) u64Ty = true := checkVal_of_u64 hw1 hs1 hwf1
  have hChk2 : checkVal (.scalar s2) u64Ty = true := checkVal_of_u64 hw2 hs2 hwf2
  have hChk3 : checkVal (.scalar s3) u64Ty = true := checkVal_of_u64 hw3 hs3 hwf3
  have hChk4 : checkVal (.scalar s4) u64Ty = true := checkVal_of_u64 hw4 hs4 hwf4
  have hChkD : checkVal (.scalar sDenom) u64Ty = true := checkVal_of_u64 hDW hDS hDWf
  have hChkR : checkVal (.scalar sRaw) u64Ty = true := checkVal_of_u64 hRW hRS hRWf
  have hChkC : checkVal (.scalar sCap) u64Ty = true := checkVal_of_u64 hCW hCS hCWf
  have hChkRes : checkVal (.scalar sRes) u64Ty = true := checkVal_of_u64 hResW hResS hResWf
  -- bb0
  have s_0_0 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 0) (i := 0)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .dead, .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_0_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 0) (i := 1)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate none, .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_0_2 : evalStepV2 p (stateV2 (frameV2 0 0 2
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate none, .immediate none, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 0 3
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate none, .immediate (some (.scalar s2)), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChk2 rfl rfl)
  have s_0_term : evalStepV2 p (stateV2 (frameV2 0 0 3
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate none, .immediate (some (.scalar s2)), .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 1 0
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) := by
    have hCall := cmpMax_u64_eq mem s2 oneSv hw2 hs2 ht2 hlt2 rfl rfl hOneT hOneLt
    have hOneNat : oneSv.bits.toNat = 1 := by decide
    rw [hOneNat] at hCall
    exact evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl hCall
      (writePlaceV2_u64_local rfl hChkD rfl rfl)
  -- bb1
  have s_1_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 1) (i := 0)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_1 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 1) (i := 1)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 1) (i := 2)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate none, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_3 : evalStepV2 p (stateV2 (frameV2 0 1 3
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 1 4
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChk1 rfl rfl)
  have s_1_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 1) (i := 4)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_1_5 : evalStepV2 p (stateV2 (frameV2 0 1 5
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 1 6
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChkD rfl rfl)
  have hEqZeroFalse : evalBinOp .eq (.scalar sDenom)
      (.scalar ⟨.i64, false, truncateBits .i64 (BitVec.ofNat 128 0)⟩) = .ok (.bool false) := by
    unfold evalBinOp
    dsimp only
    rw [decodeScalar_u64 hDW hDS hDT]
    have hDecZ : decodeScalar ⟨.i64, false, truncateBits .i64 (BitVec.ofNat 128 0)⟩ = 0 := by decide
    rw [hDecZ]
    have hNe : (Int.ofNat sDenom.bits.toNat == 0) = false := by
      cases hN : sDenom.bits.toNat with
      | zero => rw [hN] at hDenomPos; exact absurd hDenomPos (Nat.lt_irrefl 0)
      | succ _ => rfl
    rw [hNe]
    rfl
  have s_1_6 : evalStepV2 p (stateV2 (frameV2 0 1 6
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 1 7
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate (some (.bool false)), .dead, .dead, .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl hEqZeroFalse)
      (writePlaceDestV2_immediate_ok rfl rfl rfl)
  have s_1_term : evalStepV2 p (stateV2 (frameV2 0 1 7
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate (some (.bool false)), .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 2 0
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .dead]) cm mem) := by
    rw [evalStepV2_term rfl rfl rfl rfl]
    rfl
  -- bb2
  have hDivOp : evalBinOp .div (.scalar s1) (.scalar sDenom) = .ok (.scalar sRaw) := by
    have hDiv := div_u64_eq s1 sDenom hw1 hs1 ht1 hlt1 hDW hDS hDT hDenomPos
    rw [hDToNat] at hDiv
    exact hDiv
  have s_2_0 : evalStepV2 p (stateV2 (frameV2 0 2 0
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar sDenom)), .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 2 1
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl
      (evalRvalueV2_binOp_ok (by intro h; cases h) rfl rfl hDivOp)
      (writePlaceDestV2_immediate_ok hChkR rfl rfl)
  have s_2_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 2) (i := 1)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .immediate none, .immediate none, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_2_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 2) (i := 2)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .immediate none, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_2_3 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 2) (i := 3)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_2_4 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 2) (i := 4)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_2_5 : evalStepV2 p (stateV2 (frameV2 0 2 5
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate none, .dead, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 2 6
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sRaw)), .dead, .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChkR rfl rfl)
  have s_2_6 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 2) (i := 6)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sRaw)), .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_2_7 : evalStepV2 p (stateV2 (frameV2 0 2 7
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sRaw)), .immediate none, .dead]) cm mem) =
    .step (stateV2 (frameV2 0 2 8
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sRaw)), .immediate (some (.scalar s4)), .dead]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChk4 rfl rfl)
  have s_2_term : evalStepV2 p (stateV2 (frameV2 0 2 8
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .immediate (some (.scalar sRaw)), .immediate (some (.scalar s4)), .dead]) cm mem) =
    .step (stateV2 (frameV2 0 3 0
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .immediate none, .immediate none, .dead]) cm mem) := by
    have hCall := cmpMin_u64_eq mem sRaw s4 hRW hRS hRT hRawSBitsLt hw4 hs4 ht4 hlt4
    rw [hRToNat] at hCall
    exact evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl hCall
      (writePlaceV2_u64_local rfl hChkC rfl rfl)
  -- bb3
  have s_3_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 3) (i := 0)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .immediate none, .immediate none, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 3) (i := 1)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .immediate none, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_2 := evalStepV2_storageLive (p := p) (cm := cm) (m := mem) (defId := 0) (b := 3) (i := 2)
    (l := [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_3_3 : evalStepV2 p (stateV2 (frameV2 0 3 3
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .dead, .dead, .immediate none]) cm mem) =
    .step (stateV2 (frameV2 0 3 4
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .dead, .dead, .immediate (some (.scalar s3))]) cm mem) :=
    evalStepV2_assign_local rfl rfl rfl rfl rfl
      (writePlaceDestV2_immediate_ok hChk3 rfl rfl)
  have s_3_term : evalStepV2 p (stateV2 (frameV2 0 3 4
      [.immediate none, .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate (some (.scalar sCap)), .dead, .dead, .immediate (some (.scalar s3))]) cm mem) =
    .step (stateV2 (frameV2 0 4 0
      [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .dead, .dead, .immediate none]) cm mem) := by
    have hCall := cmpMax_u64_eq mem sCap s3 hCW hCS hCT hCapSBitsLt hw3 hs3 ht3 hlt3
    rw [hCToNat] at hCall
    exact evalStepV2_coreCall_contract_ok (callers := []) rfl rfl rfl rfl rfl rfl rfl rfl hCall
      (writePlaceV2_u64_local rfl hChkRes rfl rfl)
  -- bb4
  have s_4_0 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 4) (i := 0)
    (l := [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .dead, .dead, .immediate none])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_1 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 4) (i := 1)
    (l := [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .immediate none, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_2 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 4) (i := 2)
    (l := [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .immediate (some (.scalar sRaw)), .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_3 := evalStepV2_storageDead (p := p) (cm := cm) (m := mem) (defId := 0) (b := 4) (i := 3)
    (l := [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
           .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
           .immediate (some (.scalar sDenom)), .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead])
    rfl rfl rfl rfl rfl rfl rfl
  have s_4_ret : evalStepV2 p (stateV2 (frameV2 0 4 4
      [.immediate (some (.scalar sRes)), .immediate (some (.scalar s1)), .immediate (some (.scalar s2)),
       .immediate (some (.scalar s3)), .immediate (some (.scalar s4)),
       .dead, .dead, .dead, .dead, .dead, .immediate none, .dead, .dead, .dead, .dead]) cm mem) =
    .done (.returned ⟨.scalar sRes, cm⟩) :=
    evalStepV2_return_entry_ok hCM rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  have hRuns : RunsV2 p (fun o => o = .returned ⟨.scalar sRes, cm⟩)
      (stateV2 (frameV2 0 0 0 (initLocalsLoop Captured.body_0
        [.scalar s1, .scalar s2, .scalar s3, .scalar s4] 0 Captured.body_0.locals)) cm mem) :=
    runsV2_step s_0_0 (runsV2_step s_0_1 (runsV2_step s_0_2 (runsV2_step s_0_term
    (runsV2_step s_1_0 (runsV2_step s_1_1 (runsV2_step s_1_2 (runsV2_step s_1_3
    (runsV2_step s_1_4 (runsV2_step s_1_5 (runsV2_step s_1_6 (runsV2_step s_1_term
    (runsV2_step s_2_0 (runsV2_step s_2_1 (runsV2_step s_2_2 (runsV2_step s_2_3
    (runsV2_step s_2_4 (runsV2_step s_2_5 (runsV2_step s_2_6 (runsV2_step s_2_7
    (runsV2_step s_2_term
    (runsV2_step s_3_0 (runsV2_step s_3_1 (runsV2_step s_3_2 (runsV2_step s_3_3
    (runsV2_step s_3_term
    (runsV2_step s_4_0 (runsV2_step s_4_1 (runsV2_step s_4_2 (runsV2_step s_4_3
    (runsV2_done s_4_ret rfl))))))))))))))))))))))))))))))
  let ⟨_, hExecProg⟩ := execProgV2_of_runsV2 hInit hRuns
  let ⟨hWf, hBeh, hTerm, hPost⟩ := spec_and_behaviorV2_of_exec_eq hExecProg
  refine ⟨hWf, fun hPre => ?_⟩
  unfold Spec.validConfigPre at hPre
  rw [hArgs] at hPre ⊢
  dsimp only at hPre ⊢
  have hISF1 : Spec.SatisfiesISF1 s1.bits.toNat s2.bits.toNat s3.bits.toNat s4.bits.toNat sRes.bits.toNat := by
    rw [hResToNat]
    exact clamp_satisfies_ISF1 s1.bits.toNat s2.bits.toNat s3.bits.toNat s4.bits.toNat hPre
  exact ⟨hWf, hTerm, sRes, hResW, hResS, hResWf, hISF1, hBeh, hPost _ rfl⟩

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro defId body hFound
    cases defId with
    | zero =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst hEq
      refine ⟨hFound, rfl, fun q hValid _ => ?_⟩
      exact (inlineThreshold_run q hValid).1
    | succ _ => cases hFound
  · refine ⟨rfl, fun q hValid hPre => ?_⟩
    exact (inlineThreshold_run q hValid).2 hPre

end Proof
