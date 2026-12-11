module
prelude
import Init.Data.Nat.Lemmas
import Init.Data.Int.Order
import Spec
public import Expected
import Anneal.NatBitwise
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
      rw [hBeq]
      rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (int_beq_iff_eq.mp hBeq)))
  | false =>
    have hEq : b1.toNat = b2.toNat :=
      Decidable.byContradiction (fun hNe => absurd (decide_eq_true hNe) (by rw [hCmp]; decide))
    rw [hEq, int_bne_self_eq_false]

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

private theorem symScalar_bitAnd_uint {env : SymEnv} {l r : SymScalar}
    {w : IntWidth} {b1 b2 : BitVec 128}
    (hL : l.eval env = ⟨w, false, b1⟩) (hR : r.eval env = ⟨w, false, b2⟩)
    (h1 : b1.toNat < intWidthModulus w) (h2 : b2.toNat < intWidthModulus w)
    (hMod128 : intWidthModulus w ≤ Nat.pow 2 128) :
    (SymScalar.binOp .bitAnd l r).eval env =
      ⟨w, false, BitVec.ofNat 128 (Nat.land b1.toNat b2.toNat)⟩ := by
  dsimp only [SymScalar.eval]
  rw [hL, hR, evalBinOpComp_eq, evalBinOp_bitAnd_eq w false b1 b2 h1 h2]
  dsimp only
  have hLandLtW : Nat.land b1.toNat b2.toNat < intWidthModulus w :=
    Nat.lt_of_le_of_lt (Anneal.NatBitwise.land_le_left _ _) h1
  have hLandLt128 : Nat.land b1.toNat b2.toNat < Nat.pow 2 128 :=
    Nat.lt_of_lt_of_le hLandLtW hMod128
  have hBvLtW : (BitVec.ofNat 128 (Nat.land b1.toNat b2.toNat)).toNat < intWidthModulus w := by
    change (Nat.land b1.toNat b2.toNat) % Nat.pow 2 128 < intWidthModulus w
    rw [Nat.mod_eq_of_lt hLandLt128]
    exact hLandLtW
  rw [truncateBits_of_toNat_lt hBvLtW]

private theorem symScalar_cast_u32_to_u64 {env : SymEnv} {src : SymScalar} {b : BitVec 128}
    (hSrc : src.eval env = ⟨.i32, false, b⟩)
    (hLt : b.toNat < intWidthModulus .i32) :
    (SymScalar.cast .i64 false src).eval env = ⟨.i64, false, b⟩ := by
  have hLt64 : b.toNat < intWidthModulus .i64 :=
    Nat.lt_trans hLt (by decide)
  dsimp only [SymScalar.eval]
  rw [hSrc, evalIntToIntCastComp_eq]
  dsimp only [evalIntToIntCast, intLikeBits]
  rw [ite_prop_false (by decide : ¬ (false = true))]
  dsimp only
  have hOfToNat : BitVec.ofNat 128 b.toNat = b :=
    bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b.isLt)
  rw [truncateBits_of_toNat_lt hLt, hOfToNat, truncateBits_of_toNat_lt hLt64]

private theorem bv128_toNat_lt_of_lt_u32 {n : Nat} (h : n < intWidthModulus .i32) :
    (BitVec.ofNat 128 n).toNat = n :=
  Nat.mod_eq_of_lt (Nat.lt_trans h (by decide))

private theorem bv128_toNat_lt_of_lt_u64 {n : Nat} (h : n < intWidthModulus .i64) :
    (BitVec.ofNat 128 n).toNat = n :=
  Nat.mod_eq_of_lt (Nat.lt_trans h (by decide))

/-! ## 1. `is_power_of_two_u32` (`body_0`) -/

private noncomputable def oneU32Arg : List SymVal := [.scalar (.var 0 .i32 false)]

private noncomputable def treeIsPow2 : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 24
      (symProgEntry 0 Captured.body_0 oneU32Arg) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem is_pow2_eval_eq {env : SymEnv} {id : Nat} {bN : BitVec 128}
    (hEv : (SymScalar.var id .i32 false).eval env = ⟨.i32, false, bN⟩)
    (hMN : bN.toNat < intWidthModulus .i32) :
    ((SymBool.cmp .eq (.var id .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
      decide (bN.toNat = 0)) ∧
    (0 < bN.toNat →
      (SymBool.cmp .eq
        (.binOp .bitAnd (.var id .i32 false)
          (.binOp .sub (.var id .i32 false)
            (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 1)⟩)))
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
      decide (Nat.land bN.toNat (bN.toNat - 1) = 0)) := by
  have h0Lt : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
  have h1Lt : (BitVec.ofNat 128 1).toNat < intWidthModulus .i32 := by decide
  have h0Tr : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
  have h1Tr : truncateBitsComp .i32 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by decide
  refine ⟨?_, fun hPos => ?_⟩
  · rw [h0Tr]
    exact symBool_cmp_eq_uint hEv (symScalar_lit_eval_uint env .i32 _ h0Lt) hMN h0Lt
  · rw [h0Tr, h1Tr]
    have hSubEv := symScalar_sub_uint hEv
      (symScalar_lit_eval_uint env .i32 _ h1Lt) hMN h1Lt hPos
    have h1ToNat : (BitVec.ofNat 128 1).toNat = 1 := rfl
    rw [h1ToNat] at hSubEv
    have hSubLtW : bN.toNat - 1 < intWidthModulus .i32 :=
      Nat.lt_of_le_of_lt (Nat.sub_le _ _) hMN
    have hSubBvToNat : (BitVec.ofNat 128 (bN.toNat - 1)).toNat = bN.toNat - 1 :=
      bv128_toNat_lt_of_lt_u32 hSubLtW
    have hSubBvLt : (BitVec.ofNat 128 (bN.toNat - 1)).toNat < intWidthModulus .i32 := by
      rw [hSubBvToNat]; exact hSubLtW
    have hAndEv := symScalar_bitAnd_uint hEv hSubEv hMN hSubBvLt (by decide)
    rw [hSubBvToNat] at hAndEv
    have hLandLtW : Nat.land bN.toNat (bN.toNat - 1) < intWidthModulus .i32 :=
      Nat.lt_of_le_of_lt (Anneal.NatBitwise.land_le_left _ _) hMN
    have hLandBvToNat : (BitVec.ofNat 128 (Nat.land bN.toNat (bN.toNat - 1))).toNat =
        Nat.land bN.toNat (bN.toNat - 1) :=
      bv128_toNat_lt_of_lt_u32 hLandLtW
    have hLandBvLt : (BitVec.ofNat 128 (Nat.land bN.toNat (bN.toNat - 1))).toNat <
        intWidthModulus .i32 := by
      rw [hLandBvToNat]; exact hLandLtW
    have hEq := symBool_cmp_eq_uint hAndEv
      (symScalar_lit_eval_uint env .i32 _ h0Lt) hLandBvLt h0Lt
    rw [hLandBvToNat] at hEq
    exact hEq

private theorem is_pow2_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.IsPow2Contract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sN] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesPow2 sN.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨bN, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i32, false, bN⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bN.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i32, false, bN⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bN rfl hTr0
    have hMap : oneU32Arg.map (SymVal.eval env) = [.scalar ⟨.i32, false, bN⟩] := by
      dsimp only [oneU32Arg, List.map]
      rw [symVal_var_eval env 0 .i32 bN rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_0 (oneU32Arg.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have ⟨hEq0, hAndEq0⟩ := is_pow2_eval_eq hEv0 hM0
    let ok : Bool :=
      if bN.toNat = 0 then false else decide (Nat.land bN.toNat (bN.toNat - 1) = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeIsPow2 := by
      dsimp only [treeIsPow2, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNe0 => ?_, fun hIs0 => ?_⟩
      · rw [hEq0] at hNe0
        have hN0 : ¬ (bN.toNat = 0) := of_decide_eq_false hNe0
        have hPos : 0 < bN.toNat := Nat.pos_of_ne_zero hN0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hAndEq0 hPos, ite_prop_false hN0]
      · rw [hEq0] at hIs0
        have hZ : bN.toNat = 0 := of_decide_eq_true hIs0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_true hZ]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 24) rfl rfl env hVE (t := treeIsPow2) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesPow2 bN.toNat ok := by
      dsimp only [Spec.SatisfiesPow2, ok]
      cases Decidable.em (bN.toNat = 0) with
      | inl hZ =>
        rw [ite_prop_true hZ]
        exact ⟨fun h => (by cases h), fun h => absurd h.1 (by rw [hZ]; exact Nat.lt_irrefl 0)⟩
      | inr hNZ =>
        rw [ite_prop_false hNZ]
        have hPos := Nat.pos_of_ne_zero hNZ
        exact ⟨fun h => ⟨hPos, of_decide_eq_true h⟩, fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i32, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `extent_is_pow2_block_aligned` (`body_1`) -/

private noncomputable def pow2AlignedArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i32 false)]

private noncomputable def treePow2Aligned : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 pow2AlignedArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem pow2_aligned_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.Pow2AlignedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sOff, .scalar sLen, .scalar sBs] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ aligned : Bool,
          Spec.SatisfiesIC7Aligned sOff.bits.toNat sLen.bits.toNat sBs.bits.toNat aligned ∧
          Behavior ep q (.returned ⟨.bool aligned, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool aligned, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bOff, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bLen, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bBs, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bLen⟩, .scalar ⟨.i32, false, bBs⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bOff.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bLen.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bBs.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bOff⟩
      | 1 => .scalar ⟨.i64, false, bLen⟩
      | _ => .scalar ⟨.i32, false, bBs⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bOff rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bLen rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bBs rfl hTr2
    have hMap : pow2AlignedArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bLen⟩, .scalar ⟨.i32, false, bBs⟩] := by
      dsimp only [pow2AlignedArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bOff rfl hTr0,
          symVal_var_eval env 1 .i64 bLen rfl hTr1,
          symVal_var_eval env 2 .i32 bBs rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_1 (pow2AlignedArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have ⟨hBsEq0, hBsPow2⟩ := is_pow2_eval_eq hEv2 hM2
    have h0Lt64 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have h1Lt64 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
    have h0Tr64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have h1Tr64 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by decide
    have hMaskAnd : ∀ (x : SymScalar) (bX : BitVec 128),
        x.eval env = ⟨.i64, false, bX⟩ →
        bX.toNat < intWidthModulus .i64 →
        0 < bBs.toNat →
        (SymBool.cmp .eq
          (.binOp .bitAnd x
            (.binOp .sub (.cast .i64 false (.var 2 .i32 false))
              (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 1)⟩)))
          (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (Nat.land bX.toNat (bBs.toNat - 1) = 0) := by
      intro x bX hEvX hMX hBsPos
      rw [h0Tr64, h1Tr64]
      have hCast := symScalar_cast_u32_to_u64 hEv2 hM2
      have hM2_64 : bBs.toNat < intWidthModulus .i64 := Nat.lt_trans hM2 (by decide)
      have hMask := symScalar_sub_uint hCast
        (symScalar_lit_eval_uint env .i64 _ h1Lt64) hM2_64 h1Lt64 hBsPos
      have h1ToNat : (BitVec.ofNat 128 1).toNat = 1 := rfl
      rw [h1ToNat] at hMask
      have hMaskLtW : bBs.toNat - 1 < intWidthModulus .i64 :=
        Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2_64
      have hMaskToNat : (BitVec.ofNat 128 (bBs.toNat - 1)).toNat = bBs.toNat - 1 :=
        bv128_toNat_lt_of_lt_u64 hMaskLtW
      have hMaskBvLt : (BitVec.ofNat 128 (bBs.toNat - 1)).toNat < intWidthModulus .i64 := by
        rw [hMaskToNat]; exact hMaskLtW
      have hAnd := symScalar_bitAnd_uint hEvX hMask hMX hMaskBvLt (by decide)
      rw [hMaskToNat] at hAnd
      have hLandLtW : Nat.land bX.toNat (bBs.toNat - 1) < intWidthModulus .i64 :=
        Nat.lt_of_le_of_lt (Anneal.NatBitwise.land_le_left _ _) hMX
      have hLandToNat : (BitVec.ofNat 128 (Nat.land bX.toNat (bBs.toNat - 1))).toNat =
          Nat.land bX.toNat (bBs.toNat - 1) :=
        bv128_toNat_lt_of_lt_u64 hLandLtW
      have hLandBvLt : (BitVec.ofNat 128 (Nat.land bX.toNat (bBs.toNat - 1))).toNat <
          intWidthModulus .i64 := by
        rw [hLandToNat]; exact hLandLtW
      have hEq := symBool_cmp_eq_uint hAnd
        (symScalar_lit_eval_uint env .i64 _ h0Lt64) hLandBvLt h0Lt64
      rw [hLandToNat] at hEq
      exact hEq
    let aligned : Bool :=
      if bBs.toNat = 0 then false
      else if Nat.land bBs.toNat (bBs.toNat - 1) = 0 then
        if Nat.land bOff.toNat (bBs.toNat - 1) = 0 then
          decide (Nat.land bLen.toNat (bBs.toNat - 1) = 0)
        else false
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool aligned) treePow2Aligned := by
      dsimp only [treePow2Aligned, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNe0 => ?_, fun hIs0 => ?_⟩
      · rw [hBsEq0] at hNe0
        have hN0 : ¬ (bBs.toNat = 0) := of_decide_eq_false hNe0
        have hPos : 0 < bBs.toNat := Nat.pos_of_ne_zero hN0
        refine ⟨fun hNotPow2 => ?_, fun hPow2 => ?_⟩
        · rw [hBsPow2 hPos] at hNotPow2
          have hNP2 : ¬ (Nat.land bBs.toNat (bBs.toNat - 1) = 0) := of_decide_eq_false hNotPow2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, aligned]
          rw [ite_prop_false hN0, ite_prop_false hNP2]
        · rw [hBsPow2 hPos] at hPow2
          have hP2 : Nat.land bBs.toNat (bBs.toNat - 1) = 0 := of_decide_eq_true hPow2
          refine ⟨fun hOffBad => ?_, fun hOffOk => ?_⟩
          · rw [hMaskAnd (.var 0 .i64 false) bOff hEv0 hM0 hPos] at hOffBad
            have hOB : ¬ (Nat.land bOff.toNat (bBs.toNat - 1) = 0) := of_decide_eq_false hOffBad
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, aligned]
            rw [ite_prop_false hN0, ite_prop_true hP2, ite_prop_false hOB]
          · rw [hMaskAnd (.var 0 .i64 false) bOff hEv0 hM0 hPos] at hOffOk
            have hOO : Nat.land bOff.toNat (bBs.toNat - 1) = 0 := of_decide_eq_true hOffOk
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, aligned]
            rw [hMaskAnd (.var 1 .i64 false) bLen hEv1 hM1 hPos,
                ite_prop_false hN0, ite_prop_true hP2, ite_prop_true hOO]
      · rw [hBsEq0] at hIs0
        have hZ : bBs.toNat = 0 := of_decide_eq_true hIs0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, aligned]
        rw [ite_prop_true hZ]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treePow2Aligned) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC7Aligned bOff.toNat bLen.toNat bBs.toNat aligned := by
      dsimp only [Spec.SatisfiesIC7Aligned, aligned]
      cases Decidable.em (bBs.toNat = 0) with
      | inl hZ =>
        rw [ite_prop_true hZ]
        exact ⟨fun h => (by cases h), fun h => absurd h.1 (by rw [hZ]; exact Nat.lt_irrefl 0)⟩
      | inr hNZ =>
        rw [ite_prop_false hNZ]
        have hPos := Nat.pos_of_ne_zero hNZ
        cases Decidable.em (Nat.land bBs.toNat (bBs.toNat - 1) = 0) with
        | inr hNP2 =>
          rw [ite_prop_false hNP2]
          exact ⟨fun h => (by cases h), fun h => False.elim (hNP2 h.2.1)⟩
        | inl hP2 =>
          rw [ite_prop_true hP2]
          cases Decidable.em (Nat.land bOff.toNat (bBs.toNat - 1) = 0) with
          | inr hNOB =>
            rw [ite_prop_false hNOB]
            exact ⟨fun h => (by cases h), fun h => False.elim (hNOB h.2.2.1)⟩
          | inl hOB =>
            rw [ite_prop_true hOB]
            exact ⟨fun h => ⟨hPos, hP2, hOB, of_decide_eq_true h⟩,
                   fun h => decide_eq_true h.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, aligned, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i32, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `free_range_in_bounds` (`body_2`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeFreeBounds : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem free_in_bounds_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.FreeInBoundsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sOff, .scalar sCnt, .scalar sTot] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesFreeInBounds sOff.bits.toNat sCnt.bits.toNat sTot.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bOff, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bCnt, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bTot, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bCnt⟩, .scalar ⟨.i64, false, bTot⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bOff.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bCnt.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bTot.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bOff⟩
      | 1 => .scalar ⟨.i64, false, bCnt⟩
      | _ => .scalar ⟨.i64, false, bTot⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bOff rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bCnt rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bTot rfl hTr2
    have hMap : threeU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bOff⟩, .scalar ⟨.i64, false, bCnt⟩, .scalar ⟨.i64, false, bTot⟩] := by
      dsimp only [threeU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bOff rfl hTr0,
          symVal_var_eval env 1 .i64 bCnt rfl hTr1,
          symVal_var_eval env 2 .i64 bTot rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_2 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if bTot.toNat < bOff.toNat then false else decide (bCnt.toNat ≤ bTot.toNat - bOff.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok) treeFreeBounds := by
      dsimp only [treeFreeBounds, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hNotGt
        have hNotLt : ¬ (bTot.toNat < bOff.toNat) := of_decide_eq_false hNotGt
        have hLe : bOff.toNat ≤ bTot.toNat := Nat.le_of_not_lt hNotLt
        have hSubEv := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
        have hSubLtW : bTot.toNat - bOff.toNat < intWidthModulus .i64 :=
          Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        have hSubToNat : (BitVec.ofNat 128 (bTot.toNat - bOff.toNat)).toNat =
            bTot.toNat - bOff.toNat :=
          bv128_toNat_lt_of_lt_u64 hSubLtW
        have hSubBvLt : (BitVec.ofNat 128 (bTot.toNat - bOff.toNat)).toNat <
            intWidthModulus .i64 := by
          rw [hSubToNat]; exact hSubLtW
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [symBool_cmp_le_uint hEv1 hSubEv hM1 hSubBvLt, hSubToNat, ite_prop_false hNotLt]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hGt
        have hLt : bTot.toNat < bOff.toNat := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_true hLt]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeFreeBounds) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesFreeInBounds bOff.toNat bCnt.toNat bTot.toNat ok := by
      dsimp only [Spec.SatisfiesFreeInBounds, ok]
      cases Decidable.em (bTot.toNat < bOff.toNat) with
      | inl hGt =>
        rw [ite_prop_true hGt]
        exact ⟨fun h => (by cases h),
               fun hSum => absurd (Nat.lt_of_lt_of_le hGt (Nat.le_add_right _ _)) (Nat.not_lt_of_ge hSum)⟩
      | inr hNotGt =>
        rw [ite_prop_false hNotGt]
        have hLe : bOff.toNat ≤ bTot.toNat := Nat.le_of_not_lt hNotGt
        constructor
        · intro hDec
          have hSub := of_decide_eq_true hDec
          have h1 := Nat.add_le_add_left hSub bOff.toNat
          rw [Nat.add_comm bOff.toNat (bTot.toNat - bOff.toNat), Nat.sub_add_cancel hLe] at h1
          exact h1
        · intro hSum
          apply decide_eq_true
          exact Nat.le_sub_of_add_le' hSum
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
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

/-! ## 4. `alloc_split_remainder_len` (`body_3`) & `used_blocks_from_free` (`body_4`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeSplitRem : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 24
      (symProgEntry 3 Captured.body_3 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeUsedFree : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 24
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem split_and_used_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.AllocSplitContract Captured.program ∧
    Spec.UsedFromFreeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [.int .i64 false, .int .i64 false] = true →
      match args with
      | [.scalar sA, .scalar sB] =>
        let q : Query := { args := args }
        let ep3 := entryProgForBody Captured.program 3
        let ep4 := entryProgForBody Captured.program 4
        (WellFormed ep3 q ∧ (¬ Diverges ep3 q) ∧
         ∃ sRem : ScalarVal,
           sRem.width = .i64 ∧ sRem.signed = false ∧ sRem.wf = true ∧
           Spec.SatisfiesAllocSplit sA.bits.toNat sB.bits.toNat sRem.bits.toNat ∧
           Behavior ep3 q (.returned ⟨.scalar sRem, ⟨[]⟩⟩) ∧
           SatisfiesPost ep3 q (fun out => out = .returned ⟨.scalar sRem, ⟨[]⟩⟩)) ∧
        (WellFormed ep4 q ∧ (¬ Diverges ep4 q) ∧
         ∃ sUsed : ScalarVal,
           sUsed.width = .i64 ∧ sUsed.signed = false ∧ sUsed.wf = true ∧
           Spec.SatisfiesUsedConservation sA.bits.toNat sB.bits.toNat sUsed.bits.toNat ∧
           Behavior ep4 q (.returned ⟨.scalar sUsed, ⟨[]⟩⟩) ∧
           SatisfiesPost ep4 q (fun out => out = .returned ⟨.scalar sUsed, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bB, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bB.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bA⟩
      | _ => .scalar ⟨.i64, false, bB⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bB rfl hTr1
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 bA rfl hTr0,
          symVal_var_eval env 1 .i64 bB rfl hTr1]
    have hVE3 : ValidEntryArgs Captured.body_3 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE4 : ValidEntryArgs Captured.body_4 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 (bA.toNat - bB.toNat)⟩
    have hSubLtW : bA.toNat - bB.toNat < intWidthModulus .i64 :=
      Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
    have hOutToNat : sOut.bits.toNat = bA.toNat - bB.toNat :=
      bv128_toNat_lt_of_lt_u64 hSubLtW
    have hOutMod : sOut.bits.toNat < intWidthModulus .i64 := by
      rw [hOutToNat]; exact hSubLtW
    have hWfOut : sOut.wf = true := beq_iff_eq.mpr (truncateBits_of_toNat_lt hOutMod)
    have hHolds3 : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sOut) treeSplitRem := by
      dsimp only [treeSplitRem, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hNotGt
        have hALeB : bA.toNat ≤ bB.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotGt)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [Nat.sub_eq_zero_of_le hALeB]
        rfl
      · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hGt
        have hBLeA : bB.toNat ≤ bA.toNat := Nat.le_of_lt (of_decide_eq_true hGt)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [symScalar_sub_uint hEv0 hEv1 hM0 hM1 hBLeA]
    have hHolds4 : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sOut) treeUsedFree := by
      dsimp only [treeUsedFree, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLe => ?_, fun hLe => ?_⟩
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hNotLe
        have hALeB : bA.toNat ≤ bB.toNat := Nat.le_of_lt (Nat.lt_of_not_le (of_decide_eq_false hNotLe))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [Nat.sub_eq_zero_of_le hALeB]
        rfl
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hLe
        have hBLeA : bB.toNat ≤ bA.toNat := of_decide_eq_true hLe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut]
        rw [symScalar_sub_uint hEv0 hEv1 hM0 hM1 hBLeA]
    have hRes3 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 24) rfl rfl env hVE3 (t := treeSplitRem) rfl hHolds3
    have hRes4 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 24) rfl rfl env hVE4 (t := treeUsedFree) rfl hHolds4
    dsimp only at hRes3 hRes4
    rw [hMap] at hRes3 hRes4
    have hSat3 : Spec.SatisfiesAllocSplit bA.toNat bB.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesAllocSplit]
      rw [hOutToNat]
      exact ⟨fun hLe => by rw [Nat.add_comm bB.toNat (bA.toNat - bB.toNat), Nat.sub_add_cancel hLe],
             fun hGe => Nat.sub_eq_zero_of_le hGe⟩
    have hSat4 : Spec.SatisfiesUsedConservation bA.toNat bB.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesUsedConservation]
      rw [hOutToNat]
      exact ⟨fun hLe => Nat.sub_add_cancel hLe,
             fun hLt => Nat.sub_eq_zero_of_le (Nat.le_of_lt hLt)⟩
    exact ⟨⟨hRes3.1, hRes3.2.2.1, sOut, rfl, rfl, hWfOut, hSat3, hRes3.2.1, hRes3.2.2.2 _ rfl⟩,
           ⟨hRes4.1, hRes4.2.2.1, sOut, rfl, rfl, hWfOut, hSat4, hRes4.2.1, hRes4.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [.int .i64 false, .int .i64 false] = true →
      WellFormed (entryProgForBody Captured.program 3) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 4) { args := args } := by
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
          ⟨3, Captured.body_3, rfl, by decide, fun args hV => by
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
          ⟨4, Captured.body_4, rfl, by decide, fun args hV => by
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

/-! ## 5. `superblock_headers_valid` (`body_5`) -/

private noncomputable def sbSymArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i64 false),
   .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false),
   .scalar (.var 6 .i64 false), .scalar (.var 7 .i64 false)]

private noncomputable def treeSuperblock : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 96
      (symProgEntry 5 Captured.body_5 sbSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem superblock_valid_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.SuperblockValidContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sVer, .scalar sFmt, .scalar sBs, .scalar sTot,
         .scalar sSbSz, .scalar sBmOff, .scalar sMirOff, .scalar sDataOff] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          Spec.SatisfiesSuperblockValid
            sVer.bits.toNat sFmt.bits.toNat sBs.bits.toNat sTot.bits.toNat
            sSbSz.bits.toNat sBmOff.bits.toNat sMirOff.bits.toNat sDataOff.bits.toNat
            valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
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
    let ⟨bVer, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bFmt, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bBs, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bTot, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨bSb, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨bBm, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    let ⟨bMir, hv6, hTr6⟩ := checkVal_int_iff.mp hc6
    let ⟨bDat, hv7, hTr7⟩ := checkVal_int_iff.mp hc7
    have hArgsEq : args = [
        .scalar ⟨.i32, false, bVer⟩, .scalar ⟨.i32, false, bFmt⟩,
        .scalar ⟨.i32, false, bBs⟩, .scalar ⟨.i64, false, bTot⟩,
        .scalar ⟨.i64, false, bSb⟩, .scalar ⟨.i64, false, bBm⟩,
        .scalar ⟨.i64, false, bMir⟩, .scalar ⟨.i64, false, bDat⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bVer.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bFmt.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bBs.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bTot.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr3
    have hM4 : bSb.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr4
    have hM5 : bBm.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr5
    have hM6 : bMir.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr6
    have hM7 : bDat.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr7
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i32, false, bVer⟩
      | 1 => .scalar ⟨.i32, false, bFmt⟩
      | 2 => .scalar ⟨.i32, false, bBs⟩
      | 3 => .scalar ⟨.i64, false, bTot⟩
      | 4 => .scalar ⟨.i64, false, bSb⟩
      | 5 => .scalar ⟨.i64, false, bBm⟩
      | 6 => .scalar ⟨.i64, false, bMir⟩
      | _ => .scalar ⟨.i64, false, bDat⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bVer rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bFmt rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bBs rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bTot rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 bSb rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 bBm rfl hTr5
    have hEv6 := symScalar_var_eval env 6 .i64 bMir rfl hTr6
    have hEv7 := symScalar_var_eval env 7 .i64 bDat rfl hTr7
    have hMap : sbSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, bVer⟩, .scalar ⟨.i32, false, bFmt⟩,
        .scalar ⟨.i32, false, bBs⟩, .scalar ⟨.i64, false, bTot⟩,
        .scalar ⟨.i64, false, bSb⟩, .scalar ⟨.i64, false, bBm⟩,
        .scalar ⟨.i64, false, bMir⟩, .scalar ⟨.i64, false, bDat⟩] := by
      dsimp only [sbSymArgs, List.map]
      rw [symVal_var_eval env 0 .i32 bVer rfl hTr0,
          symVal_var_eval env 1 .i32 bFmt rfl hTr1,
          symVal_var_eval env 2 .i32 bBs rfl hTr2,
          symVal_var_eval env 3 .i64 bTot rfl hTr3,
          symVal_var_eval env 4 .i64 bSb rfl hTr4,
          symVal_var_eval env 5 .i64 bBm rfl hTr5,
          symVal_var_eval env 6 .i64 bMir rfl hTr6,
          symVal_var_eval env 7 .i64 bDat rfl hTr7]
    have hVE : ValidEntryArgs Captured.body_5 (sbSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have ⟨hBsEq0, hBsPow2⟩ := is_pow2_eval_eq hEv2 hM2
    have h0Lt64 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
    have h0Tr64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hTotGt0 : (SymBool.cmp .gt (.var 3 .i64 false)
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (0 < bTot.toNat) := by
      rw [h0Tr64]
      exact symBool_cmp_gt_uint hEv3 (symScalar_lit_eval_uint env .i64 _ h0Lt64) hM3 h0Lt64
    let valid : Bool :=
      if bVer.toNat ≠ bFmt.toNat then false
      else if bBs.toNat = 0 then false
      else if Nat.land bBs.toNat (bBs.toNat - 1) = 0 then
        if bBm.toNat < bSb.toNat then false
        else if bMir.toNat ≤ bBm.toNat then false
        else if bDat.toNat ≤ bMir.toNat then false
        else decide (0 < bTot.toNat)
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool valid) treeSuperblock := by
      dsimp only [treeSuperblock, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hVerEq => ?_, fun hVerNe => ?_⟩
      · rw [symBool_cmp_ne_uint hEv0 hEv1 hM0 hM1] at hVerEq
        have p1 : ¬ (bVer.toNat ≠ bFmt.toNat) := of_decide_eq_false hVerEq
        refine ⟨fun hBsNe0 => ?_, fun hBsIs0 => ?_⟩
        · rw [hBsEq0] at hBsNe0
          have p2 : ¬ (bBs.toNat = 0) := of_decide_eq_false hBsNe0
          have hPos : 0 < bBs.toNat := Nat.pos_of_ne_zero p2
          refine ⟨fun hNotP2 => ?_, fun hIsP2 => ?_⟩
          · rw [hBsPow2 hPos] at hNotP2
            have p3 : ¬ (Nat.land bBs.toNat (bBs.toNat - 1) = 0) := of_decide_eq_false hNotP2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, valid]
            rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3]
          · rw [hBsPow2 hPos] at hIsP2
            have p3 : Nat.land bBs.toNat (bBs.toNat - 1) = 0 := of_decide_eq_true hIsP2
            refine ⟨fun hBmGe => ?_, fun hBmLt => ?_⟩
            · rw [symBool_cmp_lt_uint hEv5 hEv4 hM5 hM4] at hBmGe
              have p4 : ¬ (bBm.toNat < bSb.toNat) := of_decide_eq_false hBmGe
              refine ⟨fun hMirGt => ?_, fun hMirLe => ?_⟩
              · rw [symBool_cmp_le_uint hEv6 hEv5 hM6 hM5] at hMirGt
                have p5 : ¬ (bMir.toNat ≤ bBm.toNat) := of_decide_eq_false hMirGt
                refine ⟨fun hDatGt => ?_, fun hDatLe => ?_⟩
                · rw [symBool_cmp_le_uint hEv7 hEv6 hM7 hM6] at hDatGt
                  have p6 : ¬ (bDat.toNat ≤ bMir.toNat) := of_decide_eq_false hDatGt
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, valid]
                  rw [hTotGt0, ite_prop_false p1, ite_prop_false p2, ite_prop_true p3,
                      ite_prop_false p4, ite_prop_false p5, ite_prop_false p6]
                · rw [symBool_cmp_le_uint hEv7 hEv6 hM7 hM6] at hDatLe
                  have p6 : bDat.toNat ≤ bMir.toNat := of_decide_eq_true hDatLe
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, valid]
                  rw [ite_prop_false p1, ite_prop_false p2, ite_prop_true p3,
                      ite_prop_false p4, ite_prop_false p5, ite_prop_true p6]
              · rw [symBool_cmp_le_uint hEv6 hEv5 hM6 hM5] at hMirLe
                have p5 : bMir.toNat ≤ bBm.toNat := of_decide_eq_true hMirLe
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, valid]
                rw [ite_prop_false p1, ite_prop_false p2, ite_prop_true p3,
                    ite_prop_false p4, ite_prop_true p5]
            · rw [symBool_cmp_lt_uint hEv5 hEv4 hM5 hM4] at hBmLt
              have p4 : bBm.toNat < bSb.toNat := of_decide_eq_true hBmLt
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, valid]
              rw [ite_prop_false p1, ite_prop_false p2, ite_prop_true p3, ite_prop_true p4]
        · rw [hBsEq0] at hBsIs0
          have p2 : bBs.toNat = 0 := of_decide_eq_true hBsIs0
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, valid]
          rw [ite_prop_false p1, ite_prop_true p2]
      · rw [symBool_cmp_ne_uint hEv0 hEv1 hM0 hM1] at hVerNe
        have p1 : bVer.toNat ≠ bFmt.toNat := of_decide_eq_true hVerNe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, valid]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeSuperblock) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesSuperblockValid
        bVer.toNat bFmt.toNat bBs.toNat bTot.toNat bSb.toNat bBm.toNat bMir.toNat bDat.toNat valid := by
      dsimp only [Spec.SatisfiesSuperblockValid, valid]
      cases Decidable.em (bVer.toNat ≠ bFmt.toNat) with
      | inl hNe =>
        rw [ite_prop_true hNe]
        exact ⟨fun h => (by cases h), fun h => False.elim (hNe h.1)⟩
      | inr hNotNe =>
        rw [ite_prop_false hNotNe]
        have hVerEq : bVer.toNat = bFmt.toNat := Decidable.byContradiction hNotNe
        cases Decidable.em (bBs.toNat = 0) with
        | inl hBs0 =>
          rw [ite_prop_true hBs0]
          exact ⟨fun h => (by cases h), fun h => absurd h.2.1 (by rw [hBs0]; exact Nat.lt_irrefl 0)⟩
        | inr hBsN0 =>
          rw [ite_prop_false hBsN0]
          have hBsPos := Nat.pos_of_ne_zero hBsN0
          cases Decidable.em (Nat.land bBs.toNat (bBs.toNat - 1) = 0) with
          | inr hNP2 =>
            rw [ite_prop_false hNP2]
            exact ⟨fun h => (by cases h), fun h => False.elim (hNP2 h.2.2.1)⟩
          | inl hP2 =>
            rw [ite_prop_true hP2]
            cases Decidable.em (bBm.toNat < bSb.toNat) with
            | inl hBmLt =>
              rw [ite_prop_true hBmLt]
              exact ⟨fun h => (by cases h), fun h => absurd hBmLt (Nat.not_lt_of_ge h.2.2.2.1)⟩
            | inr hNotBmLt =>
              rw [ite_prop_false hNotBmLt]
              have hSbLeBm := Nat.le_of_not_lt hNotBmLt
              cases Decidable.em (bMir.toNat ≤ bBm.toNat) with
              | inl hMirLe =>
                rw [ite_prop_true hMirLe]
                exact ⟨fun h => (by cases h), fun h => absurd h.2.2.2.2.1 (Nat.not_lt_of_ge hMirLe)⟩
              | inr hNotMirLe =>
                rw [ite_prop_false hNotMirLe]
                have hBmLtMir := Nat.lt_of_not_le hNotMirLe
                cases Decidable.em (bDat.toNat ≤ bMir.toNat) with
                | inl hDatLe =>
                  rw [ite_prop_true hDatLe]
                  exact ⟨fun h => (by cases h), fun h => absurd h.2.2.2.2.2.1 (Nat.not_lt_of_ge hDatLe)⟩
                | inr hNotDatLe =>
                  rw [ite_prop_false hNotDatLe]
                  have hMirLtDat := Nat.lt_of_not_le hNotDatLe
                  exact ⟨fun h => ⟨hVerEq, hBsPos, hP2, hSbLeBm, hBmLtMir, hMirLtDat, of_decide_eq_true h⟩,
                         fun h => decide_eq_true h.2.2.2.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, valid, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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
  let ⟨b5, hv5, _⟩ := checkVal_int_iff.mp hc5
  let ⟨b6, hv6, _⟩ := checkVal_int_iff.mp hc6
  let ⟨b7, hv7, _⟩ := checkVal_int_iff.mp hc7
  have hEq : args = [
      .scalar ⟨.i32, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
      .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩,
      .scalar ⟨.i64, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
        hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

public theorem verify : Expected.claim := by
  have h0 := is_pow2_proof
  have h1 := pow2_aligned_proof
  have h2 := free_in_bounds_proof
  have h34 := split_and_used_proof
  have h5 := superblock_valid_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h34.2.2.1, h34.2.2.2, h5.2⟩⟩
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
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => h34.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => h34.2.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => h5.1 args hV⟩
            | succ _ => cases hFound

end Proof
