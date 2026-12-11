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

private abbrev u64Ty : MirTy := .int .i64 false

private theorem toNat_lt_modulus_of_trunc {w : IntWidth} {b : BitVec 128}
    (h : truncateBits w b = b) : b.toNat < intWidthModulus w := by
  rw [← h, toNat_truncateBits]
  exact Nat.mod_lt _ (intWidth_modulus_pos w)

private theorem toNat_le_u64Max {b : BitVec 128} (h : truncateBits .i64 b = b) :
    b.toNat ≤ Spec.u64Max :=
  Nat.le_of_lt_succ (toNat_lt_modulus_of_trunc h)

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

private theorem symScalar_lit_eval_uint (env : SymEnv) (w : IntWidth) (b : BitVec 128)
    (hLt : b.toNat < intWidthModulus w) :
    (SymScalar.lit ⟨w, false, b⟩).eval env = ⟨w, false, b⟩ := by
  dsimp only [SymScalar.eval]
  rw [truncateBitsComp_eq, truncateBits_of_toNat_lt hLt]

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
    have hEq : Int.ofNat b1.toNat = Int.ofNat b2.toNat := congrArg Int.ofNat (of_decide_eq_true hCmp)
    exact int_beq_iff_eq.mpr hEq
  | false =>
    have hNe : b1.toNat ≠ b2.toNat := of_decide_eq_false hCmp
    cases hBeq : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) with
    | false => rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (int_beq_iff_eq.mp hBeq)))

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

private theorem symScalar_add_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w)
    (hSum : b1.toNat + b2.toNat < intWidthModulus w) :
    (SymScalar.binOp .add l r).eval env =
      ⟨w, false, BitVec.ofNat 128 (b1.toNat + b2.toNat)⟩ := by
  dsimp only [SymScalar.eval]
  rw [hL, hR, evalBinOpComp_eq, evalBinOp_add_unsigned_eq w h1 h2,
      Anneal.MirSymExec.Internal.nat_mod_eq_of_lt hSum]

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

private theorem fits_u64_iff {a b : Nat} (hb : b ≤ Spec.u64Max) :
    a ≤ Spec.u64Max - b ↔ a + b ≤ Spec.u64Max := by
  constructor
  · intro h
    have h1 := Nat.add_le_add_right h b
    rw [Nat.sub_add_cancel hb] at h1
    exact h1
  · intro h
    have h1 := Nat.sub_le_sub_right h b
    rw [Nat.add_sub_cancel] at h1
    exact h1

private theorem sub_eq_iff_add_eq {a l b : Nat} (hLe : a ≤ b) :
    b - a = l ↔ a + l = b := by
  constructor
  · intro h
    rw [← h, Nat.add_comm, Nat.sub_add_cancel hLe]
  · intro h
    rw [← h, Nat.add_sub_cancel_left]

/-! ## 1. `extent_end_fits` & `extent_end_saturating` (`body_0`, `body_1`) -/

private noncomputable def ext2SymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeEndFits : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 24
      (symProgEntry 0 Captured.body_0 ext2SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeEndSat : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 ext2SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem end_fits_and_sat_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.EndFitsContract Captured.program ∧
    Spec.EndSatContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [u64Ty, u64Ty] = true →
      match args with
      | [.scalar sOff, .scalar sLen] =>
        let q : Query := { args := args }
        let epF := entryProgForBody Captured.program 0
        let epS := entryProgForBody Captured.program 1
        WellFormed epF q ∧ (¬ Diverges epF q) ∧
        WellFormed epS q ∧ (¬ Diverges epS q) ∧
        (∃ fits : Bool,
          Spec.SatisfiesEndFits sOff.bits.toNat sLen.bits.toNat fits ∧
          Behavior epF q (.returned ⟨.bool fits, ⟨[]⟩⟩) ∧
          SatisfiesPost epF q (fun out => out = .returned ⟨.bool fits, ⟨[]⟩⟩)) ∧
        (∃ sEnd : ScalarVal,
          sEnd.width = .i64 ∧ sEnd.signed = false ∧ sEnd.wf = true ∧
          Spec.SatisfiesEndSaturating sOff.bits.toNat sLen.bits.toNat sEnd.bits.toNat ∧
          Behavior epS q (.returned ⟨.scalar sEnd, ⟨[]⟩⟩) ∧
          SatisfiesPost epS q (fun out => out = .returned ⟨.scalar sEnd, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bOff, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLen, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bLen⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bOff.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLen.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hLenLe : bLen.toNat ≤ Spec.u64Max := toNat_le_u64Max hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bOff⟩
      | _ => .scalar ⟨.i64, false, bLen⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bOff rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLen rfl hTr1
    have hMap : ext2SymArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bLen⟩] := by
      dsimp only [ext2SymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bOff rfl hTr0,
          symVal_var_eval env 1 .i64 bLen rfl hTr1]
    have hVE0 : ValidEntryArgs Captured.body_0 (ext2SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE1 : ValidEntryArgs Captured.body_1 (ext2SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hMaxLt : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
    have hMaxTr : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
        BitVec.ofNat 128 18446744073709551615 := by decide
    have hMaxToNat : (BitVec.ofNat 128 18446744073709551615).toNat = Spec.u64Max := rfl
    have hRemLt128 : Spec.u64Max - bLen.toNat < Nat.pow 2 128 :=
      Nat.lt_of_le_of_lt (Nat.sub_le _ _) (by decide)
    have hRemToNat : (BitVec.ofNat 128 (Spec.u64Max - bLen.toNat)).toNat =
        Spec.u64Max - bLen.toNat := Nat.mod_eq_of_lt hRemLt128
    have hRemMod : (BitVec.ofNat 128 (Spec.u64Max - bLen.toNat)).toNat < intWidthModulus .i64 := by
      rw [hRemToNat]
      exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) (by decide)
    have hCondEval : (SymBool.cmp .le (.var 0 .i64 false)
        (.binOp .sub (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩)
          (.var 1 .i64 false))).eval env =
        decide (bOff.toNat + bLen.toNat ≤ Spec.u64Max) := by
      rw [hMaxTr]
      have hSub := symScalar_sub_uint
        (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 18446744073709551615) hMaxLt)
        hEv1 hMaxLt hM1 (by rw [hMaxToNat]; exact hLenLe)
      rw [hMaxToNat] at hSub
      rw [symBool_cmp_le_uint hEv0 hSub hM0 hRemMod, hRemToNat]
      cases Decidable.em (bOff.toNat + bLen.toNat ≤ Spec.u64Max) with
      | inl hFits =>
        rw [decide_eq_true ((fits_u64_iff hLenLe).mpr hFits), decide_eq_true hFits]
      | inr hNotFits =>
        rw [decide_eq_false (fun h => hNotFits ((fits_u64_iff hLenLe).mp h)),
            decide_eq_false hNotFits]
    let fits : Bool := decide (bOff.toNat + bLen.toNat ≤ Spec.u64Max)
    let sEnd : ScalarVal :=
      if bOff.toNat + bLen.toNat ≤ Spec.u64Max then
        ⟨.i64, false, BitVec.ofNat 128 (bOff.toNat + bLen.toNat)⟩
      else
        ⟨.i64, false, BitVec.ofNat 128 18446744073709551615⟩
    have hHolds0 : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool fits) treeEndFits := by
      dsimp only [treeEndFits, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, fits]
      rw [hCondEval]
    have hHolds1 : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sEnd) treeEndSat := by
      dsimp only [treeEndSat, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotFits => ?_, fun hFits => ?_⟩
      · rw [hCondEval] at hNotFits
        have hOv : ¬ (bOff.toNat + bLen.toNat ≤ Spec.u64Max) := of_decide_eq_false hNotFits
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sEnd]
        rw [ite_prop_false hOv]
        rfl
      · rw [hCondEval] at hFits
        have hOk : bOff.toNat + bLen.toNat ≤ Spec.u64Max := of_decide_eq_true hFits
        have hSumMod : bOff.toNat + bLen.toNat < intWidthModulus .i64 :=
          Nat.lt_succ_of_le hOk
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sEnd]
        rw [symScalar_add_uint hEv0 hEv1 hM0 hM1 hSumMod, ite_prop_true hOk]
    have hRes0 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 24) rfl rfl env hVE0 (t := treeEndFits) rfl hHolds0
    have hRes1 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE1 (t := treeEndSat) rfl hHolds1
    dsimp only at hRes0 hRes1
    rw [hMap] at hRes0 hRes1
    have hSat0 : Spec.SatisfiesEndFits bOff.toNat bLen.toNat fits :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    have hDom1 :
        sEnd.width = .i64 ∧ sEnd.signed = false ∧ sEnd.wf = true ∧
        Spec.SatisfiesEndSaturating bOff.toNat bLen.toNat sEnd.bits.toNat := by
      unfold sEnd
      cases Decidable.em (bOff.toNat + bLen.toNat ≤ Spec.u64Max) with
      | inl hOk =>
        rw [ite_prop_true hOk]
        have hSumLt128 : bOff.toNat + bLen.toNat < Nat.pow 2 128 :=
          Nat.lt_of_le_of_lt hOk (by decide)
        have hToNat : (BitVec.ofNat 128 (bOff.toNat + bLen.toNat)).toNat =
            bOff.toNat + bLen.toNat := Nat.mod_eq_of_lt hSumLt128
        have hMod : (BitVec.ofNat 128 (bOff.toNat + bLen.toNat)).toNat < intWidthModulus .i64 := by
          rw [hToNat]; exact Nat.lt_succ_of_le hOk
        refine ⟨rfl, rfl, beq_iff_eq.mpr (truncateBits_of_toNat_lt hMod), ?_⟩
        dsimp only [Spec.SatisfiesEndSaturating]
        rw [hToNat]
        exact ⟨fun _ => rfl, fun hGt => absurd hGt (Nat.not_lt_of_ge hOk)⟩
      | inr hNotOk =>
        rw [ite_prop_false hNotOk]
        refine ⟨rfl, rfl, by decide, ?_⟩
        dsimp only [Spec.SatisfiesEndSaturating]
        rw [hMaxToNat]
        exact ⟨fun hOk => False.elim (hNotOk hOk), fun _ => rfl⟩
    exact ⟨hRes0.1, hRes0.2.2.1, hRes1.1, hRes1.2.2.1,
           ⟨fits, hSat0, hRes0.2.1, hRes0.2.2.2 _ rfl⟩,
           ⟨sEnd, hDom1.1, hDom1.2.1, hDom1.2.2.1, hDom1.2.2.2, hRes1.2.1, hRes1.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [u64Ty, u64Ty] = true →
      WellFormed (entryProgForBody Captured.program 0) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 1) { args := args } := by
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
    exact ⟨hC.1, hC.2.2.1⟩
  refine ⟨fun args hV => (hWf args hV).1,
          fun args hV => (hWf args hV).2,
          ⟨0, Captured.body_0, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
              rw [hr0, hr1, hr2, hv0, hv1]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact ⟨hC.1, hC.2.1, hC.2.2.2.2.1⟩⟩,
          ⟨1, Captured.body_1, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
              rw [hr0, hr1, hr2, hv0, hv1]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact ⟨hC.2.2.1, hC.2.2.2.1, hC.2.2.2.2.2⟩⟩⟩

/-! ## 2. `extent_is_adjacent_before` & `extent_merged_offset` (`body_2`, `body_4`) -/

private noncomputable def ext3SymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeAdjBefore : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 ext3SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeMergedOff : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 64
      (symProgEntry 4 Captured.body_4 ext3SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem adj_and_merged_offset_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.AdjacencyContract Captured.program ∧
    Spec.MergedOffsetContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [u64Ty, u64Ty, u64Ty] = true →
      match args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB] =>
        let q : Query := { args := args }
        let epA := entryProgForBody Captured.program 2
        let epM := entryProgForBody Captured.program 4
        WellFormed epA q ∧ (¬ Diverges epA q) ∧
        WellFormed epM q ∧ (¬ Diverges epM q) ∧
        (∃ adj : Bool,
          Spec.SatisfiesAdjacency sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat adj ∧
          Behavior epA q (.returned ⟨.bool adj, ⟨[]⟩⟩) ∧
          SatisfiesPost epA q (fun out => out = .returned ⟨.bool adj, ⟨[]⟩⟩)) ∧
        (∃ sStart : ScalarVal,
          sStart.width = .i64 ∧ sStart.signed = false ∧ sStart.wf = true ∧
          Spec.SatisfiesMergedOffset
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat sStart.bits.toNat ∧
          Behavior epM q (.returned ⟨.scalar sStart, ⟨[]⟩⟩) ∧
          SatisfiesPost epM q (fun out => out = .returned ⟨.scalar sStart, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bOffA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLenA, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bOffB, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bOffA⟩,
        .scalar ⟨.i64, false, bLenA⟩,
        .scalar ⟨.i64, false, bOffB⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bOffA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLenA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bOffB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bOffA⟩
      | 1 => .scalar ⟨.i64, false, bLenA⟩
      | _ => .scalar ⟨.i64, false, bOffB⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bOffA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLenA rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bOffB rfl hTr2
    have hMap : ext3SymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bOffA⟩,
        .scalar ⟨.i64, false, bLenA⟩,
        .scalar ⟨.i64, false, bOffB⟩] := by
      dsimp only [ext3SymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bOffA rfl hTr0,
          symVal_var_eval env 1 .i64 bLenA rfl hTr1,
          symVal_var_eval env 2 .i64 bOffB rfl hTr2]
    have hVE2 : ValidEntryArgs Captured.body_2 (ext3SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE4 : ValidEntryArgs Captured.body_4 (ext3SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let adj : Bool := decide (bOffA.toNat + bLenA.toNat = bOffB.toNat)
    let sStart : ScalarVal :=
      if bOffA.toNat + bLenA.toNat = bOffB.toNat then ⟨.i64, false, bOffA⟩
      else ⟨.i64, false, bOffB⟩
    have hDiffEqEval : bOffA.toNat ≤ bOffB.toNat →
        (SymBool.cmp .eq (.binOp .sub (.var 2 .i64 false) (.var 0 .i64 false))
          (.var 1 .i64 false)).eval env =
        decide (bOffA.toNat + bLenA.toNat = bOffB.toNat) := by
      intro hALeB
      have hDiffLt128 : bOffB.toNat - bOffA.toNat < Nat.pow 2 128 :=
        Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2) (by decide)
      have hDiffToNat : (BitVec.ofNat 128 (bOffB.toNat - bOffA.toNat)).toNat =
          bOffB.toNat - bOffA.toNat := Nat.mod_eq_of_lt hDiffLt128
      have hDiffMod : (BitVec.ofNat 128 (bOffB.toNat - bOffA.toNat)).toNat < intWidthModulus .i64 := by
        rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
      rw [symBool_cmp_eq_uint (symScalar_sub_uint hEv2 hEv0 hM2 hM0 hALeB) hEv1 hDiffMod hM1,
          hDiffToNat]
      cases Decidable.em (bOffA.toNat + bLenA.toNat = bOffB.toNat) with
      | inl hEq =>
        rw [decide_eq_true ((sub_eq_iff_add_eq hALeB).mpr hEq), decide_eq_true hEq]
      | inr hNe =>
        rw [decide_eq_false (fun h => hNe ((sub_eq_iff_add_eq hALeB).mp h)),
            decide_eq_false hNe]
    have hHolds2 : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool adj) treeAdjBefore := by
      dsimp only [treeAdjBefore, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hNotLt
        have hALeB : bOffA.toNat ≤ bOffB.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotLt)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, adj]
        rw [hDiffEqEval hALeB]
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hLt
        have hBLtA : bOffB.toNat < bOffA.toNat := of_decide_eq_true hLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, adj]
        have hNe : bOffA.toNat + bLenA.toNat ≠ bOffB.toNat :=
          Nat.ne_of_gt (Nat.lt_of_lt_of_le hBLtA (Nat.le_add_right _ _))
        rw [decide_eq_false hNe]
    have hHolds4 : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sStart) treeMergedOff := by
      dsimp only [treeMergedOff, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hNotLt
        have hALeB : bOffA.toNat ≤ bOffB.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotLt)
        refine ⟨fun hNe => ?_, fun hEq => ?_⟩
        · rw [hDiffEqEval hALeB] at hNe
          have hNotAdj : bOffA.toNat + bLenA.toNat ≠ bOffB.toNat := of_decide_eq_false hNe
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sStart]
          rw [hEv2, ite_prop_false hNotAdj]
        · rw [hDiffEqEval hALeB] at hEq
          have hAdj : bOffA.toNat + bLenA.toNat = bOffB.toNat := of_decide_eq_true hEq
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sStart]
          rw [hEv0, ite_prop_true hAdj]
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hLt
        have hBLtA : bOffB.toNat < bOffA.toNat := of_decide_eq_true hLt
        have hNotAdj : bOffA.toNat + bLenA.toNat ≠ bOffB.toNat :=
          Nat.ne_of_gt (Nat.lt_of_lt_of_le hBLtA (Nat.le_add_right _ _))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sStart]
        rw [hEv2, ite_prop_false hNotAdj]
    have hRes2 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE2 (t := treeAdjBefore) rfl hHolds2
    have hRes4 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 64) rfl rfl env hVE4 (t := treeMergedOff) rfl hHolds4
    dsimp only at hRes2 hRes4
    rw [hMap] at hRes2 hRes4
    have hSat2 : Spec.SatisfiesAdjacency bOffA.toNat bLenA.toNat bOffB.toNat adj :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    have hDom4 :
        sStart.width = .i64 ∧ sStart.signed = false ∧ sStart.wf = true ∧
        Spec.SatisfiesMergedOffset bOffA.toNat bLenA.toNat bOffB.toNat sStart.bits.toNat := by
      unfold sStart
      cases Decidable.em (bOffA.toNat + bLenA.toNat = bOffB.toNat) with
      | inl hAdj =>
        rw [ite_prop_true hAdj]
        refine ⟨rfl, rfl, beq_iff_eq.mpr hTr0, fun _ => rfl, fun hNe => False.elim (hNe hAdj)⟩
      | inr hNotAdj =>
        rw [ite_prop_false hNotAdj]
        refine ⟨rfl, rfl, beq_iff_eq.mpr hTr2, fun hAdj => False.elim (hNotAdj hAdj), fun _ => rfl⟩
    exact ⟨hRes2.1, hRes2.2.2.1, hRes4.1, hRes4.2.2.1,
           ⟨adj, hSat2, hRes2.2.1, hRes2.2.2.2 _ rfl⟩,
           ⟨sStart, hDom4.1, hDom4.2.1, hDom4.2.2.1, hDom4.2.2.2, hRes4.2.1, hRes4.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [u64Ty, u64Ty, u64Ty] = true →
      WellFormed (entryProgForBody Captured.program 2) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 4) { args := args } := by
    intro args hV
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
    have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    have hC := hCore args hV
    rw [hEq] at hC ⊢
    exact ⟨hC.1, hC.2.2.1⟩
  refine ⟨fun args hV => (hWf args hV).1,
          fun args hV => (hWf args hV).2,
          ⟨2, Captured.body_2, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
            have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
            have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
              rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact ⟨hC.1, hC.2.1, hC.2.2.2.2.1⟩⟩,
          ⟨4, Captured.body_4, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
            have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
            have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
              rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact ⟨hC.2.2.1, hC.2.2.2.1, hC.2.2.2.2.2⟩⟩⟩

/-! ## 3. `extent_can_merge` (`body_3`) -/

private noncomputable def ext4SymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeCanMerge : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 96
      (symProgEntry 3 Captured.body_3 ext4SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_merge_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.CanMergeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB, .scalar sLenB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ canMerge : Bool,
          Spec.SatisfiesCanMerge
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat sLenB.bits.toNat
            canMerge ∧
          Behavior ep q (.returned ⟨.bool canMerge, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool canMerge, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bOffA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLenA, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bOffB, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bLenB, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bOffA⟩, .scalar ⟨.i64, false, bLenA⟩,
        .scalar ⟨.i64, false, bOffB⟩, .scalar ⟨.i64, false, bLenB⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bOffA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLenA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bOffB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bLenB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr3
    have hLenBLe : bLenB.toNat ≤ Spec.u64Max := toNat_le_u64Max hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bOffA⟩
      | 1 => .scalar ⟨.i64, false, bLenA⟩
      | 2 => .scalar ⟨.i64, false, bOffB⟩
      | _ => .scalar ⟨.i64, false, bLenB⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bOffA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLenA rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bOffB rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bLenB rfl hTr3
    have hMap : ext4SymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bOffA⟩, .scalar ⟨.i64, false, bLenA⟩,
        .scalar ⟨.i64, false, bOffB⟩, .scalar ⟨.i64, false, bLenB⟩] := by
      dsimp only [ext4SymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bOffA rfl hTr0,
          symVal_var_eval env 1 .i64 bLenA rfl hTr1,
          symVal_var_eval env 2 .i64 bOffB rfl hTr2,
          symVal_var_eval env 3 .i64 bLenB rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_3 (ext4SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hDiffABEval : bOffA.toNat ≤ bOffB.toNat →
        (SymBool.cmp .eq (.binOp .sub (.var 2 .i64 false) (.var 0 .i64 false))
          (.var 1 .i64 false)).eval env =
        decide (bOffA.toNat + bLenA.toNat = bOffB.toNat) := by
      intro hALeB
      have hDiffLt128 : bOffB.toNat - bOffA.toNat < Nat.pow 2 128 :=
        Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2) (by decide)
      have hDiffToNat : (BitVec.ofNat 128 (bOffB.toNat - bOffA.toNat)).toNat =
          bOffB.toNat - bOffA.toNat := Nat.mod_eq_of_lt hDiffLt128
      have hDiffMod : (BitVec.ofNat 128 (bOffB.toNat - bOffA.toNat)).toNat < intWidthModulus .i64 := by
        rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
      rw [symBool_cmp_eq_uint (symScalar_sub_uint hEv2 hEv0 hM2 hM0 hALeB) hEv1 hDiffMod hM1,
          hDiffToNat]
      cases Decidable.em (bOffA.toNat + bLenA.toNat = bOffB.toNat) with
      | inl hEq => rw [decide_eq_true ((sub_eq_iff_add_eq hALeB).mpr hEq), decide_eq_true hEq]
      | inr hNe => rw [decide_eq_false (fun h => hNe ((sub_eq_iff_add_eq hALeB).mp h)), decide_eq_false hNe]
    have hDiffBAEval : bOffB.toNat ≤ bOffA.toNat →
        (SymBool.cmp .eq (.binOp .sub (.var 0 .i64 false) (.var 2 .i64 false))
          (.var 3 .i64 false)).eval env =
        decide (bOffB.toNat + bLenB.toNat = bOffA.toNat) := by
      intro hBLeA
      have hDiffLt128 : bOffA.toNat - bOffB.toNat < Nat.pow 2 128 :=
        Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0) (by decide)
      have hDiffToNat : (BitVec.ofNat 128 (bOffA.toNat - bOffB.toNat)).toNat =
          bOffA.toNat - bOffB.toNat := Nat.mod_eq_of_lt hDiffLt128
      have hDiffMod : (BitVec.ofNat 128 (bOffA.toNat - bOffB.toNat)).toNat < intWidthModulus .i64 := by
        rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
      rw [symBool_cmp_eq_uint (symScalar_sub_uint hEv0 hEv2 hM0 hM2 hBLeA) hEv3 hDiffMod hM3,
          hDiffToNat]
      cases Decidable.em (bOffB.toNat + bLenB.toNat = bOffA.toNat) with
      | inl hEq => rw [decide_eq_true ((sub_eq_iff_add_eq hBLeA).mpr hEq), decide_eq_true hEq]
      | inr hNe => rw [decide_eq_false (fun h => hNe ((sub_eq_iff_add_eq hBLeA).mp h)), decide_eq_false hNe]
    have hMaxLt : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
    have hMaxTr : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
        BitVec.ofNat 128 18446744073709551615 := by decide
    have hMaxToNat : (BitVec.ofNat 128 18446744073709551615).toNat = Spec.u64Max := rfl
    have hRemLt128 : Spec.u64Max - bLenB.toNat < Nat.pow 2 128 :=
      Nat.lt_of_le_of_lt (Nat.sub_le _ _) (by decide)
    have hRemToNat : (BitVec.ofNat 128 (Spec.u64Max - bLenB.toNat)).toNat =
        Spec.u64Max - bLenB.toNat := Nat.mod_eq_of_lt hRemLt128
    have hRemMod : (BitVec.ofNat 128 (Spec.u64Max - bLenB.toNat)).toNat < intWidthModulus .i64 := by
      rw [hRemToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) (by decide)
    have hLenFitsEval : (SymBool.cmp .le (.var 1 .i64 false)
        (.binOp .sub (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩)
          (.var 3 .i64 false))).eval env =
        decide (bLenA.toNat + bLenB.toNat ≤ Spec.u64Max) := by
      rw [hMaxTr]
      have hSub := symScalar_sub_uint
        (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 18446744073709551615) hMaxLt)
        hEv3 hMaxLt hM3 (by rw [hMaxToNat]; exact hLenBLe)
      rw [hMaxToNat] at hSub
      rw [symBool_cmp_le_uint hEv1 hSub hM1 hRemMod, hRemToNat]
      cases Decidable.em (bLenA.toNat + bLenB.toNat ≤ Spec.u64Max) with
      | inl hFits => rw [decide_eq_true ((fits_u64_iff hLenBLe).mpr hFits), decide_eq_true hFits]
      | inr hNotFits => rw [decide_eq_false (fun h => hNotFits ((fits_u64_iff hLenBLe).mp h)), decide_eq_false hNotFits]
    let canMerge : Bool :=
      decide ((bOffA.toNat + bLenA.toNat = bOffB.toNat ∨ bOffB.toNat + bLenB.toNat = bOffA.toNat) ∧
              bLenA.toNat + bLenB.toNat ≤ Spec.u64Max)
    have hTrueLeaf : (bOffA.toNat + bLenA.toNat = bOffB.toNat ∨ bOffB.toNat + bLenB.toNat = bOffA.toNat) →
        Val.bool (decide (bLenA.toNat + bLenB.toNat ≤ Spec.u64Max)) = Val.bool canMerge := by
      intro hAdj
      dsimp only [canMerge]
      cases Decidable.em (bLenA.toNat + bLenB.toNat ≤ Spec.u64Max) with
      | inl hF => rw [decide_eq_true hF, decide_eq_true ⟨hAdj, hF⟩]
      | inr hNF => rw [decide_eq_false hNF, decide_eq_false (fun h => hNF h.2)]
    have hFalseLeaf : ¬ (bOffA.toNat + bLenA.toNat = bOffB.toNat ∨ bOffB.toNat + bLenB.toNat = bOffA.toNat) →
        Val.bool false = Val.bool canMerge := by
      intro hNoAdj
      dsimp only [canMerge]
      rw [decide_eq_false (fun h => hNoAdj h.1)]
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool canMerge) treeCanMerge := by
      dsimp only [treeCanMerge, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotBLtA => ?_, fun hBLtA => ?_⟩
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hNotBLtA
        have hALeB : bOffA.toNat ≤ bOffB.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotBLtA)
        refine ⟨fun hNotAdjAB => ?_, fun hAdjAB => ?_⟩
        · rw [hDiffABEval hALeB] at hNotAdjAB
          have hNeAB : bOffA.toNat + bLenA.toNat ≠ bOffB.toNat := of_decide_eq_false hNotAdjAB
          refine ⟨fun hNotALtB => ?_, fun hALtB => ?_⟩
          · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hNotALtB
            have hBLeA : bOffB.toNat ≤ bOffA.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotALtB)
            refine ⟨fun hNotAdjBA => ?_, fun hAdjBA => ?_⟩
            · rw [hDiffBAEval hBLeA] at hNotAdjBA
              have hNeBA : bOffB.toNat + bLenB.toNat ≠ bOffA.toNat := of_decide_eq_false hNotAdjBA
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval]
              exact hFalseLeaf (fun h => by cases h with | inl h => exact hNeAB h | inr h => exact hNeBA h)
            · rw [hDiffBAEval hBLeA] at hAdjBA
              have hEqBA : bOffB.toNat + bLenB.toNat = bOffA.toNat := of_decide_eq_true hAdjBA
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval]
              rw [hLenFitsEval]
              exact hTrueLeaf (Or.inr hEqBA)
          · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hALtB
            have hLtAB : bOffA.toNat < bOffB.toNat := of_decide_eq_true hALtB
            have hNeBA : bOffB.toNat + bLenB.toNat ≠ bOffA.toNat :=
              Nat.ne_of_gt (Nat.lt_of_lt_of_le hLtAB (Nat.le_add_right _ _))
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval]
            exact hFalseLeaf (fun h => by cases h with | inl h => exact hNeAB h | inr h => exact hNeBA h)
        · rw [hDiffABEval hALeB] at hAdjAB
          have hEqAB : bOffA.toNat + bLenA.toNat = bOffB.toNat := of_decide_eq_true hAdjAB
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval]
          rw [hLenFitsEval]
          exact hTrueLeaf (Or.inl hEqAB)
      · rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0] at hBLtA
        have hLtBA : bOffB.toNat < bOffA.toNat := of_decide_eq_true hBLtA
        have hNeAB : bOffA.toNat + bLenA.toNat ≠ bOffB.toNat :=
          Nat.ne_of_gt (Nat.lt_of_lt_of_le hLtBA (Nat.le_add_right _ _))
        refine ⟨fun hNotALtB => ?_, fun hALtB => ?_⟩
        · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hNotALtB
          have hBLeA : bOffB.toNat ≤ bOffA.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotALtB)
          refine ⟨fun hNotAdjBA => ?_, fun hAdjBA => ?_⟩
          · rw [hDiffBAEval hBLeA] at hNotAdjBA
            have hNeBA : bOffB.toNat + bLenB.toNat ≠ bOffA.toNat := of_decide_eq_false hNotAdjBA
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval]
            exact hFalseLeaf (fun h => by cases h with | inl h => exact hNeAB h | inr h => exact hNeBA h)
          · rw [hDiffBAEval hBLeA] at hAdjBA
            have hEqBA : bOffB.toNat + bLenB.toNat = bOffA.toNat := of_decide_eq_true hAdjBA
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval]
            rw [hLenFitsEval]
            exact hTrueLeaf (Or.inr hEqBA)
        · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hALtB
          exact False.elim (Nat.lt_asymm hLtBA (of_decide_eq_true hALtB))
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeCanMerge) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesCanMerge bOffA.toNat bLenA.toNat bOffB.toNat bLenB.toNat canMerge :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, canMerge, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

public theorem verify : Expected.claim := by
  have hFS := end_fits_and_sat_proof
  have hAM := adj_and_merged_offset_proof
  have hCM := can_merge_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨hFS.2.2.1, hFS.2.2.2, hAM.2.2.1, hCM.2, hAM.2.2.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hFS.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hFS.2.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hAM.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hCM.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hAM.2.1 args hV⟩
          | succ _ => cases hFound

end Proof
