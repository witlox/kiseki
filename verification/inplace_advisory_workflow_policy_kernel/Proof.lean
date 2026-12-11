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

/-! ## 1. `budget_child_within_parent` (`body_0`) -/

private noncomputable def budgetArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i64 false),
   .scalar (.var 4 .i32 false), .scalar (.var 5 .i32 false),
   .scalar (.var 6 .i32 false), .scalar (.var 7 .i64 false)]

private noncomputable def treeBudgetChild : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 80
      (symProgEntry 0 Captured.body_0 budgetArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem budget_child_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.BudgetChildContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar pH, .scalar pF, .scalar pP, .scalar pB,
         .scalar cH, .scalar cF, .scalar cP, .scalar cB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA7BudgetChild
            pH.bits.toNat pF.bits.toNat pP.bits.toNat pB.bits.toNat
            cH.bits.toNat cF.bits.toNat cP.bits.toNat cB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
    let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
    let ⟨v6, r6, hr6, hc6, hm6⟩ := checkArgsMatch_cons_iff.mp hm5
    let ⟨v7, r7, hr7, hc7, hm7⟩ := checkArgsMatch_cons_iff.mp hm6
    have hr8 : r7 = [] := checkArgsMatch_nil_iff.mp hm7
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    let ⟨b6, hv6, hTr6⟩ := checkVal_int_iff.mp hc6
    let ⟨b7, hv7, hTr7⟩ := checkVal_int_iff.mp hc7
    have hArgsEq : args = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i32, false, b4⟩, .scalar ⟨.i32, false, b5⟩,
        .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM5 := toNat_lt_modulus_of_trunc hTr5
    have hM6 := toNat_lt_modulus_of_trunc hTr6
    have hM7 := toNat_lt_modulus_of_trunc hTr7
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | 1 => .scalar ⟨.i32, false, b1⟩
      | 2 => .scalar ⟨.i32, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | 4 => .scalar ⟨.i32, false, b4⟩
      | 5 => .scalar ⟨.i32, false, b5⟩
      | 6 => .scalar ⟨.i32, false, b6⟩
      | _ => .scalar ⟨.i64, false, b7⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i32 b4 rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i32 b5 rfl hTr5
    have hEv6 := symScalar_var_eval env 6 .i32 b6 rfl hTr6
    have hEv7 := symScalar_var_eval env 7 .i64 b7 rfl hTr7
    have hMap : budgetArgs.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i32, false, b4⟩, .scalar ⟨.i32, false, b5⟩,
        .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
      dsimp only [budgetArgs, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i32 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i32 b4 rfl hTr4,
          symVal_var_eval env 5 .i32 b5 rfl hTr5,
          symVal_var_eval env 6 .i32 b6 rfl hTr6,
          symVal_var_eval env 7 .i64 b7 rfl hTr7]
    have hVE : ValidEntryArgs Captured.body_0 (budgetArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      decide (b4.toNat ≤ b0.toNat) && decide (b5.toNat ≤ b1.toNat) &&
      decide (b6.toNat ≤ b2.toNat) && decide (b7.toNat ≤ b3.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeBudgetChild := by
      dsimp only [treeBudgetChild, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · rw [symBool_cmp_le_uint hEv4 hEv0 hM4 hM0] at hF1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hF1]; rfl
      · rw [symBool_cmp_le_uint hEv4 hEv0 hM4 hM0] at hT1
        refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
        · rw [symBool_cmp_le_uint hEv5 hEv1 hM5 hM1] at hF2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hT1, hF2]; rfl
        · rw [symBool_cmp_le_uint hEv5 hEv1 hM5 hM1] at hT2
          refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
          · rw [symBool_cmp_le_uint hEv6 hEv2 hM6 hM2] at hF3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hT1, hT2, hF3]; rfl
          · rw [symBool_cmp_le_uint hEv6 hEv2 hM6 hM2] at hT3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [hT1, hT2, hT3, symBool_cmp_le_uint hEv7 hEv3 hM7 hM3]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeBudgetChild) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA7BudgetChild
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat b5.toNat b6.toNat b7.toNat ok := by
      dsimp only [Spec.SatisfiesIWA7BudgetChild, ok]
      cases h1 : decide (b4.toNat ≤ b0.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        cases h2 : decide (b5.toNat ≤ b1.toNat) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h2) h.2.1)⟩
        | true =>
          cases h3 : decide (b6.toNat ≤ b2.toNat) with
          | false =>
            exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h3) h.2.2.1)⟩
          | true =>
            exact ⟨fun h4 => ⟨of_decide_eq_true h1, of_decide_eq_true h2,
                              of_decide_eq_true h3, of_decide_eq_true h4⟩,
                   fun h => decide_eq_true h.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  let ⟨v6, r6, hr6, hc6, hm6⟩ := checkArgsMatch_cons_iff.mp hm5
  let ⟨v7, r7, hr7, hc7, hm7⟩ := checkArgsMatch_cons_iff.mp hm6
  have hr8 : r7 = [] := checkArgsMatch_nil_iff.mp hm7
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  let ⟨b5, hv5, _⟩ := checkVal_int_iff.mp hc5
  let ⟨b6, hv6, _⟩ := checkVal_int_iff.mp hc6
  let ⟨b7, hv7, _⟩ := checkVal_int_iff.mp hc7
  have hEq : args = [
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
      .scalar ⟨.i32, false, b4⟩, .scalar ⟨.i32, false, b5⟩,
      .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
        hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `advisory_opt_out_transition_valid` (`body_1`) -/

private noncomputable def optOutArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false), .bool (.var 2), .bool (.var 3)]

private noncomputable def treeOptOut : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 80
      (symProgEntry 1 Captured.body_1 optOutArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem opt_out_trans_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.OptOutTransContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sFrom, .scalar sTo, .bool isAdm, .bool isRev] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA12Transition sFrom.bits.toNat sTo.bits.toNat isAdm isRev ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨isAdm, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨isRev, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool isAdm, .bool isRev] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .scalar ⟨.i8, false, b1⟩
      | 2 => .bool isAdm
      | _ => .bool isRev
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i8 b1 rfl hTr1
    have e2 := symBool_var_eval env 2 isAdm rfl
    have e3 := symBool_var_eval env 3 isRev rfl
    have hMap : optOutArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool isAdm, .bool isRev] := by
      dsimp only [optOutArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_var_eval env 1 .i8 b1 rfl hTr1,
          symVal_bool_var_eval env 2 isAdm rfl,
          symVal_bool_var_eval env 3 isRev rfl]
    have hVE : ValidEntryArgs Captured.body_1 (optOutArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if isRev then (decide (b0.toNat = 2) && decide (b1.toNat = 0))
      else if decide (b0.toNat = 0) then
        (if decide (b1.toNat = 1) then true else if decide (b1.toNat = 2) then isAdm else false)
      else if decide (b0.toNat = 1) then decide (b1.toNat = 2)
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeOptOut := by
      dsimp only [treeOptOut, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      refine ⟨fun hFRev => ?_, fun hTRev => ?_⟩
      · rw [e3] at hFRev
        have hnRev : ¬ (isRev = true) := by rw [hFRev]; decide
        refine ⟨fun hFF0 => ?_, fun hTF0 => ?_⟩
        · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
          rw [hTr0_8, hEq0, hBv0] at hFF0
          have hnF0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hFF0]; decide
          refine ⟨fun hFF1 => ?_, fun hTF1 => ?_⟩
          · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
            rw [hTr1_8, hEq1, hBv1] at hFF1
            have hnF1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hFF1]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [ite_prop_false hnRev, ite_prop_false hnF0, ite_prop_false hnF1]
          · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
            rw [hTr1_8, hEq1, hBv1] at hTF1
            have hEqTo2 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [hTr2_8, hEqTo2, hBv2, ite_prop_false hnRev, ite_prop_false hnF0, ite_prop_true hTF1]
        · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
          rw [hTr0_8, hEq0, hBv0] at hTF0
          refine ⟨fun hFTo1 => ?_, fun hTTo1 => ?_⟩
          · have hEqTo1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
            rw [hTr1_8, hEqTo1, hBv1] at hFTo1
            have hnTo1 : ¬ (decide (b1.toNat = 1) = true) := by rw [hFTo1]; decide
            refine ⟨fun hFTo2 => ?_, fun hTTo2 => ?_⟩
            · have hEqTo2 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
              rw [hTr2_8, hEqTo2, hBv2] at hFTo2
              have hnTo2 : ¬ (decide (b1.toNat = 2) = true) := by rw [hFTo2]; decide
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [ite_prop_false hnRev, ite_prop_true hTF0, ite_prop_false hnTo1, ite_prop_false hnTo2]
            · have hEqTo2 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
              rw [hTr2_8, hEqTo2, hBv2] at hTTo2
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [e2, ite_prop_false hnRev, ite_prop_true hTF0, ite_prop_false hnTo1, ite_prop_true hTTo2]
          · have hEqTo1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
            rw [hTr1_8, hEqTo1, hBv1] at hTTo1
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [ite_prop_false hnRev, ite_prop_true hTF0, ite_prop_true hTTo1]
      · rw [e3] at hTRev
        refine ⟨fun hFF2 => ?_, fun hTF2 => ?_⟩
        · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
          rw [hTr2_8, hEq2, hBv2] at hFF2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_true hTRev, hFF2]; rfl
        · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
          rw [hTr2_8, hEq2, hBv2] at hTF2
          have hEqTo0 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hTr0_8, hEqTo0, hBv0, ite_prop_true hTRev, hTF2]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeOptOut) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA12Transition b0.toNat b1.toNat isAdm isRev ok := by
      dsimp only [Spec.SatisfiesIWA12Transition, ok]
      cases isRev with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        refine ⟨fun _ => ?_, fun h => (by cases h)⟩
        cases h1 : decide (b0.toNat = 2) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
        | true =>
          exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
                 fun h => decide_eq_true h.2⟩
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        refine ⟨fun h => (by cases h), fun _ => ?_⟩
        cases hf0 : decide (b0.toNat = 0) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          have hp0 := of_decide_eq_true hf0
          cases ht1 : decide (b1.toNat = 1) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            exact ⟨fun _ => Or.inl ⟨hp0, Or.inl (of_decide_eq_true ht1)⟩, fun _ => rfl⟩
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            have hnt1 := of_decide_eq_false ht1
            cases ht2 : decide (b1.toNat = 2) with
            | true =>
              rw [ite_prop_true (rfl : true = true)]
              have hpt2 := of_decide_eq_true ht2
              exact ⟨fun hAdm => Or.inl ⟨hp0, Or.inr ⟨hAdm, hpt2⟩⟩,
                     fun h => by
                       cases h with
                       | inl hA =>
                         cases hA.2 with
                         | inl h1 => exact False.elim (hnt1 h1)
                         | inr h2 => exact h2.1
                       | inr hB =>
                         have h01 : 0 = 1 := hp0.symm.trans hB.1
                         exact False.elim (by cases h01)⟩
            | false =>
              rw [ite_prop_false (by decide : ¬ (false = true))]
              have hnt2 := of_decide_eq_false ht2
              exact ⟨fun h => (by cases h),
                     fun h => by
                       cases h with
                       | inl hA =>
                         cases hA.2 with
                         | inl h1 => exact False.elim (hnt1 h1)
                         | inr h2 => exact False.elim (hnt2 h2.2)
                       | inr hB =>
                         have h01 : 0 = 1 := hp0.symm.trans hB.1
                         exact False.elim (by cases h01)⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hnf0 := of_decide_eq_false hf0
          cases hf1 : decide (b0.toNat = 1) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            have hp1 := of_decide_eq_true hf1
            exact ⟨fun ht2 => Or.inr ⟨hp1, of_decide_eq_true ht2⟩,
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hnf0 hA.1)
                     | inr hB => exact decide_eq_true hB.2⟩
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            have hnf1 := of_decide_eq_false hf1
            exact ⟨fun h => (by cases h),
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hnf0 hA.1)
                     | inr hB => exact False.elim (hnf1 hB.1)⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool b2, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `advisory_state_allows_declare` (`body_2`) -/

private noncomputable def oneU8Args : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeAllowsDecl : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem allows_decl_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.AllowsDeclareContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA12AllowsDeclare sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, b0⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_2 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeAllowsDecl := by
      dsimp only [treeAllowsDecl, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [hTr0_8, hEq0, hBv0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeAllowsDecl) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA12AllowsDeclare b0.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `advisory_state_allows_existing_hints` (`body_3`) -/

private noncomputable def treeAllowsHints : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem allows_hints_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.AllowsHintsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA12AllowsHints sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, b0⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_3 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 0) || decide (b0.toNat = 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeAllowsHints := by
      dsimp only [treeAllowsHints, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hF0
        have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hTr1_8, hEq1, hBv1, hF0]; rfl
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hT0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hT0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeAllowsHints) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA12AllowsHints b0.toNat ok := by
      dsimp only [Spec.SatisfiesIWA12AllowsHints, ok]
      cases h0 : decide (b0.toNat = 0) with
      | true => exact ⟨fun _ => Or.inl (of_decide_eq_true h0), fun _ => rfl⟩
      | false =>
        have hn0 := of_decide_eq_false h0
        exact ⟨fun h1 => Or.inr (of_decide_eq_true h1),
               fun h => by
                 cases h with
                 | inl hp0 => exact False.elim (hn0 hp0)
                 | inr hp1 => exact decide_eq_true hp1⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `phase_advance_is_monotonic` (`body_4`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treePhaseMono : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem phase_mono_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.PhaseMonoContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sCurr, .scalar sReq] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA13PhaseMono sCurr.bits.toNat sReq.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_4 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treePhaseMono := by
      dsimp only [treePhaseMono, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_gt_uint hEv1 hEv0 hM1 hM0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treePhaseMono) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA13PhaseMono b0.toNat b1.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 6. `phase_ring_should_evict` (`body_5`) -/

private noncomputable def treePhaseEvict : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem phase_evict_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.PhaseEvictContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sLen, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ev : Bool,
          Spec.SatisfiesIWA13PhaseEvict sLen.bits.toNat sMax.bits.toNat ev ∧
          Behavior ep q (.returned ⟨.bool ev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ev, ⟨[]⟩⟩)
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
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_5 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ev : Bool := decide (b1.toNat < b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ev) treePhaseEvict := by
      dsimp only [treePhaseEvict, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ev]
      rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treePhaseEvict) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA13PhaseEvict b0.toNat b1.toNat ev :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ev, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

/-! ## 7. `workflow_ttl_is_expired` (`body_6`) -/

private noncomputable def treeWfTtl : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 64
      (symProgEntry 6 Captured.body_6 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem wf_ttl_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.WfTtlContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sTtl, .scalar sEl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exp : Bool,
          Spec.SatisfiesIWA10WfTtl sTtl.bits.toNat sEl.bits.toNat exp ∧
          Behavior ep q (.returned ⟨.bool exp, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exp, ⟨[]⟩⟩)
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
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .scalar ⟨.i64, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let exp : Bool := decide (0 < b0.toNat) && decide (b0.toNat < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool exp) treeWfTtl := by
      dsimp only [treeWfTtl, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · have hGt0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hGt0, hBv0] at hF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, exp]
        rw [hF]; rfl
      · have hGt0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hGt0, hBv0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, exp]
        rw [hT, symBool_cmp_gt_uint hEv1 hEv0 hM1 hM0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeWfTtl) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA10WfTtl b0.toNat b1.toNat exp := by
      dsimp only [Spec.SatisfiesIWA10WfTtl, exp]
      cases h1 : decide (0 < b0.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, exp, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 8. `hint_within_capability_bounds` (`body_7`) -/

private noncomputable def capArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .scalar (.var 2 .i8 false),
   .scalar (.var 3 .i8 false), .bool (.var 4)]

private noncomputable def treeCapBounds : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 capArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem cap_bounds_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.CapBoundsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.bool hasH, .bool isT, .scalar sReqP, .scalar sMaxP, .bool profOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA14CapBounds hasH isT sReqP.bits.toNat sMaxP.bits.toNat profOk ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
    have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
    let ⟨hasH, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨isT, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨profOk, hv4⟩ := checkVal_bool_iff.mp hc4
    have hArgsEq : args = [
        .bool hasH, .bool isT, .scalar ⟨.i8, false, b2⟩,
        .scalar ⟨.i8, false, b3⟩, .bool profOk] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool hasH
      | 1 => .bool isT
      | 2 => .scalar ⟨.i8, false, b2⟩
      | 3 => .scalar ⟨.i8, false, b3⟩
      | _ => .bool profOk
    have e0 := symBool_var_eval env 0 hasH rfl
    have e1 := symBool_var_eval env 1 isT rfl
    have hEv2 := symScalar_var_eval env 2 .i8 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i8 b3 rfl hTr3
    have e4 := symBool_var_eval env 4 profOk rfl
    have hMap : capArgs.map (SymVal.eval env) = [
        .bool hasH, .bool isT, .scalar ⟨.i8, false, b2⟩,
        .scalar ⟨.i8, false, b3⟩, .bool profOk] := by
      dsimp only [capArgs, List.map]
      rw [symVal_bool_var_eval env 0 hasH rfl,
          symVal_bool_var_eval env 1 isT rfl,
          symVal_var_eval env 2 .i8 b2 rfl hTr2,
          symVal_var_eval env 3 .i8 b3 rfl hTr3,
          symVal_bool_var_eval env 4 profOk rfl]
    have hVE : ValidEntryArgs Captured.body_7 (capArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := ((!hasH) || (!isT)) && decide (b2.toNat ≤ b3.toNat) && profOk
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeCapBounds := by
      dsimp only [treeCapBounds, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFH => ?_, fun hTH => ?_⟩
      · rw [e0] at hFH
        refine ⟨fun hFP => ?_, fun hTP => ?_⟩
        · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hFP
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFH, hFP]; rfl
        · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hTP
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e4, hFH, hTP]; rfl
      · rw [e0] at hTH
        refine ⟨fun hFT => ?_, fun hTT => ?_⟩
        · rw [e1] at hFT
          refine ⟨fun hFP => ?_, fun hTP => ?_⟩
          · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hFP
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hTH, hFT, hFP]; rfl
          · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hTP
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [e4, hTH, hFT, hTP]; rfl
        · rw [e1] at hTT
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTH, hTT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCapBounds) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA14CapBounds hasH isT b2.toNat b3.toNat profOk ok := by
      dsimp only [Spec.SatisfiesIWA14CapBounds, ok]
      refine ⟨fun hBoth => ?_, ?_⟩
      · rw [hBoth.1, hBoth.2]; rfl
      · cases hasH with
        | false =>
          cases hP : decide (b2.toNat ≤ b3.toNat) with
          | false =>
            exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false hP) h.2.1)⟩
          | true =>
            exact ⟨fun hPr => ⟨Or.inl rfl, of_decide_eq_true hP, hPr⟩, fun h => h.2.2⟩
        | true =>
          cases isT with
          | true =>
            exact ⟨fun h => (by cases h),
                   fun h => by cases h.1 with | inl h1 => cases h1 | inr h2 => cases h2⟩
          | false =>
            cases hP : decide (b2.toNat ≤ b3.toNat) with
            | false =>
              exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false hP) h.2.1)⟩
            | true =>
              exact ⟨fun hPr => ⟨Or.inr rfl, of_decide_eq_true hP, hPr⟩, fun h => h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  have hEq : args = [
      .bool b0, .bool b1, .scalar ⟨.i8, false, b2⟩,
      .scalar ⟨.i8, false, b3⟩, .bool b4] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `uniform_scope_error_code` (`body_8`) -/

private noncomputable def twoBoolArgs : List SymVal := [.bool (.var 0), .bool (.var 1)]

private noncomputable def treeScopeCode : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 64
      (symProgEntry 8 Captured.body_8 twoBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem scope_code_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.ScopeCodeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.bool exT, .bool ownT] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIWA6ScopeCode exT ownT sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨exT, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨ownT, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool exT, .bool ownT] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool exT
      | _ => .bool ownT
    have e0 := symBool_var_eval env 0 exT rfl
    have e1 := symBool_var_eval env 1 ownT rfl
    have hMap : twoBoolArgs.map (SymVal.eval env) = [.bool exT, .bool ownT] := by
      dsimp only [twoBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 exT rfl, symVal_bool_var_eval env 1 ownT rfl]
    have hVE : ValidEntryArgs Captured.body_8 (twoBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if exT && ownT then 0 else 14
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLtM : outNat < intWidthModulus .i8 := by
      dsimp only [outNat]
      cases exT <;> cases ownT <;> decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .scalar sOut) treeScopeCode := by
      dsimp only [treeScopeCode, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFEx => ?_, fun hTEx => ?_⟩
      · rw [e0] at hFEx
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hFEx]; rfl
      · rw [e0] at hTEx
        refine ⟨fun hFOwn => ?_, fun hTOwn => ?_⟩
        · rw [e1] at hFOwn
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTEx, hFOwn]; rfl
        · rw [e1] at hTOwn
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTEx, hTOwn]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeScopeCode) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA6ScopeCode exT ownT sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIWA6ScopeCode, outNat]
      cases exT <;> cases ownT <;> decide
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.bool b0, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`9/9` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := budget_child_proof
  have h1 := opt_out_trans_proof
  have h2 := allows_decl_proof
  have h3 := allows_hints_proof
  have h4 := phase_mono_proof
  have h5 := phase_evict_proof
  have h6 := wf_ttl_proof
  have h7 := cap_bounds_proof
  have h8 := scope_code_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2, h7.2, h8.2⟩⟩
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
                | succ d8 =>
                  cases d8 with
                  | zero =>
                    have hEq : Captured.body_8 = body := Option.some.inj hFound
                    subst hEq; exact ⟨hFound, by decide, fun args hV _ => h8.1 args hV⟩
                  | succ _ => cases hFound

end Proof
