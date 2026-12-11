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

/-! ## 1. `effective_k_threshold` (`body_0`) -/

private noncomputable def oneU64Args : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeEffK : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem eff_k_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.EffKContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sK] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIWA5EffK sK.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_0 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if decide (5 ≤ b0.toNat) then b0.toNat else 5
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOfToNat0 : BitVec.ofNat 128 b0.toNat = b0 :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b0.isLt)
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases decide (5 ≤ b0.toNat) with
      | true => rw [ite_prop_true (rfl : true = true)]; exact hM0
      | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .scalar sOut) treeEffK := by
      dsimp only [treeEffK, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL5 : (BitVec.ofNat 128 5).toNat < intWidthModulus .i64 := by decide
      have hBv5 : (BitVec.ofNat 128 5).toNat = 5 := rfl
      have hTr5 : truncateBitsComp .i64 (BitVec.ofNat 128 5) = BitVec.ofNat 128 5 := rfl
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · have hGe := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL5) hM0 hL5
        rw [hTr5, hGe, hBv5] at hF
        have hn : ¬ (decide (5 ≤ b0.toNat) = true) := by rw [hF]; decide
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [ite_prop_false hn]; rfl
      · have hGe := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL5) hM0 hL5
        rw [hTr5, hGe, hBv5] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, outNat]
        rw [hEv0, ite_prop_true hT, hOfToNat0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeEffK) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA5EffK b0.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIWA5EffK, outNat]
      have hMaxDef : Nat.max 5 b0.toNat = if 5 ≤ b0.toNat then b0.toNat else 5 := rfl
      rw [hMaxDef]
      cases hGe : decide (5 ≤ b0.toNat) with
      | true =>
        have hp := of_decide_eq_true hGe
        rw [ite_prop_true (rfl : true = true), ite_prop_true hp]
        exact ⟨hp, Nat.le_refl _, rfl⟩
      | false =>
        have hn := of_decide_eq_false hGe
        rw [ite_prop_false (by decide : ¬ (false = true)), ite_prop_false hn]
        exact ⟨Nat.le_refl _, Nat.le_of_lt (Nat.lt_of_not_le hn), rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `is_low_k_anonymous` (`body_1`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeLowK : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem low_k_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.LowKContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sN, .scalar sK] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ low : Bool,
          Spec.SatisfiesIWA5LowK sN.bits.toNat sK.bits.toNat low ∧
          Behavior ep q (.returned ⟨.bool low, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool low, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_1 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let low : Bool := decide (b0.toNat < Nat.max 5 b1.toNat)
    have hMaxDef : Nat.max 5 b1.toNat = if 5 ≤ b1.toNat then b1.toNat else 5 := rfl
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool low) treeLowK := by
      dsimp only [treeLowK, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL5 : (BitVec.ofNat 128 5).toNat < intWidthModulus .i64 := by decide
      have hBv5 : (BitVec.ofNat 128 5).toNat = 5 := rfl
      have hTr5 : truncateBitsComp .i64 (BitVec.ofNat 128 5) = BitVec.ofNat 128 5 := rfl
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · have hGe := symBool_cmp_ge_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL5) hM1 hL5
        rw [hTr5, hGe, hBv5] at hF
        have hn := of_decide_eq_false hF
        have hLt := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL5) hM0 hL5
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, low]
        rw [hTr5, hLt, hBv5, hMaxDef, ite_prop_false hn]
      · have hGe := symBool_cmp_ge_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL5) hM1 hL5
        rw [hTr5, hGe, hBv5] at hT
        have hp := of_decide_eq_true hT
        have hLt := symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, low]
        rw [hLt, hMaxDef, ite_prop_true hp]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeLowK) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA5LowK b0.toNat b1.toNat low := by
      dsimp only [Spec.SatisfiesIWA5LowK, low]
      refine ⟨fun hLt5 => ?_, of_decide_eq_true, decide_eq_true⟩
      apply decide_eq_true
      rw [hMaxDef]
      cases Decidable.em (5 ≤ b1.toNat) with
      | inl hp => rw [ite_prop_true hp]; exact Nat.lt_of_lt_of_le hLt5 hp
      | inr hn => rw [ite_prop_false hn]; exact hLt5
    exact ⟨hRes.1, hRes.2.2.1, low, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 3. `select_telemetry_size_bucket` (`body_2`) -/

private noncomputable def treeSizeBucket : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem size_bucket_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.SizeBucketContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sEst] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIWA15SizeBucket sEst.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_2 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if decide (b0.toNat ≤ 128) then 128
      else if decide (b0.toNat ≤ 256) then 256
      else if decide (b0.toNat ≤ 512) then 512
      else 1024
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOutLe : outNat ≤ 1024 := by
      dsimp only [outNat]
      cases decide (b0.toNat ≤ 128) with
      | true => rw [ite_prop_true (rfl : true = true)]; decide
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases decide (b0.toNat ≤ 256) with
        | true => rw [ite_prop_true (rfl : true = true)]; decide
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          cases decide (b0.toNat ≤ 512) with
          | true => rw [ite_prop_true (rfl : true = true)]; decide
          | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutLtM : outNat < intWidthModulus .i64 := Nat.lt_of_le_of_lt hOutLe (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sOut) treeSizeBucket := by
      dsimp only [treeSizeBucket, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL128 : (BitVec.ofNat 128 128).toNat < intWidthModulus .i64 := by decide
      have hL256 : (BitVec.ofNat 128 256).toNat < intWidthModulus .i64 := by decide
      have hL512 : (BitVec.ofNat 128 512).toNat < intWidthModulus .i64 := by decide
      have hBv128 : (BitVec.ofNat 128 128).toNat = 128 := rfl
      have hBv256 : (BitVec.ofNat 128 256).toNat = 256 := rfl
      have hBv512 : (BitVec.ofNat 128 512).toNat = 512 := rfl
      have hTr128 : truncateBitsComp .i64 (BitVec.ofNat 128 128) = BitVec.ofNat 128 128 := rfl
      have hTr256 : truncateBitsComp .i64 (BitVec.ofNat 128 256) = BitVec.ofNat 128 256 := rfl
      have hTr512 : truncateBitsComp .i64 (BitVec.ofNat 128 512) = BitVec.ofNat 128 512 := rfl
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · have hC1 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL128) hM0 hL128
        rw [hTr128, hC1, hBv128] at hF1
        have hn1 : ¬ (decide (b0.toNat ≤ 128) = true) := by rw [hF1]; decide
        refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
        · have hC2 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL256) hM0 hL256
          rw [hTr256, hC2, hBv256] at hF2
          have hn2 : ¬ (decide (b0.toNat ≤ 256) = true) := by rw [hF2]; decide
          refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
          · have hC3 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL512) hM0 hL512
            rw [hTr512, hC3, hBv512] at hF3
            have hn3 : ¬ (decide (b0.toNat ≤ 512) = true) := by rw [hF3]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [ite_prop_false hn1, ite_prop_false hn2, ite_prop_false hn3]; rfl
          · have hC3 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL512) hM0 hL512
            rw [hTr512, hC3, hBv512] at hT3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [ite_prop_false hn1, ite_prop_false hn2, ite_prop_true hT3]; rfl
        · have hC2 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL256) hM0 hL256
          rw [hTr256, hC2, hBv256] at hT2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [ite_prop_false hn1, ite_prop_true hT2]; rfl
      · have hC1 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL128) hM0 hL128
        rw [hTr128, hC1, hBv128] at hT1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [ite_prop_true hT1]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeSizeBucket) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA15SizeBucket b0.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIWA15SizeBucket, outNat]
      cases h1 : decide (b0.toNat ≤ 128) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        have hp1 := of_decide_eq_true h1
        exact ⟨Or.inl rfl,
               fun _ => hp1,
               fun _ => rfl,
               fun h => False.elim (Nat.not_lt_of_ge hp1 h.1),
               fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp1 (by decide)) h.1),
               fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp1 (by decide)) h)⟩
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        have hn1 := of_decide_eq_false h1
        cases h2 : decide (b0.toNat ≤ 256) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          have hp2 := of_decide_eq_true h2
          exact ⟨Or.inr (Or.inl rfl),
                 fun _ => hp2,
                 fun h => False.elim (hn1 h),
                 fun _ => rfl,
                 fun h => False.elim (Nat.not_lt_of_ge hp2 h.1),
                 fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp2 (by decide)) h)⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hn2 := of_decide_eq_false h2
          cases h3 : decide (b0.toNat ≤ 512) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            have hp3 := of_decide_eq_true h3
            exact ⟨Or.inr (Or.inr (Or.inl rfl)),
                   fun _ => hp3,
                   fun h => False.elim (hn1 h),
                   fun h => False.elim (hn2 h.2),
                   fun _ => rfl,
                   fun h => False.elim (Nat.not_lt_of_ge hp3 h)⟩
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            have hn3 := of_decide_eq_false h3
            exact ⟨Or.inr (Or.inr (Or.inr rfl)),
                   fun h => h,
                   fun h => False.elim (hn1 h),
                   fun h => False.elim (hn2 h.2),
                   fun h => False.elim (hn3 h.2),
                   fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `select_retry_after_bucket_ms` (`body_3`) -/

private noncomputable def treeRetryBucket : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem retry_bucket_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.RetryBucketContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sRaw] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIWA15RetryBucket sRaw.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_3 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if decide (b0.toNat ≤ 50) then 50
      else if decide (b0.toNat ≤ 100) then 100
      else if decide (b0.toNat ≤ 250) then 250
      else 500
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOutLe : outNat ≤ 500 := by
      dsimp only [outNat]
      cases decide (b0.toNat ≤ 50) with
      | true => rw [ite_prop_true (rfl : true = true)]; decide
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases decide (b0.toNat ≤ 100) with
        | true => rw [ite_prop_true (rfl : true = true)]; decide
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          cases decide (b0.toNat ≤ 250) with
          | true => rw [ite_prop_true (rfl : true = true)]; decide
          | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutLtM : outNat < intWidthModulus .i64 := Nat.lt_of_le_of_lt hOutLe (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sOut) treeRetryBucket := by
      dsimp only [treeRetryBucket, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL50 : (BitVec.ofNat 128 50).toNat < intWidthModulus .i64 := by decide
      have hL100 : (BitVec.ofNat 128 100).toNat < intWidthModulus .i64 := by decide
      have hL250 : (BitVec.ofNat 128 250).toNat < intWidthModulus .i64 := by decide
      have hBv50 : (BitVec.ofNat 128 50).toNat = 50 := rfl
      have hBv100 : (BitVec.ofNat 128 100).toNat = 100 := rfl
      have hBv250 : (BitVec.ofNat 128 250).toNat = 250 := rfl
      have hTr50 : truncateBitsComp .i64 (BitVec.ofNat 128 50) = BitVec.ofNat 128 50 := rfl
      have hTr100 : truncateBitsComp .i64 (BitVec.ofNat 128 100) = BitVec.ofNat 128 100 := rfl
      have hTr250 : truncateBitsComp .i64 (BitVec.ofNat 128 250) = BitVec.ofNat 128 250 := rfl
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · have hC1 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL50) hM0 hL50
        rw [hTr50, hC1, hBv50] at hF1
        have hn1 : ¬ (decide (b0.toNat ≤ 50) = true) := by rw [hF1]; decide
        refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
        · have hC2 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL100) hM0 hL100
          rw [hTr100, hC2, hBv100] at hF2
          have hn2 : ¬ (decide (b0.toNat ≤ 100) = true) := by rw [hF2]; decide
          refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
          · have hC3 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL250) hM0 hL250
            rw [hTr250, hC3, hBv250] at hF3
            have hn3 : ¬ (decide (b0.toNat ≤ 250) = true) := by rw [hF3]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [ite_prop_false hn1, ite_prop_false hn2, ite_prop_false hn3]; rfl
          · have hC3 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL250) hM0 hL250
            rw [hTr250, hC3, hBv250] at hT3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [ite_prop_false hn1, ite_prop_false hn2, ite_prop_true hT3]; rfl
        · have hC2 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL100) hM0 hL100
          rw [hTr100, hC2, hBv100] at hT2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [ite_prop_false hn1, ite_prop_true hT2]; rfl
      · have hC1 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL50) hM0 hL50
        rw [hTr50, hC1, hBv50] at hT1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [ite_prop_true hT1]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeRetryBucket) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA15RetryBucket b0.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIWA15RetryBucket, outNat]
      cases h1 : decide (b0.toNat ≤ 50) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        have hp1 := of_decide_eq_true h1
        exact ⟨Or.inl rfl,
               fun _ => hp1,
               fun _ => rfl,
               fun h => False.elim (Nat.not_lt_of_ge hp1 h.1),
               fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp1 (by decide)) h.1),
               fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp1 (by decide)) h)⟩
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        have hn1 := of_decide_eq_false h1
        cases h2 : decide (b0.toNat ≤ 100) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          have hp2 := of_decide_eq_true h2
          exact ⟨Or.inr (Or.inl rfl),
                 fun _ => hp2,
                 fun h => False.elim (hn1 h),
                 fun _ => rfl,
                 fun h => False.elim (Nat.not_lt_of_ge hp2 h.1),
                 fun h => False.elim (Nat.not_lt_of_ge (Nat.le_trans hp2 (by decide)) h)⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hn2 := of_decide_eq_false h2
          cases h3 : decide (b0.toNat ≤ 250) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            have hp3 := of_decide_eq_true h3
            exact ⟨Or.inr (Or.inr (Or.inl rfl)),
                   fun _ => hp3,
                   fun h => False.elim (hn1 h),
                   fun h => False.elim (hn2 h.2),
                   fun _ => rfl,
                   fun h => False.elim (Nat.not_lt_of_ge hp3 h)⟩
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            have hn3 := of_decide_eq_false h3
            exact ⟨Or.inr (Or.inr (Or.inr rfl)),
                   fun h => h,
                   fun h => False.elim (hn1 h),
                   fun h => False.elim (hn2 h.2),
                   fun h => False.elim (hn3 h.2),
                   fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `batched_audit_should_emit` (`body_4`) -/

private noncomputable def treeBatchEmit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 64
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem batch_emit_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.BatchEmitContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sAcc, .scalar sThr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ emit : Bool,
          Spec.SatisfiesIWA8BatchEmit sAcc.bits.toNat sThr.bits.toNat emit ∧
          Behavior ep q (.returned ⟨.bool emit, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool emit, ⟨[]⟩⟩)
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
    let emit : Bool := decide (0 < b0.toNat) || decide (0 < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool emit) treeBatchEmit := by
      dsimp only [treeBatchEmit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · have hGt0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hGt0, hBv0] at hF
        have hGt1 := symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0) hM1 hL0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, emit]
        rw [hTr0_64, hGt1, hBv0, hF]; rfl
      · have hGt0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hGt0, hBv0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, emit]
        rw [hT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeBatchEmit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA8BatchEmit b0.toNat b1.toNat emit := by
      dsimp only [Spec.SatisfiesIWA8BatchEmit, emit]
      cases h1 : decide (0 < b0.toNat) with
      | true => exact ⟨fun _ => Or.inl (of_decide_eq_true h1), fun _ => rfl⟩
      | false =>
        have hn1 := of_decide_eq_false h1
        exact ⟨fun h2 => Or.inr (of_decide_eq_true h2),
               fun h => by
                 cases h with
                 | inl hp1 => exact False.elim (hn1 hp1)
                 | inr hp2 => exact decide_eq_true hp2⟩
    exact ⟨hRes.1, hRes.2.2.1, emit, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 6. `hint_payload_admissible` (`body_5`) -/

private noncomputable def payloadArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i32 false)]

private noncomputable def treePayload : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 payloadArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hint_payload_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.HintPayloadContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.bool isP, .scalar sTup, .scalar sMaxT, .scalar sBytes] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA16Payload isP sTup.bits.toNat sMaxT.bits.toNat sBytes.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨isP, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .bool isP, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool isP
      | 1 => .scalar ⟨.i32, false, b1⟩
      | 2 => .scalar ⟨.i32, false, b2⟩
      | _ => .scalar ⟨.i32, false, b3⟩
    have e0 := symBool_var_eval env 0 isP rfl
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 b3 rfl hTr3
    have hMap : payloadArgs.map (SymVal.eval env) = [
        .bool isP, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
      dsimp only [payloadArgs, List.map]
      rw [symVal_bool_var_eval env 0 isP rfl,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i32 b2 rfl hTr2,
          symVal_var_eval env 3 .i32 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_5 (payloadArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if isP then (decide (b2.toNat ≤ 16384) && decide (b1.toNat ≤ b2.toNat))
      else decide (b3.toNat ≤ 4096)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treePayload := by
      dsimp only [treePayload, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL16k : (BitVec.ofNat 128 16384).toNat < intWidthModulus .i32 := by decide
      have hL4k : (BitVec.ofNat 128 4096).toNat < intWidthModulus .i32 := by decide
      have hBv16k : (BitVec.ofNat 128 16384).toNat = 16384 := rfl
      have hBv4k : (BitVec.ofNat 128 4096).toNat = 4096 := rfl
      have hTr16k : truncateBitsComp .i32 (BitVec.ofNat 128 16384) = BitVec.ofNat 128 16384 := rfl
      have hTr4k : truncateBitsComp .i32 (BitVec.ofNat 128 4096) = BitVec.ofNat 128 4096 := rfl
      refine ⟨fun hFP => ?_, fun hTP => ?_⟩
      · rw [e0] at hFP
        have hLe := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i32 _ hL4k) hM3 hL4k
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hTr4k, hLe, hBv4k, hFP, ite_prop_false (by decide : ¬ (false = true))]
      · rw [e0] at hTP
        refine ⟨fun hFCeil => ?_, fun hTCeil => ?_⟩
        · have hLe := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i32 _ hL16k) hM2 hL16k
          rw [hTr16k, hLe, hBv16k] at hFCeil
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_true hTP, hFCeil]; rfl
        · have hLe := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i32 _ hL16k) hM2 hL16k
          rw [hTr16k, hLe, hBv16k] at hTCeil
          have hLeT := symBool_cmp_le_uint hEv1 hEv2 hM1 hM2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [ite_prop_true hTP, hTCeil, hLeT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treePayload) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA16Payload isP b1.toNat b2.toNat b3.toNat ok := by
      dsimp only [Spec.SatisfiesIWA16Payload, ok]
      cases isP with
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        exact ⟨fun h => (by cases h), fun _ => ⟨of_decide_eq_true, decide_eq_true⟩⟩
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        refine ⟨fun _ => ?_, fun h => (by cases h)⟩
        cases h1 : decide (b2.toNat ≤ 16384) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
        | true =>
          exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
                 fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .bool b0, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `hint_token_admitted` (`body_6`) -/

private noncomputable def twoU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false)]

private noncomputable def treeHintToken : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 32
      (symProgEntry 6 Captured.body_6 twoU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hint_token_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.HintTokenContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sUsed, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA7HintToken sUsed.bits.toNat sCap.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | _ => .scalar ⟨.i32, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hMap : twoU32Args.map (SymVal.eval env) =
        [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩] := by
      dsimp only [twoU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0, symVal_var_eval env 1 .i32 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (twoU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeHintToken := by
      dsimp only [treeHintToken, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeHintToken) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA7HintToken b0.toNat b1.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `workflow_declare_admitted` (`body_7`) -/

private noncomputable def fourU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i32 false)]

private noncomputable def treeDeclareAdm : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 fourU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem declare_adm_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.DeclareAdmContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sD, .scalar sMaxD, .scalar sA, .scalar sMaxA] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIWA17Declare
            sD.bits.toNat sMaxD.bits.toNat sA.bits.toNat sMaxA.bits.toNat ok ∧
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
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | 1 => .scalar ⟨.i32, false, b1⟩
      | 2 => .scalar ⟨.i32, false, b2⟩
      | _ => .scalar ⟨.i32, false, b3⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 b3 rfl hTr3
    have hMap : fourU32Args.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
      dsimp only [fourU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i32 b2 rfl hTr2,
          symVal_var_eval env 3 .i32 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_7 (fourU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat) && decide (b2.toNat < b3.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeDeclareAdm := by
      dsimp only [treeDeclareAdm, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hF]; rfl
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hT, symBool_cmp_lt_uint hEv2 hEv3 hM2 hM3]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeDeclareAdm) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIWA17Declare b0.toNat b1.toNat b2.toNat b3.toNat ok := by
      dsimp only [Spec.SatisfiesIWA17Declare, ok]
      cases h1 : decide (b0.toNat < b1.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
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
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`8/8` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := eff_k_proof
  have h1 := low_k_proof
  have h2 := size_bucket_proof
  have h3 := retry_bucket_proof
  have h4 := batch_emit_proof
  have h5 := hint_payload_proof
  have h6 := hint_token_proof
  have h7 := declare_adm_proof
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
