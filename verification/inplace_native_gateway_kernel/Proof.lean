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

/-! ## 1. `trusted_compute_config_admissible` (`body_0`) -/

private noncomputable def twoBoolArgs : List SymVal := [.bool (.var 0), .bool (.var 1)]

private noncomputable def treeTrustedComp : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 32
      (symProgEntry 0 Captured.body_0 twoBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem trusted_comp_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.TrustedCompContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.bool tc, .bool best] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING6cTrusted tc best ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨tc, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨best, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool tc, .bool best] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool tc
      | _ => .bool best
    have e0 := symBool_var_eval env 0 tc rfl
    have e1 := symBool_var_eval env 1 best rfl
    have hMap : twoBoolArgs.map (SymVal.eval env) = [.bool tc, .bool best] := by
      dsimp only [twoBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 tc rfl, symVal_bool_var_eval env 1 best rfl]
    have hVE : ValidEntryArgs Captured.body_0 (twoBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!tc) || best
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeTrustedComp := by
      dsimp only [treeTrustedComp, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFTc => ?_, fun hTTc => ?_⟩
      · rw [e0] at hFTc
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFTc]; rfl
      · rw [e0] at hTTc
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [e1, hTTc]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeTrustedComp) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING6cTrusted tc best ok := by
      dsimp only [Spec.SatisfiesING6cTrusted, ok]
      refine ⟨fun ⟨hT, hB⟩ => ?_, ?_⟩
      · rw [hT, hB]; rfl
      · cases tc with
        | false => exact ⟨fun _ => Or.inl rfl, fun _ => rfl⟩
        | true =>
          cases best with
          | true => exact ⟨fun _ => Or.inr rfl, fun _ => rfl⟩
          | false =>
            refine ⟨fun h => (by cases h), fun h => ?_⟩
            cases h with
            | inl h1 => cases h1
            | inr h2 => cases h2
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨tc, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨best, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.bool tc, .bool best] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `classify_write_rpc_mode` (`body_1`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeWriteMode : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 48
      (symProgEntry 1 Captured.body_1 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem write_mode_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.WriteModeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sPay, .scalar sThr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING9WriteMode sPay.bits.toNat sThr.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_1 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if decide (b0.toNat ≤ b1.toNat) = true then 0
      else if decide (b0.toNat ≤ 67108864) = true then 1
      else 2
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe2 : outNat ≤ 2 := by
      dsimp only [outNat]
      cases h1 : decide (b0.toNat ≤ b1.toNat) with
      | true => rw [ite_prop_true (rfl : true = true)]; decide
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases h2 : decide (b0.toNat ≤ 67108864) with
        | true => rw [ite_prop_true (rfl : true = true)]; decide
        | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe2 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sOut) treeWriteMode := by
      dsimp only [treeWriteMode, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL64M : (BitVec.ofNat 128 67108864).toNat < intWidthModulus .i64 := by decide
      have hBv64M : (BitVec.ofNat 128 67108864).toNat = 67108864 := rfl
      have hTr64M : truncateBitsComp .i64 (BitVec.ofNat 128 67108864) =
          BitVec.ofNat 128 67108864 := rfl
      refine ⟨fun hFInline => ?_, fun hTInline => ?_⟩
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hFInline
        refine ⟨fun hFStr => ?_, fun hTStr => ?_⟩
        · have hC := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL64M) hM0 hL64M
          rw [hTr64M, hC, hBv64M] at hFStr
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFInline, hFStr]; rfl
        · have hC := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL64M) hM0 hL64M
          rw [hTr64M, hC, hBv64M] at hTStr
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFInline, hTStr]; rfl
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hTInline
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hTInline]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeWriteMode) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING9WriteMode b0.toNat b1.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe2, fun hLe => ?_, fun ⟨hGt, hLe64⟩ => ?_, fun ⟨hGt64, hGt⟩ => ?_⟩
      · dsimp only [outNat]
        rw [decide_eq_true hLe]; rfl
      · dsimp only [outNat]
        rw [decide_eq_false (Nat.not_le_of_gt hGt), decide_eq_true hLe64]; rfl
      · dsimp only [outNat]
        rw [decide_eq_false (Nat.not_le_of_gt hGt),
            decide_eq_false (Nat.not_le_of_gt hGt64)]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 3. `stream_open_admitted` (`body_2`) -/

private noncomputable def treeStreamCap : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem stream_cap_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.StreamCapContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sAct, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING11StreamCap sAct.bits.toNat sCap.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_2 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeStreamCap := by
      dsimp only [treeStreamCap, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeStreamCap) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING11StreamCap b0.toNat b1.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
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

/-! ## 4. `fenced_write_check_order` (`body_3`) -/

private noncomputable def fencedOrderArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false), .bool (.var 3)]

private noncomputable def treeFencedOrder : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 fencedOrderArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem fenced_order_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.FencedOrderContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.bool hasH, .scalar sCurr, .scalar sPres, .bool inDed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING18FencedOrder hasH sCurr.bits.toNat sPres.bits.toNat inDed sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨hasH, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨inDed, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .bool hasH, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool inDed] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool hasH
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .bool inDed
    have e0 := symBool_var_eval env 0 hasH rfl
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have e3 := symBool_var_eval env 3 inDed rfl
    have hMap : fencedOrderArgs.map (SymVal.eval env) = [
        .bool hasH, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool inDed] := by
      dsimp only [fencedOrderArgs, List.map]
      rw [symVal_bool_var_eval env 0 hasH rfl,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_bool_var_eval env 3 inDed rfl]
    have hVE : ValidEntryArgs Captured.body_3 (fencedOrderArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let tokOk : Bool :=
      (hasH && decide (b2.toNat = b1.toNat)) || ((!hasH) && decide (b2.toNat = 0))
    let outNat : Nat :=
      if tokOk = false then 2 else if inDed = true then 1 else 0
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe2 : outNat ≤ 2 := by
      dsimp only [outNat]
      cases hTok : tokOk with
      | false => rw [ite_prop_true (rfl : false = false)]; decide
      | true =>
        rw [ite_prop_false (by decide : ¬ (true = false))]
        cases inDed with
        | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
        | true => rw [ite_prop_true (rfl : true = true)]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe2 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sOut) treeFencedOrder := by
      dsimp only [treeFencedOrder, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFH => ?_, fun hTH => ?_⟩
      · rw [e0] at hFH
        refine ⟨fun hFTok => ?_, fun hTTok => ?_⟩
        · have hC0 := symBool_cmp_eq_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
          rw [hTr0_64, hC0, hBv0] at hFTok
          have hTokEq : tokOk = false := by dsimp only [tokOk]; rw [hFH, hFTok]; rfl
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTokEq]; rfl
        · have hC0 := symBool_cmp_eq_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
          rw [hTr0_64, hC0, hBv0] at hTTok
          have hTokEq : tokOk = true := by dsimp only [tokOk]; rw [hFH, hTTok]; rfl
          refine ⟨fun hFDed => ?_, fun hTDed => ?_⟩
          · rw [e3] at hFDed
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTokEq, hFDed]; rfl
          · rw [e3] at hTDed
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTokEq, hTDed]; rfl
      · rw [e0] at hTH
        refine ⟨fun hFTok => ?_, fun hTTok => ?_⟩
        · rw [symBool_cmp_eq_uint hEv2 hEv1 hM2 hM1] at hFTok
          have hTokEq : tokOk = false := by dsimp only [tokOk]; rw [hTH, hFTok]; rfl
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTokEq]; rfl
        · rw [symBool_cmp_eq_uint hEv2 hEv1 hM2 hM1] at hTTok
          have hTokEq : tokOk = true := by dsimp only [tokOk]; rw [hTH, hTTok]; rfl
          refine ⟨fun hFDed => ?_, fun hTDed => ?_⟩
          · rw [e3] at hFDed
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTokEq, hFDed]; rfl
          · rw [e3] at hTDed
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTokEq, hTDed]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeFencedOrder) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hTokTrue : ((hasH = true ∧ b2.toNat = b1.toNat) ∨ (hasH = false ∧ b2.toNat = 0)) →
        tokOk = true := by
      intro h
      dsimp only [tokOk]
      cases h with
      | inl h1 => rw [h1.1, decide_eq_true h1.2]; rfl
      | inr h2 => rw [h2.1, decide_eq_true h2.2]; rfl
    have hTokFalse : ¬ ((hasH = true ∧ b2.toNat = b1.toNat) ∨ (hasH = false ∧ b2.toNat = 0)) →
        tokOk = false := by
      intro hN
      dsimp only [tokOk]
      cases hasH with
      | true =>
        rw [decide_eq_false (fun hEq => hN (Or.inl ⟨rfl, hEq⟩))]; rfl
      | false =>
        rw [decide_eq_false (fun hEq => hN (Or.inr ⟨rfl, hEq⟩))]; rfl
    have hSat : Spec.SatisfiesING18FencedOrder hasH b1.toNat b2.toNat inDed sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe2, fun hN => ?_, fun ⟨hT, hD⟩ => ?_, fun ⟨hT, hD⟩ => ?_⟩
      · dsimp only [outNat]
        rw [hTokFalse hN]; rfl
      · dsimp only [outNat]
        rw [hTokTrue hT, hD]; rfl
      · dsimp only [outNat]
        rw [hTokTrue hT, hD]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨hasH, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨inDed, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .bool hasH, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .bool inDed] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `lease_acquire_on_node_allowed` (`body_4`) -/

private noncomputable def drainLeaseArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeDrainLease : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 48
      (symProgEntry 4 Captured.body_4 drainLeaseArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem drain_lease_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.DrainLeaseContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.bool dr, .scalar sTtl, .scalar sQ] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING14DrainLease dr sTtl.bits.toNat sQ.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨dr, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .bool dr, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool dr
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .scalar ⟨.i64, false, b2⟩
    have e0 := symBool_var_eval env 0 dr rfl
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : drainLeaseArgs.map (SymVal.eval env) = [
        .bool dr, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [drainLeaseArgs, List.map]
      rw [symVal_bool_var_eval env 0 dr rfl,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_4 (drainLeaseArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      (!dr) || (decide (0 < b2.toNat) && decide (b1.toNat ≤ b2.toNat))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeDrainLease := by
      dsimp only [treeDrainLease, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFDr => ?_, fun hTDr => ?_⟩
      · rw [e0] at hFDr
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFDr]; rfl
      · rw [e0] at hTDr
        refine ⟨fun hFQ => ?_, fun hTQ => ?_⟩
        · have hC0 := symBool_cmp_gt_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
          rw [hTr0_64, hC0, hBv0] at hFQ
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTDr, hFQ]; rfl
        · have hC0 := symBool_cmp_gt_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
          rw [hTr0_64, hC0, hBv0] at hTQ
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hTDr, hTQ, symBool_cmp_le_uint hEv1 hEv2 hM1 hM2]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeDrainLease) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING14DrainLease dr b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesING14DrainLease, ok]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [hF]; rfl
      · rw [hT]
        cases h1 : decide (0 < b2.toNat) with
        | false =>
          exact ⟨fun h => (by cases h),
                 fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
        | true =>
          exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
                 fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨dr, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [
      .bool dr, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `workflow_ref_write_policy_outcome` (`body_5`) -/

private noncomputable def treeWfPolicy : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 twoBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem wf_policy_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.WfPolicyContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.bool pres, .bool req] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING19WfPolicy pres req sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨pres, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨req, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool pres, .bool req] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool pres
      | _ => .bool req
    have e0 := symBool_var_eval env 0 pres rfl
    have e1 := symBool_var_eval env 1 req rfl
    have hMap : twoBoolArgs.map (SymVal.eval env) = [.bool pres, .bool req] := by
      dsimp only [twoBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 pres rfl, symVal_bool_var_eval env 1 req rfl]
    have hVE : ValidEntryArgs Captured.body_5 (twoBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if pres = true then 0 else if req = true then 2 else 1
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe2 : outNat ≤ 2 := by
      dsimp only [outNat]
      cases pres with
      | true => rw [ite_prop_true (rfl : true = true)]; decide
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases req with
        | true => rw [ite_prop_true (rfl : true = true)]; decide
        | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe2 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .scalar sOut) treeWfPolicy := by
      dsimp only [treeWfPolicy, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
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
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeWfPolicy) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING19WfPolicy pres req sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe2, fun hP => ?_, fun ⟨hP, hR⟩ => ?_, fun ⟨hP, hR⟩ => ?_⟩
      · dsimp only [outNat]; rw [hP]; rfl
      · dsimp only [outNat]; rw [hP, hR]; rfl
      · dsimp only [outNat]; rw [hP, hR]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨pres, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨req, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.bool pres, .bool req] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `stream_frame_transition` (`body_6`) -/

private noncomputable def twoU8Args : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false)]

private noncomputable def treeStreamAuto : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 64
      (symProgEntry 6 Captured.body_6 twoU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem stream_auto_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.StreamAutoContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sSt, .scalar sFr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING24StreamAuto sSt.bits.toNat sFr.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | _ => .scalar ⟨.i8, false, b1⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i8 b1 rfl hTr1
    have hMap : twoU8Args.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩] := by
      dsimp only [twoU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_var_eval env 1 .i8 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (twoU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if decide (b0.toNat = 0) = true then
        if decide (b1.toNat = 0) = true then 1 else 3
      else if decide (b0.toNat = 1) = true then
        if decide (b1.toNat = 1) = true then 1
        else if decide (b1.toNat = 2) = true then 2
        else 3
      else 3
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe3 : outNat ≤ 3 := by
      dsimp only [outNat]
      cases hS0 : decide (b0.toNat = 0) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        cases hF0 : decide (b1.toNat = 0) with
        | true => rw [ite_prop_true (rfl : true = true)]; decide
        | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases hS1 : decide (b0.toNat = 1) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          cases hF1 : decide (b1.toNat = 1) with
          | true => rw [ite_prop_true (rfl : true = true)]; decide
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            cases hF2 : decide (b1.toNat = 2) with
            | true => rw [ite_prop_true (rfl : true = true)]; decide
            | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe3 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .scalar sOut) treeStreamAuto := by
      dsimp only [treeStreamAuto, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      have hS0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
      have hS1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
      have hF0 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
      have hF1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
      have hF2 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
      refine ⟨fun hFS0 => ?_, fun hTS0 => ?_⟩
      · rw [hTr0_8, hS0, hBv0] at hFS0
        refine ⟨fun hFS1 => ?_, fun hTS1 => ?_⟩
        · rw [hTr1_8, hS1, hBv1] at hFS1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hFS0, hFS1]; rfl
        · rw [hTr1_8, hS1, hBv1] at hTS1
          refine ⟨fun hFF1 => ?_, fun hTF1 => ?_⟩
          · rw [hTr1_8, hF1, hBv1] at hFF1
            refine ⟨fun hFF2 => ?_, fun hTF2 => ?_⟩
            · rw [hTr2_8, hF2, hBv2] at hFF2
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFS0, hTS1, hFF1, hFF2]; rfl
            · rw [hTr2_8, hF2, hBv2] at hTF2
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFS0, hTS1, hFF1, hTF2]; rfl
          · rw [hTr1_8, hF1, hBv1] at hTF1
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hFS0, hTS1, hTF1]; rfl
      · rw [hTr0_8, hS0, hBv0] at hTS0
        refine ⟨fun hFF0 => ?_, fun hTF0 => ?_⟩
        · rw [hTr0_8, hF0, hBv0] at hFF0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTS0, hFF0]; rfl
        · rw [hTr0_8, hF0, hBv0] at hTF0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [hTS0, hTF0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeStreamAuto) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING24StreamAuto b0.toNat b1.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe3, fun ⟨hS, hF⟩ => ?_, fun ⟨hS, hF⟩ => ?_,
              fun ⟨hS, hF⟩ => ?_, fun ⟨hS, hF⟩ => ?_, fun ⟨hS, hF⟩ => ?_, fun h2 => ?_⟩
      · dsimp only [outNat]; rw [hS, hF]; rfl
      · dsimp only [outNat]; rw [hS, decide_eq_false hF]; rfl
      · dsimp only [outNat]; rw [hS, hF]; rfl
      · dsimp only [outNat]; rw [hS, hF]; rfl
      · dsimp only [outNat]; rw [hS, hF]; rfl
      · dsimp only [outNat]
        have hNe0 : decide (b0.toNat = 0) = false :=
          decide_eq_false (fun h0 => Nat.not_le_of_gt (by rw [h0]; decide : b0.toNat < 2) h2)
        have hNe1 : decide (b0.toNat = 1) = false :=
          decide_eq_false (fun h1 => Nat.not_le_of_gt (by rw [h1]; decide : b0.toNat < 2) h2)
        rw [hNe0, hNe1]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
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

/-! ## 8. `next_monotonic_inode` (`body_7`) -/

private noncomputable def oneU64Args : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeNextInode : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 48
      (symProgEntry 7 Captured.body_7 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_inode_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.NextInodeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING22NextInode sLast.bits.toNat sOut.bits.toNat ∧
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
    have hVE : ValidEntryArgs Captured.body_7 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat := if decide (b0.toNat < Spec.u64Max) = true then b0.toNat + 1 else 0
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases hLt : decide (b0.toNat < Spec.u64Max) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        exact Nat.lt_of_le_of_lt (Nat.succ_le_of_lt (of_decide_eq_true hLt))
          (by decide : Spec.u64Max < intWidthModulus .i64)
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .scalar sOut) treeNextInode := by
      dsimp only [treeNextInode, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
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
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [ite_prop_false hNLt]; rfl
      · have hCmp := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hLMax) hM0 hLMax
        rw [hTrMax, hCmp, hBvMax] at hTLt
        have hp := of_decide_eq_true hTLt
        have hSumLt : b0.toNat + (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by
          rw [hBv1]
          exact Nat.lt_of_le_of_lt (Nat.succ_le_of_lt hp)
            (by decide : Spec.u64Max < intWidthModulus .i64)
        have hAdd := symScalar_add_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1 hSumLt
        rw [hBv1] at hAdd
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, outNat]
        rw [hTr1, hAdd, ite_prop_true hTLt]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeNextInode) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING22NextInode b0.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesING22NextInode, outNat]
      refine ⟨fun hLt => ?_, fun hEq => ?_⟩
      · rw [ite_prop_true (decide_eq_true hLt)]
        exact ⟨rfl, Nat.lt_succ_self _⟩
      · rw [hEq, ite_prop_false (by decide : ¬ (decide (Spec.u64Max < Spec.u64Max) = true))]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `node_bindings_state_consistent` (`body_8`) -/

private noncomputable def nodeBindArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .bool (.var 1), .bool (.var 2), .bool (.var 3)]

private noncomputable def treeNodeBind : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 80
      (symProgEntry 8 Captured.body_8 nodeBindArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem node_bind_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.NodeBindContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sSt, .bool emp, .bool allD, .bool noneD] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING28NodeBind sSt.bits.toNat emp allD noneD ok ∧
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
    let ⟨emp, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨allD, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨noneD, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .bool emp, .bool allD, .bool noneD] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .bool emp
      | 2 => .bool allD
      | _ => .bool noneD
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 emp rfl
    have e2 := symBool_var_eval env 2 allD rfl
    have e3 := symBool_var_eval env 3 noneD rfl
    have hMap : nodeBindArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .bool emp, .bool allD, .bool noneD] := by
      dsimp only [nodeBindArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_bool_var_eval env 1 emp rfl,
          symVal_bool_var_eval env 2 allD rfl,
          symVal_bool_var_eval env 3 noneD rfl]
    have hVE : ValidEntryArgs Captured.body_8 (nodeBindArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if (decide (b0.toNat = 3) || decide (b0.toNat = 4)) = true then emp
      else if decide (b0.toNat = 2) = true then (!emp) && allD
      else if (decide (b0.toNat = 0) || decide (b0.toNat = 1)) = true then (!emp) && noneD
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .bool ok) treeNodeBind := by
      dsimp only [treeNodeBind, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
      have hL4 : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hBv3 : (BitVec.ofNat 128 3).toNat = 3 := rfl
      have hBv4 : (BitVec.ofNat 128 4).toNat = 4 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      have hTr3_8 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := rfl
      have hTr4_8 : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := rfl
      have hE0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
      have hE1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
      have hE2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
      have hE3 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL3) hM0 hL3
      have hE4 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL4) hM0 hL4
      refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
      · rw [hTr3_8, hE3, hBv3] at hF3
        refine ⟨fun hF4 => ?_, fun hT4 => ?_⟩
        · rw [hTr4_8, hE4, hBv4] at hF4
          refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
          · rw [hTr2_8, hE2, hBv2] at hF2
            refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
            · rw [hTr0_8, hE0, hBv0] at hF0
              refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
              · rw [hTr1_8, hE1, hBv1] at hF1
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, ok]
                rw [hF3, hF4, hF2, hF0, hF1]; rfl
              · rw [hTr1_8, hE1, hBv1] at hT1
                refine ⟨fun hFEmp => ?_, fun hTEmp => ?_⟩
                · rw [e1] at hFEmp
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, ok]
                  rw [e3, hF3, hF4, hF2, hF0, hT1, hFEmp]; rfl
                · rw [e1] at hTEmp
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, ok]
                  rw [hF3, hF4, hF2, hF0, hT1, hTEmp]; rfl
            · rw [hTr0_8, hE0, hBv0] at hT0
              refine ⟨fun hFEmp => ?_, fun hTEmp => ?_⟩
              · rw [e1] at hFEmp
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, ok]
                rw [e3, hF3, hF4, hF2, hT0, hFEmp]; rfl
              · rw [e1] at hTEmp
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, ok]
                rw [hF3, hF4, hF2, hT0, hTEmp]; rfl
          · rw [hTr2_8, hE2, hBv2] at hT2
            refine ⟨fun hFEmp => ?_, fun hTEmp => ?_⟩
            · rw [e1] at hFEmp
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [e2, hF3, hF4, hT2, hFEmp]; rfl
            · rw [e1] at hTEmp
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [hF3, hF4, hT2, hTEmp]; rfl
        · rw [hTr4_8, hE4, hBv4] at hT4
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e1, hF3, hT4]; rfl
      · rw [hTr3_8, hE3, hBv3] at hT3
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [e1, hT3]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeNodeBind) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING28NodeBind b0.toNat emp allD noneD ok := by
      dsimp only [Spec.SatisfiesING28NodeBind, ok]
      cases h3 : decide (b0.toNat = 3) with
      | true =>
        have hEq3 := of_decide_eq_true h3
        exact ⟨fun h => Or.inl ⟨Or.inl hEq3, h⟩,
               fun h => by
                 cases h with
                 | inl c1 => exact c1.2
                 | inr r =>
                   cases r with
                   | inl c2 => rw [hEq3] at c2; cases c2.1
                   | inr c3 =>
                     cases c3.1 with
                     | inl z => rw [hEq3] at z; cases z
                     | inr o => rw [hEq3] at o; cases o⟩
      | false =>
        cases h4 : decide (b0.toNat = 4) with
        | true =>
          have hEq4 := of_decide_eq_true h4
          exact ⟨fun h => Or.inl ⟨Or.inr hEq4, h⟩,
                 fun h => by
                   cases h with
                   | inl c1 => exact c1.2
                   | inr r =>
                     cases r with
                     | inl c2 => rw [hEq4] at c2; cases c2.1
                     | inr c3 =>
                       cases c3.1 with
                       | inl z => rw [hEq4] at z; cases z
                       | inr o => rw [hEq4] at o; cases o⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ ((false || false) = true))]
          cases h2 : decide (b0.toNat = 2) with
          | true =>
            have hEq2 := of_decide_eq_true h2
            rw [ite_prop_true (rfl : true = true)]
            refine ⟨fun h => ?_, fun h => ?_⟩
            · cases emp with
              | true => cases h
              | false => exact Or.inr (Or.inl ⟨hEq2, rfl, h⟩)
            · cases h with
              | inl c1 =>
                cases c1.1 with
                | inl e3 => rw [hEq2] at e3; cases e3
                | inr e4 => rw [hEq2] at e4; cases e4
              | inr r =>
                cases r with
                | inl c2 => rw [c2.2.1, c2.2.2]; rfl
                | inr c3 =>
                  cases c3.1 with
                  | inl z => rw [hEq2] at z; cases z
                  | inr o => rw [hEq2] at o; cases o
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            cases h0 : decide (b0.toNat = 0) with
            | true =>
              have hEq0 := of_decide_eq_true h0
              rw [ite_prop_true (P := (true || decide (b0.toNat = 1)) = true) rfl]
              refine ⟨fun h => ?_, fun h => ?_⟩
              · cases emp with
                | true => cases h
                | false => exact Or.inr (Or.inr ⟨Or.inl hEq0, rfl, h⟩)
              · cases h with
                | inl c1 =>
                  cases c1.1 with
                  | inl e3 => rw [hEq0] at e3; cases e3
                  | inr e4 => rw [hEq0] at e4; cases e4
                | inr r =>
                  cases r with
                  | inl c2 => rw [hEq0] at c2; cases c2.1
                  | inr c3 => rw [c3.2.1, c3.2.2]; rfl
            | false =>
              cases h1 : decide (b0.toNat = 1) with
              | true =>
                have hEq1 := of_decide_eq_true h1
                rw [ite_prop_true (P := (false || true) = true) rfl]
                refine ⟨fun h => ?_, fun h => ?_⟩
                · cases emp with
                  | true => cases h
                  | false => exact Or.inr (Or.inr ⟨Or.inr hEq1, rfl, h⟩)
                · cases h with
                  | inl c1 =>
                    cases c1.1 with
                    | inl e3 => rw [hEq1] at e3; cases e3
                    | inr e4 => rw [hEq1] at e4; cases e4
                  | inr r =>
                    cases r with
                    | inl c2 => rw [hEq1] at c2; cases c2.1
                    | inr c3 => rw [c3.2.1, c3.2.2]; rfl
              | false =>
                rw [ite_prop_false (by decide : ¬ ((false || false) = true))]
                refine ⟨fun h => (by cases h), fun h => ?_⟩
                cases h with
                | inl c1 =>
                  cases c1.1 with
                  | inl e3 => exact False.elim ((of_decide_eq_false h3) e3)
                  | inr e4 => exact False.elim ((of_decide_eq_false h4) e4)
                | inr r =>
                  cases r with
                  | inl c2 => exact False.elim ((of_decide_eq_false h2) c2.1)
                  | inr c3 =>
                    cases c3.1 with
                    | inl e0 => exact False.elim ((of_decide_eq_false h0) e0)
                    | inr e1 => exact False.elim ((of_decide_eq_false h1) e1)
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨emp, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨allD, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨noneD, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .bool emp, .bool allD, .bool noneD] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 10. `cxi_pre_decode_dos_admitted` (`body_9`) -/

private noncomputable def cxiDosArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i32 false),
   .scalar (.var 4 .i32 false), .bool (.var 5),
   .scalar (.var 6 .i32 false), .scalar (.var 7 .i32 false)]

private noncomputable def treeCxiDos : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 9) [] 96
      (symProgEntry 9 Captured.body_9 cxiDosArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem cxi_dos_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_9 args →
      WellFormed (entryProgForBody Captured.program 9) { args := args }) ∧
    Spec.CxiDosContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_9 args →
      match args with
      | [.scalar sR, .scalar sMR, .scalar sTot, .scalar sCert, .scalar sSig,
         .bool cool, .scalar sQD, .scalar sQC] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 9
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING26CxiDos
            sR.bits.toNat sMR.bits.toNat sTot.bits.toNat sCert.bits.toNat sSig.bits.toNat
            cool sQD.bits.toNat sQC.bits.toNat ok ∧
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
    let ⟨cool, hv5⟩ := checkVal_bool_iff.mp hc5
    let ⟨b6, hv6, hTr6⟩ := checkVal_int_iff.mp hc6
    let ⟨b7, hv7, hTr7⟩ := checkVal_int_iff.mp hc7
    have hArgsEq : args = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩,
        .scalar ⟨.i32, false, b4⟩, .bool cool,
        .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i32, false, b7⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM6 := toNat_lt_modulus_of_trunc hTr6
    have hM7 := toNat_lt_modulus_of_trunc hTr7
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | 1 => .scalar ⟨.i32, false, b1⟩
      | 2 => .scalar ⟨.i32, false, b2⟩
      | 3 => .scalar ⟨.i32, false, b3⟩
      | 4 => .scalar ⟨.i32, false, b4⟩
      | 5 => .bool cool
      | 6 => .scalar ⟨.i32, false, b6⟩
      | _ => .scalar ⟨.i32, false, b7⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i32 b4 rfl hTr4
    have e5 := symBool_var_eval env 5 cool rfl
    have hEv6 := symScalar_var_eval env 6 .i32 b6 rfl hTr6
    have hEv7 := symScalar_var_eval env 7 .i32 b7 rfl hTr7
    have hMap : cxiDosArgs.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩,
        .scalar ⟨.i32, false, b4⟩, .bool cool,
        .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i32, false, b7⟩] := by
      dsimp only [cxiDosArgs, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i32 b2 rfl hTr2,
          symVal_var_eval env 3 .i32 b3 rfl hTr3,
          symVal_var_eval env 4 .i32 b4 rfl hTr4,
          symVal_bool_var_eval env 5 cool rfl,
          symVal_var_eval env 6 .i32 b6 rfl hTr6,
          symVal_var_eval env 7 .i32 b7 rfl hTr7]
    have hVE : ValidEntryArgs Captured.body_9 (cxiDosArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      (!cool) && decide (b0.toNat < b1.toNat) && decide (b2.toNat ≤ 16384) &&
      decide (b3.toNat ≤ 8192) && decide (b4.toNat ≤ 128) && decide (b6.toNat < b7.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 9) env
        (fun v => v = .bool ok) treeCxiDos := by
      dsimp only [treeCxiDos, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL16K : (BitVec.ofNat 128 16384).toNat < intWidthModulus .i32 := by decide
      have hL8K : (BitVec.ofNat 128 8192).toNat < intWidthModulus .i32 := by decide
      have hL128 : (BitVec.ofNat 128 128).toNat < intWidthModulus .i32 := by decide
      have hBv16K : (BitVec.ofNat 128 16384).toNat = 16384 := rfl
      have hBv8K : (BitVec.ofNat 128 8192).toNat = 8192 := rfl
      have hBv128 : (BitVec.ofNat 128 128).toNat = 128 := rfl
      have hTr16K : truncateBitsComp .i32 (BitVec.ofNat 128 16384) = BitVec.ofNat 128 16384 := rfl
      have hTr8K : truncateBitsComp .i32 (BitVec.ofNat 128 8192) = BitVec.ofNat 128 8192 := rfl
      have hTr128 : truncateBitsComp .i32 (BitVec.ofNat 128 128) = BitVec.ofNat 128 128 := rfl
      refine ⟨fun hFCool => ?_, fun hTCool => ?_⟩
      · rw [e5] at hFCool
        refine ⟨fun hFRate => ?_, fun hTRate => ?_⟩
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hFRate
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFCool, hFRate]; rfl
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hTRate
          refine ⟨fun hFTot => ?_, fun hTTot => ?_⟩
          · have hCT := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i32 _ hL16K) hM2 hL16K
            rw [hTr16K, hCT, hBv16K] at hFTot
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hFCool, hTRate, hFTot]; rfl
          · have hCT := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i32 _ hL16K) hM2 hL16K
            rw [hTr16K, hCT, hBv16K] at hTTot
            refine ⟨fun hFCert => ?_, fun hTCert => ?_⟩
            · have hCC := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i32 _ hL8K) hM3 hL8K
              rw [hTr8K, hCC, hBv8K] at hFCert
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [hFCool, hTRate, hTTot, hFCert]; rfl
            · have hCC := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i32 _ hL8K) hM3 hL8K
              rw [hTr8K, hCC, hBv8K] at hTCert
              refine ⟨fun hFSig => ?_, fun hTSig => ?_⟩
              · have hCS := symBool_cmp_le_uint hEv4 (symScalar_lit_eval_uint env .i32 _ hL128) hM4 hL128
                rw [hTr128, hCS, hBv128] at hFSig
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, ok]
                rw [hFCool, hTRate, hTTot, hTCert, hFSig]; rfl
              · have hCS := symBool_cmp_le_uint hEv4 (symScalar_lit_eval_uint env .i32 _ hL128) hM4 hL128
                rw [hTr128, hCS, hBv128] at hTSig
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, ok]
                rw [hFCool, hTRate, hTTot, hTCert, hTSig,
                    symBool_cmp_lt_uint hEv6 hEv7 hM6 hM7]; rfl
      · rw [e5] at hTCool
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTCool]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 9)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeCxiDos) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING26CxiDos
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat cool b6.toNat b7.toNat ok := by
      dsimp only [Spec.SatisfiesING26CxiDos, ok]
      refine ⟨fun hC => ?_, ?_⟩
      · rw [hC]; rfl
      · cases cool with
        | true =>
          exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
        | false =>
          cases hR : decide (b0.toNat < b1.toNat) with
          | false =>
            exact ⟨fun h => (by cases h),
                   fun h => False.elim ((of_decide_eq_false hR) h.2.1)⟩
          | true =>
            cases hT : decide (b2.toNat ≤ 16384) with
            | false =>
              exact ⟨fun h => (by cases h),
                     fun h => False.elim ((of_decide_eq_false hT) h.2.2.1)⟩
            | true =>
              cases hC : decide (b3.toNat ≤ 8192) with
              | false =>
                exact ⟨fun h => (by cases h),
                       fun h => False.elim ((of_decide_eq_false hC) h.2.2.2.1)⟩
              | true =>
                cases hS : decide (b4.toNat ≤ 128) with
                | false =>
                  exact ⟨fun h => (by cases h),
                         fun h => False.elim ((of_decide_eq_false hS) h.2.2.2.2.1)⟩
                | true =>
                  exact ⟨fun hQ => ⟨rfl, of_decide_eq_true hR, of_decide_eq_true hT,
                                    of_decide_eq_true hC, of_decide_eq_true hS,
                                    of_decide_eq_true hQ⟩,
                         fun h => decide_eq_true h.2.2.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨9, Captured.body_9, rfl, by decide, hCore⟩⟩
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
  let ⟨cool, hv5⟩ := checkVal_bool_iff.mp hc5
  let ⟨b6, hv6, _⟩ := checkVal_int_iff.mp hc6
  let ⟨b7, hv7, _⟩ := checkVal_int_iff.mp hc7
  have hEq : args = [
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩,
      .scalar ⟨.i32, false, b4⟩, .bool cool,
      .scalar ⟨.i32, false, b6⟩, .scalar ⟨.i32, false, b7⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
        hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 11. `inode_successor_exists` (`body_10`) -/

private noncomputable def treeSuccExists : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 10) [] 32
      (symProgEntry 10 Captured.body_10 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem succ_exists_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_10 args →
      WellFormed (entryProgForBody Captured.program 10) { args := args }) ∧
    Spec.SuccExistsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_10 args →
      match args with
      | [.scalar sLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 10
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING22SuccessorExists sLast.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_10 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < Spec.u64Max)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 10) env
        (fun v => v = .bool ok) treeSuccExists := by
      dsimp only [treeSuccExists, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hLMax : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
      have hBvMax : (BitVec.ofNat 128 18446744073709551615).toNat = Spec.u64Max := rfl
      have hTrMax : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
          BitVec.ofNat 128 18446744073709551615 := rfl
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [hTrMax, symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hLMax) hM0 hLMax,
          hBvMax]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 10)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSuccExists) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING22SuccessorExists b0.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨10, Captured.body_10, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`11/11` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := trusted_comp_proof
  have h1 := write_mode_proof
  have h2 := stream_cap_proof
  have h3 := fenced_order_proof
  have h4 := drain_lease_proof
  have h5 := wf_policy_proof
  have h6 := stream_auto_proof
  have h7 := next_inode_proof
  have h8 := node_bind_proof
  have h9 := cxi_dos_proof
  have h10 := succ_exists_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2, h7.2, h8.2, h9.2, h10.2⟩⟩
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
                  | succ d9 =>
                    cases d9 with
                    | zero =>
                      have hEq : Captured.body_9 = body := Option.some.inj hFound
                      subst hEq; exact ⟨hFound, by decide, fun args hV _ => h9.1 args hV⟩
                    | succ d10 =>
                      cases d10 with
                      | zero =>
                        have hEq : Captured.body_10 = body := Option.some.inj hFound
                        subst hEq; exact ⟨hFound, by decide, fun args hV _ => h10.1 args hV⟩
                      | succ _ => cases hFound

end Proof
