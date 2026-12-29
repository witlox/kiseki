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

/-! ## 1. `reclaim_permitted` (`body_0`) -/

private noncomputable def u64BoolArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .bool (.var 1)]

private noncomputable def treeReclaimPermitted : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 u64BoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem reclaim_permitted_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.ReclaimPermittedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sHolds, .bool behind] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIC2bReclaimFence sHolds.bits.toNat behind ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨behind, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool behind] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .bool behind
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 behind rfl
    have hMap : u64BoolArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool behind] := by
      dsimp only [u64BoolArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_bool_var_eval env 1 behind rfl]
    have hVE : ValidEntryArgs Captured.body_0 (u64BoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 0) && (!behind)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeReclaimPermitted := by
      dsimp only [treeReclaimPermitted, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFRef => ?_, fun hTRef => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hFRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFRef]; rfl
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hTRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTRef]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeReclaimPermitted) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC2bReclaimFence b0.toNat behind ok := by
      dsimp only [Spec.SatisfiesIC2bReclaimFence, ok]
      refine ⟨fun hBehind => ?_, ?_⟩
      · rw [hBehind]; cases decide (b0.toNat = 0) <;> rfl
      · cases h0 : decide (b0.toNat = 0) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h0) h.1)⟩
        | true =>
          cases behind with
          | true => exact ⟨fun h => (by cases h), fun h => (by cases h.2)⟩
          | false => exact ⟨fun _ => ⟨of_decide_eq_true h0, rfl⟩, fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `can_gc_chunk_with_hold` (`body_1`) -/

private noncomputable def treeCanGcHold : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 u64BoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_gc_hold_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.CanGcHoldContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sRef, .bool isHeld] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIC2bChunkGc sRef.bits.toNat isHeld ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨isHeld, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool isHeld] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .bool isHeld
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 isHeld rfl
    have hMap : u64BoolArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool isHeld] := by
      dsimp only [u64BoolArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_bool_var_eval env 1 isHeld rfl]
    have hVE : ValidEntryArgs Captured.body_1 (u64BoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 0) && (!isHeld)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeCanGcHold := by
      dsimp only [treeCanGcHold, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFRef => ?_, fun hTRef => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hFRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFRef]; rfl
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hTRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTRef]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCanGcHold) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC2bChunkGc b0.toNat isHeld ok := by
      dsimp only [Spec.SatisfiesIC2bChunkGc, ok]
      refine ⟨fun hHeld => ?_, ?_⟩
      · rw [hHeld]; cases decide (b0.toNat = 0) <;> rfl
      · cases h0 : decide (b0.toNat = 0) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h0) h.1)⟩
        | true =>
          cases isHeld with
          | true => exact ⟨fun h => (by cases h), fun h => (by cases h.2)⟩
          | false => exact ⟨fun _ => ⟨of_decide_eq_true h0, rfl⟩, fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`2/2` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := reclaim_permitted_proof
  have h1 := can_gc_hold_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, ⟨h0.2, h1.2⟩⟩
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
    | succ _ => cases hFound

end Proof
