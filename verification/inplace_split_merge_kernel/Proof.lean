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

private theorem symScalar_lit_eval_sint (env : SymEnv) (w : IntWidth) (b : BitVec 128)
    (hLt : b.toNat < intWidthModulus w) :
    (SymScalar.lit ⟨w, true, b⟩).eval env = ⟨w, true, b⟩ := by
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

private theorem symBool_cmp_ne_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w) :
    (SymBool.cmp .ne l r).eval env = decide (b1.toNat ≠ b2.toNat) := by
  dsimp only [SymBool.eval]
  rw [hL, hR, evalBinOpComp_eq, (evalBinOp_cmp_eq w false b1 b2).2.1,
      decodeScalar_unsigned_of_lt h1, decodeScalar_unsigned_of_lt h2]
  dsimp only
  cases hCmp : decide (b1.toNat ≠ b2.toNat) with
  | true =>
    have hNe := of_decide_eq_true hCmp
    cases hBeq : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) with
    | false =>
      change (!(Int.ofNat b1.toNat == Int.ofNat b2.toNat)) = true
      rw [hBeq]; rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (int_beq_iff_eq.mp hBeq)))
  | false =>
    have hEq : b1.toNat = b2.toNat :=
      match Nat.decEq b1.toNat b2.toNat with
      | isTrue h => h
      | isFalse h => False.elim ((of_decide_eq_false hCmp) h)
    have hBeq : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) = true :=
      int_beq_iff_eq.mpr (congrArg Int.ofNat hEq)
    change (!(Int.ofNat b1.toNat == Int.ofNat b2.toNat)) = false
    rw [hBeq]; rfl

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

private theorem symScalar_shr_u64_const2 {env : SymEnv} {l r : SymScalar} {b : BitVec 128}
    (hL : l.eval env = ⟨.i64, false, b⟩)
    (hR : r.eval env = ⟨.i32, true, BitVec.ofNat 128 2⟩)
    (h1 : b.toNat < intWidthModulus .i64) :
    (SymScalar.shift .shr l r).eval env =
      ⟨.i64, false, BitVec.ofNat 128 (b.toNat / 4)⟩ := by
  have h2 : (BitVec.ofNat 128 2).toNat < intWidthHalfModulus .i32 := by decide
  dsimp only [SymScalar.eval]
  rw [hL, hR, evalBinOpComp_eq, evalBinOp_shr_unsigned_signed_rhs_eq .i64 .i32 h1 h2]
  have hMod : Nat.mod (BitVec.ofNat 128 2).toNat IntWidth.i64.bitWidth = 2 := rfl
  rw [hMod]
  have hShr : Nat.shiftRight b.toNat 2 = b.toNat / 4 := by
    change (b.toNat / 2) / 2 = b.toNat / 4
    rw [Nat.div_div_eq_div_mul]
  rw [hShr]

private theorem u32_prod_lt_u64 {a b : Nat}
    (ha : a < intWidthModulus .i32) (hb : b < intWidthModulus .i32) :
    a * b < intWidthModulus .i64 := by
  have h1 : a * b ≤ (intWidthModulus .i32 - 1) * (intWidthModulus .i32 - 1) :=
    Nat.mul_le_mul (Nat.le_sub_one_of_lt ha) (Nat.le_sub_one_of_lt hb)
  exact Nat.lt_of_le_of_lt h1 (by decide)

/-! ## 1. `should_split_3d` (`body_0`) -/

private noncomputable def sixU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false),
   .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false)]

private noncomputable def treeShouldSplit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 80
      (symProgEntry 0 Captured.body_0 sixU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem should_split_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.ShouldSplitContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sCnt, .scalar sMCnt, .scalar sBytes, .scalar sMBytes, .scalar sBps, .scalar sMBps] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ split : Bool,
          Spec.SatisfiesIL6Split3D
            sCnt.bits.toNat sMCnt.bits.toNat sBytes.bits.toNat sMBytes.bits.toNat
            sBps.bits.toNat sMBps.bits.toNat split ∧
          Behavior ep q (.returned ⟨.bool split, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool split, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
    let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
    have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM5 := toNat_lt_modulus_of_trunc hTr5
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | 4 => .scalar ⟨.i64, false, b4⟩
      | _ => .scalar ⟨.i64, false, b5⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 b5 rfl hTr5
    have hMap : sixU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
      dsimp only [sixU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4,
          symVal_var_eval env 5 .i64 b5 rfl hTr5]
    have hVE : ValidEntryArgs Captured.body_0 (sixU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let split : Bool :=
      if decide (b1.toNat ≤ b0.toNat) then true
      else if decide (b3.toNat ≤ b2.toNat) then true
      else if decide (0 < b5.toNat) then decide (b5.toNat ≤ b4.toNat)
      else false
    have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
    have hTrC0 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool split) treeShouldSplit := by
      dsimp only [treeShouldSplit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1] at hF1
        have hN1 : ¬ (decide (b1.toNat ≤ b0.toNat) = true) := by rw [hF1]; decide
        refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
        · rw [symBool_cmp_ge_uint hEv2 hEv3 hM2 hM3] at hF2
          have hN2 : ¬ (decide (b3.toNat ≤ b2.toNat) = true) := by rw [hF2]; decide
          refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
          · have hGt := symBool_cmp_gt_uint hEv5 (symScalar_lit_eval_uint env .i64 _ hL0) hM5 hL0
            rw [hTrC0, hGt, hBv0] at hF3
            have hN3 : ¬ (decide (0 < b5.toNat) = true) := by rw [hF3]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, split]
            rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]
          · have hGt := symBool_cmp_gt_uint hEv5 (symScalar_lit_eval_uint env .i64 _ hL0) hM5 hL0
            rw [hTrC0, hGt, hBv0] at hT3
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, split]
            rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_true hT3,
                symBool_cmp_ge_uint hEv4 hEv5 hM4 hM5]
        · rw [symBool_cmp_ge_uint hEv2 hEv3 hM2 hM3] at hT2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, split]
          rw [ite_prop_false hN1, ite_prop_true hT2]
      · rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1] at hT1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, split]
        rw [ite_prop_true hT1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeShouldSplit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL6Split3D
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat b5.toNat split := by
      dsimp only [Spec.SatisfiesIL6Split3D, split]
      cases h1 : decide (b1.toNat ≤ b0.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        exact ⟨fun _ => Or.inl (of_decide_eq_true h1), fun _ => rfl⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hn1 := of_decide_eq_false h1
        cases h2 : decide (b3.toNat ≤ b2.toNat) with
        | true =>
          rw [ite_prop_true rfl]
          exact ⟨fun _ => Or.inr (Or.inl (of_decide_eq_true h2)), fun _ => rfl⟩
        | false =>
          rw [ite_prop_false (by decide)]
          have hn2 := of_decide_eq_false h2
          cases h3 : decide (0 < b5.toNat) with
          | true =>
            rw [ite_prop_true rfl]
            have hp3 := of_decide_eq_true h3
            refine ⟨fun h4 => Or.inr (Or.inr ⟨hp3, of_decide_eq_true h4⟩), fun h => ?_⟩
            cases h with
            | inl hc => exact False.elim (hn1 hc)
            | inr hr =>
              cases hr with
              | inl hb => exact False.elim (hn2 hb)
              | inr hbp => exact decide_eq_true hbp.2
          | false =>
            rw [ite_prop_false (by decide)]
            have hn3 := of_decide_eq_false h3
            refine ⟨fun h => (by cases h), fun h => ?_⟩
            cases h with
            | inl hc => exact False.elim (hn1 hc)
            | inr hr =>
              cases hr with
              | inl hb => exact False.elim (hn2 hb)
              | inr hbp => exact False.elim (hn3 hbp.1)
    exact ⟨hRes.1, hRes.2.2.1, split, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  let ⟨b5, hv5, _⟩ := checkVal_int_iff.mp hc5
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
      .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `can_replay_unpruned_delta_log` (`body_1`) -/

private noncomputable def oneU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false)]

private noncomputable def treeCanReplay : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_replay_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.CanReplayContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sGc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesISF6Unpruned sGc.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_1 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat ≤ 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeCanReplay := by
      dsimp only [treeCanReplay, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hTrC1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      rw [hTrC1, symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1]
      rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeCanReplay) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesISF6Unpruned b0.toNat ok :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `is_cross_shard_exdev` (`body_2`) -/

private noncomputable def fourU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeCrossShard : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 fourU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem cross_shard_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.CrossShardExdevContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sSHi, .scalar sSLo, .scalar sDHi, .scalar sDLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exdev : Bool,
          Spec.SatisfiesIL8Exdev
            sSHi.bits.toNat sSLo.bits.toNat sDHi.bits.toNat sDLo.bits.toNat exdev ∧
          Behavior ep q (.returned ⟨.bool exdev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exdev, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_2 (fourU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let exdev : Bool :=
      if decide (b0.toNat ≠ b2.toNat) then true else decide (b1.toNat ≠ b3.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool exdev) treeCrossShard := by
      dsimp only [treeCrossShard, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
      · rw [symBool_cmp_ne_uint hEv0 hEv2 hM0 hM2] at hF1
        have hN1 : ¬ (decide (b0.toNat ≠ b2.toNat) = true) := by rw [hF1]; decide
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, exdev]
        rw [ite_prop_false hN1, symBool_cmp_ne_uint hEv1 hEv3 hM1 hM3]
      · rw [symBool_cmp_ne_uint hEv0 hEv2 hM0 hM2] at hT1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, exdev]
        rw [ite_prop_true hT1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCrossShard) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL8Exdev b0.toNat b1.toNat b2.toNat b3.toNat exdev := by
      dsimp only [Spec.SatisfiesIL8Exdev, exdev]
      cases h1 : decide (b0.toNat ≠ b2.toNat) with
      | true =>
        rw [ite_prop_true rfl]
        have hne1 := of_decide_eq_true h1
        exact ⟨⟨fun h => (by cases h), fun h => False.elim (hne1 h.1)⟩,
               ⟨fun _ => Or.inl hne1, fun _ => rfl⟩⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have heq1 : b0.toNat = b2.toNat :=
          match Nat.decEq b0.toNat b2.toNat with
          | isTrue h => h
          | isFalse h => False.elim ((of_decide_eq_false h1) h)
        cases h2 : decide (b1.toNat ≠ b3.toNat) with
        | true =>
          have hne2 := of_decide_eq_true h2
          exact ⟨⟨fun h => (by cases h), fun h => False.elim (hne2 h.2)⟩,
                 ⟨fun _ => Or.inr hne2, fun _ => rfl⟩⟩
        | false =>
          have heq2 : b1.toNat = b3.toNat :=
            match Nat.decEq b1.toNat b3.toNat with
            | isTrue h => h
            | isFalse h => False.elim ((of_decide_eq_false h2) h)
          refine ⟨⟨fun _ => ⟨heq1, heq2⟩, fun _ => rfl⟩, ⟨fun h => (by cases h), fun h => ?_⟩⟩
          cases h with
          | inl hn1 => exact False.elim (hn1 heq1)
          | inr hn2 => exact False.elim (hn2 heq2)
    exact ⟨hRes.1, hRes.2.2.1, exdev, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `combined_under_quarter_ceiling` (`body_3`) -/

private theorem quarter_ceiling_iff (a b ceil : Nat) :
    (ceil ≠ 0 ∧ a ≤ (ceil - 1) / 4 ∧ b ≤ (ceil - 1) / 4 - a) ↔ 4 * (a + b) < ceil := by
  constructor
  · intro ⟨hNe0, ha, hb⟩
    have hPos : 1 ≤ ceil := Nat.pos_of_ne_zero hNe0
    have hSum : a + b ≤ (ceil - 1) / 4 := by
      have h1 : a + b ≤ a + ((ceil - 1) / 4 - a) := Nat.add_le_add_left hb a
      rw [Nat.add_sub_of_le ha] at h1
      exact h1
    have hMul : (a + b) * 4 ≤ ((ceil - 1) / 4) * 4 := Nat.mul_le_mul_right 4 hSum
    have hDivLe : ((ceil - 1) / 4) * 4 ≤ ceil - 1 := Nat.div_mul_le_self (ceil - 1) 4
    have hLeSub : 4 * (a + b) ≤ ceil - 1 := by
      rw [Nat.mul_comm 4 (a + b)]
      exact Nat.le_trans hMul hDivLe
    have hSubLt : ceil - 1 < ceil := by
      have hAdd : (ceil - 1) + 1 = ceil := Nat.sub_add_cancel hPos
      rw [← hAdd]
      exact Nat.lt_succ_self (ceil - 1)
    exact Nat.lt_of_le_of_lt hLeSub hSubLt
  · intro hLt
    have hNe0 : ceil ≠ 0 := by
      intro h0
      rw [h0] at hLt
      exact Nat.not_lt_zero _ hLt
    have hLeSub : 4 * (a + b) ≤ ceil - 1 := Nat.le_sub_one_of_lt hLt
    have hSumLe : a + b ≤ (ceil - 1) / 4 := by
      have hDiv : (4 * (a + b)) / 4 ≤ (ceil - 1) / 4 := Nat.div_le_div_right hLeSub
      rw [Nat.mul_comm 4 (a + b), Nat.mul_div_cancel (a + b) (by decide : 0 < 4)] at hDiv
      exact hDiv
    have ha : a ≤ (ceil - 1) / 4 := Nat.le_trans (Nat.le_add_right a b) hSumLe
    have hb : b ≤ (ceil - 1) / 4 - a := by
      have hSub := Nat.sub_le_sub_right hSumLe a
      rw [Nat.add_sub_cancel_left] at hSub
      exact hSub
    exact ⟨hNe0, ha, hb⟩

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeUnderQuarter : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 80
      (symProgEntry 3 Captured.body_3 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem under_quarter_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.UnderQuarterContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sA, .scalar sB, .scalar sCeil] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL13Quarter sA.bits.toNat sB.bits.toNat sCeil.bits.toNat ok ∧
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
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | _ => .scalar ⟨.i64, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_3 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let qMax : Nat := (b2.toNat - 1) / 4
    let ok : Bool :=
      if decide (b2.toNat = 0) then false
      else if decide (qMax < b0.toNat) then false
      else decide (b1.toNat ≤ qMax - b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeUnderQuarter := by
      dsimp only [treeUnderQuarter, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hL2i32 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i32 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTrC0 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTrC1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTrC2 : truncateBitsComp .i32 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      refine ⟨fun hFC0 => ?_, fun hTC0 => ?_⟩
      · have hEq := symBool_cmp_eq_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
        rw [hTrC0, hEq, hBv0] at hFC0
        have hN0 : ¬ (decide (b2.toNat = 0) = true) := by rw [hFC0]; decide
        have hNe0 : b2.toNat ≠ 0 := of_decide_eq_false hFC0
        have hGe1 : (BitVec.ofNat 128 1).toNat ≤ b2.toNat := by
          rw [hBv1]; exact Nat.pos_of_ne_zero hNe0
        have hSub1 := symScalar_sub_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL1) hM2 hL1 hGe1
        rw [hBv1] at hSub1
        have hSub1Lt : b2.toNat - 1 < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        have hSub1ToNat : (BitVec.ofNat 128 (b2.toNat - 1)).toNat = b2.toNat - 1 :=
          Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSub1Lt (by decide))
        have hSub1M : (BitVec.ofNat 128 (b2.toNat - 1)).toNat < intWidthModulus .i64 := by
          rw [hSub1ToNat]; exact hSub1Lt
        have hShr := symScalar_shr_u64_const2 hSub1
          (symScalar_lit_eval_sint env .i32 _ hL2i32) hSub1M
        have hQLt : qMax < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.div_le_self _ _) hSub1Lt
        have hQToNat : (BitVec.ofNat 128 qMax).toNat = qMax :=
          Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hQLt (by decide))
        have hQM : (BitVec.ofNat 128 qMax).toNat < intWidthModulus .i64 := by
          rw [hQToNat]; exact hQLt
        refine ⟨fun hFCGt => ?_, fun hTCGt => ?_⟩
        · rw [hTrC1, hTrC2] at hFCGt
          rw [hSub1ToNat] at hShr
          have hCmp := symBool_cmp_gt_uint hEv0 hShr hM0 hQM
          rw [hQToNat] at hCmp
          rw [hCmp] at hFCGt
          have hNGt : ¬ (decide (qMax < b0.toNat) = true) := by rw [hFCGt]; decide
          have hALeQ : b0.toNat ≤ (BitVec.ofNat 128 qMax).toNat := by
            rw [hQToNat]
            exact Nat.le_of_not_lt (of_decide_eq_false hFCGt)
          have hSubA := symScalar_sub_uint hShr hEv0 hQM hM0 hALeQ
          have hDiffLt : qMax - b0.toNat < intWidthModulus .i64 :=
            Nat.lt_of_le_of_lt (Nat.sub_le _ _) hQLt
          have hDiffToNat : (BitVec.ofNat 128 (qMax - b0.toNat)).toNat = qMax - b0.toNat :=
            Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hDiffLt (by decide))
          have hDiffM : (BitVec.ofNat 128 (qMax - b0.toNat)).toNat < intWidthModulus .i64 := by
            rw [hDiffToNat]; exact hDiffLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [ite_prop_false hN0, ite_prop_false hNGt, hTrC1, hTrC2]
          rw [hQToNat] at hSubA
          have hCmpLe := symBool_cmp_le_uint hEv1 hSubA hM1 hDiffM
          rw [hDiffToNat] at hCmpLe
          rw [hCmpLe]
        · rw [hTrC1, hTrC2] at hTCGt
          rw [hSub1ToNat] at hShr
          have hCmp := symBool_cmp_gt_uint hEv0 hShr hM0 hQM
          rw [hQToNat] at hCmp
          rw [hCmp] at hTCGt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_false hN0, ite_prop_true hTCGt]
      · have hEq := symBool_cmp_eq_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL0) hM2 hL0
        rw [hTrC0, hEq, hBv0] at hTC0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hTC0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeUnderQuarter) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL13Quarter b0.toNat b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesIL13Quarter, ok, qMax]
      rw [← quarter_ceiling_iff]
      cases h0 : decide (b2.toNat = 0) with
      | true =>
        rw [ite_prop_true rfl]
        have heq0 := of_decide_eq_true h0
        exact ⟨fun h => (by cases h), fun h => False.elim (h.1 heq0)⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hne0 := of_decide_eq_false h0
        cases h1 : decide ((b2.toNat - 1) / 4 < b0.toNat) with
        | true =>
          rw [ite_prop_true rfl]
          have hgt := of_decide_eq_true h1
          exact ⟨fun h => (by cases h), fun h => False.elim (Nat.not_le_of_gt hgt h.2.1)⟩
        | false =>
          rw [ite_prop_false (by decide)]
          have hle := Nat.le_of_not_lt (of_decide_eq_false h1)
          exact ⟨fun h2 => ⟨hne0, hle, of_decide_eq_true h2⟩,
                 fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `can_merge_post_ratio_milli` (`body_4`) -/

private noncomputable def threeU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false), .scalar (.var 2 .i32 false)]

private noncomputable def treePostRatio : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 80
      (symProgEntry 4 Captured.body_4 threeU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem post_ratio_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.MergePostRatioContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sShards, .scalar sNodes, .scalar sMilli] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL11PostMergeRatio
            sShards.bits.toNat sNodes.bits.toNat sMilli.bits.toNat ok ∧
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
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM1_64 : b1.toNat < intWidthModulus .i64 := Nat.lt_trans hM1 (by decide)
    have hM2_64 : b2.toNat < intWidthModulus .i64 := Nat.lt_trans hM2 (by decide)
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | 1 => .scalar ⟨.i32, false, b1⟩
      | _ => .scalar ⟨.i32, false, b2⟩
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hMap : threeU32Args.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
      dsimp only [threeU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i32 b2 rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_4 (threeU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b1.toNat = 0) then false
      else decide (b1.toNat * b2.toNat ≤ (b0.toNat - 1) * 1000)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treePostRatio := by
      dsimp only [treePostRatio, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0_32 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
      have hL1_32 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i32 := by decide
      have hL1000 : (BitVec.ofNat 128 1000).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv1000 : (BitVec.ofNat 128 1000).toNat = 1000 := rfl
      have hTrC0 : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTrC1 : truncateBitsComp .i32 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTrC1000 : truncateBitsComp .i64 (BitVec.ofNat 128 1000) = BitVec.ofNat 128 1000 := rfl
      have hC1_64 := symScalar_cast_u32_to_u64 hEv1 hM1
      have hC2_64 := symScalar_cast_u32_to_u64 hEv2 hM2
      have hProdRNat := u32_prod_lt_u64 hM1 hM2
      have hMulR := symScalar_mul_uint hC1_64 hC2_64 hM1_64 hM2_64 hProdRNat
      have hMulRToNat : (BitVec.ofNat 128 (b1.toNat * b2.toNat)).toNat = b1.toNat * b2.toNat :=
        Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hProdRNat (by decide))
      have hMulRM : (BitVec.ofNat 128 (b1.toNat * b2.toNat)).toNat < intWidthModulus .i64 := by
        rw [hMulRToNat]; exact hProdRNat
      refine ⟨fun hFCN0 => ?_, fun hTCN0 => ?_⟩
      · have hEq := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i32 _ hL0_32) hM1 hL0_32
        rw [hTrC0, hEq, hBv0] at hFCN0
        have hNN0 : ¬ (decide (b1.toNat = 0) = true) := by rw [hFCN0]; decide
        refine ⟨fun hFCSGt => ?_, fun hTCSGt => ?_⟩
        · have hGt := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL0_32) hM0 hL0_32
          rw [hTrC0, hGt, hBv0] at hFCSGt
          have hS0 : b0.toNat = 0 := Nat.eq_zero_of_not_pos (of_decide_eq_false hFCSGt)
          have hSub0 : (b0.toNat - 1) * 1000 = 0 := by rw [hS0]
          have hL0_64 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [ite_prop_false hNN0, hSub0]
          apply congrArg Val.bool
          refine (symBool_cmp_ge_uint (b1 := BitVec.ofNat 128 0) ?_ hMulR hL0_64 hMulRM).trans ?_
          · rfl
          · rw [hMulRToNat, hBv0]
        · have hGt := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL0_32) hM0 hL0_32
          rw [hTrC0, hGt, hBv0] at hTCSGt
          have hSGt : (BitVec.ofNat 128 1).toNat ≤ b0.toNat := by
            rw [hBv1]; exact of_decide_eq_true hTCSGt
          have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL1_32) hM0 hL1_32 hSGt
          rw [hBv1] at hSub
          have hSubLt32 : b0.toNat - 1 < intWidthModulus .i32 :=
            Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
          have hSubToNat : (BitVec.ofNat 128 (b0.toNat - 1)).toNat = b0.toNat - 1 :=
            Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hSubLt32 (by decide))
          have hSubM32 : (BitVec.ofNat 128 (b0.toNat - 1)).toNat < intWidthModulus .i32 := by
            rw [hSubToNat]; exact hSubLt32
          have hSubM64 : (BitVec.ofNat 128 (b0.toNat - 1)).toNat < intWidthModulus .i64 :=
            Nat.lt_trans hSubM32 (by decide)
          have hCastSub := symScalar_cast_u32_to_u64 hSub hSubM32
          have hProdLNat : (b0.toNat - 1) * 1000 < intWidthModulus .i64 :=
            u32_prod_lt_u64 hSubLt32 (by decide : 1000 < intWidthModulus .i32)
          have hProdLM : (BitVec.ofNat 128 (b0.toNat - 1)).toNat * (BitVec.ofNat 128 1000).toNat <
              intWidthModulus .i64 := by
            rw [hSubToNat, hBv1000]; exact hProdLNat
          have hMulL := symScalar_mul_uint hCastSub
            (symScalar_lit_eval_uint env .i64 _ hL1000) hSubM64 hL1000 hProdLM
          rw [hSubToNat, hBv1000] at hMulL
          have hMulLToNat : (BitVec.ofNat 128 ((b0.toNat - 1) * 1000)).toNat =
              (b0.toNat - 1) * 1000 :=
            Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hProdLNat (by decide))
          have hMulLM : (BitVec.ofNat 128 ((b0.toNat - 1) * 1000)).toNat < intWidthModulus .i64 := by
            rw [hMulLToNat]; exact hProdLNat
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [ite_prop_false hNN0, hTrC1, hTrC1000]
          have hCmp := symBool_cmp_ge_uint hMulL hMulR hMulLM hMulRM
          rw [hMulLToNat, hMulRToNat] at hCmp
          rw [hCmp]
      · have hEq := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i32 _ hL0_32) hM1 hL0_32
        rw [hTrC0, hEq, hBv0] at hTCN0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [ite_prop_true hTCN0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treePostRatio) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL11PostMergeRatio b0.toNat b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesIL11PostMergeRatio, ok]
      cases h0 : decide (b1.toNat = 0) with
      | true =>
        rw [ite_prop_true rfl]
        have heq0 := of_decide_eq_true h0
        exact ⟨fun h => (by cases h), fun h => False.elim (Nat.ne_of_gt h.1 heq0)⟩
      | false =>
        rw [ite_prop_false (by decide)]
        have hpos := Nat.pos_of_ne_zero (of_decide_eq_false h0)
        exact ⟨fun h => ⟨hpos, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `can_merge_adjacent_shards` (`body_5`) -/

private noncomputable def sixBoolArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2),
   .bool (.var 3), .bool (.var 4), .bool (.var 5)]

private noncomputable def treeCanMergeAdj : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 sixBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_merge_adj_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.CanMergeAdjacentContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.bool adj, .bool notBusy, .bool cOk, .bool bOk, .bool bpsOk, .bool rOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL13CanMerge adj notBusy cOk bOk bpsOk rOk ok ∧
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
    have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
    let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
    let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
    let ⟨b5, hv5⟩ := checkVal_bool_iff.mp hc5
    have hArgsEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool b0
      | 1 => .bool b1
      | 2 => .bool b2
      | 3 => .bool b3
      | 4 => .bool b4
      | _ => .bool b5
    have hMap : sixBoolArgs.map (SymVal.eval env) =
        [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
      dsimp only [sixBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 b0 rfl,
          symVal_bool_var_eval env 1 b1 rfl,
          symVal_bool_var_eval env 2 b2 rfl,
          symVal_bool_var_eval env 3 b3 rfl,
          symVal_bool_var_eval env 4 b4 rfl,
          symVal_bool_var_eval env 5 b5 rfl]
    have hVE : ValidEntryArgs Captured.body_5 (sixBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := b0 && b1 && b2 && b3 && b4 && b5
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treeCanMergeAdj := by
      dsimp only [treeCanMergeAdj, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have e0 := symBool_var_eval env 0 b0 rfl
      have e1 := symBool_var_eval env 1 b1 rfl
      have e2 := symBool_var_eval env 2 b2 rfl
      have e3 := symBool_var_eval env 3 b3 rfl
      have e4 := symBool_var_eval env 4 b4 rfl
      have e5 := symVal_bool_var_eval env 5 b5 rfl
      refine ⟨fun h0 => ⟨rfl, by rw [e0] at h0; dsimp only [SymVal.eval, SymBool.eval, ok]; rw [h0]; rfl⟩, fun h0 => ?_⟩
      rw [e0] at h0
      refine ⟨fun h1 => ⟨rfl, by rw [e1] at h1; dsimp only [SymVal.eval, SymBool.eval, ok]; rw [h0, h1]; rfl⟩, fun h1 => ?_⟩
      rw [e1] at h1
      refine ⟨fun h2 => ⟨rfl, by rw [e2] at h2; dsimp only [SymVal.eval, SymBool.eval, ok]; rw [h0, h1, h2]; rfl⟩, fun h2 => ?_⟩
      rw [e2] at h2
      refine ⟨fun h3 => ⟨rfl, by rw [e3] at h3; dsimp only [SymVal.eval, SymBool.eval, ok]; rw [h0, h1, h2, h3]; rfl⟩, fun h3 => ?_⟩
      rw [e3] at h3
      refine ⟨fun h4 => ⟨rfl, by rw [e4] at h4; dsimp only [SymVal.eval, SymBool.eval, ok]; rw [h0, h1, h2, h3, h4]; rfl⟩, fun h4 => ?_⟩
      rw [e4] at h4
      exact ⟨rfl, by rw [e5]; dsimp only [ok]; rw [h0, h1, h2, h3, h4]; rfl⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCanMergeAdj) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL13CanMerge b0 b1 b2 b3 b4 b5 ok := by
      dsimp only [Spec.SatisfiesIL13CanMerge, ok]
      cases b0 <;> cases b1 <;> cases b2 <;> cases b3 <;> cases b4 <;> cases b5 <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  let ⟨b5, hv5⟩ := checkVal_bool_iff.mp hc5
  have hEq : args = [.bool b0, .bool b1, .bool b2, .bool b3, .bool b4, .bool b5] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `merge_tiebreak_order_code` (`body_6`) -/

private theorem ite_code_le2 (p q : Bool) {r : Nat} (hr : r ≤ 2) :
    (if p = true then 0 else if q = true then 2 else r) ≤ 2 := by
  cases p with
  | true => rw [ite_prop_true rfl]; decide
  | false =>
    rw [ite_prop_false (by decide)]
    cases q with
    | true => rw [ite_prop_true rfl]; decide
    | false => rw [ite_prop_false (by decide)]; exact hr

private theorem lexStep_spec {a b rest : Nat} {tLtAB tEq tLtBA : Prop}
    (h0 : rest = 0 ↔ tLtAB)
    (h1 : rest = 1 ↔ tEq)
    (h2 : rest = 2 ↔ tLtBA) :
    let c := if decide (a < b) then 0 else if decide (b < a) then 2 else rest
    (c = 0 ↔ (a < b ∨ (a = b ∧ tLtAB))) ∧
    (c = 1 ↔ (a = b ∧ tEq)) ∧
    (c = 2 ↔ (b < a ∨ (b = a ∧ tLtBA))) := by
  dsimp only
  cases hLt : decide (a < b) with
  | true =>
    rw [ite_prop_true rfl]
    have hab : a < b := of_decide_eq_true hLt
    have hna : ¬ (a = b) := Nat.ne_of_lt hab
    have hnb : ¬ (b < a) := Nat.not_lt_of_le (Nat.le_of_lt hab)
    refine ⟨⟨fun _ => Or.inl hab, fun _ => rfl⟩,
            ⟨fun h => (by cases h), fun h => False.elim (hna h.1)⟩,
            ⟨fun h => (by cases h), fun h => ?_⟩⟩
    cases h with
    | inl hba => exact False.elim (hnb hba)
    | inr heq => exact False.elim (hna heq.1.symm)
  | false =>
    rw [ite_prop_false (by decide)]
    have hnab : ¬ (a < b) := of_decide_eq_false hLt
    cases hGt : decide (b < a) with
    | true =>
      rw [ite_prop_true rfl]
      have hba : b < a := of_decide_eq_true hGt
      have hna : ¬ (a = b) := fun h => Nat.ne_of_lt hba h.symm
      refine ⟨⟨fun h => (by cases h), fun h => ?_⟩,
              ⟨fun h => (by cases h), fun h => False.elim (hna h.1)⟩,
              ⟨fun _ => Or.inl hba, fun _ => rfl⟩⟩
      cases h with
      | inl hab => exact False.elim (hnab hab)
      | inr heq => exact False.elim (hna heq.1)
    | false =>
      rw [ite_prop_false (by decide)]
      have hnba : ¬ (b < a) := of_decide_eq_false hGt
      have heq : a = b := Nat.le_antisymm (Nat.le_of_not_lt hnba) (Nat.le_of_not_lt hnab)
      refine ⟨⟨fun hr0 => Or.inr ⟨heq, h0.mp hr0⟩, fun h => ?_⟩,
              ⟨fun hr1 => ⟨heq, h1.mp hr1⟩, fun h => h1.mpr h.2⟩,
              ⟨fun hr2 => Or.inr ⟨heq.symm, h2.mp hr2⟩, fun h => ?_⟩⟩
      · cases h with
        | inl hab => exact False.elim (hnab hab)
        | inr hr => exact h0.mpr hr.2
      · cases h with
        | inl hba => exact False.elim (hnba hba)
        | inr hr => exact h2.mpr hr.2

private theorem lexBase_spec (a b : Nat) :
    let c := if decide (a < b) then 0 else if decide (b < a) then 2 else 1
    (c = 0 ↔ a < b) ∧ (c = 1 ↔ a = b) ∧ (c = 2 ↔ b < a) := by
  have h := lexStep_spec (a := a) (b := b) (rest := 1)
    (tLtAB := False) (tEq := True) (tLtBA := False)
    ⟨fun h => (by cases h), fun h => False.elim h⟩
    ⟨fun _ => trivial, fun _ => rfl⟩
    ⟨fun h => (by cases h), fun h => False.elim h⟩
  dsimp only at h ⊢
  refine ⟨⟨fun hc => ?_, fun hlt => h.1.mpr (Or.inl hlt)⟩,
          ⟨fun hc => (h.2.1.mp hc).1, fun heq => h.2.1.mpr ⟨heq, trivial⟩⟩,
          ⟨fun hc => ?_, fun hgt => h.2.2.mpr (Or.inl hgt)⟩⟩
  · cases h.1.mp hc with
    | inl hlt => exact hlt
    | inr hr => exact False.elim hr.2
  · cases h.2.2.mp hc with
    | inl hgt => exact hgt
    | inr hr => exact False.elim hr.2

private noncomputable def tenTiebreakArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false),
   .scalar (.var 5 .i64 false), .scalar (.var 6 .i32 false),
   .scalar (.var 7 .i64 false), .scalar (.var 8 .i64 false), .scalar (.var 9 .i64 false)]

private noncomputable def treeTiebreak : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 120
      (symProgEntry 6 Captured.body_6 tenTiebreakArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem tiebreak_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.TiebreakOrderContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sPA, .scalar sLA, .scalar sNA, .scalar sHiA, .scalar sLoA,
         .scalar sPB, .scalar sLB, .scalar sNB, .scalar sHiB, .scalar sLoB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          Spec.SatisfiesIL14Tiebreak
            sPA.bits.toNat sLA.bits.toNat sNA.bits.toNat sHiA.bits.toNat sLoA.bits.toNat
            sPB.bits.toNat sLB.bits.toNat sNB.bits.toNat sHiB.bits.toNat sLoB.bits.toNat
            sCode.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)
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
    let ⟨v8, r8, hr8, hc8, hm8⟩ := checkArgsMatch_cons_iff.mp hm7
    let ⟨v9, r9, hr9, hc9, hm9⟩ := checkArgsMatch_cons_iff.mp hm8
    have hr10 : r9 = [] := checkArgsMatch_nil_iff.mp hm9
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    let ⟨b6, hv6, hTr6⟩ := checkVal_int_iff.mp hc6
    let ⟨b7, hv7, hTr7⟩ := checkVal_int_iff.mp hc7
    let ⟨b8, hv8, hTr8⟩ := checkVal_int_iff.mp hc8
    let ⟨b9, hv9, hTr9⟩ := checkVal_int_iff.mp hc9
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩,
        .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i32, false, b6⟩,
        .scalar ⟨.i64, false, b7⟩, .scalar ⟨.i64, false, b8⟩, .scalar ⟨.i64, false, b9⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8, hr9, hr10,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7, hv8, hv9]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM5 := toNat_lt_modulus_of_trunc hTr5
    have hM6 := toNat_lt_modulus_of_trunc hTr6
    have hM7 := toNat_lt_modulus_of_trunc hTr7
    have hM8 := toNat_lt_modulus_of_trunc hTr8
    have hM9 := toNat_lt_modulus_of_trunc hTr9
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i32, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | 4 => .scalar ⟨.i64, false, b4⟩
      | 5 => .scalar ⟨.i64, false, b5⟩
      | 6 => .scalar ⟨.i32, false, b6⟩
      | 7 => .scalar ⟨.i64, false, b7⟩
      | 8 => .scalar ⟨.i64, false, b8⟩
      | _ => .scalar ⟨.i64, false, b9⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 b5 rfl hTr5
    have hEv6 := symScalar_var_eval env 6 .i32 b6 rfl hTr6
    have hEv7 := symScalar_var_eval env 7 .i64 b7 rfl hTr7
    have hEv8 := symScalar_var_eval env 8 .i64 b8 rfl hTr8
    have hEv9 := symScalar_var_eval env 9 .i64 b9 rfl hTr9
    have hMap : tenTiebreakArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
        .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩,
        .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i32, false, b6⟩,
        .scalar ⟨.i64, false, b7⟩, .scalar ⟨.i64, false, b8⟩, .scalar ⟨.i64, false, b9⟩] := by
      dsimp only [tenTiebreakArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i32 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4,
          symVal_var_eval env 5 .i64 b5 rfl hTr5,
          symVal_var_eval env 6 .i32 b6 rfl hTr6,
          symVal_var_eval env 7 .i64 b7 rfl hTr7,
          symVal_var_eval env 8 .i64 b8 rfl hTr8,
          symVal_var_eval env 9 .i64 b9 rfl hTr9]
    have hVE : ValidEntryArgs Captured.body_6 (tenTiebreakArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let c4 : Nat := if decide (b4.toNat < b9.toNat) then 0 else if decide (b9.toNat < b4.toNat) then 2 else 1
    let c3 : Nat := if decide (b3.toNat < b8.toNat) then 0 else if decide (b8.toNat < b3.toNat) then 2 else c4
    let c2 : Nat := if decide (b2.toNat < b7.toNat) then 0 else if decide (b7.toNat < b2.toNat) then 2 else c3
    let c1 : Nat := if decide (b1.toNat < b6.toNat) then 0 else if decide (b6.toNat < b1.toNat) then 2 else c2
    let code : Nat := if decide (b0.toNat < b5.toNat) then 0 else if decide (b5.toNat < b0.toNat) then 2 else c1
    let sCode : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 code⟩
    have hCodeLe2 : code ≤ 2 :=
      ite_code_le2 _ _ (ite_code_le2 _ _ (ite_code_le2 _ _ (ite_code_le2 _ _
        (ite_code_le2 _ _ (by decide : 1 ≤ 2)))))
    have hCodeLtM : code < intWidthModulus .i8 := Nat.lt_of_le_of_lt hCodeLe2 (by decide)
    have hCodeToNat : sCode.bits.toNat = code :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hCodeLtM (by decide))
    have hCodeWf : sCode.wf = true := by
      dsimp only [ScalarVal.wf, sCode]
      have hBitsLt : (BitVec.ofNat 128 code).toNat < intWidthModulus .i8 := by
        rw [hCodeToNat]; exact hCodeLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBitsLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .scalar sCode) treeTiebreak := by
      dsimp only [treeTiebreak, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF0L => ?_, fun hT0L => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv5 hM0 hM5] at hF0L
        have hn0l : ¬ (decide (b0.toNat < b5.toNat) = true) := by rw [hF0L]; decide
        refine ⟨fun hF0G => ?_, fun hT0G => ?_⟩
        · rw [symBool_cmp_gt_uint hEv0 hEv5 hM0 hM5] at hF0G
          have hn0g : ¬ (decide (b5.toNat < b0.toNat) = true) := by rw [hF0G]; decide
          refine ⟨fun hF1L => ?_, fun hT1L => ?_⟩
          · rw [symBool_cmp_lt_uint hEv1 hEv6 hM1 hM6] at hF1L
            have hn1l : ¬ (decide (b1.toNat < b6.toNat) = true) := by rw [hF1L]; decide
            refine ⟨fun hF1G => ?_, fun hT1G => ?_⟩
            · rw [symBool_cmp_gt_uint hEv1 hEv6 hM1 hM6] at hF1G
              have hn1g : ¬ (decide (b6.toNat < b1.toNat) = true) := by rw [hF1G]; decide
              refine ⟨fun hF2L => ?_, fun hT2L => ?_⟩
              · rw [symBool_cmp_lt_uint hEv2 hEv7 hM2 hM7] at hF2L
                have hn2l : ¬ (decide (b2.toNat < b7.toNat) = true) := by rw [hF2L]; decide
                refine ⟨fun hF2G => ?_, fun hT2G => ?_⟩
                · rw [symBool_cmp_gt_uint hEv2 hEv7 hM2 hM7] at hF2G
                  have hn2g : ¬ (decide (b7.toNat < b2.toNat) = true) := by rw [hF2G]; decide
                  refine ⟨fun hF3L => ?_, fun hT3L => ?_⟩
                  · rw [symBool_cmp_lt_uint hEv3 hEv8 hM3 hM8] at hF3L
                    have hn3l : ¬ (decide (b3.toNat < b8.toNat) = true) := by rw [hF3L]; decide
                    refine ⟨fun hF3G => ?_, fun hT3G => ?_⟩
                    · rw [symBool_cmp_gt_uint hEv3 hEv8 hM3 hM8] at hF3G
                      have hn3g : ¬ (decide (b8.toNat < b3.toNat) = true) := by rw [hF3G]; decide
                      refine ⟨fun hF4L => ?_, fun hT4L => ?_⟩
                      · rw [symBool_cmp_lt_uint hEv4 hEv9 hM4 hM9] at hF4L
                        have hn4l : ¬ (decide (b4.toNat < b9.toNat) = true) := by rw [hF4L]; decide
                        refine ⟨fun hF4G => ?_, fun hT4G => ?_⟩
                        · rw [symBool_cmp_gt_uint hEv4 hEv9 hM4 hM9] at hF4G
                          have hn4g : ¬ (decide (b9.toNat < b4.toNat) = true) := by rw [hF4G]; decide
                          refine ⟨rfl, ?_⟩
                          dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2, c3, c4]
                          rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                              ite_prop_false hn2l, ite_prop_false hn2g, ite_prop_false hn3l, ite_prop_false hn3g,
                              ite_prop_false hn4l, ite_prop_false hn4g]; rfl
                        · rw [symBool_cmp_gt_uint hEv4 hEv9 hM4 hM9] at hT4G
                          refine ⟨rfl, ?_⟩
                          dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2, c3, c4]
                          rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                              ite_prop_false hn2l, ite_prop_false hn2g, ite_prop_false hn3l, ite_prop_false hn3g,
                              ite_prop_false hn4l, ite_prop_true hT4G]; rfl
                      · rw [symBool_cmp_lt_uint hEv4 hEv9 hM4 hM9] at hT4L
                        refine ⟨rfl, ?_⟩
                        dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2, c3, c4]
                        rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                            ite_prop_false hn2l, ite_prop_false hn2g, ite_prop_false hn3l, ite_prop_false hn3g,
                            ite_prop_true hT4L]; rfl
                    · rw [symBool_cmp_gt_uint hEv3 hEv8 hM3 hM8] at hT3G
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2, c3]
                      rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                          ite_prop_false hn2l, ite_prop_false hn2g, ite_prop_false hn3l, ite_prop_true hT3G]; rfl
                  · rw [symBool_cmp_lt_uint hEv3 hEv8 hM3 hM8] at hT3L
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2, c3]
                    rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                        ite_prop_false hn2l, ite_prop_false hn2g, ite_prop_true hT3L]; rfl
                · rw [symBool_cmp_gt_uint hEv2 hEv7 hM2 hM7] at hT2G
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2]
                  rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                      ite_prop_false hn2l, ite_prop_true hT2G]; rfl
              · rw [symBool_cmp_lt_uint hEv2 hEv7 hM2 hM7] at hT2L
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1, c2]
                rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_false hn1g,
                    ite_prop_true hT2L]; rfl
            · rw [symBool_cmp_gt_uint hEv1 hEv6 hM1 hM6] at hT1G
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1]
              rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_false hn1l, ite_prop_true hT1G]; rfl
          · rw [symBool_cmp_lt_uint hEv1 hEv6 hM1 hM6] at hT1L
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sCode, code, c1]
            rw [ite_prop_false hn0l, ite_prop_false hn0g, ite_prop_true hT1L]; rfl
        · rw [symBool_cmp_gt_uint hEv0 hEv5 hM0 hM5] at hT0G
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sCode, code]
          rw [ite_prop_false hn0l, ite_prop_true hT0G]; rfl
      · rw [symBool_cmp_lt_uint hEv0 hEv5 hM0 hM5] at hT0L
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sCode, code]
        rw [ite_prop_true hT0L]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 120) rfl rfl env hVE (t := treeTiebreak) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL14Tiebreak
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat
        b5.toNat b6.toNat b7.toNat b8.toNat b9.toNat sCode.bits.toNat := by
      rw [hCodeToNat]
      have s4 := lexBase_spec b4.toNat b9.toNat
      have s3 := lexStep_spec (a := b3.toNat) (b := b8.toNat) (rest := c4) s4.1 s4.2.1 s4.2.2
      have s2 := lexStep_spec (a := b2.toNat) (b := b7.toNat) (rest := c3) s3.1 s3.2.1 s3.2.2
      have s1 := lexStep_spec (a := b1.toNat) (b := b6.toNat) (rest := c2) s2.1 s2.2.1 s2.2.2
      have s0 := lexStep_spec (a := b0.toNat) (b := b5.toNat) (rest := c1) s1.1 s1.2.1 s1.2.2
      dsimp only [Spec.SatisfiesIL14Tiebreak, Spec.Tuple5Lt, Spec.Tuple5Eq] at s0 ⊢
      exact ⟨s0.1, s0.2.1, s0.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, sCode, rfl, rfl, hCodeWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  let ⟨v6, r6, hr6, hc6, hm6⟩ := checkArgsMatch_cons_iff.mp hm5
  let ⟨v7, r7, hr7, hc7, hm7⟩ := checkArgsMatch_cons_iff.mp hm6
  let ⟨v8, r8, hr8, hc8, hm8⟩ := checkArgsMatch_cons_iff.mp hm7
  let ⟨v9, r9, hr9, hc9, hm9⟩ := checkArgsMatch_cons_iff.mp hm8
  have hr10 : r9 = [] := checkArgsMatch_nil_iff.mp hm9
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  let ⟨b5, hv5, _⟩ := checkVal_int_iff.mp hc5
  let ⟨b6, hv6, _⟩ := checkVal_int_iff.mp hc6
  let ⟨b7, hv7, _⟩ := checkVal_int_iff.mp hc7
  let ⟨b8, hv8, _⟩ := checkVal_int_iff.mp hc8
  let ⟨b9, hv9, _⟩ := checkVal_int_iff.mp hc9
  have hEq : args = [
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩,
      .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i32, false, b6⟩,
      .scalar ⟨.i64, false, b7⟩, .scalar ⟨.i64, false, b8⟩, .scalar ⟨.i64, false, b9⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8, hr9, hr10,
        hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7, hv8, hv9]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`7/7` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := should_split_proof
  have h1 := can_replay_proof
  have h2 := cross_shard_proof
  have h3 := under_quarter_proof
  have h4 := post_ratio_proof
  have h5 := can_merge_adj_proof
  have h6 := tiebreak_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2⟩⟩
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
              | succ _ => cases hFound

end Proof
