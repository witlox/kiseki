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

private noncomputable def oneBoolArgs : List SymVal := [.bool (.var 0)]

/-! ## 1. `reply_can_finalize` (`body_0`) -/

private noncomputable def treeCanFinalize : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 32
      (symProgEntry 0 Captured.body_0 oneBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_finalize_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.CanFinalizeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.bool pend] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIFuse1CanFinalize pend ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨pend, hv0⟩ := checkVal_bool_iff.mp hc0
    have hArgsEq : args = [.bool pend] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun _ => .bool pend
    have e0 := symBool_var_eval env 0 pend rfl
    have hMap : oneBoolArgs.map (SymVal.eval env) = [.bool pend] := by
      dsimp only [oneBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 pend rfl]
    have hVE : ValidEntryArgs Captured.body_0 (oneBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool pend) treeCanFinalize := by
      dsimp only [treeCanFinalize, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval]
      rw [e0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeCanFinalize) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse1CanFinalize pend pend := ⟨fun h => h, fun h => h⟩
    exact ⟨hRes.1, hRes.2.2.1, pend, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨pend, hv0⟩ := checkVal_bool_iff.mp hc0
  have hEq : args = [.bool pend] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `reply_drop_action` (`body_1`) -/

private noncomputable def treeDropAction : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 oneBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem drop_action_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.DropActionContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.bool pend] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIFuse2DropAction pend sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨pend, hv0⟩ := checkVal_bool_iff.mp hc0
    have hArgsEq : args = [.bool pend] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun _ => .bool pend
    have e0 := symBool_var_eval env 0 pend rfl
    have hMap : oneBoolArgs.map (SymVal.eval env) = [.bool pend] := by
      dsimp only [oneBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 pend rfl]
    have hVE : ValidEntryArgs Captured.body_1 (oneBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if pend = true then 1 else 0
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe1 : outNat ≤ 1 := by
      dsimp only [outNat]
      cases pend with
      | false => rw [ite_prop_false (P := false = true) (by decide)]; decide
      | true => rw [ite_prop_true (P := true = true) rfl]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe1 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sOut) treeDropAction := by
      dsimp only [treeDropAction, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFP => ?_, fun hTP => ?_⟩
      · rw [e0] at hFP
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hFP]; rfl
      · rw [e0] at hTP
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hTP]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeDropAction) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse2DropAction pend sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe1, fun hF => ?_, fun hT => ?_⟩
      · dsimp only [outNat]; rw [hF]; rfl
      · dsimp only [outNat]; rw [hT]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨pend, hv0⟩ := checkVal_bool_iff.mp hc0
  have hEq : args = [.bool pend] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `classify_bridge_outcome` (`body_2`) -/

private noncomputable def threeBoolArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2)]

private noncomputable def treeBridgeOutcome : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 48
      (symProgEntry 2 Captured.body_2 threeBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem bridge_outcome_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.BridgeOutcomeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.bool canc, .bool tmo, .bool hOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIFuse4BridgeOutcome canc tmo hOk sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨canc, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨tmo, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨hOk, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.bool canc, .bool tmo, .bool hOk] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool canc
      | 1 => .bool tmo
      | _ => .bool hOk
    have e0 := symBool_var_eval env 0 canc rfl
    have e1 := symBool_var_eval env 1 tmo rfl
    have e2 := symBool_var_eval env 2 hOk rfl
    have hMap : threeBoolArgs.map (SymVal.eval env) = [
        .bool canc, .bool tmo, .bool hOk] := by
      dsimp only [threeBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 canc rfl,
          symVal_bool_var_eval env 1 tmo rfl,
          symVal_bool_var_eval env 2 hOk rfl]
    have hVE : ValidEntryArgs Captured.body_2 (threeBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if canc = true then 3
      else if tmo = true then 2
      else if hOk = true then 0
      else 1
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe3 : outNat ≤ 3 := by
      dsimp only [outNat]
      cases canc with
      | true => rw [ite_prop_true (P := true = true) rfl]; decide
      | false =>
        rw [ite_prop_false (P := false = true) (by decide)]
        cases tmo with
        | true => rw [ite_prop_true (P := true = true) rfl]; decide
        | false =>
          rw [ite_prop_false (P := false = true) (by decide)]
          cases hOk with
          | true => rw [ite_prop_true (P := true = true) rfl]; decide
          | false => rw [ite_prop_false (P := false = true) (by decide)]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe3 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sOut) treeBridgeOutcome := by
      dsimp only [treeBridgeOutcome, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFC => ?_, fun hTC => ?_⟩
      · rw [e0] at hFC
        refine ⟨fun hFT => ?_, fun hTT => ?_⟩
        · rw [e1] at hFT
          refine ⟨fun hFO => ?_, fun hTO => ?_⟩
          · rw [e2] at hFO
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hFC, hFT, hFO]; rfl
          · rw [e2] at hTO
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hFC, hFT, hTO]; rfl
        · rw [e1] at hTT
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFC, hTT]; rfl
      · rw [e0] at hTC
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hTC]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeBridgeOutcome) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse4BridgeOutcome canc tmo hOk sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe3, fun hC => ?_, fun ⟨hC, hT⟩ => ?_,
              fun ⟨hC, hT, hO⟩ => ?_, fun ⟨hC, hT, hO⟩ => ?_⟩
      · dsimp only [outNat]; rw [hC]; rfl
      · dsimp only [outNat]; rw [hC, hT]; rfl
      · dsimp only [outNat]; rw [hC, hT, hO]; rfl
      · dsimp only [outNat]; rw [hC, hT, hO]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨canc, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨tmo, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨hOk, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.bool canc, .bool tmo, .bool hOk] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `bridge_outcome_releases_slot` (`body_3`) -/

private noncomputable def oneU8Args : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeOutcomeReleases : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem outcome_releases_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.OutcomeReleasesContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sOut] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ rel : Bool,
          Spec.SatisfiesIFuse7OutcomeReleases sOut.bits.toNat rel ∧
          Behavior ep q (.returned ⟨.bool rel, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool rel, ⟨[]⟩⟩)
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
    let rel : Bool := decide (b0.toNat ≤ 3)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool rel) treeOutcomeReleases := by
      dsimp only [treeOutcomeReleases, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
      have hBv3 : (BitVec.ofNat 128 3).toNat = 3 := rfl
      have hTr3 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := rfl
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, rel]
      have hCmp := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL3) hM0 hL3
      rw [hTr3, hCmp, hBv3]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeOutcomeReleases) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse7OutcomeReleases b0.toNat rel :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, rel, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `zero_on_cancel_should_zeroize` (`body_4`) -/

private noncomputable def treeZeroOnCancel : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 oneBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem zero_on_cancel_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.ZeroOnCancelContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.bool dis] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ z : Bool,
          Spec.SatisfiesIFuse4ZeroOnCancel dis z ∧
          Behavior ep q (.returned ⟨.bool z, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool z, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨dis, hv0⟩ := checkVal_bool_iff.mp hc0
    have hArgsEq : args = [.bool dis] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun _ => .bool dis
    have e0 := symBool_var_eval env 0 dis rfl
    have hMap : oneBoolArgs.map (SymVal.eval env) = [.bool dis] := by
      dsimp only [oneBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 dis rfl]
    have hVE : ValidEntryArgs Captured.body_4 (oneBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let z : Bool := !dis
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool z) treeZeroOnCancel := by
      dsimp only [treeZeroOnCancel, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      exact ⟨rfl, rfl⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeZeroOnCancel) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse4ZeroOnCancel dis z := by
      dsimp only [Spec.SatisfiesIFuse4ZeroOnCancel, z]
      cases dis with
      | false => exact ⟨fun _ => rfl, fun _ => rfl⟩
      | true => exact ⟨fun h => (by cases h), fun h => (by cases h)⟩
    exact ⟨hRes.1, hRes.2.2.1, z, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨dis, hv0⟩ := checkVal_bool_iff.mp hc0
  have hEq : args = [.bool dis] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `bridge_slot_claim_admitted` (`body_5`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeSlotClaim : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem slot_claim_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.SlotClaimContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sCur, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIFuse7SlotClaim sCur.bits.toNat sCap.bits.toNat ok ∧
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
    have hMap : twoU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_5 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treeSlotClaim := by
      dsimp only [treeSlotClaim, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSlotClaim) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse7SlotClaim b0.toNat b1.toNat ok := by
      dsimp only [Spec.SatisfiesIFuse7SlotClaim, ok]
      exact ⟨fun hGe => decide_eq_false (Nat.not_lt_of_ge hGe),
             ⟨of_decide_eq_true, decide_eq_true⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 7. `bridge_next_pending_on_release` (`body_6`) -/

private noncomputable def slotReleaseArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .bool (.var 1)]

private noncomputable def treeSlotRelease : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 48
      (symProgEntry 6 Captured.body_6 slotReleaseArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem slot_release_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.SlotReleaseContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sCur, .bool pres] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIFuse7SlotRelease sCur.bits.toNat pres sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨pres, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool pres] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .bool pres
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 pres rfl
    have hMap : slotReleaseArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .bool pres] := by
      dsimp only [slotReleaseArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_bool_var_eval env 1 pres rfl]
    have hVE : ValidEntryArgs Captured.body_6 (slotReleaseArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let doSub : Bool := pres && decide (0 < b0.toNat)
    let outBv : BitVec 128 := if doSub = true then BitVec.ofNat 128 (b0.toNat - 1) else b0
    let sNext : ScalarVal := ⟨.i64, false, outBv⟩
    have hSubToNat : (BitVec.ofNat 128 (b0.toNat - 1)).toNat = b0.toNat - 1 :=
      Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_trans hM0 (by decide)))
    have hOutWf : sNext.wf = true := by
      dsimp only [ScalarVal.wf, sNext, outBv]
      cases hD : doSub with
      | false =>
        rw [ite_prop_false (P := false = true) (by decide)]
        exact beq_iff_eq.mpr hTr0
      | true =>
        rw [ite_prop_true (P := true = true) rfl]
        have hSubM : (BitVec.ofNat 128 (b0.toNat - 1)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
        exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hSubM)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .scalar sNext) treeSlotRelease := by
      dsimp only [treeSlotRelease, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_64 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFP => ?_, fun hTP => ?_⟩
      · rw [e1] at hFP
        have hDoEq : doSub = false := by dsimp only [doSub]; rw [hFP]; rfl
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sNext, outBv]
        rw [hEv0, hDoEq, ite_prop_false (P := false = true) (by decide)]
      · rw [e1] at hTP
        refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
        · have hC0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
          rw [hTr0_64, hC0, hBv0] at hFGt
          have hDoEq : doSub = false := by dsimp only [doSub]; rw [hTP, hFGt]; rfl
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sNext, outBv]
          rw [hEv0, hDoEq, ite_prop_false (P := false = true) (by decide)]
        · have hC0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
          rw [hTr0_64, hC0, hBv0] at hTGt
          have hDoEq : doSub = true := by dsimp only [doSub]; rw [hTP, hTGt]; rfl
          have hLe1 : (BitVec.ofNat 128 1).toNat ≤ b0.toNat :=
            Nat.succ_le_of_lt (of_decide_eq_true hTGt)
          have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1 hLe1
          rw [hBv1] at hSub
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sNext, outBv]
          rw [hTr1_64, hSub, hDoEq, ite_prop_true (P := true = true) rfl]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeSlotRelease) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse7SlotRelease b0.toNat pres sNext.bits.toNat := by
      dsimp only [Spec.SatisfiesIFuse7SlotRelease, sNext, outBv]
      refine ⟨?_, fun ⟨hP, hPos⟩ => ?_, fun hOr => ?_⟩
      · cases hD : doSub with
        | false =>
          rw [ite_prop_false (P := false = true) (by decide)]
          exact Nat.le_refl _
        | true =>
          rw [ite_prop_true (P := true = true) rfl, hSubToNat]
          exact Nat.sub_le _ _
      · have hDoEq : doSub = true := by
          dsimp only [doSub]; rw [hP, decide_eq_true hPos]; rfl
        rw [hDoEq, ite_prop_true (P := true = true) rfl, hSubToNat]
        exact ⟨rfl, Nat.sub_lt hPos (by decide : 0 < 1)⟩
      · have hDoEq : doSub = false := by
          dsimp only [doSub]
          cases hOr with
          | inl hNP => rw [hNP]; rfl
          | inr hZ =>
            rw [hZ]
            cases pres with
            | false => rfl
            | true => rfl
        rw [hDoEq, ite_prop_false (P := false = true) (by decide)]
    exact ⟨hRes.1, hRes.2.2.1, sNext, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨pres, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool pres] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `classify_session_exit` (`body_7`) -/

private noncomputable def twoBoolArgs : List SymVal := [.bool (.var 0), .bool (.var 1)]

private noncomputable def treeSessionExit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 32
      (symProgEntry 7 Captured.body_7 twoBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem session_exit_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.SessionExitContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.bool pan, .bool rcZ] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIFuse8SessionExit pan rcZ sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨pan, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨rcZ, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool pan, .bool rcZ] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool pan
      | _ => .bool rcZ
    have e0 := symBool_var_eval env 0 pan rfl
    have e1 := symBool_var_eval env 1 rcZ rfl
    have hMap : twoBoolArgs.map (SymVal.eval env) = [.bool pan, .bool rcZ] := by
      dsimp only [twoBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 pan rfl, symVal_bool_var_eval env 1 rcZ rfl]
    have hVE : ValidEntryArgs Captured.body_7 (twoBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if pan = true then 2 else if rcZ = true then 0 else 1
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe2 : outNat ≤ 2 := by
      dsimp only [outNat]
      cases pan with
      | true => rw [ite_prop_true (P := true = true) rfl]; decide
      | false =>
        rw [ite_prop_false (P := false = true) (by decide)]
        cases rcZ with
        | true => rw [ite_prop_true (P := true = true) rfl]; decide
        | false => rw [ite_prop_false (P := false = true) (by decide)]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe2 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .scalar sOut) treeSessionExit := by
      dsimp only [treeSessionExit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFP => ?_, fun hTP => ?_⟩
      · rw [e0] at hFP
        refine ⟨fun hFR => ?_, fun hTR => ?_⟩
        · rw [e1] at hFR
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFP, hFR]; rfl
        · rw [e1] at hTR
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFP, hTR]; rfl
      · rw [e0] at hTP
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hTP]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSessionExit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse8SessionExit pan rcZ sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe2, fun hP => ?_, fun ⟨hP, hR⟩ => ?_, fun ⟨hP, hR⟩ => ?_⟩
      · dsimp only [outNat]; rw [hP]; rfl
      · dsimp only [outNat]; rw [hP, hR]; rfl
      · dsimp only [outNat]; rw [hP, hR]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨pan, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨rcZ, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.bool pan, .bool rcZ] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `watchdog_crash_action` (`body_8`) -/

private noncomputable def watchdogArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .bool (.var 1), .bool (.var 2), .bool (.var 3)]

private noncomputable def treeWatchdog : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 64
      (symProgEntry 8 Captured.body_8 watchdogArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem watchdog_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.WatchdogContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sCls, .bool propM, .bool autoR, .bool alr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIFuse8Watchdog sCls.bits.toNat propM autoR alr sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨propM, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨autoR, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨alr, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .bool propM, .bool autoR, .bool alr] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .bool propM
      | 2 => .bool autoR
      | _ => .bool alr
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 propM rfl
    have e2 := symBool_var_eval env 2 autoR rfl
    have e3 := symBool_var_eval env 3 alr rfl
    have hMap : watchdogArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .bool propM, .bool autoR, .bool alr] := by
      dsimp only [watchdogArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_bool_var_eval env 1 propM rfl,
          symVal_bool_var_eval env 2 autoR rfl,
          symVal_bool_var_eval env 3 alr rfl]
    have hVE : ValidEntryArgs Captured.body_8 (watchdogArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let canRemount : Bool := autoR && (!alr)
    let outNat : Nat :=
      if decide (b0.toNat = 0) = true then 0
      else if propM = true then 1
      else if canRemount = true then 2
      else 3
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe3 : outNat ≤ 3 := by
      dsimp only [outNat]
      cases hC : decide (b0.toNat = 0) with
      | true => rw [ite_prop_true (P := true = true) rfl]; decide
      | false =>
        rw [ite_prop_false (P := false = true) (by decide)]
        cases propM with
        | true => rw [ite_prop_true (P := true = true) rfl]; decide
        | false =>
          rw [ite_prop_false (P := false = true) (by decide)]
          cases hCR : canRemount with
          | true => rw [ite_prop_true (P := true = true) rfl]; decide
          | false => rw [ite_prop_false (P := false = true) (by decide)]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe3 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .scalar sOut) treeWatchdog := by
      dsimp only [treeWatchdog, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFC => ?_, fun hTC => ?_⟩
      · have hE0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hE0, hBv0] at hFC
        refine ⟨fun hFP => ?_, fun hTP => ?_⟩
        · rw [e1] at hFP
          refine ⟨fun hFA => ?_, fun hTA => ?_⟩
          · rw [e2] at hFA
            have hCREq : canRemount = false := by dsimp only [canRemount]; rw [hFA]; rfl
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hFC, hFP, hCREq]; rfl
          · rw [e2] at hTA
            refine ⟨fun hFAlr => ?_, fun hTAlr => ?_⟩
            · rw [e3] at hFAlr
              have hCREq : canRemount = true := by dsimp only [canRemount]; rw [hTA, hFAlr]; rfl
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFC, hFP, hCREq]; rfl
            · rw [e3] at hTAlr
              have hCREq : canRemount = false := by dsimp only [canRemount]; rw [hTA, hTAlr]; rfl
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFC, hFP, hCREq]; rfl
        · rw [e1] at hTP
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFC, hTP]; rfl
      · have hE0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hE0, hBv0] at hTC
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hTC]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeWatchdog) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIFuse8Watchdog b0.toNat propM autoR alr sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe3, fun h0 => ?_, fun ⟨hN0, hP⟩ => ?_,
              fun ⟨hN0, hP, hA, hAlr⟩ => ?_, fun ⟨hN0, hP, hOr⟩ => ?_⟩
      · dsimp only [outNat]; rw [h0]; rfl
      · dsimp only [outNat]; rw [decide_eq_false hN0, hP]; rfl
      · have hCREq : canRemount = true := by dsimp only [canRemount]; rw [hA, hAlr]; rfl
        dsimp only [outNat]; rw [decide_eq_false hN0, hP, hCREq]; rfl
      · have hCREq : canRemount = false := by
          dsimp only [canRemount]
          cases hOr with
          | inl hNA => rw [hNA]; rfl
          | inr hYAlr =>
            rw [hYAlr]
            cases autoR with
            | false => rfl
            | true => rfl
        dsimp only [outNat]; rw [decide_eq_false hN0, hP, hCREq]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨propM, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨autoR, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨alr, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .bool propM, .bool autoR, .bool alr] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`9/9` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := can_finalize_proof
  have h1 := drop_action_proof
  have h2 := bridge_outcome_proof
  have h3 := outcome_releases_proof
  have h4 := zero_on_cancel_proof
  have h5 := slot_claim_proof
  have h6 := slot_release_proof
  have h7 := session_exit_proof
  have h8 := watchdog_proof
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
