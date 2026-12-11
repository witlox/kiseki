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

/-! ## 1. `is_system_disk_hard_breached` (`body_0`) & `is_system_disk_soft_reached` (`body_1`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeHard : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 16
      (symProgEntry 0 Captured.body_0 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeSoft : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 16
      (symProgEntry 1 Captured.body_1 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hard_and_soft_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.HardBreachedContract Captured.program ∧
    Spec.SoftReachedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [.int .i64 false, .int .i64 false] = true →
      match args with
      | [.scalar sUsed, .scalar sLim] =>
        let q : Query := { args := args }
        let epH := entryProgForBody Captured.program 0
        let epS := entryProgForBody Captured.program 1
        (WellFormed epH q ∧ (¬ Diverges epH q) ∧
         ∃ breached : Bool,
           Spec.SatisfiesISF2Hard sUsed.bits.toNat sLim.bits.toNat breached ∧
           Behavior epH q (.returned ⟨.bool breached, ⟨[]⟩⟩) ∧
           SatisfiesPost epH q (fun out => out = .returned ⟨.bool breached, ⟨[]⟩⟩)) ∧
        (WellFormed epS q ∧ (¬ Diverges epS q) ∧
         ∃ reached : Bool,
           Spec.SatisfiesISF2Soft sUsed.bits.toNat sLim.bits.toNat reached ∧
           Behavior epS q (.returned ⟨.bool reached, ⟨[]⟩⟩) ∧
           SatisfiesPost epS q (fun out => out = .returned ⟨.bool reached, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bUsed, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLim, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bUsed⟩, .scalar ⟨.i64, false, bLim⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bUsed.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLim.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bUsed⟩
      | _ => .scalar ⟨.i64, false, bLim⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bUsed rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLim rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bUsed⟩, .scalar ⟨.i64, false, bLim⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bUsed rfl hTr0,
          symVal_var_eval env 1 .i64 bLim rfl hTr1]
    have hVE0 : ValidEntryArgs Captured.body_0 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE1 : ValidEntryArgs Captured.body_1 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let breached : Bool := decide (bLim.toNat < bUsed.toNat)
    let reached : Bool := decide (bLim.toNat ≤ bUsed.toNat)
    have hHolds0 : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool breached) treeHard := by
      dsimp only [treeHard, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, breached]
      rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1]
    have hHolds1 : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool reached) treeSoft := by
      dsimp only [treeSoft, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, reached]
      rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1]
    have hRes0 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 16) rfl rfl env hVE0 (t := treeHard) rfl hHolds0
    have hRes1 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 16) rfl rfl env hVE1 (t := treeSoft) rfl hHolds1
    dsimp only at hRes0 hRes1
    rw [hMap] at hRes0 hRes1
    have hSat0 : Spec.SatisfiesISF2Hard bUsed.toNat bLim.toNat breached :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    have hSat1 : Spec.SatisfiesISF2Soft bUsed.toNat bLim.toNat reached :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨⟨hRes0.1, hRes0.2.2.1, breached, hSat0, hRes0.2.1, hRes0.2.2.2 _ rfl⟩,
           ⟨hRes1.1, hRes1.2.2.1, reached, hSat1, hRes1.2.1, hRes1.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [.int .i64 false, .int .i64 false] = true →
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
    exact ⟨hC.1.1, hC.2.1⟩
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
            exact hC.1⟩,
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
            exact hC.2⟩⟩

/-! ## 2. `select_threshold_under_disk_pressure` (`body_2`) -/

private noncomputable def selectSymArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeSelect : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 24
      (symProgEntry 2 Captured.body_2 selectSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem select_threshold_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.SelectThresholdContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.bool hardBreached, .scalar sComp, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesISF2Select hardBreached sComp.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨hardB, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨bComp, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bFloor, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [.bool hardB, .scalar ⟨.i64, false, bComp⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun i =>
      match i with
      | 0 => .bool hardB
      | 1 => .scalar ⟨.i64, false, bComp⟩
      | _ => .scalar ⟨.i64, false, bFloor⟩
    have hEv0 := symBool_var_eval env 0 hardB rfl
    have hEv1 := symScalar_var_eval env 1 .i64 bComp rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bFloor rfl hTr2
    have hMap : selectSymArgs.map (SymVal.eval env) =
        [.bool hardB, .scalar ⟨.i64, false, bComp⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      dsimp only [selectSymArgs, List.map]
      rw [symVal_bool_var_eval env 0 hardB rfl,
          symVal_var_eval env 1 .i64 bComp rfl hTr1,
          symVal_var_eval env 2 .i64 bFloor rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_2 (selectSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sOut : ScalarVal :=
      if hardB then ⟨.i64, false, bFloor⟩ else ⟨.i64, false, bComp⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sOut) treeSelect := by
      dsimp only [treeSelect, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [hEv0] at hF
        subst hF
        exact ⟨rfl, by dsimp only [SymVal.eval, sOut]; rw [hEv1]; rfl⟩
      · rw [hEv0] at hT
        subst hT
        exact ⟨rfl, by dsimp only [SymVal.eval, sOut]; rw [hEv2]; rfl⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 24) rfl rfl env hVE (t := treeSelect) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom :
        sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
        Spec.SatisfiesISF2Select hardB bComp.toNat bFloor.toNat sOut.bits.toNat := by
      unfold sOut
      cases hardB with
      | false =>
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr1, ⟨fun h => (by cases h), fun _ => rfl⟩⟩
      | true =>
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr2, ⟨fun _ => rfl, fun h => (by cases h)⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [.bool b0, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `classify_threshold_reason_code` (`body_3`) -/

private noncomputable def reasonSymArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeReason : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 40
      (symProgEntry 3 Captured.body_3 reasonSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem classify_reason_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.ClassifyReasonContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.bool hardB, .bool softB, .scalar sThresh, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          Spec.SatisfiesISF2Reason
            hardB softB sThresh.bits.toNat sFloor.bits.toNat sCode.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨hardB, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨softB, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨bThresh, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bFloor, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .bool hardB, .bool softB,
        .scalar ⟨.i64, false, bThresh⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM2 : bThresh.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bFloor.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .bool hardB
      | 1 => .bool softB
      | 2 => .scalar ⟨.i64, false, bThresh⟩
      | _ => .scalar ⟨.i64, false, bFloor⟩
    have hEv0 := symBool_var_eval env 0 hardB rfl
    have hEv1 := symBool_var_eval env 1 softB rfl
    have hEv2 := symScalar_var_eval env 2 .i64 bThresh rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bFloor rfl hTr3
    have hMap : reasonSymArgs.map (SymVal.eval env) = [
        .bool hardB, .bool softB,
        .scalar ⟨.i64, false, bThresh⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      dsimp only [reasonSymArgs, List.map]
      rw [symVal_bool_var_eval env 0 hardB rfl,
          symVal_bool_var_eval env 1 softB rfl,
          symVal_var_eval env 2 .i64 bThresh rfl hTr2,
          symVal_var_eval env 3 .i64 bFloor rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_3 (reasonSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sCode : ScalarVal :=
      if hardB = true then ⟨.i8, false, BitVec.ofNat 128 3⟩
      else if softB = true then ⟨.i8, false, BitVec.ofNat 128 1⟩
      else if bThresh.toNat = bFloor.toNat then ⟨.i8, false, BitVec.ofNat 128 3⟩
      else ⟨.i8, false, BitVec.ofNat 128 0⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sCode) treeReason := by
      dsimp only [treeReason, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hHardF => ?_, fun hHardT => ?_⟩
      · rw [hEv0] at hHardF
        have hNotHard : ¬ (hardB = true) := by rw [hHardF]; decide
        refine ⟨fun hSoftF => ?_, fun hSoftT => ?_⟩
        · rw [hEv1] at hSoftF
          have hNotSoft : ¬ (softB = true) := by rw [hSoftF]; decide
          refine ⟨fun hEqF => ?_, fun hEqT => ?_⟩
          · rw [symBool_cmp_eq_uint hEv2 hEv3 hM2 hM3] at hEqF
            have hNe : ¬ (bThresh.toNat = bFloor.toNat) := of_decide_eq_false hEqF
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sCode]
            rw [ite_prop_false hNotHard, ite_prop_false hNotSoft, ite_prop_false hNe]
            rfl
          · rw [symBool_cmp_eq_uint hEv2 hEv3 hM2 hM3] at hEqT
            have hEq : bThresh.toNat = bFloor.toNat := of_decide_eq_true hEqT
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sCode]
            rw [ite_prop_false hNotHard, ite_prop_false hNotSoft, ite_prop_true hEq]
            rfl
        · rw [hEv1] at hSoftT
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sCode]
          rw [ite_prop_false hNotHard, ite_prop_true hSoftT]
          rfl
      · rw [hEv0] at hHardT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sCode]
        rw [ite_prop_true hHardT]
        rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 40) rfl rfl env hVE (t := treeReason) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom :
        sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
        Spec.SatisfiesISF2Reason hardB softB bThresh.toNat bFloor.toNat sCode.bits.toNat := by
      unfold sCode
      cases hardB with
      | true =>
        rw [ite_prop_true rfl]
        exact ⟨rfl, rfl, by decide, ⟨fun _ => rfl, fun h => (by cases h), fun h => (by cases h)⟩⟩
      | false =>
        rw [ite_prop_false (by decide)]
        cases softB with
        | true =>
          rw [ite_prop_true rfl]
          exact ⟨rfl, rfl, by decide,
                 ⟨fun h => (by cases h), fun _ _ => rfl, fun _ h => (by cases h)⟩⟩
        | false =>
          rw [ite_prop_false (by decide)]
          cases Decidable.em (bThresh.toNat = bFloor.toNat) with
          | inl hEq =>
            rw [ite_prop_true hEq]
            exact ⟨rfl, rfl, by decide,
                   ⟨fun h => (by cases h), fun _ h => (by cases h),
                    fun _ _ => ⟨fun _ => rfl, fun hNe => False.elim (hNe hEq)⟩⟩⟩
          | inr hNe =>
            rw [ite_prop_false hNe]
            exact ⟨rfl, rfl, by decide,
                   ⟨fun h => (by cases h), fun _ h => (by cases h),
                    fun _ _ => ⟨fun hEq => False.elim (hNe hEq), fun _ => rfl⟩⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, sCode, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [.bool b0, .bool b1, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `effective_inline_threshold_under_mbps` (`body_4`) -/

private noncomputable def rateSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeRate : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 24
      (symProgEntry 4 Captured.body_4 rateSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem rate_drop_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.RateDropContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sCurr, .scalar sLim, .scalar sCfg, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesISF7RateDrop
            sCurr.bits.toNat sLim.bits.toNat sCfg.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bCurr, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLim, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bCfg, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bFloor, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bCurr⟩, .scalar ⟨.i64, false, bLim⟩,
        .scalar ⟨.i64, false, bCfg⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCurr.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLim.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bCurr⟩
      | 1 => .scalar ⟨.i64, false, bLim⟩
      | 2 => .scalar ⟨.i64, false, bCfg⟩
      | _ => .scalar ⟨.i64, false, bFloor⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bCurr rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLim rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bCfg rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bFloor rfl hTr3
    have hMap : rateSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bCurr⟩, .scalar ⟨.i64, false, bLim⟩,
        .scalar ⟨.i64, false, bCfg⟩, .scalar ⟨.i64, false, bFloor⟩] := by
      dsimp only [rateSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bCurr rfl hTr0,
          symVal_var_eval env 1 .i64 bLim rfl hTr1,
          symVal_var_eval env 2 .i64 bCfg rfl hTr2,
          symVal_var_eval env 3 .i64 bFloor rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_4 (rateSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sOut : ScalarVal :=
      if bLim.toNat < bCurr.toNat then ⟨.i64, false, bFloor⟩ else ⟨.i64, false, bCfg⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sOut) treeRate := by
      dsimp only [treeRate, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hNotGt
        have hLe : ¬ (bLim.toNat < bCurr.toNat) := of_decide_eq_false hNotGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [hEv2, ite_prop_false hLe]
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hGt
        have hLt : bLim.toNat < bCurr.toNat := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [hEv3, ite_prop_true hLt]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 24) rfl rfl env hVE (t := treeRate) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDom :
        sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
        Spec.SatisfiesISF7RateDrop bCurr.toNat bLim.toNat bCfg.toNat bFloor.toNat sOut.bits.toNat := by
      unfold sOut
      cases Decidable.em (bLim.toNat < bCurr.toNat) with
      | inl hGt =>
        rw [ite_prop_true hGt]
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr3,
               ⟨fun _ => rfl, fun hLe => absurd hGt (Nat.not_lt_of_ge hLe)⟩⟩
      | inr hNotGt =>
        rw [ite_prop_false hNotGt]
        exact ⟨rfl, rfl, beq_iff_eq.mpr hTr2,
               ⟨fun hGt => False.elim (hNotGt hGt), fun _ => rfl⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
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

public theorem verify : Expected.claim := by
  have hHS := hard_and_soft_proof
  have hSel := select_threshold_proof
  have hRsn := classify_reason_proof
  have hRat := rate_drop_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨hHS.2.2.1, hHS.2.2.2, hSel.2, hRsn.2, hRat.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hHS.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hHS.2.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hSel.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hRsn.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hRat.1 args hV⟩
          | succ _ => cases hFound

end Proof
