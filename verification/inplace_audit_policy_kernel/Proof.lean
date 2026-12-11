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

/-! ## 1. `next_audit_sequence` (`body_0`) -/

private noncomputable def oneU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false)]

private noncomputable def treeNextSeq : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 48
      (symProgEntry 0 Captured.body_0 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_seq_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.NextSeqContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sTip] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIA1NextSeq sTip.bits.toNat sNext.bits.toNat ∧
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
    have hVE : ValidEntryArgs Captured.body_0 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if decide (b0.toNat < Spec.u64Max) then b0.toNat + 1 else Spec.u64Max
    let sNext : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases hLt : decide (b0.toNat < Spec.u64Max) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := of_decide_eq_true hLt
        exact Nat.lt_of_le_of_lt (Nat.succ_le_of_lt hp) (by decide : Spec.u64Max < intWidthModulus .i64)
      | false =>
        rw [ite_prop_false (by decide)]
        decide
    have hOutToNat : sNext.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sNext.wf = true := by
      dsimp only [ScalarVal.wf, sNext]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .scalar sNext) treeNextSeq := by
      dsimp only [treeNextSeq, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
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
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeNextSeq) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA1NextSeq b0.toNat sNext.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIA1NextSeq, outNat]
      refine ⟨fun hLt => ?_, fun hEq => ?_⟩
      · rw [ite_prop_true (decide_eq_true hLt)]
        exact ⟨rfl, Nat.lt_succ_self _⟩
      · rw [hEq, ite_prop_false (by decide)]
    exact ⟨hRes.1, hRes.2.2.1, sNext, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `include_in_tenant_export` (`body_1`) -/

private noncomputable def exportArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false)]

private noncomputable def treeExport : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 exportArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem tenant_export_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.TenantExportContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.bool hasT, .scalar eHi, .scalar eLo, .scalar rHi, .scalar rLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ inc : Bool,
          Spec.SatisfiesIA2Export hasT eHi.bits.toNat eLo.bits.toNat rHi.bits.toNat rLo.bits.toNat inc ∧
          Behavior ep q (.returned ⟨.bool inc, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool inc, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
    have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
    let ⟨hasT, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    have hArgsEq : args = [
        .bool hasT, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool hasT
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | _ => .scalar ⟨.i64, false, b4⟩
    have e0 := symBool_var_eval env 0 hasT rfl
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hMap : exportArgs.map (SymVal.eval env) = [
        .bool hasT, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
      dsimp only [exportArgs, List.map]
      rw [symVal_bool_var_eval env 0 hasT rfl,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4]
    have hVE : ValidEntryArgs Captured.body_1 (exportArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let inc : Bool := hasT && decide (b1.toNat = b3.toNat) && decide (b2.toNat = b4.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool inc) treeExport := by
      dsimp only [treeExport, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFT => ?_, fun hTT => ?_⟩
      · rw [e0] at hFT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, inc]
        rw [hFT]; rfl
      · rw [e0] at hTT
        refine ⟨fun hFHi => ?_, fun hTHi => ?_⟩
        · rw [symBool_cmp_eq_uint hEv1 hEv3 hM1 hM3] at hFHi
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, inc]
          rw [hTT, hFHi]; rfl
        · rw [symBool_cmp_eq_uint hEv1 hEv3 hM1 hM3] at hTHi
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, inc]
          rw [hTT, hTHi, symBool_cmp_eq_uint hEv2 hEv4 hM2 hM4]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeExport) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA2Export hasT b1.toNat b2.toNat b3.toNat b4.toNat inc := by
      dsimp only [Spec.SatisfiesIA2Export, inc]
      cases hasT with
      | false =>
        exact ⟨fun _ => rfl, ⟨fun h => (by cases h), fun h => (by cases h.1)⟩⟩
      | true =>
        refine ⟨fun h => (by cases h), ?_⟩
        cases h1 : decide (b1.toNat = b3.toNat) with
        | false =>
          have hn1 := of_decide_eq_false h1
          exact ⟨fun h => (by cases h), fun h => False.elim (hn1 h.2.1)⟩
        | true =>
          have hp1 := of_decide_eq_true h1
          exact ⟨fun h2 => ⟨rfl, hp1, of_decide_eq_true h2⟩, fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, inc, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  have hEq : args = [
      .bool b0, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
      .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `visible_in_cluster_admin_view` (`body_2`) -/

private noncomputable def oneBoolArgs : List SymVal := [.bool (.var 0)]

private noncomputable def treeAdminView : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 oneBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem admin_view_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.AdminViewContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.bool hasT] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ vis : Bool,
          Spec.SatisfiesIA3AdminView hasT vis ∧
          Behavior ep q (.returned ⟨.bool vis, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool vis, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨hasT, hv0⟩ := checkVal_bool_iff.mp hc0
    have hArgsEq : args = [.bool hasT] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun _ => .bool hasT
    have hMap : oneBoolArgs.map (SymVal.eval env) = [.bool hasT] := by
      dsimp only [oneBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 hasT rfl]
    have hVE : ValidEntryArgs Captured.body_2 (oneBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool (!hasT)) treeAdminView := by
      dsimp only [treeAdminView, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      exact ⟨rfl, rfl⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeAdminView) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA3AdminView hasT (!hasT) := by
      dsimp only [Spec.SatisfiesIA3AdminView]
      cases hasT <;> decide
    exact ⟨hRes.1, hRes.2.2.1, !hasT, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  have hEq : args = [.bool b0] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `audit_consumer_allows_delta_gc` (`body_3`) -/

private noncomputable def auditGcArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .bool (.var 2)]

private noncomputable def treeAuditGc : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 48
      (symProgEntry 3 Captured.body_3 auditGcArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem audit_gc_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.AuditGcContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sDelta, .scalar sAudit, .bool valve] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIA4AuditGc sDelta.bits.toNat sAudit.bits.toNat valve ok ∧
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
    let ⟨valve, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool valve] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .bool valve
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : auditGcArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool valve] := by
      dsimp only [auditGcArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_bool_var_eval env 2 valve rfl]
    have hVE : ValidEntryArgs Captured.body_3 (auditGcArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := if decide (b0.toNat ≤ b1.toNat) then true else valve
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeAuditGc := by
      dsimp only [treeAuditGc, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [symBool_cmp_ge_uint hEv1 hEv0 hM1 hM0] at hF
        have hN : ¬ (decide (b0.toNat ≤ b1.toNat) = true) := by rw [hF]; decide
        refine ⟨rfl, ?_⟩
        rw [symVal_bool_var_eval env 2 valve rfl]
        dsimp only [ok]
        rw [ite_prop_false hN]
      · rw [symBool_cmp_ge_uint hEv1 hEv0 hM1 hM0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeAuditGc) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA4AuditGc b0.toNat b1.toNat valve ok := by
      dsimp only [Spec.SatisfiesIA4AuditGc, ok]
      cases hLe : decide (b0.toNat ≤ b1.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hp := of_decide_eq_true hLe
        exact ⟨fun _ => ⟨fun _ => hp, fun _ => rfl⟩,
               ⟨fun _ => Or.inl hp, fun _ => rfl⟩⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hn := of_decide_eq_false hLe
        refine ⟨fun hv => by rw [hv]; exact ⟨fun h => (by cases h), fun h => False.elim (hn h)⟩, ?_⟩
        exact ⟨fun hv => Or.inr hv, fun h => by
          cases h with
          | inl hp => exact False.elim (hn hp)
          | inr hv => exact hv⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .bool b2] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `safety_valve_proceeds_with_gap` (`body_4`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeSafetyValve : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem safety_valve_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.SafetyValveContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sStall, .scalar sThresh] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ proceed : Bool,
          Spec.SatisfiesIA5SafetyValve sStall.bits.toNat sThresh.bits.toNat proceed ∧
          Behavior ep q (.returned ⟨.bool proceed, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool proceed, ⟨[]⟩⟩)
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
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_4 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let proceed : Bool := decide (b1.toNat < b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool proceed) treeSafetyValve := by
      dsimp only [treeSafetyValve, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, proceed]
      rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSafetyValve) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA5SafetyValve b0.toNat b1.toNat proceed :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, proceed, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 6. `backpressure_should_throttle` (`body_5`) -/

private noncomputable def twoBoolArgs : List SymVal := [.bool (.var 0), .bool (.var 1)]

private noncomputable def treeBackpressure : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 twoBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem backpressure_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.BackpressureContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.bool enabled, .bool behind] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ throttle : Bool,
          Spec.SatisfiesIA5Backpressure enabled behind throttle ∧
          Behavior ep q (.returned ⟨.bool throttle, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool throttle, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool b0, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n => match n with | 0 => .bool b0 | _ => .bool b1
    have e0 := symBool_var_eval env 0 b0 rfl
    have e1 := symVal_bool_var_eval env 1 b1 rfl
    have hMap : twoBoolArgs.map (SymVal.eval env) = [.bool b0, .bool b1] := by
      dsimp only [twoBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl, e1]
    have hVE : ValidEntryArgs Captured.body_5 (twoBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let throttle : Bool := b0 && b1
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool throttle) treeBackpressure := by
      dsimp only [treeBackpressure, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ⟨rfl, by rw [e0] at hF; dsimp only [SymVal.eval, SymBool.eval, throttle]; rw [hF]; rfl⟩,
              fun hT => ⟨rfl, by rw [e0] at hT; rw [e1]; dsimp only [throttle]; rw [hT]; rfl⟩⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeBackpressure) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIA5Backpressure b0 b1 throttle := by
      dsimp only [Spec.SatisfiesIA5Backpressure, throttle]
      cases b0 <;> cases b1 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, throttle, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

/-! ## Top-Level CrateTheorem (`6/6` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := next_seq_proof
  have h1 := tenant_export_proof
  have h2 := admin_view_proof
  have h3 := audit_gc_proof
  have h4 := safety_valve_proof
  have h5 := backpressure_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2⟩⟩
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
            | succ _ => cases hFound

end Proof
