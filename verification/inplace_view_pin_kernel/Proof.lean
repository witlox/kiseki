module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Spec
public import Expected
import Anneal.MirWp
import Anneal.MirSymExec.SymTree

namespace Proof

open Trusted.MirAst Trusted.MirSemantics
open Anneal.MirWp Anneal.MirTotal Anneal.MirSymExec Anneal.MirSymExecCall Anneal.MirSymExec.SymTree

private theorem toNat_lt_modulus_of_trunc {w : IntWidth} {b : BitVec 128}
    (h : truncateBits w b = b) : b.toNat < intWidthModulus w := by
  rw [← h, toNat_truncateBits]
  exact Nat.mod_lt _ (intWidth_modulus_pos w)

private theorem symScalar_var_eval (env : SymEnv) (id : Nat) (w : IntWidth) (b : BitVec 128)
    (hEnv : env id = .scalar ⟨w, false, b⟩) (hTr : truncateBits w b = b) :
    (SymScalar.var id w false).eval env = ⟨w, false, b⟩ := by
  dsimp only [SymScalar.eval]
  rw [hEnv]
  dsimp only
  rw [truncateBitsComp_eq, hTr]

private theorem symVal_var_eval (env : SymEnv) (id : Nat) (w : IntWidth) (b : BitVec 128)
    (hEnv : env id = .scalar ⟨w, false, b⟩) (hTr : truncateBits w b = b) :
    (SymVal.scalar (.var id w false)).eval env = .scalar ⟨w, false, b⟩ :=
  congrArg Val.scalar (symScalar_var_eval env id w b hEnv hTr)

private theorem symBool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymBool.var id).eval env = b := by
  dsimp only [SymBool.eval]
  rw [hEnv]

private theorem symVal_bool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymVal.bool (.var id)).eval env = .bool b :=
  congrArg Val.bool (symBool_var_eval env id b hEnv)

private theorem symScalar_lit_eval_uint (env : SymEnv) (w : IntWidth) (b : BitVec 128)
    (hLt : b.toNat < intWidthModulus w) :
    (SymScalar.lit ⟨w, false, b⟩).eval env = ⟨w, false, b⟩ := by
  dsimp only [SymScalar.eval]
  rw [truncateBitsComp_eq, truncateBits_of_toNat_lt hLt]

private theorem symBool_cmp_gt_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .gt l r).eval env = decide (b2.toNat < b1.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).2.2.2.2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b2.toNat < b1.toNat) with
  | true => exact decide_eq_true (Int.ofNat_lt.mpr (of_decide_eq_true hCmp))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_lt.mp h))

private theorem symBool_cmp_lt_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .lt l r).eval env = decide (b1.toNat < b2.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).2.2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b1.toNat < b2.toNat) with
  | true => exact decide_eq_true (Int.ofNat_lt.mpr (of_decide_eq_true hCmp))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_lt.mp h))

private theorem symBool_cmp_le_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .le l r).eval env = decide (b1.toNat ≤ b2.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).2.2.2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b1.toNat ≤ b2.toNat) with
  | true => exact decide_eq_true (Int.ofNat_le.mpr (of_decide_eq_true hCmp))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_le.mp h))

private theorem symBool_cmp_ge_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .ge l r).eval env = decide (b2.toNat ≤ b1.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).2.2.2.2.2,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b2.toNat ≤ b1.toNat) with
  | true => exact decide_eq_true (Int.ofNat_le.mpr (of_decide_eq_true hCmp))
  | false => exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_le.mp h))

private theorem symBool_cmp_eq_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .eq l r).eval env = decide (b1.toNat = b2.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b1.toNat = b2.toNat) with
  | true =>
    have hEq := of_decide_eq_true hCmp
    exact int_beq_iff_eq.mpr (congrArg Int.ofNat hEq)
  | false =>
    have hNe := of_decide_eq_false hCmp
    cases hBeq : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) with
    | false => rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (int_beq_iff_eq.mp hBeq)))

private theorem symScalar_sub_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w)
    (hLe : b2.toNat ≤ b1.toNat) :
    (SymScalar.binOp .sub l r).eval env =
      ⟨w, false, BitVec.ofNat 128 (b1.toNat - b2.toNat)⟩ := by
  dsimp only [SymScalar.eval]
  rw [hL, hR, evalBinOpComp_eq, evalBinOp_sub_unsigned_eq w h1 h2]
  dsimp only
  have hb2M : b2.toNat ≤ intWidthModulus w := Nat.le_of_lt h2
  have e1 : b1.toNat + (intWidthModulus w - b2.toNat) =
      (b1.toNat - b2.toNat) + b2.toNat + (intWidthModulus w - b2.toNat) := by
    rw [Nat.sub_add_cancel hLe]
  have e2 : (b1.toNat - b2.toNat) + b2.toNat + (intWidthModulus w - b2.toNat) =
      (b1.toNat - b2.toNat) + intWidthModulus w := by
    rw [Nat.add_assoc, Nat.add_comm b2.toNat, Nat.sub_add_cancel hb2M]
  have hSubLt : b1.toNat - b2.toNat < intWidthModulus w :=
    Nat.lt_of_le_of_lt (Nat.sub_le _ _) h1
  have hModEq : Nat.mod (b1.toNat + (intWidthModulus w - b2.toNat)) (intWidthModulus w) =
      b1.toNat - b2.toNat := by
    change (b1.toNat + (intWidthModulus w - b2.toNat)) % intWidthModulus w = b1.toNat - b2.toNat
    rw [e1.trans e2, Nat.add_mod_right, Nat.mod_eq_of_lt hSubLt]
  rw [hModEq]

/-! ## 1. `clamp_pin_ttl_ms` (`body_0`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeClampTtl : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 48
      (symProgEntry 0 Captured.body_0 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem clamp_ttl_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.ClampTtlContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sReq, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIV4ClampTtl sReq.bits.toNat sMax.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n => match n with | 0 => .scalar ⟨.i64, false, b0⟩ | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_0 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sOut : ScalarVal := if decide (b1.toNat < b0.toNat) then ⟨.i64, false, b1⟩ else ⟨.i64, false, b0⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .scalar sOut) treeClampTtl := by
      dsimp only [treeClampTtl, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hF
        have hN : ¬ (decide (b1.toNat < b0.toNat) = true) := by rw [hF]; decide
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [hEv0, ite_prop_false hN]
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [hEv1, ite_prop_true hT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeClampTtl) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom : sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
        Spec.SatisfiesIV4ClampTtl b0.toNat b1.toNat sOut.bits.toNat := by
      dsimp only [sOut, Spec.SatisfiesIV4ClampTtl]
      cases hGt : decide (b1.toNat < b0.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := of_decide_eq_true hGt
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr1,
          Nat.le_refl _, fun hLe => False.elim (Nat.not_le_of_gt hp hLe), fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hLe := Nat.le_of_not_lt (of_decide_eq_false hGt)
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr0,
          hLe, fun _ => rfl, fun hLt => False.elim (Nat.not_lt_of_ge hLe hLt)⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `is_pin_expired` (`body_1`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treePinExpired : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem pin_expired_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.PinExpiredContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sAcq, .scalar sTtl, .scalar sNow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exp : Bool,
          Spec.SatisfiesIV4Expired sAcq.bits.toNat sTtl.bits.toNat sNow.bits.toNat exp ∧
          Behavior ep q (.returned ⟨.bool exp, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exp, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_1 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let exp : Bool :=
      if decide (b2.toNat ≤ b0.toNat) then false else decide (b1.toNat < b2.toNat - b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool exp) treePinExpired := by
      dsimp only [treePinExpired, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_le_uint hEv2 hEv0 hM2 hM0] at hF
        have hN : ¬ (decide (b2.toNat ≤ b0.toNat) = true) := by rw [hF]; decide
        have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hF))
        have hSub := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
        have hSubLt : b2.toNat - b0.toNat < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        have hSubToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat = b2.toNat - b0.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
        have hSubM : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact hSubLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, exp]
        rw [ite_prop_false hN]
        have hCmp := symBool_cmp_gt_uint hSub hEv1 hSubM hM1
        rw [hSubToNat] at hCmp
        rw [hCmp]
      · rw [symBool_cmp_le_uint hEv2 hEv0 hM2 hM0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, exp]
        rw [ite_prop_true hT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treePinExpired) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV4Expired b0.toNat b1.toNat b2.toNat exp := by
      dsimp only [Spec.SatisfiesIV4Expired, exp]
      cases hLe : decide (b2.toNat ≤ b0.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := of_decide_eq_true hLe
        exact ⟨fun h => (by cases h),
               fun hLt => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp (Nat.le_add_right _ _)) hLt)⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hAcqLe : b0.toNat ≤ b2.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hLe))
        refine ⟨fun h => ?_, fun h => ?_⟩
        · have hGt := of_decide_eq_true h
          have hAdd := Nat.add_lt_add_left hGt b0.toNat
          rw [Nat.add_sub_of_le hAcqLe] at hAdd
          exact hAdd
        · apply decide_eq_true
          cases Nat.lt_or_ge b1.toNat (b2.toNat - b0.toNat) with
          | inl hLt => exact hLt
          | inr hGe =>
            have hAdd := Nat.add_le_add_left hGe b0.toNat
            rw [Nat.add_sub_of_le hAcqLe] at hAdd
            exact False.elim (Nat.not_lt_of_ge hAdd h)
    exact ⟨hRes.1, hRes.2.2.1, exp, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `pin_protects_sequence` (`body_2`) -/

private noncomputable def protectsArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .bool (.var 1), .scalar (.var 2 .i64 false)]

private noncomputable def treeProtects : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 48
      (symProgEntry 2 Captured.body_2 protectsArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem pin_protects_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.PinProtectsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sPos, .bool exp, .scalar sCand] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ prot : Bool,
          Spec.SatisfiesIV4Protects sPos.bits.toNat exp sCand.bits.toNat prot ∧
          Behavior ep q (.returned ⟨.bool prot, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool prot, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨exp, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool exp, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .bool exp
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 exp rfl
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : protectsArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool exp, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [protectsArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_bool_var_eval env 1 exp rfl,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_2 (protectsArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let prot : Bool := (!exp) && decide (b2.toNat ≤ b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool prot) treeProtects := by
      dsimp only [treeProtects, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [e1] at hF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, prot]
        rw [hF, symBool_cmp_le_uint hEv2 hEv0 hM2 hM0]; rfl
      · rw [e1] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, prot]
        rw [hT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeProtects) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV4Protects b0.toNat exp b2.toNat prot := by
      dsimp only [Spec.SatisfiesIV4Protects, prot]
      cases exp with
      | true => exact ⟨fun _ => rfl, ⟨fun h => (by cases h), fun h => (by cases h.1)⟩⟩
      | false =>
        exact ⟨fun h => (by cases h),
               ⟨fun h => ⟨rfl, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, prot, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `is_within_staleness_bound` (`body_3`) -/

private noncomputable def treeStaleness : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem staleness_ok_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.StalenessOkContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sLast, .scalar sNow, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIV3Staleness sLast.bits.toNat sNow.bits.toNat sMax.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_3 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b1.toNat ≤ b0.toNat) then true else decide (b1.toNat - b0.toNat ≤ b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeStaleness := by
      dsimp only [treeStaleness, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hF
        have hN : ¬ (decide (b1.toNat ≤ b0.toNat) = true) := by rw [hF]; decide
        have hLe : b0.toNat ≤ b1.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hF))
        have hSub := symScalar_sub_uint hEv1 hEv0 hM1 hM0 hLe
        have hSubLt : b1.toNat - b0.toNat < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
        have hSubToNat : (BitVec.ofNat 128 (b1.toNat - b0.toNat)).toNat = b1.toNat - b0.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
        have hSubM : (BitVec.ofNat 128 (b1.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact hSubLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_false hN]
        have hCmp := symBool_cmp_le_uint hSub hEv2 hSubM hM2
        rw [hSubToNat] at hCmp
        rw [hCmp]
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeStaleness) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV3Staleness b0.toNat b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesIV3Staleness, ok]
      cases hLe : decide (b1.toNat ≤ b0.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := of_decide_eq_true hLe
        exact ⟨fun _ => Nat.le_trans hp (Nat.le_add_right _ _), fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hLastLe : b0.toNat ≤ b1.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hLe))
        refine ⟨fun h => ?_, fun h => ?_⟩
        · have hSubLe := of_decide_eq_true h
          have hAdd := Nat.add_le_add_left hSubLe b0.toNat
          rw [Nat.add_sub_of_le hLastLe] at hAdd
          exact hAdd
        · apply decide_eq_true
          have hSub := Nat.sub_le_sub_right h b0.toNat
          rw [Nat.add_sub_cancel_left] at hSub
          exact hSub
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `next_view_watermark` (`body_4`) -/

private noncomputable def treeWatermark : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 48
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_watermark_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.NextWatermarkContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sCurr, .scalar sPos] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIV2Watermark sCurr.bits.toNat sPos.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n => match n with | 0 => .scalar ⟨.i64, false, b0⟩ | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_4 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sNext : ScalarVal := if decide (b0.toNat < b1.toNat) then ⟨.i64, false, b1⟩ else ⟨.i64, false, b0⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sNext) treeWatermark := by
      dsimp only [treeWatermark, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_gt_uint hEv1 hEv0 hM1 hM0] at hF
        have hN : ¬ (decide (b0.toNat < b1.toNat) = true) := by rw [hF]; decide
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sNext]
        rw [hEv0, ite_prop_false hN]
      · rw [symBool_cmp_gt_uint hEv1 hEv0 hM1 hM0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sNext]
        rw [hEv1, ite_prop_true hT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeWatermark) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom : sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
        Spec.SatisfiesIV2Watermark b0.toNat b1.toNat sNext.bits.toNat := by
      dsimp only [sNext, Spec.SatisfiesIV2Watermark]
      cases hGt : decide (b0.toNat < b1.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := Nat.le_of_lt (of_decide_eq_true hGt)
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr1, hp, Nat.le_refl _, Or.inr rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hLe := Nat.le_of_not_lt (of_decide_eq_false hGt)
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr0, Nat.le_refl _, hLe, Or.inl rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, sNext, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `next_view_state_on_advance` (`body_5`) -/

private noncomputable def viewStateArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeViewState : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 viewStateArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_view_state_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.NextViewStateContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sState, .scalar sWm] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i8 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIV1State sState.bits.toNat sWm.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n => match n with | 0 => .scalar ⟨.i8, false, b0⟩ | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : viewStateArgs.map (SymVal.eval env) =
        [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [viewStateArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_5 (viewStateArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let nextCode : Nat :=
      if decide (b0.toNat = 2) then 2
      else if decide (b0.toNat = 0) then (if decide (0 < b1.toNat) then 1 else 0)
      else if decide (b0.toNat = 1) then 1
      else 2
    let sNext : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 nextCode⟩
    have hCodeLe2 : nextCode ≤ 2 := by
      dsimp only [nextCode]
      cases decide (b0.toNat = 2) with
      | true => rw [ite_prop_true rfl]; decide
      | false =>
        rw [ite_prop_false (by decide)]
        cases decide (b0.toNat = 0) with
        | true =>
          rw [ite_prop_true rfl]
          cases decide (0 < b1.toNat) with
          | true => rw [ite_prop_true rfl]; decide
          | false => rw [ite_prop_false (by decide)]; decide
        | false =>
          rw [ite_prop_false (by decide)]
          cases decide (b0.toNat = 1) with
          | true => rw [ite_prop_true rfl]; decide
          | false => rw [ite_prop_false (by decide)]; decide
    have hCodeLtM : nextCode < intWidthModulus .i8 := Nat.lt_of_le_of_lt hCodeLe2 (by decide)
    have hCodeToNat : sNext.bits.toNat = nextCode :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hCodeLtM (by decide))
    have hCodeWf : sNext.wf = true := by
      dsimp only [ScalarVal.wf, sNext]
      have hBLt : (BitVec.ofNat 128 nextCode).toNat < intWidthModulus .i8 := by
        rw [hCodeToNat]; exact hCodeLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .scalar sNext) treeViewState := by
      dsimp only [treeViewState, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0_8 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1_8 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2_8 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hL0_64 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
      · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2_8) hM0 hL2_8
        rw [hTr2_8, hEq2, hBv2] at hF2
        have hn2 : ¬ (decide (b0.toNat = 2) = true) := by rw [hF2]; decide
        refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
        · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0_8) hM0 hL0_8
          rw [hTr0_8, hEq0, hBv0] at hF0
          have hn0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hF0]; decide
          refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
          · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1_8) hM0 hL1_8
            rw [hTr1_8, hEq1, hBv1] at hF1
            have hn1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hF1]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sNext, nextCode]
            rw [ite_prop_false hn2, ite_prop_false hn0, ite_prop_false hn1]; rfl
          · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1_8) hM0 hL1_8
            rw [hTr1_8, hEq1, hBv1] at hT1
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sNext, nextCode]
            rw [ite_prop_false hn2, ite_prop_false hn0, ite_prop_true hT1]; rfl
        · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0_8) hM0 hL0_8
          rw [hTr0_8, hEq0, hBv0] at hT0
          refine ⟨fun hFWm => ?_, fun hTWm => ?_⟩
          · have hGt := symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0_64) hM1 hL0_64
            rw [hTr0_64, hGt, hBv0] at hFWm
            have hnWm : ¬ (decide (0 < b1.toNat) = true) := by rw [hFWm]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sNext, nextCode]
            rw [ite_prop_false hn2, ite_prop_true hT0, ite_prop_false hnWm]; rfl
          · have hGt := symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0_64) hM1 hL0_64
            rw [hTr0_64, hGt, hBv0] at hTWm
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sNext, nextCode]
            rw [ite_prop_false hn2, ite_prop_true hT0, ite_prop_true hTWm]; rfl
      · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2_8) hM0 hL2_8
        rw [hTr2_8, hEq2, hBv2] at hT2
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sNext, nextCode]
        rw [ite_prop_true hT2]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeViewState) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV1State b0.toNat b1.toNat sNext.bits.toNat := by
      rw [hCodeToNat]
      dsimp only [Spec.SatisfiesIV1State, nextCode]
      refine ⟨fun h2 => by rw [h2]; rfl,
              fun h1 => by rw [h1]; rfl,
              fun h0 => ?_,
              fun hGt2 => ?_⟩
      · have h02 : ¬ (decide (0 = 2) = true) := by decide
        have h00 : decide (0 = 0) = true := rfl
        rw [h0, ite_prop_false h02, ite_prop_true h00]
        exact ⟨fun hw0 => by rw [hw0]; rfl,
               fun hwPos => by rw [ite_prop_true (decide_eq_true hwPos)]⟩
      · have hn2 : ¬ (decide (b0.toNat = 2) = true) :=
          fun h => Nat.ne_of_gt hGt2 (of_decide_eq_true h)
        have hn0 : ¬ (decide (b0.toNat = 0) = true) :=
          fun h => Nat.ne_of_gt (Nat.lt_trans (by decide : 0 < 2) hGt2) (of_decide_eq_true h)
        have hn1 : ¬ (decide (b0.toNat = 1) = true) :=
          fun h => Nat.ne_of_gt (Nat.lt_trans (by decide : 1 < 2) hGt2) (of_decide_eq_true h)
        rw [ite_prop_false hn2, ite_prop_false hn0, ite_prop_false hn1]
    exact ⟨hRes.1, hRes.2.2.1, sNext, rfl, rfl, hCodeWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `posix_read_floor_met` (`body_6`) -/

private noncomputable def treePosixReadFloor : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 16
      (symProgEntry 6 Captured.body_6 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem posix_read_floor_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.PosixReadFloorContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sApplied, .scalar sRequired] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIV3ReadFloor sApplied.bits.toNat sRequired.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bB, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bA⟩
      | _ => .scalar ⟨.i64, false, bB⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bB rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bA rfl hTr0,
          symVal_var_eval env 1 .i64 bB rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (bB.toNat ≤ bA.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treePosixReadFloor := by
      dsimp only [treePosixReadFloor, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 16) rfl rfl env hVE (t := treePosixReadFloor) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV3ReadFloor bA.toNat bB.toNat ok :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `pin_keeps_dropped` (`body_7`) -/

private noncomputable def treeKeeps : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 48
      (symProgEntry 7 Captured.body_7 protectsArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem pin_keeps_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.PinKeepsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sPin, .bool exp, .scalar sDrop] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ prot : Bool,
          Spec.SatisfiesIV4KeepsDropped sPin.bits.toNat exp sDrop.bits.toNat prot ∧
          Behavior ep q (.returned ⟨.bool prot, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool prot, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨exp, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool exp, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .bool exp
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 exp rfl
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : protectsArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool exp, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [protectsArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_bool_var_eval env 1 exp rfl,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_7 (protectsArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let prot : Bool := (!exp) && decide (b0.toNat < b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool prot) treeKeeps := by
      dsimp only [treeKeeps, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [e1] at hF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, prot]
        rw [hF, symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2]; rfl
      · rw [e1] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, prot]
        rw [hT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeKeeps) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV4KeepsDropped b0.toNat exp b2.toNat prot := by
      dsimp only [Spec.SatisfiesIV4KeepsDropped, prot]
      cases exp with
      | true => exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
      | false => exact ⟨fun h => ⟨rfl, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, prot, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`8/8` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := clamp_ttl_proof
  have h1 := pin_expired_proof
  have h2 := pin_protects_proof
  have h3 := staleness_ok_proof
  have h4 := next_watermark_proof
  have h5 := next_view_state_proof
  have h6 := posix_read_floor_proof
  have h7 := pin_keeps_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2, h7.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => h0.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => h1.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => h2.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => h3.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => h4.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => h5.1 args hV⟩
            | succ d6 =>
              cases d6 with
              | zero =>
                have hEq : Captured.body_6 = body := Option.some.inj hFound
                subst hEq; exact ⟨hFound, by decide, fun args hV _ => h6.1 args hV⟩
              | succ d7 =>
                cases d7 with
                | zero =>
                  have hEq : Captured.body_7 = body := Option.some.inj hFound
                  subst hEq; exact ⟨hFound, by decide, fun args hV _ => h7.1 args hV⟩
                | succ _ => cases hFound

end Proof
