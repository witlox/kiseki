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

private theorem symBool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymBool.var id).eval env = b := by
  dsimp only [SymBool.eval]
  rw [hEnv]

private theorem symVal_bool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymVal.bool (.var id)).eval env = .bool b :=
  congrArg Val.bool (symBool_var_eval env id b hEnv)

private theorem and_true_iff {a b : Bool} : (a && b) = true ↔ (a = true ∧ b = true) := by
  cases a <;> cases b <;> decide

private theorem sub_window {t n w : Nat} : (w ≤ n ∧ t ≤ n - w) ↔ t + w ≤ n :=
  ⟨fun h => Nat.add_le_of_le_sub h.1 h.2,
   fun h => ⟨Nat.le_trans (Nat.le_add_left w t) h, Nat.le_sub_of_add_le h⟩⟩

/-! ## 1. `horizon_moves` (`body_0`) -/

private noncomputable def args0 : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false)]

private noncomputable def tree0 : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 args0) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem proof0 :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.HorizonMovesContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sFrom, .scalar sTo, .scalar sHanded, .scalar sAway, .scalar sNow, .scalar sWindow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIA8Horizon sFrom.bits.toNat sTo.bits.toNat sHanded.bits.toNat sAway.bits.toNat sNow.bits.toNat sWindow.bits.toNat ok ∧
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
    have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM5 := toNat_lt_modulus_of_trunc hTr5
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | 4 => .scalar ⟨.i64, false, b4⟩
      | _ => .scalar ⟨.i64, false, b5⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 b5 rfl hTr5
    have hMap : args0.map (SymVal.eval env) = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
      dsimp only [args0, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1, symVal_var_eval env 2 .i64 b2 rfl hTr2, symVal_var_eval env 3 .i64 b3 rfl hTr3, symVal_var_eval env 4 .i64 b4 rfl hTr4, symVal_var_eval env 5 .i64 b5 rfl hTr5]
    have hVE : ValidEntryArgs Captured.body_0 (args0.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat) && (decide (b1.toNat ≤ b2.toNat) &&
      (decide (b5.toNat ≤ b4.toNat) && (decide (b3.toNat ≤ b4.toNat - b5.toNat) &&
        decide (b1.toNat ≤ b4.toNat - b5.toNat))))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) tree0 := by
      dsimp only [tree0, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h1 => ?_, fun h1 => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at h1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [h1]; rfl
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at h1
        refine ⟨fun h2 => ?_, fun h2 => ?_⟩
        · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at h2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [h1, h2]; rfl
        · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at h2
          refine ⟨fun h3 => ?_, fun h3 => ?_⟩
          · rw [symBool_cmp_le_uint hEv5 hEv4 hM5 hM4] at h3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [h1, h2, h3]; rfl
          · rw [symBool_cmp_le_uint hEv5 hEv4 hM5 hM4] at h3
            have hLe := of_decide_eq_true h3
            have hSub := symScalar_sub_uint hEv4 hEv5 hM4 hM5 hLe
            have hSubLt : b4.toNat - b5.toNat < intWidthModulus .i64 :=
              Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM4
            have hSubToNat : (BitVec.ofNat 128 (b4.toNat - b5.toNat)).toNat = b4.toNat - b5.toNat :=
              Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
            have hSubM : (BitVec.ofNat 128 (b4.toNat - b5.toNat)).toNat < intWidthModulus .i64 := by
              rw [hSubToNat]; exact hSubLt
            refine ⟨fun h4 => ?_, fun h4 => ?_⟩
            · rw [symBool_cmp_le_uint hEv3 hSub hM3 hSubM, hSubToNat] at h4
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [h1, h2, h3, h4]; rfl
            · rw [symBool_cmp_le_uint hEv3 hSub hM3 hSubM, hSubToNat] at h4
              have hCmp := symBool_cmp_le_uint hEv1 hSub hM1 hSubM
              rw [hSubToNat] at hCmp
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [hCmp, h1, h2, h3, h4]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := tree0) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA8Horizon b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat b5.toNat ok := by
      dsimp only [Spec.SatisfiesIA8Horizon, ok]
      refine ⟨fun h => ?_, fun h => ?_⟩
      · let ⟨h1, h'⟩ := and_true_iff.mp h
        let ⟨h2, h3⟩ := and_true_iff.mp h'
        let ⟨h4, h5⟩ := and_true_iff.mp h3
        let ⟨h6, h7⟩ := and_true_iff.mp h5
        exact ⟨of_decide_eq_true h1, of_decide_eq_true h2,
          sub_window.mp ⟨of_decide_eq_true h4, of_decide_eq_true h6⟩,
          sub_window.mp ⟨of_decide_eq_true h4, of_decide_eq_true h7⟩⟩
      · have hA := sub_window.mpr h.2.2.1
        have hW := sub_window.mpr h.2.2.2
        exact and_true_iff.mpr ⟨decide_eq_true h.1, and_true_iff.mpr ⟨decide_eq_true h.2.1,
          and_true_iff.mpr ⟨decide_eq_true hA.1, and_true_iff.mpr
            ⟨decide_eq_true hA.2, decide_eq_true hW.2⟩⟩⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  let ⟨b5, hv5, _⟩ := checkVal_int_iff.mp hc5
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `retention_has_ended` (`body_1`) -/

private noncomputable def args1 : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def tree1 : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 args1) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem proof1 :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.RetentionEndedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sTo, .scalar sNow, .scalar sKept] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIA8Ended sTo.bits.toNat sNow.bits.toNat sKept.bits.toNat ok ∧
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
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : args1.map (SymVal.eval env) = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [args1, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1, symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_1 (args1.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b2.toNat ≤ b1.toNat) && decide (b0.toNat ≤ b1.toNat - b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) tree1 := by
      dsimp only [tree1, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h1 => ?_, fun h1 => ?_⟩
      · rw [symBool_cmp_le_uint hEv2 hEv1 hM2 hM1] at h1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [h1]; rfl
      · rw [symBool_cmp_le_uint hEv2 hEv1 hM2 hM1] at h1
        have hLe := of_decide_eq_true h1
        have hSub := symScalar_sub_uint hEv1 hEv2 hM1 hM2 hLe
        have hSubLt : b1.toNat - b2.toNat < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
        have hSubToNat : (BitVec.ofNat 128 (b1.toNat - b2.toNat)).toNat = b1.toNat - b2.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
        have hSubM : (BitVec.ofNat 128 (b1.toNat - b2.toNat)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact hSubLt
        have hCmp := symBool_cmp_le_uint hEv0 hSub hM0 hSubM
        rw [hSubToNat] at hCmp
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hCmp, h1]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := tree1) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA8Ended b0.toNat b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesIA8Ended, ok]
      refine ⟨fun h => ?_, fun h => ?_⟩
      · let ⟨h1, h2⟩ := and_true_iff.mp h
        exact sub_window.mp ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩
      · have hW := sub_window.mpr h
        exact and_true_iff.mpr ⟨decide_eq_true hW.1, decide_eq_true hW.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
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

/-! ## 3. `record_may_leave` (`body_2`) -/

private noncomputable def args2 : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2), .bool (.var 3), .bool (.var 4), .bool (.var 5)]

private noncomputable def tree2 : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 args2) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem proof2 :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.RecordMayLeaveContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.bool held, .bool hasReceiver, .bool confirmed, .bool ended, .bool deferred, .bool over] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIA8Leave held hasReceiver confirmed ended deferred over ok ∧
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
    have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
    let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
    let ⟨b5, hv5⟩ := checkVal_bool_iff.mp hc5
    have hArgsEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun i =>
      match i with
      | 0 => .bool b0
      | 1 => .bool b1
      | 2 => .bool b2
      | 3 => .bool b3
      | 4 => .bool b4
      | _ => .bool b5
    have hMap : args2.map (SymVal.eval env) = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
      dsimp only [args2, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl, symVal_bool_var_eval env 1 b1 rfl, symVal_bool_var_eval env 2 b2 rfl, symVal_bool_var_eval env 3 b3 rfl, symVal_bool_var_eval env 4 b4 rfl, symVal_bool_var_eval env 5 b5 rfl]
    have hVE : ValidEntryArgs Captured.body_2 (args2.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := !b0 && ((!b1 || b2) && (b3 || (b4 && b5)))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) tree2 := by
      dsimp only [tree2, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> cases b5 <;>
        repeat' (first
          | exact ⟨rfl, rfl⟩
          | constructor
          | (intro h
             first
               | exact Bool.noConfusion (show true = false from h)
               | exact Bool.noConfusion (show false = true from h)
               | skip))
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := tree2) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA8Leave b0 b1 b2 b3 b4 b5 ok := by
      dsimp only [Spec.SatisfiesIA8Leave, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> cases b5 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  let ⟨b5, hv5⟩ := checkVal_bool_iff.mp hc5
  have hEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`3/3` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := proof0
  have h1 := proof1
  have h2 := proof2
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, ⟨h0.2, h1.2, h2.2⟩⟩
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
      | succ _ => cases hFound

end Proof
