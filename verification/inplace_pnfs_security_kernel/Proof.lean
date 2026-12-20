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

private theorem u64_lt_mod_implies_le_max {n : Nat}
    (h : n < intWidthModulus .i64) : n ≤ 18446744073709551615 := by
  exact Nat.le_of_not_lt (fun hGt =>
    Nat.not_le_of_gt h (Nat.succ_le_of_lt hGt))

private theorem satAdd64_lt_mod (a b : Nat) :
    Spec.satAdd64 a b < intWidthModulus .i64 := by
  have hDef : Spec.satAdd64 a b =
      if a + b ≤ Spec.u64Max then a + b else Spec.u64Max := rfl
  rw [hDef]
  cases Decidable.em (a + b ≤ Spec.u64Max) with
  | inl h =>
    rw [ite_prop_true h]
    exact Nat.lt_of_le_of_lt h (by decide : Spec.u64Max < intWidthModulus .i64)
  | inr h =>
    rw [ite_prop_false h]
    decide

private theorem satAdd64_bv_toNat (a b : Nat) :
    (BitVec.ofNat 128 (Spec.satAdd64 a b)).toNat = Spec.satAdd64 a b :=
  Nat.mod_eq_of_lt (Nat.lt_trans (satAdd64_lt_mod a b) (by decide))

private theorem satAdd64_bv_lt_mod (a b : Nat) :
    (BitVec.ofNat 128 (Spec.satAdd64 a b)).toNat < intWidthModulus .i64 := by
  rw [satAdd64_bv_toNat]; exact satAdd64_lt_mod a b

private theorem satAdd64_cmp_eval {env : SymEnv} {lA rB : SymScalar}
    {bA bB : BitVec 128}
    (hA : lA.eval env = ⟨.i64, false, bA⟩)
    (hB : rB.eval env = ⟨.i64, false, bB⟩)
    (hMA : bA.toNat < intWidthModulus .i64)
    (hMB : bB.toNat < intWidthModulus .i64) :
    (SymBool.cmp .le lA
      (.binOp .sub
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩)
        rB)).eval env =
      decide (bA.toNat ≤ 18446744073709551615 - bB.toNat) := by
  have hLMax : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
  have hBvMax : (BitVec.ofNat 128 18446744073709551615).toNat = 18446744073709551615 := rfl
  have hTrMax : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
      BitVec.ofNat 128 18446744073709551615 := rfl
  have hBLe : bB.toNat ≤ (BitVec.ofNat 128 18446744073709551615).toNat := by
    rw [hBvMax]; exact u64_lt_mod_implies_le_max hMB
  have hSub := symScalar_sub_uint (symScalar_lit_eval_uint env .i64 _ hLMax) hB hLMax hMB hBLe
  rw [hBvMax] at hSub
  have hSubToNat : (BitVec.ofNat 128 (18446744073709551615 - bB.toNat)).toNat =
      18446744073709551615 - bB.toNat :=
    Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (by decide))
  have hSubM : (BitVec.ofNat 128 (18446744073709551615 - bB.toNat)).toNat < intWidthModulus .i64 := by
    rw [hSubToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hLMax
  rw [hTrMax]
  have hCmp := symBool_cmp_le_uint hA hSub hMA hSubM
  rw [hSubToNat] at hCmp
  exact hCmp

private theorem satAdd64_true_eval {env : SymEnv} {lA rB : SymScalar}
    {bA bB : BitVec 128}
    (hA : lA.eval env = ⟨.i64, false, bA⟩)
    (hB : rB.eval env = ⟨.i64, false, bB⟩)
    (hMA : bA.toNat < intWidthModulus .i64)
    (hMB : bB.toNat < intWidthModulus .i64)
    (hT : decide (bA.toNat ≤ 18446744073709551615 - bB.toNat) = true) :
    (SymScalar.binOp .add lA rB).eval env =
      ⟨.i64, false, BitVec.ofNat 128 (Spec.satAdd64 bA.toNat bB.toNat)⟩ := by
  have hBLe : bB.toNat ≤ 18446744073709551615 := u64_lt_mod_implies_le_max hMB
  have hSumLe : bA.toNat + bB.toNat ≤ Spec.u64Max :=
    Nat.add_le_of_le_sub hBLe (of_decide_eq_true hT)
  have hSumLt : bA.toNat + bB.toNat < intWidthModulus .i64 :=
    Nat.lt_of_le_of_lt hSumLe (by decide : Spec.u64Max < intWidthModulus .i64)
  have hAdd := symScalar_add_uint hA hB hMA hMB hSumLt
  have hDef : Spec.satAdd64 bA.toNat bB.toNat =
      if bA.toNat + bB.toNat ≤ Spec.u64Max then bA.toNat + bB.toNat else Spec.u64Max := rfl
  rw [hDef, ite_prop_true hSumLe]
  exact hAdd

private theorem satAdd64_false_eval {env : SymEnv} {bA bB : BitVec 128}
    (hF : decide (bA.toNat ≤ 18446744073709551615 - bB.toNat) = false) :
    (SymScalar.lit ⟨.i64, false,
      truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩).eval env =
      ⟨.i64, false, BitVec.ofNat 128 (Spec.satAdd64 bA.toNat bB.toNat)⟩ := by
  have hLMax : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
  have hTrMax : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
      BitVec.ofNat 128 18446744073709551615 := rfl
  have hNotSum : ¬ (bA.toNat + bB.toNat ≤ Spec.u64Max) := fun hSum =>
    (of_decide_eq_false hF) (Nat.le_sub_of_add_le hSum)
  have hDef : Spec.satAdd64 bA.toNat bB.toNat =
      if bA.toNat + bB.toNat ≤ Spec.u64Max then bA.toNat + bB.toNat else Spec.u64Max := rfl
  rw [hTrMax, symScalar_lit_eval_uint env .i64 _ hLMax, hDef, ite_prop_false hNotSum]
  rfl

private theorem max_one_eq_of_ge {n : Nat} (h : 1 ≤ n) : Nat.max n 1 = n := by
  have hDef : Nat.max n 1 = if n ≤ 1 then 1 else n := rfl
  rw [hDef]
  cases Decidable.em (n ≤ 1) with
  | inl hLe =>
    rw [ite_prop_true hLe]
    exact (Nat.le_antisymm hLe h).symm
  | inr hGt =>
    rw [ite_prop_false hGt]

private theorem max_one_eq_of_not_ge {n : Nat} (h : ¬ (1 ≤ n)) : Nat.max n 1 = 1 := by
  have hLe : n ≤ 1 := Nat.le_of_lt (Nat.lt_of_not_le h)
  have hDef : Nat.max n 1 = if n ≤ 1 then 1 else n := rfl
  rw [hDef, ite_prop_true hLe]

/-! ## 1. `evaluate_nfs_security_outcome` (`body_0`) -/

private noncomputable def nfsOutcomeArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2), .scalar (.var 3 .i64 false)]

private noncomputable def treeNfsOutcome : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 nfsOutcomeArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem nfs_outcome_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.NfsOutcomeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.bool cfg, .bool envF, .bool tls, .scalar sTen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIPN7Outcome cfg envF tls sTen.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨cfg, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨envF, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨tls, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .bool cfg, .bool envF, .bool tls, .scalar ⟨.i64, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool cfg
      | 1 => .bool envF
      | 2 => .bool tls
      | _ => .scalar ⟨.i64, false, b3⟩
    have e0 := symBool_var_eval env 0 cfg rfl
    have e1 := symBool_var_eval env 1 envF rfl
    have e2 := symBool_var_eval env 2 tls rfl
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hMap : nfsOutcomeArgs.map (SymVal.eval env) = [
        .bool cfg, .bool envF, .bool tls, .scalar ⟨.i64, false, b3⟩] := by
      dsimp only [nfsOutcomeArgs, List.map]
      rw [symVal_bool_var_eval env 0 cfg rfl,
          symVal_bool_var_eval env 1 envF rfl,
          symVal_bool_var_eval env 2 tls rfl,
          symVal_var_eval env 3 .i64 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_0 (nfsOutcomeArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if (cfg && envF) = true then
        if decide (1 < b3.toNat) = true then 3 else 1
      else if (cfg || envF) = true then 2
      else if tls = true then 0 else 4
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLe4 : outNat ≤ 4 := by
      dsimp only [outNat]
      cases cfg with
      | false =>
        cases envF with
        | false =>
          rw [ite_prop_false (by decide : ¬ ((false && false) = true)),
              ite_prop_false (by decide : ¬ ((false || false) = true))]
          cases tls with
          | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
          | true => rw [ite_prop_true (rfl : true = true)]; decide
        | true =>
          rw [ite_prop_false (P := (false && true) = true) (by decide),
              ite_prop_true (P := (false || true) = true) rfl]
          decide
      | true =>
        cases envF with
        | false =>
          rw [ite_prop_false (P := (true && false) = true) (by decide),
              ite_prop_true (P := (true || false) = true) rfl]
          decide
        | true =>
          rw [ite_prop_true (P := (true && true) = true) rfl]
          cases hGt : decide (1 < b3.toNat) with
          | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
          | true => rw [ite_prop_true (rfl : true = true)]; decide
    have hOutLtM : outNat < intWidthModulus .i8 :=
      Nat.lt_of_le_of_lt hOutLe4 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .scalar sOut) treeNfsOutcome := by
      dsimp only [treeNfsOutcome, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFCfg => ?_, fun hTCfg => ?_⟩
      · rw [e0] at hFCfg
        refine ⟨fun hFCfg2 => ?_, fun hTCfg2 => ?_⟩
        · refine ⟨fun hFEnv => ?_, fun hTEnv => ?_⟩
          · rw [e1] at hFEnv
            refine ⟨fun hFTls => ?_, fun hTTls => ?_⟩
            · rw [e2] at hFTls
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFCfg, hFEnv, hFTls]; rfl
            · rw [e2] at hTTls
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [hFCfg, hFEnv, hTTls]; rfl
          · rw [e1] at hTEnv
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hFCfg, hTEnv]; rfl
        · rw [e0, hFCfg] at hTCfg2; cases hTCfg2
      · rw [e0] at hTCfg
        refine ⟨fun hFEnv => ?_, fun hTEnv => ?_⟩
        · rw [e1] at hFEnv
          refine ⟨fun hFCfg2 => ?_, fun hTCfg2 => ?_⟩
          · rw [e0, hTCfg] at hFCfg2; cases hFCfg2
          · refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTCfg, hFEnv]; rfl
        · rw [e1] at hTEnv
          refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
          · have hC := symBool_cmp_gt_uint hEv3 (symScalar_lit_eval_uint env .i64 _ hL1) hM3 hL1
            rw [hTr1, hC, hBv1] at hFGt
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTCfg, hTEnv, hFGt]; rfl
          · have hC := symBool_cmp_gt_uint hEv3 (symScalar_lit_eval_uint env .i64 _ hL1) hM3 hL1
            rw [hTr1, hC, hBv1] at hTGt
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [hTCfg, hTEnv, hTGt]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeNfsOutcome) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN7Outcome cfg envF tls b3.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe4, ?_, ?_, ?_, ?_, ?_⟩
      · dsimp only [outNat]
        cases cfg with
        | false =>
          cases envF with
          | true =>
            rw [ite_prop_false (P := (false && true) = true) (by decide),
                ite_prop_true (P := (false || true) = true) rfl]
            exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
          | false =>
            rw [ite_prop_false (P := (false && false) = true) (by decide),
                ite_prop_false (P := (false || false) = true) (by decide)]
            cases tls with
            | true =>
              rw [ite_prop_true (P := true = true) rfl]
              exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
            | false =>
              rw [ite_prop_false (P := false = true) (by decide)]
              exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
        | true =>
          cases envF with
          | false =>
            rw [ite_prop_false (P := (true && false) = true) (by decide),
                ite_prop_true (P := (true || false) = true) rfl]
            exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
          | true =>
            rw [ite_prop_true (P := (true && true) = true) rfl]
            cases hGt : decide (1 < b3.toNat) with
            | true =>
              rw [ite_prop_true (rfl : true = true)]
              exact ⟨fun h => (by cases h),
                     fun h => False.elim (Nat.not_lt_of_ge h.2.2 (of_decide_eq_true hGt))⟩
            | false =>
              rw [ite_prop_false (by decide : ¬ (false = true))]
              exact ⟨fun _ => ⟨rfl, rfl, Nat.le_of_not_lt (of_decide_eq_false hGt)⟩,
                     fun _ => rfl⟩
      · intro ⟨hC, hE, hGt⟩
        dsimp only [outNat]
        rw [hC, hE, decide_eq_true hGt]; rfl
      · intro hNe
        dsimp only [outNat]
        cases cfg with
        | false =>
          cases envF with
          | false => exact False.elim (hNe rfl)
          | true => rfl
        | true =>
          cases envF with
          | false => rfl
          | true => exact False.elim (hNe rfl)
      · intro ⟨hC, hE, hT⟩
        dsimp only [outNat]
        rw [hC, hE, hT]; rfl
      · intro ⟨hC, hE, hT⟩
        dsimp only [outNat]
        rw [hC, hE, hT]; rfl
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨cfg, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨envF, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨tls, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .bool cfg, .bool envF, .bool tls, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `effective_nfs_layout_ttl_secs` (`body_1`) -/

private noncomputable def effTtlArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false)]

private noncomputable def treeEffTtl : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 effTtlArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem eff_ttl_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.EffTtlContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.bool isP, .scalar sTtl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIPN7Ttl isP sTtl.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨isP, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.bool isP, .scalar ⟨.i64, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool isP
      | _ => .scalar ⟨.i64, false, b1⟩
    have e0 := symBool_var_eval env 0 isP rfl
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hMap : effTtlArgs.map (SymVal.eval env) = [
        .bool isP, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [effTtlArgs, List.map]
      rw [symVal_bool_var_eval env 0 isP rfl,
          symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_1 (effTtlArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outBv : BitVec 128 := if isP = true then BitVec.ofNat 128 60 else b1
    let sOut : ScalarVal := ⟨.i64, false, outBv⟩
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut, outBv]
      cases isP with
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        exact beq_iff_eq.mpr hTr1
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        decide
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sOut) treeEffTtl := by
      dsimp only [treeEffTtl, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFP => ?_, fun hTP => ?_⟩
      · rw [e0] at hFP
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, outBv]
        rw [hEv1, hFP, ite_prop_false (by decide : ¬ (false = true))]
      · rw [e0] at hTP
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outBv]
        rw [hTP, ite_prop_true (rfl : true = true)]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeEffTtl) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN7Ttl isP b1.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesIPN7Ttl, sOut, outBv]
      refine ⟨fun hT => ?_, fun hF => ?_⟩
      · rw [hT, ite_prop_true (rfl : true = true)]; rfl
      · rw [hF, ite_prop_false (by decide : ¬ (false = true))]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨isP, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.bool isP, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `is_allowed_ds_opcode` (`body_2`) -/

private noncomputable def oneU32Args : List SymVal := [.scalar (.var 0 .i32 false)]

private noncomputable def treeDsOpcode : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 128
      (symProgEntry 2 Captured.body_2 oneU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem ds_opcode_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.DsOpcodeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sOp] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN7DsOpcode sOp.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i32, false, b0⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i32, false, b0⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hMap : oneU32Args.map (SymVal.eval env) = [.scalar ⟨.i32, false, b0⟩] := by
      dsimp only [oneU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_2 (oneU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      decide (b0.toNat = 5) || decide (b0.toNat = 9) || decide (b0.toNat = 22) ||
      decide (b0.toNat = 25) || decide (b0.toNat = 38) || decide (b0.toNat = 42) ||
      decide (b0.toNat = 43) || decide (b0.toNat = 44) || decide (b0.toNat = 53) ||
      decide (b0.toNat = 57) || decide (b0.toNat = 58)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeDsOpcode := by
      dsimp only [treeDsOpcode, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL5 : (BitVec.ofNat 128 5).toNat < intWidthModulus .i32 := by decide
      have hL9 : (BitVec.ofNat 128 9).toNat < intWidthModulus .i32 := by decide
      have hL22 : (BitVec.ofNat 128 22).toNat < intWidthModulus .i32 := by decide
      have hL25 : (BitVec.ofNat 128 25).toNat < intWidthModulus .i32 := by decide
      have hL38 : (BitVec.ofNat 128 38).toNat < intWidthModulus .i32 := by decide
      have hL42 : (BitVec.ofNat 128 42).toNat < intWidthModulus .i32 := by decide
      have hL43 : (BitVec.ofNat 128 43).toNat < intWidthModulus .i32 := by decide
      have hL44 : (BitVec.ofNat 128 44).toNat < intWidthModulus .i32 := by decide
      have hL53 : (BitVec.ofNat 128 53).toNat < intWidthModulus .i32 := by decide
      have hL57 : (BitVec.ofNat 128 57).toNat < intWidthModulus .i32 := by decide
      have hL58 : (BitVec.ofNat 128 58).toNat < intWidthModulus .i32 := by decide
      have hBv5 : (BitVec.ofNat 128 5).toNat = 5 := rfl
      have hBv9 : (BitVec.ofNat 128 9).toNat = 9 := rfl
      have hBv22 : (BitVec.ofNat 128 22).toNat = 22 := rfl
      have hBv25 : (BitVec.ofNat 128 25).toNat = 25 := rfl
      have hBv38 : (BitVec.ofNat 128 38).toNat = 38 := rfl
      have hBv42 : (BitVec.ofNat 128 42).toNat = 42 := rfl
      have hBv43 : (BitVec.ofNat 128 43).toNat = 43 := rfl
      have hBv44 : (BitVec.ofNat 128 44).toNat = 44 := rfl
      have hBv53 : (BitVec.ofNat 128 53).toNat = 53 := rfl
      have hBv57 : (BitVec.ofNat 128 57).toNat = 57 := rfl
      have hBv58 : (BitVec.ofNat 128 58).toNat = 58 := rfl
      have hTr5 : truncateBitsComp .i32 (BitVec.ofNat 128 5) = BitVec.ofNat 128 5 := rfl
      have hTr9 : truncateBitsComp .i32 (BitVec.ofNat 128 9) = BitVec.ofNat 128 9 := rfl
      have hTr22 : truncateBitsComp .i32 (BitVec.ofNat 128 22) = BitVec.ofNat 128 22 := rfl
      have hTr25 : truncateBitsComp .i32 (BitVec.ofNat 128 25) = BitVec.ofNat 128 25 := rfl
      have hTr38 : truncateBitsComp .i32 (BitVec.ofNat 128 38) = BitVec.ofNat 128 38 := rfl
      have hTr42 : truncateBitsComp .i32 (BitVec.ofNat 128 42) = BitVec.ofNat 128 42 := rfl
      have hTr43 : truncateBitsComp .i32 (BitVec.ofNat 128 43) = BitVec.ofNat 128 43 := rfl
      have hTr44 : truncateBitsComp .i32 (BitVec.ofNat 128 44) = BitVec.ofNat 128 44 := rfl
      have hTr53 : truncateBitsComp .i32 (BitVec.ofNat 128 53) = BitVec.ofNat 128 53 := rfl
      have hTr57 : truncateBitsComp .i32 (BitVec.ofNat 128 57) = BitVec.ofNat 128 57 := rfl
      have hTr58 : truncateBitsComp .i32 (BitVec.ofNat 128 58) = BitVec.ofNat 128 58 := rfl
      have hE5 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL5) hM0 hL5
      have hE9 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL9) hM0 hL9
      have hE22 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL22) hM0 hL22
      have hE25 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL25) hM0 hL25
      have hE38 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL38) hM0 hL38
      have hE42 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL42) hM0 hL42
      have hE43 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL43) hM0 hL43
      have hE44 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL44) hM0 hL44
      have hE53 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL53) hM0 hL53
      have hE57 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL57) hM0 hL57
      have hE58 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL58) hM0 hL58
      refine ⟨fun hF5 => ?_, fun hT5 => ?_⟩
      · rw [hTr5, hE5, hBv5] at hF5
        refine ⟨fun hF9 => ?_, fun hT9 => ?_⟩
        · rw [hTr9, hE9, hBv9] at hF9
          refine ⟨fun hF22 => ?_, fun hT22 => ?_⟩
          · rw [hTr22, hE22, hBv22] at hF22
            refine ⟨fun hF25 => ?_, fun hT25 => ?_⟩
            · rw [hTr25, hE25, hBv25] at hF25
              refine ⟨fun hF38 => ?_, fun hT38 => ?_⟩
              · rw [hTr38, hE38, hBv38] at hF38
                refine ⟨fun hF42 => ?_, fun hT42 => ?_⟩
                · rw [hTr42, hE42, hBv42] at hF42
                  refine ⟨fun hF43 => ?_, fun hT43 => ?_⟩
                  · rw [hTr43, hE43, hBv43] at hF43
                    refine ⟨fun hF44 => ?_, fun hT44 => ?_⟩
                    · rw [hTr44, hE44, hBv44] at hF44
                      refine ⟨fun hF53 => ?_, fun hT53 => ?_⟩
                      · rw [hTr53, hE53, hBv53] at hF53
                        refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
                        · rw [hTr57, hE57, hBv57] at hF57
                          refine ⟨rfl, ?_⟩
                          dsimp only [SymVal.eval, ok]
                          rw [hF5, hF9, hF22, hF25, hF38, hF42, hF43, hF44, hF53, hF57,
                              hTr58, hE58, hBv58]; rfl
                        · rw [hTr57, hE57, hBv57] at hT57
                          refine ⟨rfl, ?_⟩
                          dsimp only [SymVal.eval, SymBool.eval, ok]
                          rw [hF5, hF9, hF22, hF25, hF38, hF42, hF43, hF44, hF53, hT57]; rfl
                      · rw [hTr53, hE53, hBv53] at hT53
                        refine ⟨rfl, ?_⟩
                        dsimp only [SymVal.eval, SymBool.eval, ok]
                        rw [hF5, hF9, hF22, hF25, hF38, hF42, hF43, hF44, hT53]; rfl
                    · rw [hTr44, hE44, hBv44] at hT44
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymBool.eval, ok]
                      rw [hF5, hF9, hF22, hF25, hF38, hF42, hF43, hT44]; rfl
                  · rw [hTr43, hE43, hBv43] at hT43
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, ok]
                    rw [hF5, hF9, hF22, hF25, hF38, hF42, hT43]; rfl
                · rw [hTr42, hE42, hBv42] at hT42
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, ok]
                  rw [hF5, hF9, hF22, hF25, hF38, hT42]; rfl
              · rw [hTr38, hE38, hBv38] at hT38
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, ok]
                rw [hF5, hF9, hF22, hF25, hT38]; rfl
            · rw [hTr25, hE25, hBv25] at hT25
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [hF5, hF9, hF22, hT25]; rfl
          · rw [hTr22, hE22, hBv22] at hT22
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hF5, hF9, hT22]; rfl
        · rw [hTr9, hE9, hBv9] at hT9
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hF5, hT9]; rfl
      · rw [hTr5, hE5, hBv5] at hT5
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hT5]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 128) rfl rfl env hVE (t := treeDsOpcode) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hOrIff : ∀ (a b : Bool), (a || b) = true ↔ (a = true ∨ b = true) := by
      intro a b
      cases a with
      | true => exact ⟨fun _ => Or.inl rfl, fun _ => rfl⟩
      | false =>
        cases b with
        | true => exact ⟨fun _ => Or.inr rfl, fun _ => rfl⟩
        | false =>
          refine ⟨fun h => (by cases h), fun h => ?_⟩
          cases h with
          | inl h1 => cases h1
          | inr h2 => cases h2
    have hSat : Spec.SatisfiesIPN7DsOpcode b0.toNat ok := by
      dsimp only [Spec.SatisfiesIPN7DsOpcode, ok]
      refine ⟨fun h => ?_, fun h => ?_⟩
      · cases (hOrIff _ _).mp h with
        | inr h11 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (of_decide_eq_true h11))))))))))
        | inl p10 =>
          cases (hOrIff _ _).mp p10 with
          | inr h10 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h10))))))))))
          | inl p9 =>
            cases (hOrIff _ _).mp p9 with
            | inr h9 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h9)))))))))
            | inl p8 =>
              cases (hOrIff _ _).mp p8 with
              | inr h8 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h8))))))))
              | inl p7 =>
                cases (hOrIff _ _).mp p7 with
                | inr h7 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h7)))))))
                | inl p6 =>
                  cases (hOrIff _ _).mp p6 with
                  | inr h6 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h6))))))
                  | inl p5 =>
                    cases (hOrIff _ _).mp p5 with
                    | inr h5 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h5)))))
                    | inl p4 =>
                      cases (hOrIff _ _).mp p4 with
                      | inr h4 => exact Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h4))))
                      | inl p3 =>
                        cases (hOrIff _ _).mp p3 with
                        | inr h3 => exact Or.inr (Or.inr (Or.inl (of_decide_eq_true h3)))
                        | inl p2 =>
                          cases (hOrIff _ _).mp p2 with
                          | inr h2 => exact Or.inr (Or.inl (of_decide_eq_true h2))
                          | inl h1 => exact Or.inl (of_decide_eq_true h1)
      · cases h with
        | inl h1 => rw [h1]; rfl
        | inr r1 =>
          cases r1 with
          | inl h2 => rw [h2]; rfl
          | inr r2 =>
            cases r2 with
            | inl h3 => rw [h3]; rfl
            | inr r3 =>
              cases r3 with
              | inl h4 => rw [h4]; rfl
              | inr r4 =>
                cases r4 with
                | inl h5 => rw [h5]; rfl
                | inr r5 =>
                  cases r5 with
                  | inl h6 => rw [h6]; rfl
                  | inr r6 =>
                    cases r6 with
                    | inl h7 => rw [h7]; rfl
                    | inr r7 =>
                      cases r7 with
                      | inl h8 => rw [h8]; rfl
                      | inr r8 =>
                        cases r8 with
                        | inl h9 => rw [h9]; rfl
                        | inr r9 =>
                          cases r9 with
                          | inl h10 => rw [h10]; rfl
                          | inr h11 => rw [h11]; rfl
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i32, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `pnfs_fh_valid_on_ds` (`body_3`) -/

private noncomputable def fhValidArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false), .scalar (.var 4 .i32 false)]

private noncomputable def treeFhValid : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 fhValidArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem fh_valid_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.FhValidContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.bool rev, .bool mac, .scalar sExp, .scalar sNow, .scalar sStr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN1FhValid rev mac sExp.bits.toNat sNow.bits.toNat sStr.bits.toNat ok ∧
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
    let ⟨rev, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨mac, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    have hArgsEq : args = [
        .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i32, false, b4⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool rev
      | 1 => .bool mac
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | _ => .scalar ⟨.i32, false, b4⟩
    have e0 := symBool_var_eval env 0 rev rfl
    have e1 := symBool_var_eval env 1 mac rfl
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i32 b4 rfl hTr4
    have hMap : fhValidArgs.map (SymVal.eval env) = [
        .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i32, false, b4⟩] := by
      dsimp only [fhValidArgs, List.map]
      rw [symVal_bool_var_eval env 0 rev rfl,
          symVal_bool_var_eval env 1 mac rfl,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i32 b4 rfl hTr4]
    have hVE : ValidEntryArgs Captured.body_3 (fhValidArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!rev) && mac && decide (b3.toNat < b2.toNat) && decide (b4.toNat = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeFhValid := by
      dsimp only [treeFhValid, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_32 : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFRev => ?_, fun hTRev => ?_⟩
      · rw [e0] at hFRev
        refine ⟨fun hFMac => ?_, fun hTMac => ?_⟩
        · rw [e1] at hFMac
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFRev, hFMac]; rfl
        · rw [e1] at hTMac
          refine ⟨fun hFExp => ?_, fun hTExp => ?_⟩
          · rw [symBool_cmp_gt_uint hEv2 hEv3 hM2 hM3] at hFExp
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hFRev, hTMac, hFExp]; rfl
          · rw [symBool_cmp_gt_uint hEv2 hEv3 hM2 hM3] at hTExp
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            have hC0 := symBool_cmp_eq_uint hEv4 (symScalar_lit_eval_uint env .i32 _ hL0) hM4 hL0
            rw [hFRev, hTMac, hTExp, hTr0_32, hC0, hBv0]; rfl
      · rw [e0] at hTRev
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTRev]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeFhValid) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN1FhValid rev mac b2.toNat b3.toNat b4.toNat ok := by
      dsimp only [Spec.SatisfiesIPN1FhValid, ok]
      refine ⟨fun hRev => ?_, ?_⟩
      · rw [hRev]; rfl
      · cases rev with
        | true =>
          exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
        | false =>
          cases mac with
          | false =>
            exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
          | true =>
            cases hExp : decide (b3.toNat < b2.toNat) with
            | false =>
              exact ⟨fun h => (by cases h),
                     fun h => False.elim ((of_decide_eq_false hExp) h.2.2.1)⟩
            | true =>
              exact ⟨fun hStr => ⟨rfl, rfl, of_decide_eq_true hExp, of_decide_eq_true hStr⟩,
                     fun h => decide_eq_true h.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨rev, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨mac, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  have hEq : args = [
      .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
      .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i32, false, b4⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `node_eligible_for_new_layout` (`body_4`) -/

private noncomputable def nodeEligArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i8 false)]

private noncomputable def treeNodeElig : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 48
      (symProgEntry 4 Captured.body_4 nodeEligArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem node_elig_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.NodeEligibleContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.bool inAct, .scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN6NodeEligible inAct sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨inAct, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.bool inAct, .scalar ⟨.i8, false, b1⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool inAct
      | _ => .scalar ⟨.i8, false, b1⟩
    have e0 := symBool_var_eval env 0 inAct rfl
    have hEv1 := symScalar_var_eval env 1 .i8 b1 rfl hTr1
    have hMap : nodeEligArgs.map (SymVal.eval env) = [
        .bool inAct, .scalar ⟨.i8, false, b1⟩] := by
      dsimp only [nodeEligArgs, List.map]
      rw [symVal_bool_var_eval env 0 inAct rfl,
          symVal_var_eval env 1 .i8 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_4 (nodeEligArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := inAct && (decide (b1.toNat = 0) || decide (b1.toNat = 1))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeNodeElig := by
      dsimp only [treeNodeElig, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFAct => ?_, fun hTAct => ?_⟩
      · rw [e0] at hFAct
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFAct]; rfl
      · rw [e0] at hTAct
        refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
        · have hC0 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
          rw [hTr0_8, hC0, hBv0] at hF0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          have hC1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
          rw [hTAct, hF0, hTr1_8, hC1, hBv1]; rfl
        · have hC0 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
          rw [hTr0_8, hC0, hBv0] at hT0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTAct, hT0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeNodeElig) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN6NodeEligible inAct b1.toNat ok := by
      dsimp only [Spec.SatisfiesIPN6NodeEligible, ok]
      refine ⟨fun h2 => ?_, ?_⟩
      · have hNe0 : decide (b1.toNat = 0) = false :=
          decide_eq_false (fun h0 => Nat.not_le_of_gt (by rw [h0]; decide : b1.toNat < 2) h2)
        have hNe1 : decide (b1.toNat = 1) = false :=
          decide_eq_false (fun h1 => Nat.not_le_of_gt (by rw [h1]; decide : b1.toNat < 2) h2)
        rw [hNe0, hNe1, Bool.or_false, Bool.and_false]
      · cases inAct with
        | false =>
          exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
        | true =>
          cases h0 : decide (b1.toNat = 0) with
          | true =>
            exact ⟨fun _ => ⟨rfl, Or.inl (of_decide_eq_true h0)⟩, fun _ => rfl⟩
          | false =>
            exact ⟨fun h1 => ⟨rfl, Or.inr (of_decide_eq_true h1)⟩,
                   fun h => by
                     cases h.2 with
                     | inl hEq0 => exact False.elim ((of_decide_eq_false h0) hEq0)
                     | inr hEq1 => exact decide_eq_true hEq1⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨inAct, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.bool inAct, .scalar ⟨.i8, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `layout_segment_covers_request` (`body_5`) -/

private noncomputable def fiveU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false),
   .scalar (.var 4 .i64 false)]

private noncomputable def treeSegCovers : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 96
      (symProgEntry 5 Captured.body_5 fiveU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem seg_covers_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.SegCoversContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar fO, .scalar lO, .scalar lL, .scalar rO, .scalar rL] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN8SegCovers
            fO.bits.toNat lO.bits.toNat lL.bits.toNat rO.bits.toNat rL.bits.toNat ok ∧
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
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | _ => .scalar ⟨.i64, false, b4⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hMap : fiveU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩] := by
      dsimp only [fiveU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4]
    have hVE : ValidEntryArgs Captured.body_5 (fiveU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let effLen : Nat := Nat.max b4.toNat 1
    let ok : Bool :=
      (!decide (b3.toNat < b0.toNat)) &&
      decide (Spec.satAdd64 b3.toNat effLen ≤ Spec.satAdd64 b1.toNat b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treeSegCovers := by
      dsimp only [treeSegCovers, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hLM1 : (BitVec.ofNat 128 18446744073709551614).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBvM1 : (BitVec.ofNat 128 18446744073709551614).toNat =
          18446744073709551615 - (BitVec.ofNat 128 1).toNat := rfl
      have hTr1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hLayM := satAdd64_bv_lt_mod b1.toNat b2.toNat
      have hLayToNat := satAdd64_bv_toNat b1.toNat b2.toNat
      have hPrbM := satAdd64_bv_lt_mod b3.toNat effLen
      have hPrbToNat := satAdd64_bv_toNat b3.toNat effLen
      have hPrbLeMax : Spec.satAdd64 b3.toNat effLen ≤ Spec.u64Max := by
        have hDef : Spec.satAdd64 b3.toNat effLen =
            if b3.toNat + effLen ≤ Spec.u64Max then b3.toNat + effLen else Spec.u64Max := rfl
        rw [hDef]
        cases Decidable.em (b3.toNat + effLen ≤ Spec.u64Max) with
        | inl h => rw [ite_prop_true h]; exact h
        | inr h => rw [ite_prop_false h]; exact Nat.le_refl _
      refine ⟨fun hFFirst => ?_, fun hTFirst => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv3 hM0 hM3] at hFFirst
        refine ⟨fun hFEff => ?_, fun hTEff => ?_⟩
        · have hCEff := symBool_cmp_ge_uint hEv4 (symScalar_lit_eval_uint env .i64 _ hL1) hM4 hL1
          rw [hTr1, hCEff, hBv1] at hFEff
          have hEffEq : effLen = 1 := max_one_eq_of_not_ge (of_decide_eq_false hFEff)
          have hLit1Ev : (SymScalar.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 1)⟩).eval env =
              ⟨.i64, false, BitVec.ofNat 128 1⟩ := by
            rw [hTr1]; exact symScalar_lit_eval_uint env .i64 _ hL1
          refine ⟨fun hFLay => ?_, fun hTLay => ?_⟩
          · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hFLay
            have hLayEv := satAdd64_false_eval (env := env) hFLay
            have hLayMax : Spec.satAdd64 b1.toNat b2.toNat = Spec.u64Max := by
              have hNotSum : ¬ (b1.toNat + b2.toNat ≤ Spec.u64Max) := fun hSum =>
                (of_decide_eq_false hFLay) (Nat.le_sub_of_add_le hSum)
              have hDef : Spec.satAdd64 b1.toNat b2.toNat =
                  if b1.toNat + b2.toNat ≤ Spec.u64Max then b1.toNat + b2.toNat else Spec.u64Max := rfl
              rw [hDef, ite_prop_false hNotSum]
            refine ⟨fun _hFPrb => ?_, fun hTPrb => ?_⟩
            · refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              have hLe : Spec.satAdd64 b3.toNat effLen ≤ Spec.satAdd64 b1.toNat b2.toNat := by
                rw [hLayMax]; exact hPrbLeMax
              rw [hFFirst, decide_eq_true hLe]; rfl
            · have hTPrb' : decide (b3.toNat ≤ 18446744073709551615 - (BitVec.ofNat 128 1).toNat) = true :=
                (hTPrb.symm.trans
                  ((symBool_cmp_le_uint (b2 := BitVec.ofNat 128 18446744073709551614) hEv3 rfl hM3 hLM1).trans
                    (by rw [hBvM1]))).symm
              have hPrbEv := satAdd64_true_eval hEv3 hLit1Ev hM3 hL1 hTPrb'
              rw [hBv1] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM (satAdd64_bv_lt_mod b3.toNat 1)
              rw [hLayToNat, satAdd64_bv_toNat b3.toNat 1] at hEnd
              rw [hFFirst, hEnd, hEffEq]; rfl
          · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hTLay
            have hLayEv := satAdd64_true_eval hEv1 hEv2 hM1 hM2 hTLay
            refine ⟨fun hFPrb => ?_, fun hTPrb => ?_⟩
            · have hFPrb' : decide (b3.toNat ≤ 18446744073709551615 - (BitVec.ofNat 128 1).toNat) = false :=
                (hFPrb.symm.trans
                  ((symBool_cmp_le_uint (b2 := BitVec.ofNat 128 18446744073709551614) hEv3 rfl hM3 hLM1).trans
                    (by rw [hBvM1]))).symm
              have hPrbEv := satAdd64_false_eval (env := env) (bB := BitVec.ofNat 128 1) hFPrb'
              rw [hBv1, ← hEffEq] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM hPrbM
              rw [hLayToNat, hPrbToNat] at hEnd
              rw [hFFirst, hEnd]; rfl
            · have hTPrb' : decide (b3.toNat ≤ 18446744073709551615 - (BitVec.ofNat 128 1).toNat) = true :=
                (hTPrb.symm.trans
                  ((symBool_cmp_le_uint (b2 := BitVec.ofNat 128 18446744073709551614) hEv3 rfl hM3 hLM1).trans
                    (by rw [hBvM1]))).symm
              have hPrbEv := satAdd64_true_eval hEv3 hLit1Ev hM3 hL1 hTPrb'
              rw [hBv1] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM (satAdd64_bv_lt_mod b3.toNat 1)
              rw [hLayToNat, satAdd64_bv_toNat b3.toNat 1] at hEnd
              rw [hFFirst, hEnd, hEffEq]; rfl
        · have hCEff := symBool_cmp_ge_uint hEv4 (symScalar_lit_eval_uint env .i64 _ hL1) hM4 hL1
          rw [hTr1, hCEff, hBv1] at hTEff
          have hEffEq : effLen = b4.toNat := max_one_eq_of_ge (of_decide_eq_true hTEff)
          refine ⟨fun hFLay => ?_, fun hTLay => ?_⟩
          · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hFLay
            have hLayEv := satAdd64_false_eval (env := env) hFLay
            have hLayMax : Spec.satAdd64 b1.toNat b2.toNat = Spec.u64Max := by
              have hNotSum : ¬ (b1.toNat + b2.toNat ≤ Spec.u64Max) := fun hSum =>
                (of_decide_eq_false hFLay) (Nat.le_sub_of_add_le hSum)
              have hDef : Spec.satAdd64 b1.toNat b2.toNat =
                  if b1.toNat + b2.toNat ≤ Spec.u64Max then b1.toNat + b2.toNat else Spec.u64Max := rfl
              rw [hDef, ite_prop_false hNotSum]
            refine ⟨fun _hFPrb => ?_, fun hTPrb => ?_⟩
            · refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              have hLe : Spec.satAdd64 b3.toNat effLen ≤ Spec.satAdd64 b1.toNat b2.toNat := by
                rw [hLayMax]; exact hPrbLeMax
              rw [hFFirst, decide_eq_true hLe]; rfl
            · rw [satAdd64_cmp_eval hEv3 hEv4 hM3 hM4] at hTPrb
              have hPrbEv := satAdd64_true_eval hEv3 hEv4 hM3 hM4 hTPrb
              rw [← hEffEq] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM hPrbM
              rw [hLayToNat, hPrbToNat] at hEnd
              rw [hFFirst, hEnd]; rfl
          · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hTLay
            have hLayEv := satAdd64_true_eval hEv1 hEv2 hM1 hM2 hTLay
            refine ⟨fun hFPrb => ?_, fun hTPrb => ?_⟩
            · rw [satAdd64_cmp_eval hEv3 hEv4 hM3 hM4] at hFPrb
              have hPrbEv := satAdd64_false_eval (env := env) hFPrb
              rw [← hEffEq] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM hPrbM
              rw [hLayToNat, hPrbToNat] at hEnd
              rw [hFFirst, hEnd]; rfl
            · rw [satAdd64_cmp_eval hEv3 hEv4 hM3 hM4] at hTPrb
              have hPrbEv := satAdd64_true_eval hEv3 hEv4 hM3 hM4 hTPrb
              rw [← hEffEq] at hPrbEv
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              have hEnd := symBool_cmp_ge_uint hLayEv hPrbEv hLayM hPrbM
              rw [hLayToNat, hPrbToNat] at hEnd
              rw [hFFirst, hEnd]; rfl
      · rw [symBool_cmp_gt_uint hEv0 hEv3 hM0 hM3] at hTFirst
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTFirst]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeSegCovers) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN8SegCovers
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat ok := by
      dsimp only [Spec.SatisfiesIPN8SegCovers, ok, effLen]
      cases h1 : decide (b3.toNat < b0.toNat) with
      | true =>
        exact ⟨fun h => (by cases h),
               fun h => False.elim (Nat.not_lt_of_ge h.1 (of_decide_eq_true h1))⟩
      | false =>
        have hLeFirst : b0.toNat ≤ b3.toNat := Nat.le_of_not_lt (of_decide_eq_false h1)
        exact ⟨fun h2 => ⟨hLeFirst, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
      .scalar ⟨.i64, false, b4⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `layout_cache_hit_valid` (`body_6`) -/

private noncomputable def cacheHitArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .bool (.var 3)]

private noncomputable def treeCacheHit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 64
      (symProgEntry 6 Captured.body_6 cacheHitArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem cache_hit_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.CacheHitContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sNow, .scalar sIss, .scalar sTtl, .bool cov] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN8CacheHit sNow.bits.toNat sIss.bits.toNat sTtl.bits.toNat cov ok ∧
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
    let ⟨cov, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool cov] := by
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
      | _ => .bool cov
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have e3 := symBool_var_eval env 3 cov rfl
    have hMap : cacheHitArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .bool cov] := by
      dsimp only [cacheHitArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_bool_var_eval env 3 cov rfl]
    have hVE : ValidEntryArgs Captured.body_6 (cacheHitArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < Spec.satAdd64 b1.toNat b2.toNat) && cov
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeCacheHit := by
      dsimp only [treeCacheHit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hExpM := satAdd64_bv_lt_mod b1.toNat b2.toNat
      have hExpToNat := satAdd64_bv_toNat b1.toNat b2.toNat
      refine ⟨fun hFExp => ?_, fun hTExp => ?_⟩
      · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hFExp
        have hExpEv := satAdd64_false_eval (env := env) hFExp
        refine ⟨fun hFNow => ?_, fun hTNow => ?_⟩
        · have hC := symBool_cmp_lt_uint hEv0 hExpEv hM0 hExpM
          rw [hExpToNat] at hC
          rw [hC] at hFNow
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFNow]; rfl
        · have hC := symBool_cmp_lt_uint hEv0 hExpEv hM0 hExpM
          rw [hExpToNat] at hC
          rw [hC] at hTNow
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e3, hTNow]; rfl
      · rw [satAdd64_cmp_eval hEv1 hEv2 hM1 hM2] at hTExp
        have hExpEv := satAdd64_true_eval hEv1 hEv2 hM1 hM2 hTExp
        refine ⟨fun hFNow => ?_, fun hTNow => ?_⟩
        · have hC := symBool_cmp_lt_uint hEv0 hExpEv hM0 hExpM
          rw [hExpToNat] at hC
          rw [hC] at hFNow
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFNow]; rfl
        · have hC := symBool_cmp_lt_uint hEv0 hExpEv hM0 hExpM
          rw [hExpToNat] at hC
          rw [hC] at hTNow
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e3, hTNow]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCacheHit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN8CacheHit b0.toNat b1.toNat b2.toNat cov ok := by
      dsimp only [Spec.SatisfiesIPN8CacheHit, ok]
      refine ⟨fun hCov => ?_, ?_⟩
      · rw [hCov, Bool.and_false]
      · cases hNow : decide (b0.toNat < Spec.satAdd64 b1.toNat b2.toNat) with
        | false =>
          exact ⟨fun h => (by cases h),
                 fun h => False.elim ((of_decide_eq_false hNow) h.1)⟩
        | true =>
          cases cov with
          | false =>
            exact ⟨fun h => (by cases h), fun h => (by cases h.2)⟩
          | true =>
            exact ⟨fun _ => ⟨of_decide_eq_true hNow, rfl⟩, fun _ => rfl⟩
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
  let ⟨cov, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .bool cov] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `pnfs_fh_valid_on_ds_legacy_stripe` (`body_7`) -/

private noncomputable def fhValidLegacyArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false)]

private noncomputable def treeFhValidLegacy : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 fhValidLegacyArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem fh_valid_legacy_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.FhValidLegacyContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.bool rev, .bool mac, .scalar sExp, .scalar sNow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIPN1FhValidLegacy rev mac sExp.bits.toNat sNow.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨rev, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨mac, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool rev
      | 1 => .bool mac
      | 2 => .scalar ⟨.i64, false, b2⟩
      | _ => .scalar ⟨.i64, false, b3⟩
    have e0 := symBool_var_eval env 0 rev rfl
    have e1 := symBool_var_eval env 1 mac rfl
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hMap : fhValidLegacyArgs.map (SymVal.eval env) = [
        .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩] := by
      dsimp only [fhValidLegacyArgs, List.map]
      rw [symVal_bool_var_eval env 0 rev rfl,
          symVal_bool_var_eval env 1 mac rfl,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_7 (fhValidLegacyArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!rev) && mac && decide (b3.toNat < b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeFhValidLegacy := by
      dsimp only [treeFhValidLegacy, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFRev => ?_, fun hTRev => ?_⟩
      · rw [e0] at hFRev
        refine ⟨fun hFMac => ?_, fun hTMac => ?_⟩
        · rw [e1] at hFMac
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFRev, hFMac]; rfl
        · rw [e1] at hTMac
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hFRev, hTMac, symBool_cmp_gt_uint hEv2 hEv3 hM2 hM3]; rfl
      · rw [e0] at hTRev
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTRev]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeFhValidLegacy) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIPN1FhValidLegacy rev mac b2.toNat b3.toNat ok := by
      dsimp only [Spec.SatisfiesIPN1FhValidLegacy, ok]
      refine ⟨fun hRev => ?_, ?_⟩
      · rw [hRev]; rfl
      · cases rev with
        | true =>
          exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
        | false =>
          cases mac with
          | false =>
            exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
          | true =>
            exact ⟨fun hExp => ⟨rfl, rfl, of_decide_eq_true hExp⟩,
                   fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨rev, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨mac, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .bool rev, .bool mac, .scalar ⟨.i64, false, b2⟩,
      .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`8/8` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := nfs_outcome_proof
  have h1 := eff_ttl_proof
  have h2 := ds_opcode_proof
  have h3 := fh_valid_proof
  have h4 := node_elig_proof
  have h5 := seg_covers_proof
  have h6 := cache_hit_proof
  have h7 := fh_valid_legacy_proof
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
