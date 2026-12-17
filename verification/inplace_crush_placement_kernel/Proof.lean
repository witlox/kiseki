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

private theorem symScalar_add_one_uint {env : SymEnv} {l : SymScalar}
    {w : IntWidth} {b oneBits : BitVec 128}
    (hL : l.eval env = ⟨w, false, b⟩)
    (hOneEq : oneBits = BitVec.ofNat 128 1)
    (h1 : b.toNat + 1 < intWidthModulus w) :
    (SymScalar.binOp .add l (.lit ⟨w, false, oneBits⟩)).eval env =
      ⟨w, false, BitVec.ofNat 128 (b.toNat + 1)⟩ := by
  subst hOneEq
  have hB : b.toNat < intWidthModulus w := Nat.lt_of_succ_lt h1
  have hOneLt : (BitVec.ofNat 128 1).toNat < intWidthModulus w := by
    change 1 < intWidthModulus w
    cases w <;> decide
  have hOneTr : truncateBitsComp w (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by
    rw [truncateBitsComp_eq, truncateBits_of_toNat_lt hOneLt]
  have hOneToNat : (BitVec.ofNat 128 1).toNat = 1 := rfl
  dsimp only [SymScalar.eval]
  rw [hL, hOneTr, evalBinOpComp_eq, evalBinOp_add_unsigned_eq w hB hOneLt,
      hOneToNat, Anneal.MirSymExec.Internal.nat_mod_eq_of_lt h1]

/-! ## 1. `can_place_fragments` (`body_0`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeCanPlace : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 24
      (symProgEntry 0 Captured.body_0 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_place_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.CanPlaceContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sFrags, .scalar sOnline] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesID4CanPlace sFrags.bits.toNat sOnline.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bF, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bO, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bF⟩, .scalar ⟨.i64, false, bO⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bF.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bO.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bF⟩
      | _ => .scalar ⟨.i64, false, bO⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bF rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bO rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bF⟩, .scalar ⟨.i64, false, bO⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bF rfl hTr0,
          symVal_var_eval env 1 .i64 bO rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_0 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hZeroLt : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have hZeroTr : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hGt0 : (SymBool.cmp .gt (.var 0 .i64 false)
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (0 < bF.toNat) := by
      rw [hZeroTr]
      exact symBool_cmp_gt_uint hEv0
        (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 0) hZeroLt) hM0 hZeroLt
    let ok : Bool := if 0 < bF.toNat then decide (bF.toNat ≤ bO.toNat) else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeCanPlace := by
      dsimp only [treeCanPlace, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotPos => ?_, fun hPos => ?_⟩
      · rw [hGt0] at hNotPos
        have hNP : ¬ (0 < bF.toNat) := of_decide_eq_false hNotPos
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_false hNP]
      · rw [hGt0] at hPos
        have hP : 0 < bF.toNat := of_decide_eq_true hPos
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [symBool_cmp_ge_uint hEv1 hEv0 hM1 hM0, ite_prop_true hP]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 24) rfl rfl env hVE (t := treeCanPlace) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesID4CanPlace bF.toNat bO.toNat ok := by
      dsimp only [Spec.SatisfiesID4CanPlace, ok]
      cases Decidable.em (0 < bF.toNat) with
      | inl hP =>
        rw [ite_prop_true hP]
        exact ⟨fun h => ⟨hP, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩
      | inr hNP =>
        rw [ite_prop_false hNP]
        exact ⟨fun h => (by cases h), fun h => False.elim (hNP h.1)⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 2. `lift_removed_device_slot` (`body_1`) -/

private noncomputable def treeLiftSlot : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem lift_slot_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.LiftSlotContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sRem, .scalar sNext] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sLift : ScalarVal,
          sLift.width = .i64 ∧ sLift.signed = false ∧ sLift.wf = true ∧
          Spec.SatisfiesID4LiftDistinct sRem.bits.toNat sNext.bits.toNat sLift.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sLift, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sLift, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bRem, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bNext, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bRem⟩, .scalar ⟨.i64, false, bNext⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bRem.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bNext.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hNextLeMax : bNext.toNat ≤ Spec.u64Max := toNat_le_u64Max hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bRem⟩
      | _ => .scalar ⟨.i64, false, bNext⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bRem rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bNext rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bRem⟩, .scalar ⟨.i64, false, bNext⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bRem rfl hTr0,
          symVal_var_eval env 1 .i64 bNext rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_1 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hMaxLt : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
    have hMaxTr : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
        BitVec.ofNat 128 18446744073709551615 := by decide
    have hLtMax : (SymBool.cmp .lt (.var 1 .i64 false)
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩)).eval env =
        decide (bNext.toNat < Spec.u64Max) := by
      rw [hMaxTr]
      exact symBool_cmp_lt_uint hEv1
        (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 18446744073709551615) hMaxLt) hM1 hMaxLt
    let sLift : ScalarVal :=
      if bNext.toNat < bRem.toNat then ⟨.i64, false, bNext⟩
      else if bNext.toNat < Spec.u64Max then ⟨.i64, false, BitVec.ofNat 128 (bNext.toNat + 1)⟩
      else ⟨.i64, false, BitVec.ofNat 128 18446744073709551615⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sLift) treeLiftSlot := by
      dsimp only [treeLiftSlot, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv1 hEv0 hM1 hM0] at hNotLt
        have hGe : ¬ (bNext.toNat < bRem.toNat) := of_decide_eq_false hNotLt
        refine ⟨fun hNotMax => ?_, fun hLtM => ?_⟩
        · rw [hLtMax] at hNotMax
          have hGeM : ¬ (bNext.toNat < Spec.u64Max) := of_decide_eq_false hNotMax
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sLift]
          rw [ite_prop_false hGe, ite_prop_false hGeM]
          rfl
        · rw [hLtMax] at hLtM
          have hLM : bNext.toNat < Spec.u64Max := of_decide_eq_true hLtM
          have hAdd1Lt : bNext.toNat + 1 < intWidthModulus .i64 := Nat.succ_lt_succ hLM
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sLift]
          rw [symScalar_add_one_uint hEv1 (by decide) hAdd1Lt,
              ite_prop_false hGe, ite_prop_true hLM]
      · rw [symBool_cmp_lt_uint hEv1 hEv0 hM1 hM0] at hLt
        have hL : bNext.toNat < bRem.toNat := of_decide_eq_true hLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sLift]
        rw [hEv1, ite_prop_true hL]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeLiftSlot) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom :
        sLift.width = .i64 ∧ sLift.signed = false ∧ sLift.wf = true ∧
        Spec.SatisfiesID4LiftDistinct bRem.toNat bNext.toNat sLift.bits.toNat := by
      unfold sLift
      cases Decidable.em (bNext.toNat < bRem.toNat) with
      | inl hLt =>
        rw [ite_prop_true hLt]
        refine ⟨rfl, rfl, beq_iff_eq.mpr hTr1, ?_⟩
        dsimp only [Spec.SatisfiesID4LiftDistinct]
        exact ⟨fun online _ hRemOn _ => ⟨Nat.lt_trans hLt hRemOn, Nat.ne_of_lt hLt⟩,
               fun _ => rfl,
               fun hGe => absurd hLt (Nat.not_lt_of_ge hGe)⟩
      | inr hNotLt =>
        rw [ite_prop_false hNotLt]
        have hRemLe : bRem.toNat ≤ bNext.toNat := Nat.le_of_not_lt hNotLt
        cases Decidable.em (bNext.toNat < Spec.u64Max) with
        | inl hLM =>
          rw [ite_prop_true hLM]
          have hAdd1Lt128 : bNext.toNat + 1 < Nat.pow 2 128 :=
            Nat.lt_trans (Nat.succ_lt_succ hLM) (by decide)
          have hToNat : (BitVec.ofNat 128 (bNext.toNat + 1)).toNat = bNext.toNat + 1 :=
            Nat.mod_eq_of_lt hAdd1Lt128
          have hAdd1Mod : (BitVec.ofNat 128 (bNext.toNat + 1)).toNat < intWidthModulus .i64 := by
            rw [hToNat]; exact Nat.succ_lt_succ hLM
          refine ⟨rfl, rfl, beq_iff_eq.mpr (truncateBits_of_toNat_lt hAdd1Mod), ?_⟩
          dsimp only [Spec.SatisfiesID4LiftDistinct]
          rw [hToNat]
          have hNeRem : bNext.toNat + 1 ≠ bRem.toNat :=
            Nat.ne_of_gt (Nat.lt_of_le_of_lt hRemLe (Nat.lt_succ_self _))
          exact ⟨fun online _ _ hNextOn => ⟨hNextOn, hNeRem⟩,
                 fun hLt => False.elim (hNotLt hLt),
                 fun _ _ => ⟨rfl, hNeRem⟩⟩
        | inr hNotLM =>
          rw [ite_prop_false hNotLM]
          have hNextEqMax : bNext.toNat = Spec.u64Max :=
            Nat.le_antisymm hNextLeMax (Nat.le_of_not_lt hNotLM)
          refine ⟨rfl, rfl, by decide, ?_⟩
          dsimp only [Spec.SatisfiesID4LiftDistinct]
          refine ⟨fun online hOnLe _ hNextOn => ?_,
                  fun hLt => False.elim (hNotLt hLt),
                  fun _ hLM => False.elim (hNotLM hLM)⟩
          rw [hNextEqMax] at hNextOn
          exact False.elim (Nat.not_lt_of_ge hOnLe (Nat.lt_of_succ_lt hNextOn))
    exact ⟨hRes.1, hRes.2.2.1, sLift, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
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

/-! ## 3. `classify_write_band_code` (`body_2`) & `effective_pool_inline_threshold` (`body_3`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeWriteBand : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeEffInline : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem band_and_clamp_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.WriteBandContract Captured.program ∧
    Spec.EffectiveInlineContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [.int .i64 false, .int .i64 false, .int .i64 false] = true →
      match args with
      | [.scalar sA, .scalar sB, .scalar sC] =>
        let q : Query := { args := args }
        let ep2 := entryProgForBody Captured.program 2
        let ep3 := entryProgForBody Captured.program 3
        (WellFormed ep2 q ∧ (¬ Diverges ep2 q) ∧
         ∃ sBand : ScalarVal,
           sBand.width = .i8 ∧ sBand.signed = false ∧ sBand.wf = true ∧
           Spec.SatisfiesIC3WriteBand sA.bits.toNat sB.bits.toNat sC.bits.toNat sBand.bits.toNat ∧
           Behavior ep2 q (.returned ⟨.scalar sBand, ⟨[]⟩⟩) ∧
           SatisfiesPost ep2 q (fun out => out = .returned ⟨.scalar sBand, ⟨[]⟩⟩)) ∧
        (WellFormed ep3 q ∧ (¬ Diverges ep3 q) ∧
         ∃ sEff : ScalarVal,
           sEff.width = .i64 ∧ sEff.signed = false ∧ sEff.wf = true ∧
           Spec.SatisfiesEffectiveInlineClamp sA.bits.toNat sB.bits.toNat sC.bits.toNat sEff.bits.toNat ∧
           Behavior ep3 q (.returned ⟨.scalar sEff, ⟨[]⟩⟩) ∧
           SatisfiesPost ep3 q (fun out => out = .returned ⟨.scalar sEff, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bB, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bC, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩, .scalar ⟨.i64, false, bC⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bC.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bA⟩
      | 1 => .scalar ⟨.i64, false, bB⟩
      | _ => .scalar ⟨.i64, false, bC⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bB rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bC rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩, .scalar ⟨.i64, false, bC⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bA rfl hTr0,
          symVal_var_eval env 1 .i64 bB rfl hTr1,
          symVal_var_eval env 2 .i64 bC rfl hTr2]
    have hVE2 : ValidEntryArgs Captured.body_2 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE3 : ValidEntryArgs Captured.body_3 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sBand : ScalarVal :=
      if bA.toNat ≤ bB.toNat then ⟨.i8, false, BitVec.ofNat 128 0⟩
      else if bA.toNat ≤ bC.toNat then ⟨.i8, false, BitVec.ofNat 128 1⟩
      else ⟨.i8, false, BitVec.ofNat 128 2⟩
    let sEff : ScalarVal :=
      if bC.toNat < bA.toNat then
        if bC.toNat < bB.toNat then ⟨.i64, false, bB⟩ else ⟨.i64, false, bC⟩
      else
        if bA.toNat < bB.toNat then ⟨.i64, false, bB⟩ else ⟨.i64, false, bA⟩
    have hHolds2 : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sBand) treeWriteBand := by
      dsimp only [treeWriteBand, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotInl => ?_, fun hInl => ?_⟩
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hNotInl
        have hGtInl : ¬ (bA.toNat ≤ bB.toNat) := of_decide_eq_false hNotInl
        refine ⟨fun hNotRep => ?_, fun hRep => ?_⟩
        · rw [symBool_cmp_le_uint hEv0 hEv2 hM0 hM2] at hNotRep
          have hGtRep : ¬ (bA.toNat ≤ bC.toNat) := of_decide_eq_false hNotRep
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sBand]
          rw [ite_prop_false hGtInl, ite_prop_false hGtRep]
          rfl
        · rw [symBool_cmp_le_uint hEv0 hEv2 hM0 hM2] at hRep
          have hLeRep : bA.toNat ≤ bC.toNat := of_decide_eq_true hRep
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sBand]
          rw [ite_prop_false hGtInl, ite_prop_true hLeRep]
          rfl
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hInl
        have hLeInl : bA.toNat ≤ bB.toNat := of_decide_eq_true hInl
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sBand]
        rw [ite_prop_true hLeInl]
        rfl
    have hHolds3 : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sEff) treeEffInline := by
      dsimp only [treeEffInline, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGtC => ?_, fun hGtC => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hNotGtC
        have hLeC : ¬ (bC.toNat < bA.toNat) := of_decide_eq_false hNotGtC
        refine ⟨fun hNotLtF => ?_, fun hLtF => ?_⟩
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hNotLtF
          have hGeF : ¬ (bA.toNat < bB.toNat) := of_decide_eq_false hNotLtF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sEff]
          rw [hEv0, ite_prop_false hLeC, ite_prop_false hGeF]
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hLtF
          have hLF : bA.toNat < bB.toNat := of_decide_eq_true hLtF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sEff]
          rw [hEv1, ite_prop_false hLeC, ite_prop_true hLF]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hGtC
        have hGC : bC.toNat < bA.toNat := of_decide_eq_true hGtC
        refine ⟨fun hNotCLtF => ?_, fun hCLtF => ?_⟩
        · rw [symBool_cmp_lt_uint hEv2 hEv1 hM2 hM1] at hNotCLtF
          have hCGeF : ¬ (bC.toNat < bB.toNat) := of_decide_eq_false hNotCLtF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sEff]
          rw [hEv2, ite_prop_true hGC, ite_prop_false hCGeF]
        · rw [symBool_cmp_lt_uint hEv2 hEv1 hM2 hM1] at hCLtF
          have hCLF : bC.toNat < bB.toNat := of_decide_eq_true hCLtF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sEff]
          rw [hEv1, ite_prop_true hGC, ite_prop_true hCLF]
    have hRes2 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE2 (t := treeWriteBand) rfl hHolds2
    have hRes3 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE3 (t := treeEffInline) rfl hHolds3
    dsimp only at hRes2 hRes3
    rw [hMap] at hRes2 hRes3
    have hDom2 :
        sBand.width = .i8 ∧ sBand.signed = false ∧ sBand.wf = true ∧
        Spec.SatisfiesIC3WriteBand bA.toNat bB.toNat bC.toNat sBand.bits.toNat := by
      unfold sBand
      cases Decidable.em (bA.toNat ≤ bB.toNat) with
      | inl hInl =>
        rw [ite_prop_true hInl]
        refine ⟨rfl, rfl, by decide, ?_⟩
        dsimp only [Spec.SatisfiesIC3WriteBand]
        have h0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
        rw [h0]
        exact ⟨⟨fun _ => hInl, fun _ => rfl⟩,
               ⟨fun h => (by cases h), fun h => absurd h.1 (Nat.not_lt_of_ge hInl)⟩,
               ⟨fun h => (by cases h), fun h => absurd h.1 (Nat.not_lt_of_ge hInl)⟩⟩
      | inr hNotInl =>
        rw [ite_prop_false hNotInl]
        have hGtInl : bB.toNat < bA.toNat := Nat.lt_of_not_le hNotInl
        cases Decidable.em (bA.toNat ≤ bC.toNat) with
        | inl hRep =>
          rw [ite_prop_true hRep]
          refine ⟨rfl, rfl, by decide, ?_⟩
          dsimp only [Spec.SatisfiesIC3WriteBand]
          have h1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
          rw [h1]
          exact ⟨⟨fun h => (by cases h), fun h => False.elim (hNotInl h)⟩,
                 ⟨fun _ => ⟨hGtInl, hRep⟩, fun _ => rfl⟩,
                 ⟨fun h => (by cases h), fun h => absurd h.2 (Nat.not_lt_of_ge hRep)⟩⟩
        | inr hNotRep =>
          rw [ite_prop_false hNotRep]
          have hGtRep : bC.toNat < bA.toNat := Nat.lt_of_not_le hNotRep
          refine ⟨rfl, rfl, by decide, ?_⟩
          dsimp only [Spec.SatisfiesIC3WriteBand]
          have h2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
          rw [h2]
          exact ⟨⟨fun h => (by cases h), fun h => False.elim (hNotInl h)⟩,
                 ⟨fun h => (by cases h), fun h => False.elim (hNotRep h.2)⟩,
                 ⟨fun _ => ⟨hGtInl, hGtRep⟩, fun _ => rfl⟩⟩
    have hDom3 :
        sEff.width = .i64 ∧ sEff.signed = false ∧ sEff.wf = true ∧
        Spec.SatisfiesEffectiveInlineClamp bA.toNat bB.toNat bC.toNat sEff.bits.toNat := by
      unfold sEff
      cases Decidable.em (bC.toNat < bA.toNat) with
      | inl hGtC =>
        rw [ite_prop_true hGtC]
        cases Decidable.em (bC.toNat < bB.toNat) with
        | inl hCLtF =>
          rw [ite_prop_true hCLtF]
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr1, ?_⟩
          dsimp only [Spec.SatisfiesEffectiveInlineClamp]
          exact ⟨fun hFLeC => absurd hCLtF (Nat.not_lt_of_ge hFLeC), fun _ => rfl⟩
        | inr hNotCLtF =>
          rw [ite_prop_false hNotCLtF]
          have hFLeC : bB.toNat ≤ bC.toNat := Nat.le_of_not_lt hNotCLtF
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr2, ?_⟩
          dsimp only [Spec.SatisfiesEffectiveInlineClamp]
          exact ⟨fun _ =>
            ⟨hFLeC, Nat.le_refl _,
             fun hALtF => absurd (Nat.lt_of_le_of_lt hFLeC hGtC) (Nat.not_lt_of_ge (Nat.le_of_lt hALtF)),
             fun _ => rfl,
             fun _ hALeC => absurd hGtC (Nat.not_lt_of_ge hALeC)⟩,
            fun hCLtF => False.elim (hNotCLtF hCLtF)⟩
      | inr hNotGtC =>
        rw [ite_prop_false hNotGtC]
        have hALeC : bA.toNat ≤ bC.toNat := Nat.le_of_not_lt hNotGtC
        cases Decidable.em (bA.toNat < bB.toNat) with
        | inl hALtF =>
          rw [ite_prop_true hALtF]
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr1, ?_⟩
          dsimp only [Spec.SatisfiesEffectiveInlineClamp]
          exact ⟨fun hFLeC =>
            ⟨Nat.le_refl _, hFLeC,
             fun _ => rfl,
             fun hGtC => False.elim (hNotGtC hGtC),
             fun hFLeA _ => absurd hALtF (Nat.not_lt_of_ge hFLeA)⟩,
            fun _ => rfl⟩
        | inr hNotALtF =>
          rw [ite_prop_false hNotALtF]
          have hFLeA : bB.toNat ≤ bA.toNat := Nat.le_of_not_lt hNotALtF
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr0, ?_⟩
          dsimp only [Spec.SatisfiesEffectiveInlineClamp]
          exact ⟨fun _ =>
            ⟨hFLeA, hALeC,
             fun hALtF => False.elim (hNotALtF hALtF),
             fun hGtC => False.elim (hNotGtC hGtC),
             fun _ _ => rfl⟩,
            fun hCLtF => absurd (Nat.lt_of_le_of_lt hALeC hCLtF) (Nat.not_lt_of_ge hFLeA)⟩
    exact ⟨⟨hRes2.1, hRes2.2.2.1, sBand, hDom2.1, hDom2.2.1, hDom2.2.2.1, hDom2.2.2.2,
            hRes2.2.1, hRes2.2.2.2 _ rfl⟩,
           ⟨hRes3.1, hRes3.2.2.1, sEff, hDom3.1, hDom3.2.1, hDom3.2.2.1, hDom3.2.2.2,
            hRes3.2.1, hRes3.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val,
      checkArgsMatch args [.int .i64 false, .int .i64 false, .int .i64 false] = true →
      WellFormed (entryProgForBody Captured.program 2) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 3) { args := args } := by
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
    exact ⟨hC.1.1, hC.2.1⟩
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
            exact hC.1⟩,
          ⟨3, Captured.body_3, rfl, by decide, fun args hV => by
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
            exact hC.2⟩⟩

/-! ## 4. `can_change_pool_durability` (`body_4`) -/

private noncomputable def oneU64Arg : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeChangeDur : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 16
      (symProgEntry 4 Captured.body_4 oneU64Arg) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem change_durability_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.ChangeDurabilityContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sUsed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIC6DurabilityChange sUsed.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨bU, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i64, false, bU⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bU.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i64, false, bU⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bU rfl hTr0
    have hMap : oneU64Arg.map (SymVal.eval env) = [.scalar ⟨.i64, false, bU⟩] := by
      dsimp only [oneU64Arg, List.map]
      rw [symVal_var_eval env 0 .i64 bU rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_4 (oneU64Arg.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hZeroLt : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have hZeroTr : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    let ok : Bool := decide (bU.toNat = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeChangeDur := by
      dsimp only [treeChangeDur, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [hZeroTr,
          symBool_cmp_eq_uint hEv0
            (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 0) hZeroLt) hM0 hZeroLt]
      rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 16) rfl rfl env hVE (t := treeChangeDur) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC6DurabilityChange bU.toNat ok :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `device_transition_valid` (`body_5`) -/

private def devTransBool (f t : Nat) : Bool :=
  if 5 < f then false
  else if 5 < t then false
  else if f = t then false
  else if f = 4 then false
  else if t = 4 then decide (f = 3)
  else if f = 3 then
    if t = 0 then true else decide (t = 5)
  else if f = 5 then
    if t = 3 then true else decide (t = 0)
  else true

private theorem devTransBool_sat_bounded :
    ∀ (f t : Nat), f ≤ 5 → t ≤ 5 → Spec.SatisfiesID2Transition f t (devTransBool f t)
  | 0, 0, _, _ | 0, 1, _, _ | 0, 2, _, _ | 0, 3, _, _ | 0, 4, _, _ | 0, 5, _, _
  | 1, 0, _, _ | 1, 1, _, _ | 1, 2, _, _ | 1, 3, _, _ | 1, 4, _, _ | 1, 5, _, _
  | 2, 0, _, _ | 2, 1, _, _ | 2, 2, _, _ | 2, 3, _, _ | 2, 4, _, _ | 2, 5, _, _
  | 3, 0, _, _ | 3, 1, _, _ | 3, 2, _, _ | 3, 3, _, _ | 3, 4, _, _ | 3, 5, _, _
  | 4, 0, _, _ | 4, 1, _, _ | 4, 2, _, _ | 4, 3, _, _ | 4, 4, _, _ | 4, 5, _, _
  | 5, 0, _, _ | 5, 1, _, _ | 5, 2, _, _ | 5, 3, _, _ | 5, 4, _, _ | 5, 5, _, _ => by
    dsimp only [Spec.SatisfiesID2Transition, devTransBool]
    decide
  | n + 6, _, hf, _ =>
    False.elim (Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 5 < 6) (Nat.le_add_left 6 n)) hf)
  | _, n + 6, _, ht =>
    False.elim (Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 5 < 6) (Nat.le_add_left 6 n)) ht)

private theorem devTransBool_sat (f t : Nat) :
    Spec.SatisfiesID2Transition f t (devTransBool f t) := by
  cases Decidable.em (5 < f) with
  | inl hfGt =>
    have hVal : devTransBool f t = false := by
      unfold devTransBool; exact ite_prop_true hfGt
    rw [hVal]
    have hNotLe : ¬ (f ≤ 5) := Nat.not_le_of_gt hfGt
    exact ⟨fun _ => rfl,
           fun _ => ⟨fun h => (by cases h), fun hEq => False.elim (hNotLe (by rw [hEq]; decide))⟩,
           fun _ => rfl,
           ⟨fun h => (by cases h), fun h => False.elim (hNotLe h.1)⟩⟩
  | inr hfNotGt =>
    have hfLe : f ≤ 5 := Nat.le_of_not_lt hfNotGt
    cases Decidable.em (5 < t) with
    | inl htGt =>
      have hVal : devTransBool f t = false := by
        unfold devTransBool
        rw [ite_prop_false hfNotGt, ite_prop_true htGt]
      rw [hVal]
      have hNotLeT : ¬ (t ≤ 5) := Nat.not_le_of_gt htGt
      exact ⟨fun _ => rfl,
             fun hEq => False.elim (hNotLeT (by rw [hEq]; decide)),
             fun _ => rfl,
             ⟨fun h => (by cases h), fun h => False.elim (hNotLeT h.2.1)⟩⟩
    | inr htNotGt =>
      exact devTransBool_sat_bounded f t hfLe (Nat.le_of_not_lt htNotGt)

private noncomputable def twoU8Args : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false)]

private noncomputable def treeDevTrans : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 80
      (symProgEntry 5 Captured.body_5 twoU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem device_transition_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.DeviceTransitionContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          Spec.SatisfiesID2Transition sFrom.bits.toNat sTo.bits.toNat valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bF, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bT, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, bF⟩, .scalar ⟨.i8, false, bT⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bF.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bT.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i8, false, bF⟩
      | _ => .scalar ⟨.i8, false, bT⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bF rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i8 bT rfl hTr1
    have hMap : twoU8Args.map (SymVal.eval env) =
        [.scalar ⟨.i8, false, bF⟩, .scalar ⟨.i8, false, bT⟩] := by
      dsimp only [twoU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 bF rfl hTr0,
          symVal_var_eval env 1 .i8 bT rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_5 (twoU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
    have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
    have hL4 : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
    have hL5 : (BitVec.ofNat 128 5).toNat < intWidthModulus .i8 := by decide
    have hTrC0 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hTrC3 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := by decide
    have hTrC4 : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := by decide
    have hTrC5 : truncateBitsComp .i8 (BitVec.ofNat 128 5) = BitVec.ofNat 128 5 := by decide
    have hFGt5 : (SymBool.cmp .gt (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 5)⟩)).eval env =
        decide (5 < bF.toNat) := by
      rw [hTrC5]
      exact symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL5) hM0 hL5
    have hTGt5 : (SymBool.cmp .gt (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 5)⟩)).eval env =
        decide (5 < bT.toNat) := by
      rw [hTrC5]
      exact symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL5) hM1 hL5
    have hFEqT : (SymBool.cmp .eq (.var 0 .i8 false) (.var 1 .i8 false)).eval env =
        decide (bF.toNat = bT.toNat) :=
      symBool_cmp_eq_uint hEv0 hEv1 hM0 hM1
    have hFEq4 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bF.toNat = 4) := by
      rw [hTrC4]
      exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL4) hM0 hL4
    have hTEq4 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bT.toNat = 4) := by
      rw [hTrC4]
      exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL4) hM1 hL4
    have hFEq3 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bF.toNat = 3) := by
      rw [hTrC3]
      exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL3) hM0 hL3
    have hTEq0 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bT.toNat = 0) := by
      rw [hTrC0]
      exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
    have hTEq5 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 5)⟩)).eval env =
        decide (bT.toNat = 5) := by
      rw [hTrC5]
      exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL5) hM1 hL5
    have hFEq5 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 5)⟩)).eval env =
        decide (bF.toNat = 5) := by
      rw [hTrC5]
      exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL5) hM0 hL5
    have hTEq3 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bT.toNat = 3) := by
      rw [hTrC3]
      exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL3) hM1 hL3
    let valid : Bool := devTransBool bF.toNat bT.toNat
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool valid) treeDevTrans := by
      dsimp only [treeDevTrans, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h1F => ?_, fun h1T => ?_⟩
      · rw [hFGt5] at h1F; have p1 := of_decide_eq_false h1F
        refine ⟨fun h2F => ?_, fun h2T => ?_⟩
        · rw [hTGt5] at h2F; have p2 := of_decide_eq_false h2F
          refine ⟨fun h3F => ?_, fun h3T => ?_⟩
          · rw [hFEqT] at h3F; have p3 := of_decide_eq_false h3F
            refine ⟨fun h4F => ?_, fun h4T => ?_⟩
            · rw [hFEq4] at h4F; have p4 := of_decide_eq_false h4F
              refine ⟨fun h5F => ?_, fun h5T => ?_⟩
              · rw [hTEq4] at h5F; have p5 := of_decide_eq_false h5F
                refine ⟨fun h6F => ?_, fun h6T => ?_⟩
                · rw [hFEq3] at h6F; have p6 := of_decide_eq_false h6F
                  refine ⟨fun h7F => ?_, fun h7T => ?_⟩
                  · rw [hFEq5] at h7F; have p7 := of_decide_eq_false h7F
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, valid, devTransBool]
                    rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                        ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                        ite_prop_false p7]
                  · rw [hFEq5] at h7T; have p7 := of_decide_eq_true h7T
                    refine ⟨fun h8F => ?_, fun h8T => ?_⟩
                    · rw [hTEq3] at h8F; have p8 := of_decide_eq_false h8F
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, valid, devTransBool]
                      rw [hTEq0, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                          ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                          ite_prop_true p7, ite_prop_false p8]
                    · rw [hTEq3] at h8T; have p8 := of_decide_eq_true h8T
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, valid, devTransBool]
                      rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                          ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                          ite_prop_true p7, ite_prop_true p8]
                · rw [hFEq3] at h6T; have p6 := of_decide_eq_true h6T
                  refine ⟨fun h6bF => ?_, fun h6bT => ?_⟩
                  · rw [hTEq0] at h6bF; have p6b := of_decide_eq_false h6bF
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, valid, devTransBool]
                    rw [hTEq5, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                        ite_prop_false p4, ite_prop_false p5, ite_prop_true p6,
                        ite_prop_false p6b]
                  · rw [hTEq0] at h6bT; have p6b := of_decide_eq_true h6bT
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, valid, devTransBool]
                    rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                        ite_prop_false p4, ite_prop_false p5, ite_prop_true p6,
                        ite_prop_true p6b]
              · rw [hTEq4] at h5T; have p5 := of_decide_eq_true h5T
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, valid, devTransBool]
                rw [hFEq3, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                    ite_prop_false p4, ite_prop_true p5]
            · rw [hFEq4] at h4T; have p4 := of_decide_eq_true h4T
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, valid, devTransBool]
              rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3, ite_prop_true p4]
          · rw [hFEqT] at h3T; have p3 := of_decide_eq_true h3T
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, valid, devTransBool]
            rw [ite_prop_false p1, ite_prop_false p2, ite_prop_true p3]
        · rw [hTGt5] at h2T; have p2 := of_decide_eq_true h2T
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, valid, devTransBool]
          rw [ite_prop_false p1, ite_prop_true p2]
      · rw [hFGt5] at h1T; have p1 := of_decide_eq_true h1T
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, valid, devTransBool]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeDevTrans) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    exact ⟨hRes.1, hRes.2.2.1, valid, devTransBool_sat bF.toNat bT.toNat,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `can_remove_device_state` (`body_6`) -/

private noncomputable def u8U64Args : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeCanRemove : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 24
      (symProgEntry 6 Captured.body_6 u8U64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_remove_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.CanRemoveDeviceContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sState, .scalar sChunks] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesID5CanRemove sState.bits.toNat sChunks.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bS, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bC, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, bS⟩, .scalar ⟨.i64, false, bC⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bS.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bC.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i8, false, bS⟩
      | _ => .scalar ⟨.i64, false, bC⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bS rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bC rfl hTr1
    have hMap : u8U64Args.map (SymVal.eval env) =
        [.scalar ⟨.i8, false, bS⟩, .scalar ⟨.i64, false, bC⟩] := by
      dsimp only [u8U64Args, List.map]
      rw [symVal_var_eval env 0 .i8 bS rfl hTr0,
          symVal_var_eval env 1 .i64 bC rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (u8U64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hL4 : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
    have hTr4 : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := by decide
    have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hSEq4 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bS.toNat = 4) := by
      rw [hTr4]
      exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL4) hM0 hL4
    have hCEq0 : (SymBool.cmp .eq (.var 1 .i64 false)
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bC.toNat = 0) := by
      rw [hTr0_64]
      exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0) hM1 hL0
    let ok : Bool := if bS.toNat = 4 then decide (bC.toNat = 0) else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeCanRemove := by
      dsimp only [treeCanRemove, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNot4 => ?_, fun hIs4 => ?_⟩
      · rw [hSEq4] at hNot4
        have hN : ¬ (bS.toNat = 4) := of_decide_eq_false hNot4
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_false hN]
      · rw [hSEq4] at hIs4
        have hY : bS.toNat = 4 := of_decide_eq_true hIs4
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hCEq0, ite_prop_true hY]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 24) rfl rfl env hVE (t := treeCanRemove) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesID5CanRemove bS.toNat bC.toNat ok := by
      dsimp only [Spec.SatisfiesID5CanRemove, ok]
      cases Decidable.em (bS.toNat = 4) with
      | inl h4 =>
        rw [ite_prop_true h4]
        exact ⟨fun h => ⟨h4, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩
      | inr hN4 =>
        rw [ite_prop_false hN4]
        exact ⟨fun h => (by cases h), fun h => False.elim (hN4 h.1)⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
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

/-! ## 8. `chunk_write_durable` (`I-L5`, `body_7`) -/

private noncomputable def durableSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeDurable : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 durableSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem chunk_durable_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.ChunkDurableContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sD, .scalar sM, .scalar sV] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ met : Bool,
          Spec.SatisfiesIL5ChunkDurable sD.bits.toNat sM.bits.toNat sV.bits.toNat met ∧
          Behavior ep q (.returned ⟨.bool met, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool met, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bD, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bM, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bV, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bD.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bM.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bV.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bD⟩
      | 1 => .scalar ⟨.i64, false, bM⟩
      | _ => .scalar ⟨.i64, false, bV⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bD rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bM rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bV rfl hTr2
    have hMap : durableSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      dsimp only [durableSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bD rfl hTr0,
          symVal_var_eval env 1 .i64 bM rfl hTr1,
          symVal_var_eval env 2 .i64 bV rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_7 (durableSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let met : Bool := decide (bM.toNat ≤ bD.toNat ∧ bV.toNat ≤ bD.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool met) treeDurable := by
      dsimp only [treeDurable, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hNotLt
        have hMle : bM.toNat ≤ bD.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotLt)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, met]
        rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2]
        apply congrArg Val.bool
        cases Decidable.em (bV.toNat ≤ bD.toNat) with
        | inl hF => rw [decide_eq_true hF, decide_eq_true ⟨hMle, hF⟩]
        | inr hF => rw [decide_eq_false hF, decide_eq_false (fun h => hF h.2)]
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hLt
        have hDltM : bD.toNat < bM.toNat := of_decide_eq_true hLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, met]
        rw [decide_eq_false (fun h => Nat.lt_irrefl _ (Nat.lt_of_lt_of_le hDltM h.1))]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeDurable) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL5ChunkDurable bD.toNat bM.toNat bV.toNat met :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, met, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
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
  exact hC.1

public theorem verify : Expected.claim := by
  have hP0 := can_place_proof
  have hP1 := lift_slot_proof
  have hP23 := band_and_clamp_proof
  have hP4 := change_durability_proof
  have hP5 := device_transition_proof
  have hP6 := can_remove_proof
  have hP7 := chunk_durable_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨hP0.2, hP1.2, hP23.2.2.1, hP23.2.2.2, hP4.2, hP5.2, hP6.2, hP7.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP0.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP1.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP23.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP23.2.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP4.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP5.1 args hV⟩
            | succ d6 =>
              cases d6 with
              | zero =>
                have hEq : Captured.body_6 = body := Option.some.inj hFound
                subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP6.1 args hV⟩
              | succ d7 =>
                cases d7 with
                | zero =>
                  have hEq : Captured.body_7 = body := Option.some.inj hFound
                  subst hEq; exact ⟨hFound, by decide, fun args hV _ => hP7.1 args hV⟩
                | succ _ => cases hFound

end Proof
