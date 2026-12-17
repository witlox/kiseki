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

/-! ## 1. `epoch_admissible_in_window` (`body_0`) -/

private noncomputable def fourU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeEpochWindow : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 fourU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem epoch_window_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.EpochWindowContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sEp, .scalar sCurr, .scalar sMin, .scalar sShred] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK6EpochWindow
            sEp.bits.toNat sCurr.bits.toNat sMin.bits.toNat sShred.bits.toNat ok ∧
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
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .scalar ⟨.i64, false, b3⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hMap : fourU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      dsimp only [fourU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_0 (fourU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      decide (0 < b0.toNat) && decide (b0.toNat ≤ b1.toNat) &&
      decide (b2.toNat ≤ b0.toNat) && decide (b3.toNat ≤ b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeEpochWindow := by
      dsimp only [treeEpochWindow, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · have hGt := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0, hGt, hBv0] at hF1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hF1]; rfl
      · have hGt := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0, hGt, hBv0] at hT1
        refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
        · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hF2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hT1, hF2]; rfl
        · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hT2
          refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
          · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hF3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hT1, hT2, hF3]; rfl
          · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hT3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [hT1, hT2, hT3, symBool_cmp_ge_uint hEv0 hEv3 hM0 hM3]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeEpochWindow) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK6EpochWindow b0.toNat b1.toNat b2.toNat b3.toNat ok := by
      dsimp only [Spec.SatisfiesIK6EpochWindow, ok]
      refine ⟨fun hLt => ?_, ?_⟩
      · have hF4 : decide (b3.toNat ≤ b0.toNat) = false :=
          decide_eq_false (Nat.not_le_of_gt hLt)
        rw [hF4, Bool.and_false]
      · cases h1 : decide (0 < b0.toNat) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
        | true =>
          cases h2 : decide (b0.toNat ≤ b1.toNat) with
          | false =>
            exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h2) h.2.1)⟩
          | true =>
            cases h3 : decide (b2.toNat ≤ b0.toNat) with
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
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `next_rotated_epoch` (`body_1`) -/

private noncomputable def oneU64Args : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeNextEpoch : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 48
      (symProgEntry 1 Captured.body_1 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_epoch_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.NextEpochContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sCurr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIK6NextEpoch sCurr.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i64, false, b0⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hMap : oneU64Args.map (SymVal.eval env) = [.scalar ⟨.i64, false, b0⟩] := by
      dsimp only [oneU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_1 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if decide (b0.toNat < Spec.u64Max) then b0.toNat + 1 else Spec.u64Max
    let sNext : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases hLt : decide (b0.toNat < Spec.u64Max) with
      | true =>
        rw [ite_prop_true rfl]
        exact Nat.lt_of_le_of_lt (Nat.succ_le_of_lt (of_decide_eq_true hLt))
          (by decide : Spec.u64Max < intWidthModulus .i64)
      | false =>
        rw [ite_prop_false (by decide)]; decide
    have hOutToNat : sNext.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sNext.wf = true := by
      dsimp only [ScalarVal.wf, sNext]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sNext) treeNextEpoch := by
      dsimp only [treeNextEpoch, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hLMax : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hBvMax : (BitVec.ofNat 128 18446744073709551615).toNat = Spec.u64Max := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTrMax : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
          BitVec.ofNat 128 18446744073709551615 := rfl
      have hTr1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFLt => ?_, fun hTLt => ?_⟩
      · have hCmp := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hLMax) hM0 hLMax
        rw [hTrMax, hCmp, hBvMax] at hFLt
        have hNLt : ¬ (decide (b0.toNat < Spec.u64Max) = true) := by rw [hFLt]; decide
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sNext, outNat]
        rw [ite_prop_false hNLt]; rfl
      · have hCmp := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hLMax) hM0 hLMax
        rw [hTrMax, hCmp, hBvMax] at hTLt
        have hp := of_decide_eq_true hTLt
        have hSumLt : b0.toNat + (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by
          rw [hBv1]
          exact Nat.lt_of_le_of_lt (Nat.succ_le_of_lt hp) (by decide : Spec.u64Max < intWidthModulus .i64)
        have hAdd := symScalar_add_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1 hSumLt
        rw [hBv1] at hAdd
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sNext, outNat]
        rw [hTr1, hAdd, ite_prop_true hTLt]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeNextEpoch) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK6NextEpoch b0.toNat sNext.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIK6NextEpoch, outNat]
      refine ⟨fun hLt => ?_, fun hEq => ?_⟩
      · rw [ite_prop_true (decide_eq_true hLt)]
        exact ⟨rfl, Nat.lt_succ_self _⟩
      · rw [hEq, ite_prop_false (by decide)]
    exact ⟨hRes.1, hRes.2.2.1, sNext, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `rewrap_ready_for_atomic_switch` (`body_2`) & `rewrap_progress_is_done` (`body_3`) -/

private noncomputable def rewrapArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .bool (.var 3)]

private noncomputable def treeRewrapSwitch : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 rewrapArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeRewrapDone : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 rewrapArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem rewrap_switch_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.RewrapSwitchContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sComp, .scalar sFail, .scalar sTot, .bool canc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK20AtomicSwitch
            sComp.bits.toNat sFail.bits.toNat sTot.bits.toNat canc ok ∧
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
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨canc, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool canc] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .bool canc
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have e3 := symBool_var_eval env 3 canc rfl
    have hMap : rewrapArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool canc] := by
      dsimp only [rewrapArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_bool_var_eval env 3 canc rfl]
    have hVE : ValidEntryArgs Captured.body_2 (rewrapArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!canc) && decide (b1.toNat = 0) && decide (b2.toNat ≤ b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeRewrapSwitch := by
      dsimp only [treeRewrapSwitch, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFC => ?_, fun hTC => ?_⟩
      · rw [e3] at hFC
        refine ⟨fun hFF => ?_, fun hTF => ?_⟩
        · have hEq := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0) hM1 hL0
          rw [hTr0_64, hEq, hBv0] at hFF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFC, hFF]; rfl
        · have hEq := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0) hM1 hL0
          rw [hTr0_64, hEq, hBv0] at hTF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hFC, hTF, symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2]; rfl
      · rw [e3] at hTC
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTC]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeRewrapSwitch) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK20AtomicSwitch b0.toNat b1.toNat b2.toNat canc ok := by
      dsimp only [Spec.SatisfiesIK20AtomicSwitch, ok]
      cases canc with
      | true => exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
      | false =>
        cases h1 : decide (b1.toNat = 0) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.2.1)⟩
        | true =>
          exact ⟨fun h2 => ⟨rfl, of_decide_eq_true h1, of_decide_eq_true h2⟩,
                 fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

private theorem rewrap_done_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.RewrapDoneContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sComp, .scalar sFail, .scalar sTot, .bool canc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ done : Bool,
          Spec.SatisfiesIK6RewrapDone
            sComp.bits.toNat sFail.bits.toNat sTot.bits.toNat canc done ∧
          Behavior ep q (.returned ⟨.bool done, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool done, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨canc, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool canc] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .bool canc
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have e3 := symBool_var_eval env 3 canc rfl
    have hMap : rewrapArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool canc] := by
      dsimp only [rewrapArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_bool_var_eval env 3 canc rfl]
    have hVE : ValidEntryArgs Captured.body_3 (rewrapArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let done : Bool :=
      if canc then true
      else if decide (b2.toNat ≤ b0.toNat) then true
      else decide (b2.toNat - b0.toNat ≤ b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool done) treeRewrapDone := by
      dsimp only [treeRewrapDone, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFC => ?_, fun hTC => ?_⟩
      · rw [e3] at hFC
        have hnC : ¬ (canc = true) := by rw [hFC]; decide
        refine ⟨fun hFGe => ?_, fun hTGe => ?_⟩
        · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hFGe
          have hnGe : ¬ (decide (b2.toNat ≤ b0.toNat) = true) := by rw [hFGe]; decide
          have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hFGe))
          have hSub := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
          have hSubLt : b2.toNat - b0.toNat < intWidthModulus .i64 :=
            Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
          have hSubToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat = b2.toNat - b0.toNat :=
            Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
          have hSubM : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
            rw [hSubToNat]; exact hSubLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, done]
          rw [ite_prop_false hnC, ite_prop_false hnGe]
          have hCmp := symBool_cmp_ge_uint hEv1 hSub hM1 hSubM
          rw [hSubToNat] at hCmp
          rw [hCmp]
        · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hTGe
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, done]
          rw [ite_prop_false hnC, ite_prop_true hTGe]
      · rw [e3] at hTC
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, done]
        rw [ite_prop_true hTC]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeRewrapDone) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK6RewrapDone b0.toNat b1.toNat b2.toNat canc done := by
      dsimp only [Spec.SatisfiesIK6RewrapDone, done]
      cases canc with
      | true =>
        rw [ite_prop_true rfl]
        exact ⟨fun _ => Or.inl rfl, fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        cases hGe : decide (b2.toNat ≤ b0.toNat) with
        | true =>
          rw [ite_prop_true rfl]
          have hp := of_decide_eq_true hGe
          exact ⟨fun _ => Or.inr (Nat.le_trans hp (Nat.le_add_right _ _)), fun _ => rfl⟩
        | false =>
          rw [ite_prop_false (by decide)]
          have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hGe))
          refine ⟨fun h => ?_, fun h => ?_⟩
          · have hSubLe := of_decide_eq_true h
            have hAdd := Nat.add_le_add_left hSubLe b0.toNat
            rw [Nat.add_sub_of_le hLe] at hAdd
            exact Or.inr hAdd
          · cases h with
            | inl hc => cases hc
            | inr hSum =>
              apply decide_eq_true
              have hSub := Nat.sub_le_sub_right hSum b0.toNat
              rw [Nat.add_sub_cancel_left] at hSub
              exact hSub
    exact ⟨hRes.1, hRes.2.2.1, done, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `can_shred_with_compliance` (`body_4`) -/

private noncomputable def threeBoolArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2)]

private noncomputable def treeCanShred : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 48
      (symProgEntry 4 Captured.body_4 threeBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_shred_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.CanShredContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.bool retention, .bool holdActive, .bool override] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK5ShredCompliance retention holdActive override ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.bool b0, .bool b1, .bool b2] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool b0
      | 1 => .bool b1
      | _ => .bool b2
    have e0 := symBool_var_eval env 0 b0 rfl
    have e1 := symBool_var_eval env 1 b1 rfl
    have e2v := symVal_bool_var_eval env 2 b2 rfl
    have hMap : threeBoolArgs.map (SymVal.eval env) = [.bool b0, .bool b1, .bool b2] := by
      dsimp only [threeBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl, symVal_bool_var_eval env 1 b1 rfl, e2v]
    have hVE : ValidEntryArgs Captured.body_4 (threeBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!b0) || b1 || b2
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeCanShred := by
      dsimp only [treeCanShred, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · rw [e0] at hF0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]; rw [hF0]; rfl
      · rw [e0] at hT0
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · rw [e1] at hF1
          refine ⟨rfl, ?_⟩
          rw [e2v]; dsimp only [ok]; rw [hT0, hF1]; rfl
        · rw [e1] at hT1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]; rw [hT0, hT1]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeCanShred) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK5ShredCompliance b0 b1 b2 ok := by
      dsimp only [Spec.SatisfiesIK5ShredCompliance, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.bool b0, .bool b1, .bool b2] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `dedup_mode_admissible` (`body_5`) -/

private noncomputable def dedupArgs : List SymVal := [.scalar (.var 0 .i8 false), .bool (.var 1)]

private noncomputable def treeDedup : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 48
      (symProgEntry 5 Captured.body_5 dedupArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem dedup_mode_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.DedupModeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sPol, .bool hasKey] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK10DedupMode sPol.bits.toNat hasKey ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨hasKey, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩, .bool hasKey] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n => match n with | 0 => .scalar ⟨.i8, false, b0⟩ | _ => .bool hasKey
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symVal_bool_var_eval env 1 hasKey rfl
    have hMap : dedupArgs.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩, .bool hasKey] := by
      dsimp only [dedupArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0, e1]
    have hVE : ValidEntryArgs Captured.body_5 (dedupArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b0.toNat = 0) then true
      else if decide (b0.toNat = 1) then hasKey
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treeDedup := by
      dsimp only [treeDedup, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hF0
        have hn0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hF0]; decide
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hF1
          have hn1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hF1]; decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_false hn0, ite_prop_false hn1]
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hT1
          refine ⟨rfl, ?_⟩
          rw [e1]; dsimp only [ok]
          rw [ite_prop_false hn0, ite_prop_true hT1]
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hT0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hT0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeDedup) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK10DedupMode b0.toNat hasKey ok := by
      dsimp only [Spec.SatisfiesIK10DedupMode, ok]
      refine ⟨fun hp1 hk => by rw [hp1, hk]; rfl, ?_⟩
      cases h0 : decide (b0.toNat = 0) with
      | true =>
        rw [ite_prop_true rfl]
        exact ⟨fun _ => Or.inl (of_decide_eq_true h0), fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hn0 := of_decide_eq_false h0
        cases h1 : decide (b0.toNat = 1) with
        | true =>
          rw [ite_prop_true rfl]
          have hp1 := of_decide_eq_true h1
          refine ⟨fun hk => Or.inr ⟨hp1, hk⟩, fun h => ?_⟩
          cases h with
          | inl hp0 => exact False.elim (hn0 hp0)
          | inr hr => exact hr.2
        | false =>
          rw [ite_prop_false (by decide)]
          have hn1 := of_decide_eq_false h1
          refine ⟨fun h => (by cases h), fun h => ?_⟩
          cases h with
          | inl hp0 => exact False.elim (hn0 hp0)
          | inr hr => exact False.elim (hn1 hr.1)
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i8, false, b0⟩, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `circuit_breaker_allows_request` (`body_6`) -/

private noncomputable def circuitArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeCircuit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 80
      (symProgEntry 6 Captured.body_6 circuitArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem circuit_allow_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.CircuitAllowContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sSt, .scalar sNow, .scalar sLast, .scalar sProbe] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK16CircuitAllow
            sSt.bits.toNat sNow.bits.toNat sLast.bits.toNat sProbe.bits.toNat ok ∧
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
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .scalar ⟨.i64, false, b3⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hMap : circuitArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      dsimp only [circuitArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_6 (circuitArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b0.toNat = 0) then true
      else if decide (b0.toNat = 1) then
        (if decide (b2.toNat ≤ b1.toNat) then decide (b3.toNat ≤ b1.toNat - b2.toNat) else false)
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeCircuit := by
      dsimp only [treeCircuit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hF0
        have hn0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hF0]; decide
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hF1
          have hn1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hF1]; decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_false hn0, ite_prop_false hn1]
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hT1
          refine ⟨fun hFGe => ?_, fun hTGe => ?_⟩
          · rw [symBool_cmp_ge_uint hEv1 hEv2 hM1 hM2] at hFGe
            have hnGe : ¬ (decide (b2.toNat ≤ b1.toNat) = true) := by rw [hFGe]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [ite_prop_false hn0, ite_prop_true hT1, ite_prop_false hnGe]
          · rw [symBool_cmp_ge_uint hEv1 hEv2 hM1 hM2] at hTGe
            have hLe := of_decide_eq_true hTGe
            have hSub := symScalar_sub_uint hEv1 hEv2 hM1 hM2 hLe
            have hSubLt : b1.toNat - b2.toNat < intWidthModulus .i64 :=
              Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
            have hSubToNat : (BitVec.ofNat 128 (b1.toNat - b2.toNat)).toNat = b1.toNat - b2.toNat :=
              Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt (by decide))
            have hSubM : (BitVec.ofNat 128 (b1.toNat - b2.toNat)).toNat < intWidthModulus .i64 := by
              rw [hSubToNat]; exact hSubLt
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [ite_prop_false hn0, ite_prop_true hT1, ite_prop_true hTGe]
            have hCmp := symBool_cmp_ge_uint hSub hEv3 hSubM hM3
            rw [hSubToNat] at hCmp
            rw [hCmp]
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hT0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hT0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeCircuit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK16CircuitAllow b0.toNat b1.toNat b2.toNat b3.toNat ok := by
      dsimp only [Spec.SatisfiesIK16CircuitAllow, ok]
      refine ⟨fun hs0 => by rw [hs0]; rfl, fun hs2 => by rw [hs2]; rfl, ?_⟩
      cases h0 : decide (b0.toNat = 0) with
      | true =>
        rw [ite_prop_true rfl]
        exact ⟨fun _ => Or.inl (of_decide_eq_true h0), fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hn0 := of_decide_eq_false h0
        cases h1 : decide (b0.toNat = 1) with
        | false =>
          rw [ite_prop_false (by decide)]
          have hn1 := of_decide_eq_false h1
          refine ⟨fun h => (by cases h), fun h => ?_⟩
          cases h with
          | inl hs0 => exact False.elim (hn0 hs0)
          | inr hr => exact False.elim (hn1 hr.1)
        | true =>
          rw [ite_prop_true rfl]
          have hp1 := of_decide_eq_true h1
          cases hGe : decide (b2.toNat ≤ b1.toNat) with
          | false =>
            rw [ite_prop_false (by decide)]
            have hnGe := of_decide_eq_false hGe
            refine ⟨fun h => (by cases h), fun h => ?_⟩
            cases h with
            | inl hs0 => exact False.elim (hn0 hs0)
            | inr hr =>
              exact False.elim (hnGe (Nat.le_trans (Nat.le_add_right _ _) hr.2))
          | true =>
            rw [ite_prop_true rfl]
            have hLe := of_decide_eq_true hGe
            refine ⟨fun h => ?_, fun h => ?_⟩
            · have hSubLe := of_decide_eq_true h
              have hAdd := Nat.add_le_add_left hSubLe b2.toNat
              rw [Nat.add_sub_of_le hLe] at hAdd
              exact Or.inr ⟨hp1, hAdd⟩
            · cases h with
              | inl hs0 => exact False.elim (hn0 hs0)
              | inr hr =>
                apply decide_eq_true
                have hSub := Nat.sub_le_sub_right hr.2 b2.toNat
                rw [Nat.add_sub_cancel_left] at hSub
                exact hSub
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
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
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `chunk_id_keyed` (`body_7`) -/

private noncomputable def keyedArgs : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeKeyed : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 32
      (symProgEntry 7 Captured.body_7 keyedArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem chunk_id_keyed_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.ChunkIdKeyedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sPol] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ keyed : Bool,
          Spec.SatisfiesIK10ChunkIdKeyed sPol.bits.toNat keyed ∧
          Behavior ep q (.returned ⟨.bool keyed, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool keyed, ⟨[]⟩⟩)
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
    have hMap : keyedArgs.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [keyedArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_7 (keyedArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let keyed : Bool := decide (b0.toNat = 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool keyed) treeKeyed := by
      dsimp only [treeKeyed, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval]
      rw [hTr1_8, hEq1, hBv1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeKeyed) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK10ChunkIdKeyed b0.toNat keyed := by
      dsimp only [Spec.SatisfiesIK10ChunkIdKeyed, keyed]
      exact ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, keyed, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `master_epoch_kept` (`body_8`) -/

private noncomputable def keptArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .bool (.var 2)]

private noncomputable def treeKept : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 32
      (symProgEntry 8 Captured.body_8 keptArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem epoch_kept_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.EpochKeptContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sE, .scalar sC, .bool retained] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ kept : Bool,
          Spec.SatisfiesIK6EpochKept sE.bits.toNat sC.bits.toNat retained kept ∧
          Behavior ep q (.returned ⟨.bool kept, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool kept, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨rt, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool rt] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .bool rt
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have e2 := symVal_bool_var_eval env 2 rt rfl
    have hMap : keptArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool rt] := by
      dsimp only [keptArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1, e2]
    have hVE : ValidEntryArgs Captured.body_8 (keptArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let kept : Bool := decide (b0.toNat = b1.toNat) || rt
    have hEq := symBool_cmp_eq_uint hEv0 hEv1 hM0 hM1
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .bool kept) treeKept := by
      dsimp only [treeKept, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ⟨rfl, ?_⟩, fun hT => ⟨rfl, ?_⟩⟩
      · rw [hEq] at hF
        rw [e2]; dsimp only [kept]; rw [hF]; rfl
      · rw [hEq] at hT
        dsimp only [SymVal.eval, SymBool.eval, kept]; rw [hT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeKept) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK6EpochKept b0.toNat b1.toNat rt kept := by
      dsimp only [Spec.SatisfiesIK6EpochKept, kept]
      cases h : decide (b0.toNat = b1.toNat) with
      | true =>
        exact ⟨fun _ => Or.inl (of_decide_eq_true h), fun _ => rfl⟩
      | false =>
        have hn := of_decide_eq_false h
        cases rt with
        | true => exact ⟨fun _ => Or.inr rfl, fun _ => rfl⟩
        | false =>
          refine ⟨fun hc => (by cases hc), fun hc => ?_⟩
          cases hc with
          | inl he => exact absurd he hn
          | inr hr => cases hr
    exact ⟨hRes.1, hRes.2.2.1, kept, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨rt, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool rt] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`9/9` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := epoch_window_proof
  have h1 := next_epoch_proof
  have h2 := rewrap_switch_proof
  have h3 := rewrap_done_proof
  have h4 := can_shred_proof
  have h5 := dedup_mode_proof
  have h6 := circuit_allow_proof
  have h7 := chunk_id_keyed_proof
  have h8 := epoch_kept_proof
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
