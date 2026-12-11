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

private theorem symScalar_cast_u32_to_u64 {env : SymEnv} {src : SymScalar} {b : BitVec 128}
    (hSrc : src.eval env = ⟨.i32, false, b⟩)
    (hLt : b.toNat < intWidthModulus .i32) :
    (SymScalar.cast .i64 false src).eval env = ⟨.i64, false, b⟩ := by
  have hLt64 : b.toNat < intWidthModulus .i64 := Nat.lt_trans hLt (by decide)
  dsimp only [SymScalar.eval]
  rw [hSrc, evalIntToIntCastComp_eq]
  dsimp only [evalIntToIntCast, intLikeBits]
  rw [ite_prop_false (by decide : ¬ (false = true))]
  dsimp only
  have hOfToNat : BitVec.ofNat 128 b.toNat = b :=
    bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b.isLt)
  rw [truncateBits_of_toNat_lt hLt, hOfToNat, truncateBits_of_toNat_lt hLt64]

private theorem symScalar_cast_u64_to_u32 {env : SymEnv} {src : SymScalar} {b : BitVec 128}
    (hSrc : src.eval env = ⟨.i64, false, b⟩)
    (hLt32 : b.toNat < intWidthModulus .i32) :
    (SymScalar.cast .i32 false src).eval env = ⟨.i32, false, b⟩ := by
  have hLt64 : b.toNat < intWidthModulus .i64 := Nat.lt_trans hLt32 (by decide)
  dsimp only [SymScalar.eval]
  rw [hSrc, evalIntToIntCastComp_eq]
  dsimp only [evalIntToIntCast, intLikeBits]
  rw [ite_prop_false (by decide : ¬ (false = true))]
  dsimp only
  have hOfToNat : BitVec.ofNat 128 b.toNat = b :=
    bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b.isLt)
  rw [truncateBits_of_toNat_lt hLt64, hOfToNat, truncateBits_of_toNat_lt hLt32]

private theorem symScalar_mul_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w)
    (hProd : b1.toNat * b2.toNat < intWidthModulus w) :
    (SymScalar.binOp .mul l r).eval env =
      ⟨w, false, BitVec.ofNat 128 (b1.toNat * b2.toNat)⟩ := by
  dsimp only [SymScalar.eval]
  rw [hL, hR, evalBinOpComp_eq, evalBinOp_mul_unsigned_eq w h1 h2,
      Anneal.MirSymExec.Internal.nat_mod_eq_of_lt hProd]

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

private theorem u32_prod_lt_u64 {a b : Nat}
    (ha : a < intWidthModulus .i32) (hb : b < intWidthModulus .i32) :
    a * b < intWidthModulus .i64 := by
  have h1 : a * b ≤ (intWidthModulus .i32 - 1) * (intWidthModulus .i32 - 1) :=
    Nat.mul_le_mul (Nat.le_sub_one_of_lt ha) (Nat.le_sub_one_of_lt hb)
  exact Nat.lt_of_le_of_lt h1 (by decide)

/-! ## 1. `compute_initial_shards_u32` (`body_0`) -/

private noncomputable def fourU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i32 false)]

private noncomputable def treeInitShards : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 80
      (symProgEntry 0 Captured.body_0 fourU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem initial_shards_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.InitialShardsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sMult, .scalar sNodes, .scalar sCap, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i32 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIL10InitialShards
            sMult.bits.toNat sNodes.bits.toNat sCap.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bM, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bN, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bC, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bF, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i32, false, bM⟩, .scalar ⟨.i32, false, bN⟩,
        .scalar ⟨.i32, false, bC⟩, .scalar ⟨.i32, false, bF⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bM.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bN.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bC.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bF.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i32, false, bM⟩
      | 1 => .scalar ⟨.i32, false, bN⟩
      | 2 => .scalar ⟨.i32, false, bC⟩
      | _ => .scalar ⟨.i32, false, bF⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bM rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bN rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bC rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 bF rfl hTr3
    have hMap : fourU32Args.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, bM⟩, .scalar ⟨.i32, false, bN⟩,
        .scalar ⟨.i32, false, bC⟩, .scalar ⟨.i32, false, bF⟩] := by
      dsimp only [fourU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 bM rfl hTr0,
          symVal_var_eval env 1 .i32 bN rfl hTr1,
          symVal_var_eval env 2 .i32 bC rfl hTr2,
          symVal_var_eval env 3 .i32 bF rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_0 (fourU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hCastM := symScalar_cast_u32_to_u64 hEv0 hM0
    have hCastN := symScalar_cast_u32_to_u64 hEv1 hM1
    have hCastC := symScalar_cast_u32_to_u64 hEv2 hM2
    have hMM64 : bM.toNat < intWidthModulus .i64 := Nat.lt_trans hM0 (by decide)
    have hMN64 : bN.toNat < intWidthModulus .i64 := Nat.lt_trans hM1 (by decide)
    have hMC64 : bC.toNat < intWidthModulus .i64 := Nat.lt_trans hM2 (by decide)
    have hProdLt64 : bM.toNat * bN.toNat < intWidthModulus .i64 := u32_prod_lt_u64 hM0 hM1
    have hRawEv := symScalar_mul_uint hCastM hCastN hMM64 hMN64 hProdLt64
    have hRawToNat : (BitVec.ofNat 128 (bM.toNat * bN.toNat)).toNat = bM.toNat * bN.toNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hProdLt64 (by decide))
    have hRawBvLt64 : (BitVec.ofNat 128 (bM.toNat * bN.toNat)).toNat < intWidthModulus .i64 := by
      rw [hRawToNat]; exact hProdLt64
    let outNat : Nat := Spec.natMax (Spec.natMin (bM.toNat * bN.toNat) bC.toNat) bF.toNat
    let sOut : ScalarVal := ⟨.i32, false, BitVec.ofNat 128 outNat⟩
    have hOfToNatC : BitVec.ofNat 128 bC.toNat = bC :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt bC.isLt)
    have hOfToNatF : BitVec.ofNat 128 bF.toNat = bF :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt bF.isLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .scalar sOut) treeInitShards := by
      dsimp only [treeInitShards, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGtC => ?_, fun hGtC => ?_⟩
      · rw [symBool_cmp_gt_uint hRawEv hCastC hRawBvLt64 hMC64, hRawToNat] at hNotGtC
        have hLeC : bM.toNat * bN.toNat ≤ bC.toNat := Nat.le_of_not_lt (of_decide_eq_true (by
          cases hD : decide (bC.toNat < bM.toNat * bN.toNat) with
          | true => rw [hD] at hNotGtC; cases hNotGtC
          | false => exact decide_eq_true (of_decide_eq_false hD)))
        have hRawBvLt32 : (BitVec.ofNat 128 (bM.toNat * bN.toNat)).toNat < intWidthModulus .i32 := by
          rw [hRawToNat]; exact Nat.lt_of_le_of_lt hLeC hM2
        have hCastBack := symScalar_cast_u64_to_u32 hRawEv hRawBvLt32
        refine ⟨fun hNotLtF => ?_, fun hLtF => ?_⟩
        · rw [symBool_cmp_lt_uint hCastBack hEv3 hRawBvLt32 hM3, hRawToNat] at hNotLtF
          have hNotL : ¬ (bM.toNat * bN.toNat < bF.toNat) := of_decide_eq_false hNotLtF
          have hNotLeF : ¬ (bM.toNat * bN.toNat ≤ bF.toNat) ∨ bM.toNat * bN.toNat = bF.toNat := by
            cases Decidable.em (bM.toNat * bN.toNat = bF.toNat) with
            | inl hEq => exact Or.inr hEq
            | inr hNe =>
              exact Or.inl (fun hLe => hNotL (Nat.lt_of_le_of_ne hLe hNe))
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
          rw [hCastBack, ite_prop_true hLeC]
          cases hNotLeF with
          | inl hNLe => rw [ite_prop_false hNLe]
          | inr hEq => rw [ite_prop_true (Nat.le_of_eq hEq), hEq]
        · rw [symBool_cmp_lt_uint hCastBack hEv3 hRawBvLt32 hM3, hRawToNat] at hLtF
          have hLeF : bM.toNat * bN.toNat ≤ bF.toNat := Nat.le_of_lt (of_decide_eq_true hLtF)
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
          rw [hEv3, ite_prop_true hLeC, ite_prop_true hLeF, hOfToNatF]
      · rw [symBool_cmp_gt_uint hRawEv hCastC hRawBvLt64 hMC64, hRawToNat] at hGtC
        have hNotLeC : ¬ (bM.toNat * bN.toNat ≤ bC.toNat) :=
          Nat.not_le_of_gt (of_decide_eq_true hGtC)
        refine ⟨fun hNotCLtF => ?_, fun hCLtF => ?_⟩
        · rw [symBool_cmp_lt_uint hEv2 hEv3 hM2 hM3] at hNotCLtF
          have hNotCL : ¬ (bC.toNat < bF.toNat) := of_decide_eq_false hNotCLtF
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
          rw [hEv2, ite_prop_false hNotLeC]
          cases Decidable.em (bC.toNat ≤ bF.toNat) with
          | inl hLe =>
            have hEq : bC.toNat = bF.toNat := Nat.le_antisymm hLe (Nat.le_of_not_lt hNotCL)
            rw [ite_prop_true hLe, ← hEq, hOfToNatC]
          | inr hNLe =>
            rw [ite_prop_false hNLe, hOfToNatC]
        · rw [symBool_cmp_lt_uint hEv2 hEv3 hM2 hM3] at hCLtF
          have hCLeF : bC.toNat ≤ bF.toNat := Nat.le_of_lt (of_decide_eq_true hCLtF)
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
          rw [hEv3, ite_prop_false hNotLeC, ite_prop_true hCLeF, hOfToNatF]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeInitShards) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hMinLt32 : Spec.natMin (bM.toNat * bN.toNat) bC.toNat < intWidthModulus .i32 := by
      dsimp only [Spec.natMin]
      cases Decidable.em (bM.toNat * bN.toNat ≤ bC.toNat) with
      | inl h => rw [ite_prop_true h]; exact Nat.lt_of_le_of_lt h hM2
      | inr h => rw [ite_prop_false h]; exact hM2
    have hOutLt32 : outNat < intWidthModulus .i32 := by
      dsimp only [outNat, Spec.natMax]
      cases Decidable.em (Spec.natMin (bM.toNat * bN.toNat) bC.toNat ≤ bF.toNat) with
      | inl h => rw [ite_prop_true h]; exact hM3
      | inr h => rw [ite_prop_false h]; exact hMinLt32
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLt32 (by decide))
    have hOutMod : sOut.bits.toNat < intWidthModulus .i32 := by rw [hOutToNat]; exact hOutLt32
    have hWfOut : sOut.wf = true := beq_iff_eq.mpr (truncateBits_of_toNat_lt hOutMod)
    have hSat : Spec.SatisfiesIL10InitialShards bM.toNat bN.toNat bC.toNat bF.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesIL10InitialShards]
      rw [hOutToNat]
      refine ⟨rfl, fun hFLeC => ?_⟩
      dsimp only [outNat, Spec.natMax, Spec.natMin]
      cases Decidable.em (bM.toNat * bN.toNat ≤ bC.toNat) with
      | inl hLeC =>
        rw [ite_prop_true hLeC]
        cases Decidable.em (bM.toNat * bN.toNat ≤ bF.toNat) with
        | inl hLeF => rw [ite_prop_true hLeF]; exact ⟨Nat.le_refl _, hFLeC⟩
        | inr hGtF => rw [ite_prop_false hGtF]; exact ⟨Nat.le_of_not_le hGtF, hLeC⟩
      | inr hGtC =>
        rw [ite_prop_false hGtC]
        cases Decidable.em (bC.toNat ≤ bF.toNat) with
        | inl hCLeF => rw [ite_prop_true hCLeF]; exact ⟨Nat.le_refl _, hFLeC⟩
        | inr hCGtF => rw [ite_prop_false hCGtF]; exact ⟨hFLeC, Nat.le_refl _⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hWfOut, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `resolve_tenant_requested_shards` (`body_1`) & `ratio_floor_satisfied_milli` (`body_2`) -/

private noncomputable def threeU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false), .scalar (.var 2 .i32 false)]

private noncomputable def treeTenantShards : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 threeU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeRatioFloor : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 threeU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem tenant_and_ratio_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.TenantBoundsContract Captured.program ∧
    Spec.RatioFloorContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [.int .i32 false, .int .i32 false, .int .i32 false] = true →
      match args with
      | [.scalar sA, .scalar sB, .scalar sC] =>
        let q : Query := { args := args }
        let ep1 := entryProgForBody Captured.program 1
        let ep2 := entryProgForBody Captured.program 2
        (WellFormed ep1 q ∧ (¬ Diverges ep1 q) ∧
         ∃ sOut : ScalarVal,
           sOut.width = .i32 ∧ sOut.signed = false ∧ sOut.wf = true ∧
           Spec.SatisfiesIL10TenantBounds sA.bits.toNat sB.bits.toNat sC.bits.toNat sOut.bits.toNat ∧
           Behavior ep1 q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
           SatisfiesPost ep1 q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)) ∧
        (WellFormed ep2 q ∧ (¬ Diverges ep2 q) ∧
         ∃ ok : Bool,
           Spec.SatisfiesIL11RatioFloor sA.bits.toNat sB.bits.toNat sC.bits.toNat ok ∧
           Behavior ep2 q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
           SatisfiesPost ep2 q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bB, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bC, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i32, false, bA⟩, .scalar ⟨.i32, false, bB⟩, .scalar ⟨.i32, false, bC⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bA.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bB.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bC.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i32, false, bA⟩
      | 1 => .scalar ⟨.i32, false, bB⟩
      | _ => .scalar ⟨.i32, false, bC⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bB rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bC rfl hTr2
    have hMap : threeU32Args.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, bA⟩, .scalar ⟨.i32, false, bB⟩, .scalar ⟨.i32, false, bC⟩] := by
      dsimp only [threeU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 bA rfl hTr0,
          symVal_var_eval env 1 .i32 bB rfl hTr1,
          symVal_var_eval env 2 .i32 bC rfl hTr2]
    have hVE1 : ValidEntryArgs Captured.body_1 (threeU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE2 : ValidEntryArgs Captured.body_2 (threeU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sOut : ScalarVal :=
      if bC.toNat < bA.toNat then ⟨.i32, false, BitVec.ofNat 128 0⟩
      else if bA.toNat < bB.toNat then ⟨.i32, false, bB⟩
      else ⟨.i32, false, bA⟩
    have hHolds1 : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sOut) treeTenantShards := by
      dsimp only [treeTenantShards, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hNotGt
        have p1 := of_decide_eq_false hNotGt
        refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hNotLt
          have p2 := of_decide_eq_false hNotLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut]
          rw [hEv0, ite_prop_false p1, ite_prop_false p2]
        · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hLt
          have p2 := of_decide_eq_true hLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut]
          rw [hEv1, ite_prop_false p1, ite_prop_true p2]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hGt
        have p1 := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [ite_prop_true p1]
        rfl
    have h0Lt32 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
    have h0Tr32 : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have h1000Lt64 : (BitVec.ofNat 128 1000).toNat < intWidthModulus .i64 := by decide
    have h1000Tr64 : truncateBitsComp .i64 (BitVec.ofNat 128 1000) = BitVec.ofNat 128 1000 := by decide
    have hBEq0 : (SymBool.cmp .eq (.var 1 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bB.toNat = 0) := by
      rw [h0Tr32]; exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i32 _ h0Lt32) hM1 h0Lt32
    have hCastA := symScalar_cast_u32_to_u64 hEv0 hM0
    have hCastB := symScalar_cast_u32_to_u64 hEv1 hM1
    have hCastC := symScalar_cast_u32_to_u64 hEv2 hM2
    have hMA64 : bA.toNat < intWidthModulus .i64 := Nat.lt_trans hM0 (by decide)
    have hMB64 : bB.toNat < intWidthModulus .i64 := Nat.lt_trans hM1 (by decide)
    have hMC64 : bC.toNat < intWidthModulus .i64 := Nat.lt_trans hM2 (by decide)
    have hLhsLt : bA.toNat * 1000 < intWidthModulus .i64 :=
      u32_prod_lt_u64 hM0 (by decide : 1000 < intWidthModulus .i32)
    have hRhsLt : bB.toNat * bC.toNat < intWidthModulus .i64 := u32_prod_lt_u64 hM1 hM2
    have hLhsEv : (SymScalar.binOp .mul (.cast .i64 false (.var 0 .i32 false))
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 1000)⟩)).eval env =
        ⟨.i64, false, BitVec.ofNat 128 (bA.toNat * 1000)⟩ := by
      rw [h1000Tr64]
      exact symScalar_mul_uint hCastA (symScalar_lit_eval_uint env .i64 _ h1000Lt64)
        hMA64 h1000Lt64 hLhsLt
    have hRhsEv := symScalar_mul_uint hCastB hCastC hMB64 hMC64 hRhsLt
    have hLhsToNat : (BitVec.ofNat 128 (bA.toNat * 1000)).toNat = bA.toNat * 1000 :=
      Nat.mod_eq_of_lt (Nat.lt_trans hLhsLt (by decide))
    have hRhsToNat : (BitVec.ofNat 128 (bB.toNat * bC.toNat)).toNat = bB.toNat * bC.toNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hRhsLt (by decide))
    have hLhsBvLt : (BitVec.ofNat 128 (bA.toNat * 1000)).toNat < intWidthModulus .i64 := by
      rw [hLhsToNat]; exact hLhsLt
    have hRhsBvLt : (BitVec.ofNat 128 (bB.toNat * bC.toNat)).toNat < intWidthModulus .i64 := by
      rw [hRhsToNat]; exact hRhsLt
    let ok : Bool := if bB.toNat = 0 then true else decide (bB.toNat * bC.toNat ≤ bA.toNat * 1000)
    have hHolds2 : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeRatioFloor := by
      dsimp only [treeRatioFloor, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNe0 => ?_, fun hIs0 => ?_⟩
      · rw [hBEq0] at hNe0
        have p1 := of_decide_eq_false hNe0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [symBool_cmp_ge_uint hLhsEv hRhsEv hLhsBvLt hRhsBvLt, hLhsToNat, hRhsToNat,
            ite_prop_false p1]
      · rw [hBEq0] at hIs0
        have p1 := of_decide_eq_true hIs0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_true p1]
    have hRes1 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE1 (t := treeTenantShards) rfl hHolds1
    have hRes2 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE2 (t := treeRatioFloor) rfl hHolds2
    dsimp only at hRes1 hRes2
    rw [hMap] at hRes1 hRes2
    have hDom1 :
        sOut.width = .i32 ∧ sOut.signed = false ∧ sOut.wf = true ∧
        Spec.SatisfiesIL10TenantBounds bA.toNat bB.toNat bC.toNat sOut.bits.toNat := by
      unfold sOut
      cases Decidable.em (bC.toNat < bA.toNat) with
      | inl hGt =>
        rw [ite_prop_true hGt]
        exact ⟨rfl, rfl, by decide, ⟨fun _ => rfl, fun hLe => absurd hGt (Nat.not_lt_of_ge hLe)⟩⟩
      | inr hNotGt =>
        rw [ite_prop_false hNotGt]
        cases Decidable.em (bA.toNat < bB.toNat) with
        | inl hLt =>
          rw [ite_prop_true hLt]
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr1,
                  ⟨fun hGt => False.elim (hNotGt hGt), fun _ => ?_⟩⟩
          dsimp only [Spec.natMax]
          rw [ite_prop_true (Nat.le_of_lt hLt)]
        | inr hNotLt =>
          rw [ite_prop_false hNotLt]
          refine ⟨rfl, rfl, beq_iff_eq.mpr hTr0,
                  ⟨fun hGt => False.elim (hNotGt hGt), fun _ => ?_⟩⟩
          dsimp only [Spec.natMax]
          cases Decidable.em (bA.toNat ≤ bB.toNat) with
          | inl hLe =>
            rw [ite_prop_true hLe]
            exact Nat.le_antisymm hLe (Nat.le_of_not_lt hNotLt)
          | inr hNLe =>
            rw [ite_prop_false hNLe]
    have hSat2 : Spec.SatisfiesIL11RatioFloor bA.toNat bB.toNat bC.toNat ok := by
      dsimp only [Spec.SatisfiesIL11RatioFloor, ok]
      cases Decidable.em (bB.toNat = 0) with
      | inl h0 =>
        rw [ite_prop_true h0]
        exact ⟨fun _ => Or.inl h0, fun _ => rfl⟩
      | inr hN0 =>
        rw [ite_prop_false hN0]
        exact ⟨fun h => Or.inr (of_decide_eq_true h),
               fun h => by
                 cases h with
                 | inl h0 => exact False.elim (hN0 h0)
                 | inr hLe => exact decide_eq_true hLe⟩
    exact ⟨⟨hRes1.1, hRes1.2.2.1, sOut, hDom1.1, hDom1.2.1, hDom1.2.2.1, hDom1.2.2.2,
            hRes1.2.1, hRes1.2.2.2 _ rfl⟩,
           ⟨hRes2.1, hRes2.2.2.1, ok, hSat2, hRes2.2.1, hRes2.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val,
      checkArgsMatch args [.int .i32 false, .int .i32 false, .int .i32 false] = true →
      WellFormed (entryProgForBody Captured.program 1) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 2) { args := args } := by
    intro args hV
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
    have hEq : args = [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    have hC := hCore args hV
    rw [hEq] at hC ⊢
    exact ⟨hC.1.1, hC.2.1⟩
  refine ⟨fun args hV => (hWf args hV).1,
          fun args hV => (hWf args hV).2,
          ⟨1, Captured.body_1, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
            have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
            have hEq : args = [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
              rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact hC.1⟩,
          ⟨2, Captured.body_2, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
            let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
            have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
            let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
            have hEq : args = [.scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
              rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact hC.2⟩⟩

/-! ## 3. `prefer_leader_candidate` (`body_3`) -/

private noncomputable def preferSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i32 false)]

private noncomputable def treePrefer : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 preferSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem prefer_leader_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.PreferLeaderContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sIdA, .scalar sCntA, .scalar sIdB, .scalar sCntB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ prefer : Bool,
          Spec.SatisfiesIL12PreferLeader
            sIdA.bits.toNat sCntA.bits.toNat sIdB.bits.toNat sCntB.bits.toNat prefer ∧
          Behavior ep q (.returned ⟨.bool prefer, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool prefer, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bIdA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bCA, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bIdB, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bCB, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bIdA⟩, .scalar ⟨.i32, false, bCA⟩,
        .scalar ⟨.i64, false, bIdB⟩, .scalar ⟨.i32, false, bCB⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bIdA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bCA.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bIdB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bCB.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bIdA⟩
      | 1 => .scalar ⟨.i32, false, bCA⟩
      | 2 => .scalar ⟨.i64, false, bIdB⟩
      | _ => .scalar ⟨.i32, false, bCB⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bIdA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bCA rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bIdB rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 bCB rfl hTr3
    have hMap : preferSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bIdA⟩, .scalar ⟨.i32, false, bCA⟩,
        .scalar ⟨.i64, false, bIdB⟩, .scalar ⟨.i32, false, bCB⟩] := by
      dsimp only [preferSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bIdA rfl hTr0,
          symVal_var_eval env 1 .i32 bCA rfl hTr1,
          symVal_var_eval env 2 .i64 bIdB rfl hTr2,
          symVal_var_eval env 3 .i32 bCB rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_3 (preferSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let prefer : Bool :=
      if bCB.toNat < bCA.toNat then true
      else if bCB.toNat = bCA.toNat then decide (bIdB.toNat < bIdA.toNat)
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool prefer) treePrefer := by
      dsimp only [treePrefer, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv3 hEv1 hM3 hM1] at hNotLt
        have p1 := of_decide_eq_false hNotLt
        refine ⟨fun hNotEq => ?_, fun hEq => ?_⟩
        · rw [symBool_cmp_eq_uint hEv3 hEv1 hM3 hM1] at hNotEq
          have p2 := of_decide_eq_false hNotEq
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, prefer]
          rw [ite_prop_false p1, ite_prop_false p2]
        · rw [symBool_cmp_eq_uint hEv3 hEv1 hM3 hM1] at hEq
          have p2 := of_decide_eq_true hEq
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, prefer]
          rw [symBool_cmp_lt_uint hEv2 hEv0 hM2 hM0, ite_prop_false p1, ite_prop_true p2]
      · rw [symBool_cmp_lt_uint hEv3 hEv1 hM3 hM1] at hLt
        have p1 := of_decide_eq_true hLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, prefer]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treePrefer) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL12PreferLeader bIdA.toNat bCA.toNat bIdB.toNat bCB.toNat prefer := by
      dsimp only [Spec.SatisfiesIL12PreferLeader, prefer]
      refine ⟨?_, fun hIdEq hCEq => ?_⟩
      · cases Decidable.em (bCB.toNat < bCA.toNat) with
        | inl hLt =>
          rw [ite_prop_true hLt]
          exact ⟨fun _ => Or.inl hLt, fun _ => rfl⟩
        | inr hNotLt =>
          rw [ite_prop_false hNotLt]
          cases Decidable.em (bCB.toNat = bCA.toNat) with
          | inl hEq =>
            rw [ite_prop_true hEq]
            exact ⟨fun h => Or.inr ⟨hEq, of_decide_eq_true h⟩,
                   fun h => by
                     cases h with
                     | inl h1 => exact False.elim (hNotLt h1)
                     | inr h2 => exact decide_eq_true h2.2⟩
          | inr hNe =>
            rw [ite_prop_false hNe]
            exact ⟨fun h => (by cases h),
                   fun h => by
                     cases h with
                     | inl h1 => exact False.elim (hNotLt h1)
                     | inr h2 => exact False.elim (hNe h2.1)⟩
      · rw [hIdEq, hCEq, ite_prop_false (Nat.lt_irrefl _), ite_prop_true rfl]
        exact decide_eq_false (Nat.lt_irrefl _)
    exact ⟨hRes.1, hRes.2.2.1, prefer, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `key_in_shard_range_u64` (`body_4`) -/

private noncomputable def keyRangeArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .bool (.var 3)]

private noncomputable def treeKeyRange : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 keyRangeArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem key_in_range_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.KeyInRangeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sKey, .scalar sStart, .scalar sEnd, .bool isLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesKeyInRange sKey.bits.toNat sStart.bits.toNat sEnd.bits.toNat isLast ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bK, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bS, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bE, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨isL, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bK⟩, .scalar ⟨.i64, false, bS⟩,
        .scalar ⟨.i64, false, bE⟩, .bool isL] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bK.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bS.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bE.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bK⟩
      | 1 => .scalar ⟨.i64, false, bS⟩
      | 2 => .scalar ⟨.i64, false, bE⟩
      | _ => .bool isL
    have hEv0 := symScalar_var_eval env 0 .i64 bK rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bS rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bE rfl hTr2
    have hEv3 := symBool_var_eval env 3 isL rfl
    have hMap : keyRangeArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bK⟩, .scalar ⟨.i64, false, bS⟩,
        .scalar ⟨.i64, false, bE⟩, .bool isL] := by
      dsimp only [keyRangeArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bK rfl hTr0,
          symVal_var_eval env 1 .i64 bS rfl hTr1,
          symVal_var_eval env 2 .i64 bE rfl hTr2,
          symVal_bool_var_eval env 3 isL rfl]
    have hVE : ValidEntryArgs Captured.body_4 (keyRangeArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if bK.toNat < bS.toNat then false
      else if isL = true then decide (bK.toNat ≤ bE.toNat)
      else decide (bK.toNat < bE.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeKeyRange := by
      dsimp only [treeKeyRange, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLtS => ?_, fun hLtS => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hNotLtS
        have p1 := of_decide_eq_false hNotLtS
        refine ⟨fun hNotLast => ?_, fun hLast => ?_⟩
        · rw [hEv3] at hNotLast
          have p2 : ¬ (isL = true) := by rw [hNotLast]; decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2, ite_prop_false p1, ite_prop_false p2]
        · rw [hEv3] at hLast
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [symBool_cmp_le_uint hEv0 hEv2 hM0 hM2, ite_prop_false p1, ite_prop_true hLast]
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hLtS
        have p1 := of_decide_eq_true hLtS
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeKeyRange) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesKeyInRange bK.toNat bS.toNat bE.toNat isL ok := by
      dsimp only [Spec.SatisfiesKeyInRange, ok]
      cases Decidable.em (bK.toNat < bS.toNat) with
      | inl hLtS =>
        rw [ite_prop_true hLtS]
        exact ⟨fun _ => ⟨fun h => (by cases h), fun h => absurd hLtS (Nat.not_lt_of_ge h.1)⟩,
               fun _ => ⟨fun h => (by cases h), fun h => absurd hLtS (Nat.not_lt_of_ge h.1)⟩⟩
      | inr hNotLtS =>
        rw [ite_prop_false hNotLtS]
        have hGeS := Nat.le_of_not_lt hNotLtS
        cases isL with
        | false =>
          rw [ite_prop_false (by decide)]
          exact ⟨fun _ => ⟨fun h => ⟨hGeS, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩,
                 fun h => (by cases h)⟩
        | true =>
          rw [ite_prop_true rfl]
          exact ⟨fun h => (by cases h),
                 fun _ => ⟨fun h => ⟨hGeS, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `next_placement_backoff_secs` (`body_5`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeBackoff : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_backoff_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.NextBackoffContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sCurr, .scalar sFloor, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesISF4Backoff
            sCurr.bits.toNat sFloor.bits.toNat sCap.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bCurr, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bFloor, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bCap, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bCurr⟩, .scalar ⟨.i64, false, bFloor⟩, .scalar ⟨.i64, false, bCap⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCurr.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bFloor.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bCap.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bCurr⟩
      | 1 => .scalar ⟨.i64, false, bFloor⟩
      | _ => .scalar ⟨.i64, false, bCap⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bCurr rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bFloor rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bCap rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bCurr⟩, .scalar ⟨.i64, false, bFloor⟩, .scalar ⟨.i64, false, bCap⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bCurr rfl hTr0,
          symVal_var_eval env 1 .i64 bFloor rfl hTr1,
          symVal_var_eval env 2 .i64 bCap rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_5 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if bCap.toNat < bFloor.toNat then bFloor.toNat
      else Spec.natMax bFloor.toNat (Spec.natMin (2 * bCurr.toNat) bCap.toNat)
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOfToNatF : BitVec.ofNat 128 bFloor.toNat = bFloor :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt bFloor.isLt)
    have hOfToNatC : BitVec.ofNat 128 bCap.toNat = bCap :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt bCap.isLt)
    have hTwoMul : ∀ n : Nat, 2 * n = n + n := fun n => by
      rw [Nat.succ_mul, Nat.one_mul]
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .scalar sOut) treeBackoff := by
      dsimp only [treeBackoff, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotCapLtF => ?_, fun hCapLtF => ?_⟩
      · rw [symBool_cmp_lt_uint hEv2 hEv1 hM2 hM1] at hNotCapLtF
        have p1 : ¬ (bCap.toNat < bFloor.toNat) := of_decide_eq_false hNotCapLtF
        have hFLeCap : bFloor.toNat ≤ bCap.toNat := Nat.le_of_not_lt p1
        refine ⟨fun hNotGeCap => ?_, fun hGeCap => ?_⟩
        · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hNotGeCap
          have hCurrLtCap : bCurr.toNat < bCap.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotGeCap)
          have hCurrLeCap : bCurr.toNat ≤ bCap.toNat := Nat.le_of_lt hCurrLtCap
          have hSubEv := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hCurrLeCap
          have hSubLtW : bCap.toNat - bCurr.toNat < intWidthModulus .i64 :=
            Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
          have hSubToNat : (BitVec.ofNat 128 (bCap.toNat - bCurr.toNat)).toNat =
              bCap.toNat - bCurr.toNat :=
            Nat.mod_eq_of_lt (Nat.lt_trans hSubLtW (by decide))
          have hSubBvLt : (BitVec.ofNat 128 (bCap.toNat - bCurr.toNat)).toNat <
              intWidthModulus .i64 := by rw [hSubToNat]; exact hSubLtW
          refine ⟨fun hNotGtRem => ?_, fun hGtRem => ?_⟩
          · rw [symBool_cmp_gt_uint hEv0 hSubEv hM0 hSubBvLt, hSubToNat] at hNotGtRem
            have hLeRem : bCurr.toNat ≤ bCap.toNat - bCurr.toNat :=
              Nat.le_of_not_lt (of_decide_eq_false hNotGtRem)
            have hDoubLeCap : bCurr.toNat + bCurr.toNat ≤ bCap.toNat := by
              have h1 := Nat.add_le_add_right hLeRem bCurr.toNat
              rw [Nat.sub_add_cancel hCurrLeCap] at h1
              exact h1
            have hDoubLtW : bCurr.toNat + bCurr.toNat < intWidthModulus .i64 :=
              Nat.lt_of_le_of_lt hDoubLeCap hM2
            have hAddEv := symScalar_add_uint hEv0 hEv0 hM0 hM0 hDoubLtW
            have hDoubToNat : (BitVec.ofNat 128 (bCurr.toNat + bCurr.toNat)).toNat =
                bCurr.toNat + bCurr.toNat :=
              Nat.mod_eq_of_lt (Nat.lt_trans hDoubLtW (by decide))
            have hDoubBvLt : (BitVec.ofNat 128 (bCurr.toNat + bCurr.toNat)).toNat <
                intWidthModulus .i64 := by rw [hDoubToNat]; exact hDoubLtW
            have hTwoLeCap : 2 * bCurr.toNat ≤ bCap.toNat := by
              rw [hTwoMul]; exact hDoubLeCap
            refine ⟨fun hNotLtF => ?_, fun hLtF => ?_⟩
            · rw [symBool_cmp_lt_uint hAddEv hEv1 hDoubBvLt hM1, hDoubToNat] at hNotLtF
              have hFLeDoub : bFloor.toNat ≤ 2 * bCurr.toNat := by
                rw [hTwoMul]; exact Nat.le_of_not_lt (of_decide_eq_false hNotLtF)
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
              rw [hAddEv, ite_prop_false p1, ite_prop_true hTwoLeCap, ite_prop_true hFLeDoub, hTwoMul]
            · rw [symBool_cmp_lt_uint hAddEv hEv1 hDoubBvLt hM1, hDoubToNat] at hLtF
              have hDoubLtF : 2 * bCurr.toNat < bFloor.toNat := by
                rw [hTwoMul]; exact of_decide_eq_true hLtF
              have hNotFLeDoub : ¬ (bFloor.toNat ≤ 2 * bCurr.toNat) := Nat.not_le_of_gt hDoubLtF
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
              rw [hEv1, ite_prop_false p1, ite_prop_true hTwoLeCap, ite_prop_false hNotFLeDoub,
                  hOfToNatF]
          · rw [symBool_cmp_gt_uint hEv0 hSubEv hM0 hSubBvLt, hSubToNat] at hGtRem
            have hGtR : bCap.toNat - bCurr.toNat < bCurr.toNat := of_decide_eq_true hGtRem
            have hNotTwoLeCap : ¬ (2 * bCurr.toNat ≤ bCap.toNat) := by
              rw [hTwoMul]
              intro hSumLe
              exact Nat.not_le_of_gt hGtR (Nat.le_sub_of_add_le hSumLe)
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
            rw [hEv2, ite_prop_false p1, ite_prop_false hNotTwoLeCap, ite_prop_true hFLeCap,
                hOfToNatC]
        · rw [symBool_cmp_ge_uint hEv0 hEv2 hM0 hM2] at hGeCap
          have hCapLeCurr : bCap.toNat ≤ bCurr.toNat := of_decide_eq_true hGeCap
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat, Spec.natMax, Spec.natMin]
          rw [hEv2, ite_prop_false p1]
          cases Decidable.em (2 * bCurr.toNat ≤ bCap.toNat) with
          | inl hTwoLe =>
            have hCapLeTwo : bCap.toNat ≤ 2 * bCurr.toNat := by
              rw [hTwoMul]; exact Nat.le_trans hCapLeCurr (Nat.le_add_left _ _)
            have hEqCap : 2 * bCurr.toNat = bCap.toNat := Nat.le_antisymm hTwoLe hCapLeTwo
            rw [ite_prop_true hTwoLe, hEqCap, ite_prop_true hFLeCap, hOfToNatC]
          | inr hNotTwoLe =>
            rw [ite_prop_false hNotTwoLe, ite_prop_true hFLeCap, hOfToNatC]
      · rw [symBool_cmp_lt_uint hEv2 hEv1 hM2 hM1] at hCapLtF
        have p1 : bCap.toNat < bFloor.toNat := of_decide_eq_true hCapLtF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, outNat]
        rw [hEv1, ite_prop_true p1, hOfToNatF]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeBackoff) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hMinLt64 : Spec.natMin (2 * bCurr.toNat) bCap.toNat < intWidthModulus .i64 := by
      dsimp only [Spec.natMin]
      cases Decidable.em (2 * bCurr.toNat ≤ bCap.toNat) with
      | inl h => rw [ite_prop_true h]; exact Nat.lt_of_le_of_lt h hM2
      | inr h => rw [ite_prop_false h]; exact hM2
    have hOutLt64 : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases Decidable.em (bCap.toNat < bFloor.toNat) with
      | inl h => rw [ite_prop_true h]; exact hM1
      | inr h =>
        rw [ite_prop_false h]
        dsimp only [Spec.natMax]
        cases Decidable.em (bFloor.toNat ≤ Spec.natMin (2 * bCurr.toNat) bCap.toNat) with
        | inl h2 => rw [ite_prop_true h2]; exact hMinLt64
        | inr h2 => rw [ite_prop_false h2]; exact hM1
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLt64 (by decide))
    have hOutMod : sOut.bits.toNat < intWidthModulus .i64 := by rw [hOutToNat]; exact hOutLt64
    have hWfOut : sOut.wf = true := beq_iff_eq.mpr (truncateBits_of_toNat_lt hOutMod)
    have hSat : Spec.SatisfiesISF4Backoff bCurr.toNat bFloor.toNat bCap.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesISF4Backoff]
      rw [hOutToNat]
      dsimp only [outNat]
      cases Decidable.em (bCap.toNat < bFloor.toNat) with
      | inl hCapLt =>
        rw [ite_prop_true hCapLt]
        exact ⟨Nat.le_refl _, fun hLe => absurd hCapLt (Nat.not_lt_of_ge hLe), fun _ => rfl⟩
      | inr hNotCapLt =>
        rw [ite_prop_false hNotCapLt]
        have hFLeCap := Nat.le_of_not_lt hNotCapLt
        have hFloorLe : bFloor.toNat ≤ Spec.natMax bFloor.toNat (Spec.natMin (2 * bCurr.toNat) bCap.toNat) := by
          dsimp only [Spec.natMax]
          cases Decidable.em (bFloor.toNat ≤ Spec.natMin (2 * bCurr.toNat) bCap.toNat) with
          | inl h => rw [ite_prop_true h]; exact h
          | inr h => rw [ite_prop_false h]; exact Nat.le_refl _
        have hLeCap : Spec.natMax bFloor.toNat (Spec.natMin (2 * bCurr.toNat) bCap.toNat) ≤ bCap.toNat := by
          dsimp only [Spec.natMax, Spec.natMin]
          cases Decidable.em (2 * bCurr.toNat ≤ bCap.toNat) with
          | inl h1 =>
            rw [ite_prop_true h1]
            cases Decidable.em (bFloor.toNat ≤ 2 * bCurr.toNat) with
            | inl h2 => rw [ite_prop_true h2]; exact h1
            | inr h2 => rw [ite_prop_false h2]; exact hFLeCap
          | inr h1 =>
            rw [ite_prop_false h1]
            cases Decidable.em (bFloor.toNat ≤ bCap.toNat) with
            | inl h2 => rw [ite_prop_true h2]; exact Nat.le_refl _
            | inr h2 => rw [ite_prop_false h2]; exact hFLeCap
        exact ⟨hFloorLe, fun _ => ⟨hLeCap, rfl⟩, fun hLt => False.elim (hNotCapLt hLt)⟩
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hWfOut, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

public theorem verify : Expected.claim := by
  have h0 := initial_shards_proof
  have h12 := tenant_and_ratio_proof
  have h3 := prefer_leader_proof
  have h4 := key_in_range_proof
  have h5 := next_backoff_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h12.2.2.1, h12.2.2.2, h3.2, h4.2, h5.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => h0.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => h12.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => h12.2.1 args hV⟩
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
