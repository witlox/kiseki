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

private theorem symBool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymBool.var id).eval env = b := by
  dsimp only [SymBool.eval]
  rw [hEnv]

private theorem symVal_bool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymVal.bool (.var id)).eval env = .bool b :=
  congrArg Val.bool (symBool_var_eval env id b hEnv)

/-- Walks an execution tree under concrete arguments: the branch that is not
    taken is absurd, and a leaf has the answer. -/
local syntax "walk" : tactic
local macro_rules
  | `(tactic| walk) => `(tactic|
      first
        | exact ⟨rfl, rfl⟩
        | (refine ⟨fun h => ?_, fun h => ?_⟩ <;>
            first
              | exact nomatch (show false = true from h)
              | exact nomatch (show true = false from h)
              | walk))

/-! ## 1. `entry_applies` (`body_0`) -/

private noncomputable def argsEntryApplies : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2), .bool (.var 3), .bool (.var 4)]

private noncomputable def treeEntryApplies : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 argsEntryApplies) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem entry_applies_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.EntryAppliesContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAcc4EntryApplies b0 b1 b2 b3 b4 ok ∧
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
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
    let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
    have hArgsEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool b0
      | 1 => .bool b1
      | 2 => .bool b2
      | 3 => .bool b3
      | _ => .bool b4
    have hMap : argsEntryApplies.map (SymVal.eval env) = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
      dsimp only [argsEntryApplies, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl,
          symVal_bool_var_eval env 1 b1 rfl,
          symVal_bool_var_eval env 2 b2 rfl,
          symVal_bool_var_eval env 3 b3 rfl,
          symVal_bool_var_eval env 4 b4 rfl]
    have hVE : ValidEntryArgs Captured.body_0 (argsEntryApplies.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := b4 && (b1 || cond b0 b2 (!b3))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeEntryApplies := by
      clear hVE hMap hMatch hArgsEq
      dsimp only [treeEntryApplies, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> walk
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeEntryApplies) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAcc4EntryApplies b0 b1 b2 b3 b4 ok := by
      dsimp only [Spec.SatisfiesIAcc4EntryApplies, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hMatch
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  have hEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hMatch
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `list_step` (`body_1`) -/

private noncomputable def argsListStep : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2)]

private noncomputable def treeListStep : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 argsListStep) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem list_step_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.ListStepContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.bool b0, .bool b1, .bool b2] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAcc4ListStep b0 b1 b2 ok ∧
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
    have hMap : argsListStep.map (SymVal.eval env) = [.bool b0, .bool b1, .bool b2] := by
      dsimp only [argsListStep, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl,
          symVal_bool_var_eval env 1 b1 rfl,
          symVal_bool_var_eval env 2 b2 rfl]
    have hVE : ValidEntryArgs Captured.body_1 (argsListStep.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := cond b0 b1 b2
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeListStep := by
      clear hVE hMap hMatch hArgsEq
      dsimp only [treeListStep, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      cases b0 <;> cases b1 <;> cases b2 <;> walk
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeListStep) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAcc4ListStep b0 b1 b2 ok := by
      dsimp only [Spec.SatisfiesIAcc4ListStep, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hMatch
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.bool b0, .bool b1, .bool b2] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hMatch
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `policy_says` (`body_2`) -/

private noncomputable def argsPolicySays : List SymVal :=
  [.bool (.var 0), .bool (.var 1)]

private noncomputable def treePolicySays : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 argsPolicySays) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem policy_says_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.PolicySaysContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.bool b0, .bool b1] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAcc4PolicySays b0 b1 ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool b0, .bool b1] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool b0
      | _ => .bool b1
    have hMap : argsPolicySays.map (SymVal.eval env) = [.bool b0, .bool b1] := by
      dsimp only [argsPolicySays, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl,
          symVal_bool_var_eval env 1 b1 rfl]
    have hVE : ValidEntryArgs Captured.body_2 (argsPolicySays.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := b0 && !b1
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treePolicySays := by
      clear hVE hMap hMatch hArgsEq
      dsimp only [treePolicySays, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      cases b0 <;> cases b1 <;> walk
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treePolicySays) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAcc4PolicySays b0 b1 ok := by
      dsimp only [Spec.SatisfiesIAcc4PolicySays, ok]
      cases b0 <;> cases b1 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hMatch
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.bool b0, .bool b1] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hMatch
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `right_granted` (`body_3`) -/

private noncomputable def argsRightGranted : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2), .bool (.var 3), .bool (.var 4)]

private noncomputable def treeRightGranted : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 argsRightGranted) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem right_granted_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.RightGrantedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAcc4RightGranted b0 b1 b2 b3 b4 ok ∧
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
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
    let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
    have hArgsEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool b0
      | 1 => .bool b1
      | 2 => .bool b2
      | 3 => .bool b3
      | _ => .bool b4
    have hMap : argsRightGranted.map (SymVal.eval env) = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
      dsimp only [argsRightGranted, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl,
          symVal_bool_var_eval env 1 b1 rfl,
          symVal_bool_var_eval env 2 b2 rfl,
          symVal_bool_var_eval env 3 b3 rfl,
          symVal_bool_var_eval env 4 b4 rfl]
    have hVE : ValidEntryArgs Captured.body_3 (argsRightGranted.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := b0 || (b1 && b2 && (!b3 || b4))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeRightGranted := by
      clear hVE hMap hMatch hArgsEq
      dsimp only [treeRightGranted, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> walk
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeRightGranted) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAcc4RightGranted b0 b1 b2 b3 b4 ok := by
      dsimp only [Spec.SatisfiesIAcc4RightGranted, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hMatch
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  have hEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hMatch
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`4/4` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := entry_applies_proof
  have h1 := list_step_proof
  have h2 := policy_says_proof
  have h3 := right_granted_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, h0.2, h1.2, h2.2, h3.2⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => h0.1 args hV⟩
  | succ n =>
    cases n with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => h1.1 args hV⟩
    | succ n =>
      cases n with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => h2.1 args hV⟩
      | succ n =>
        cases n with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => h3.1 args hV⟩
        | succ n =>
          cases hFound

end Proof
