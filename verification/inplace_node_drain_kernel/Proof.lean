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

/-! ## 1. `can_drain_node` (`body_0`) -/

private noncomputable def drainSymArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false), .scalar (.var 2 .i32 false)]

private noncomputable def treeDrain : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 32
      (symProgEntry 0 Captured.body_0 drainSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_drain_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.CanDrainContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sCand, .scalar sShards, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ canDrain : Bool,
          Spec.SatisfiesIN4 sCand.bits.toNat sShards.bits.toNat sRf.bits.toNat canDrain ∧
          Behavior ep q (.returned ⟨.bool canDrain, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool canDrain, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bCand, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bShards, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bRf, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i32, false, bCand⟩,
        .scalar ⟨.i32, false, bShards⟩,
        .scalar ⟨.i32, false, bRf⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCand.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bShards.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bRf.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    have hZeroLt : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i32, false, bCand⟩
      | 1 => .scalar ⟨.i32, false, bShards⟩
      | _ => .scalar ⟨.i32, false, bRf⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bCand rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bShards rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bRf rfl hTr2
    have hMap : drainSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, bCand⟩,
        .scalar ⟨.i32, false, bShards⟩,
        .scalar ⟨.i32, false, bRf⟩] := by
      dsimp only [drainSymArgs, List.map]
      rw [symVal_var_eval env 0 .i32 bCand rfl hTr0,
          symVal_var_eval env 1 .i32 bShards rfl hTr1,
          symVal_var_eval env 2 .i32 bRf rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_0 (drainSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hZeroTr : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hCShardsGt0 : (SymBool.cmp .gt (.var 1 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (0 < bShards.toNat) := by
      rw [hZeroTr]
      exact symBool_cmp_gt_uint hEv1
        (symScalar_lit_eval_uint env .i32 (BitVec.ofNat 128 0) hZeroLt) hM1 hZeroLt
    let canDrain : Bool :=
      if 0 < bShards.toNat then decide (¬ (bCand.toNat < bRf.toNat)) else true
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool canDrain) treeDrain := by
      dsimp only [treeDrain, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotPos => ?_, fun hPos => ?_⟩
      · rw [hCShardsGt0] at hNotPos
        have hNotGt0 : ¬ (0 < bShards.toNat) := of_decide_eq_false hNotPos
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, canDrain]
        rw [ite_prop_false hNotGt0]
      · rw [hCShardsGt0] at hPos
        have hGt0 : 0 < bShards.toNat := of_decide_eq_true hPos
        refine ⟨fun hNotLtRf => ?_, fun hLtRf => ?_⟩
        · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hNotLtRf
          have hGeRf : ¬ (bCand.toNat < bRf.toNat) := of_decide_eq_false hNotLtRf
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, canDrain]
          rw [ite_prop_true hGt0, decide_eq_true hGeRf]
        · rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2] at hLtRf
          have hLt : bCand.toNat < bRf.toNat := of_decide_eq_true hLtRf
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, canDrain]
          rw [ite_prop_true hGt0, decide_eq_false (fun h => h hLt)]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeDrain) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIN4 bCand.toNat bShards.toNat bRf.toNat canDrain := by
      dsimp only [Spec.SatisfiesIN4, canDrain]
      cases Decidable.em (0 < bShards.toNat) with
      | inl hPos =>
        rw [ite_prop_true hPos]
        have hNe0 : bShards.toNat ≠ 0 := Nat.ne_of_gt hPos
        refine ⟨⟨fun h => Or.inr (Nat.le_of_not_lt (of_decide_eq_true h)),
                 fun h => ?_⟩,
                fun _ hRf3 hCandLt3 => ?_⟩
        · cases h with
          | inl h0 => exact absurd h0 hNe0
          | inr hGe => exact decide_eq_true (Nat.not_lt_of_ge hGe)
        · rw [hRf3]
          exact decide_eq_false (fun h => h hCandLt3)
      | inr hNotPos =>
        rw [ite_prop_false hNotPos]
        have hEq0 : bShards.toNat = 0 := Nat.eq_zero_of_le_zero (Nat.le_of_not_lt hNotPos)
        exact ⟨⟨fun _ => Or.inl hEq0, fun _ => rfl⟩,
               fun hP => False.elim (hNotPos hP)⟩
    exact ⟨hRes.1, hRes.2.2.1, canDrain, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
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
  exact hC.1

/-! ## 2. `node_state_transition_valid` (`body_1`) -/

private def nodeTransBool (f t : Nat) : Bool :=
  if 4 < f then false
  else if 4 < t then false
  else if f = t then false
  else if f = 4 then false
  else if t = 4 then decide (f = 3)
  else if f = 3 then decide (t = 0)
  else if f = 2 then
    if t = 0 then true else decide (t = 3)
  else true

private theorem nodeTransBool_sat_bounded :
    ∀ (f t : Nat), f ≤ 4 → t ≤ 4 → Spec.SatisfiesIN1Transition f t (nodeTransBool f t)
  | 0, 0, _, _ | 0, 1, _, _ | 0, 2, _, _ | 0, 3, _, _ | 0, 4, _, _
  | 1, 0, _, _ | 1, 1, _, _ | 1, 2, _, _ | 1, 3, _, _ | 1, 4, _, _
  | 2, 0, _, _ | 2, 1, _, _ | 2, 2, _, _ | 2, 3, _, _ | 2, 4, _, _
  | 3, 0, _, _ | 3, 1, _, _ | 3, 2, _, _ | 3, 3, _, _ | 3, 4, _, _
  | 4, 0, _, _ | 4, 1, _, _ | 4, 2, _, _ | 4, 3, _, _ | 4, 4, _, _ => by
    dsimp only [Spec.SatisfiesIN1Transition, nodeTransBool]
    decide
  | n + 5, _, hf, _ =>
    False.elim (Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 4 < 5) (Nat.le_add_left 5 n)) hf)
  | _, n + 5, _, ht =>
    False.elim (Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 4 < 5) (Nat.le_add_left 5 n)) ht)

private theorem nodeTransBool_sat (f t : Nat) :
    Spec.SatisfiesIN1Transition f t (nodeTransBool f t) := by
  cases Decidable.em (4 < f) with
  | inl hfGt =>
    have hVal : nodeTransBool f t = false := by
      unfold nodeTransBool; exact ite_prop_true hfGt
    rw [hVal]
    have hNotLe : ¬ (f ≤ 4) := Nat.not_le_of_gt hfGt
    exact ⟨fun _ => rfl,
           fun _ => ⟨fun h => (by cases h), fun hEq => False.elim (hNotLe (by rw [hEq]; decide))⟩,
           fun hEq => False.elim (hNotLe (by rw [hEq]; decide)),
           fun _ => rfl,
           ⟨fun h => (by cases h), fun h => False.elim (hNotLe h.1)⟩⟩
  | inr hfNotGt =>
    have hfLe : f ≤ 4 := Nat.le_of_not_lt hfNotGt
    cases Decidable.em (4 < t) with
    | inl htGt =>
      have hVal : nodeTransBool f t = false := by
        unfold nodeTransBool
        rw [ite_prop_false hfNotGt, ite_prop_true htGt]
      rw [hVal]
      have hNotLeT : ¬ (t ≤ 4) := Nat.not_le_of_gt htGt
      refine ⟨fun _ => rfl,
              fun hEq => False.elim (hNotLeT (by rw [hEq]; decide)),
              fun _ => ⟨fun h => (by cases h), fun hOr => ?_⟩,
              fun _ => rfl,
              ⟨fun h => (by cases h), fun h => False.elim (hNotLeT h.2.1)⟩⟩
      cases hOr with
      | inl h0 => exact False.elim (hNotLeT (by rw [h0]; decide))
      | inr h4 => exact False.elim (hNotLeT (by rw [h4]; decide))
    | inr htNotGt =>
      exact nodeTransBool_sat_bounded f t hfLe (Nat.le_of_not_lt htNotGt)

private noncomputable def twoU8Args : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false)]

private noncomputable def treeNodeTrans : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 80
      (symProgEntry 1 Captured.body_1 twoU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem node_transition_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.NodeTransitionContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          Spec.SatisfiesIN1Transition sFrom.bits.toNat sTo.bits.toNat valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bF, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bT, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i8, false, bF⟩, .scalar ⟨.i8, false, bT⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bF.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bT.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i8, false, bF⟩
      | _ => .scalar ⟨.i8, false, bT⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bF rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i8 bT rfl hTr1
    have hMap : twoU8Args.map (SymVal.eval env) =
        [.scalar ⟨.i8, false, bF⟩, .scalar ⟨.i8, false, bT⟩] := by
      dsimp only [twoU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 bF rfl hTr0,
          symVal_var_eval env 1 .i8 bT rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_1 (twoU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
    have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
    have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
    have hL4 : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
    have hTrC0 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hTrC2 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := by decide
    have hTrC3 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := by decide
    have hTrC4 : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := by decide
    have hFGt4 : (SymBool.cmp .gt (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (4 < bF.toNat) := by
      rw [hTrC4]; exact symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL4) hM0 hL4
    have hTGt4 : (SymBool.cmp .gt (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (4 < bT.toNat) := by
      rw [hTrC4]; exact symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL4) hM1 hL4
    have hFEqT : (SymBool.cmp .eq (.var 0 .i8 false) (.var 1 .i8 false)).eval env =
        decide (bF.toNat = bT.toNat) :=
      symBool_cmp_eq_uint hEv0 hEv1 hM0 hM1
    have hFEq4 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bF.toNat = 4) := by
      rw [hTrC4]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL4) hM0 hL4
    have hTEq4 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bT.toNat = 4) := by
      rw [hTrC4]; exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL4) hM1 hL4
    have hFEq3 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bF.toNat = 3) := by
      rw [hTrC3]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL3) hM0 hL3
    have hTEq0 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bT.toNat = 0) := by
      rw [hTrC0]; exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL0) hM1 hL0
    have hFEq2 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 2)⟩)).eval env =
        decide (bF.toNat = 2) := by
      rw [hTrC2]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
    have hTEq3 : (SymBool.cmp .eq (.var 1 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bT.toNat = 3) := by
      rw [hTrC3]; exact symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL3) hM1 hL3
    let valid : Bool := nodeTransBool bF.toNat bT.toNat
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool valid) treeNodeTrans := by
      dsimp only [treeNodeTrans, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h1F => ?_, fun h1T => ?_⟩
      · rw [hFGt4] at h1F; have p1 := of_decide_eq_false h1F
        refine ⟨fun h2F => ?_, fun h2T => ?_⟩
        · rw [hTGt4] at h2F; have p2 := of_decide_eq_false h2F
          refine ⟨fun h3F => ?_, fun h3T => ?_⟩
          · rw [hFEqT] at h3F; have p3 := of_decide_eq_false h3F
            refine ⟨fun h4F => ?_, fun h4T => ?_⟩
            · rw [hFEq4] at h4F; have p4 := of_decide_eq_false h4F
              refine ⟨fun h5F => ?_, fun h5T => ?_⟩
              · rw [hTEq4] at h5F; have p5 := of_decide_eq_false h5F
                refine ⟨fun h6F => ?_, fun h6T => ?_⟩
                · rw [hFEq3] at h6F; have p6 := of_decide_eq_false h6F
                  refine ⟨fun h7F => ?_, fun h7T => ?_⟩
                  · rw [hFEq2] at h7F; have p7 := of_decide_eq_false h7F
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, valid, nodeTransBool]
                    rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                        ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                        ite_prop_false p7]
                  · rw [hFEq2] at h7T; have p7 := of_decide_eq_true h7T
                    refine ⟨fun h8F => ?_, fun h8T => ?_⟩
                    · rw [hTEq0] at h8F; have p8 := of_decide_eq_false h8F
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, valid, nodeTransBool]
                      rw [hTEq3, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                          ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                          ite_prop_true p7, ite_prop_false p8]
                    · rw [hTEq0] at h8T; have p8 := of_decide_eq_true h8T
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, valid, nodeTransBool]
                      rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                          ite_prop_false p4, ite_prop_false p5, ite_prop_false p6,
                          ite_prop_true p7, ite_prop_true p8]
                · rw [hFEq3] at h6T; have p6 := of_decide_eq_true h6T
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, valid, nodeTransBool]
                  rw [hTEq0, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                      ite_prop_false p4, ite_prop_false p5, ite_prop_true p6]
              · rw [hTEq4] at h5T; have p5 := of_decide_eq_true h5T
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, valid, nodeTransBool]
                rw [hFEq3, ite_prop_false p1, ite_prop_false p2, ite_prop_false p3,
                    ite_prop_false p4, ite_prop_true p5]
            · rw [hFEq4] at h4T; have p4 := of_decide_eq_true h4T
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, valid, nodeTransBool]
              rw [ite_prop_false p1, ite_prop_false p2, ite_prop_false p3, ite_prop_true p4]
          · rw [hFEqT] at h3T; have p3 := of_decide_eq_true h3T
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, valid, nodeTransBool]
            rw [ite_prop_false p1, ite_prop_false p2, ite_prop_true p3]
        · rw [hTGt4] at h2T; have p2 := of_decide_eq_true h2T
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, valid, nodeTransBool]
          rw [ite_prop_false p1, ite_prop_true p2]
      · rw [hFGt4] at h1T; have p1 := of_decide_eq_true h1T
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, valid, nodeTransBool]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeNodeTrans) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    exact ⟨hRes.1, hRes.2.2.1, valid, nodeTransBool_sat bF.toNat bT.toNat,
           hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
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

/-! ## 3. `node_is_voter_replacement_eligible` (`body_2`) & `node_accepts_new_leadership` (`body_3`) -/

private noncomputable def oneU8Arg : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeVoterElig : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 16
      (symProgEntry 2 Captured.body_2 oneU8Arg) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeAcceptsLead : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 16
      (symProgEntry 3 Captured.body_3 oneU8Arg) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem eligibility_proofs :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.VoterEligibleContract Captured.program ∧
    Spec.AcceptsLeadershipContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [.int .i8 false] = true →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep2 := entryProgForBody Captured.program 2
        let ep3 := entryProgForBody Captured.program 3
        (WellFormed ep2 q ∧ (¬ Diverges ep2 q) ∧
         ∃ ok : Bool,
           Spec.SatisfiesVoterEligible sSt.bits.toNat ok ∧
           Behavior ep2 q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
           SatisfiesPost ep2 q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)) ∧
        (WellFormed ep3 q ∧ (¬ Diverges ep3 q) ∧
         ∃ ok : Bool,
           Spec.SatisfiesAcceptsLeadership sSt.bits.toNat ok ∧
           Behavior ep3 q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
           SatisfiesPost ep3 q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨bS, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, bS⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bS.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, bS⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bS rfl hTr0
    have hMap : oneU8Arg.map (SymVal.eval env) = [.scalar ⟨.i8, false, bS⟩] := by
      dsimp only [oneU8Arg, List.map]
      rw [symVal_var_eval env 0 .i8 bS rfl hTr0]
    have hVE2 : ValidEntryArgs Captured.body_2 (oneU8Arg.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE3 : ValidEntryArgs Captured.body_3 (oneU8Arg.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
    have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
    have hTrC0 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hTrC1 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by decide
    let ok2 : Bool := decide (bS.toNat ≤ 1)
    let ok3 : Bool := decide (bS.toNat = 0)
    have hHolds2 : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool ok2) treeVoterElig := by
      dsimp only [treeVoterElig, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok2]
      rw [hTrC1, symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1]
      rfl
    have hHolds3 : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok3) treeAcceptsLead := by
      dsimp only [treeAcceptsLead, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok3]
      rw [hTrC0, symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0]
      rfl
    have hRes2 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 16) rfl rfl env hVE2 (t := treeVoterElig) rfl hHolds2
    have hRes3 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 16) rfl rfl env hVE3 (t := treeAcceptsLead) rfl hHolds3
    dsimp only at hRes2 hRes3
    rw [hMap] at hRes2 hRes3
    have hSat2 : Spec.SatisfiesVoterEligible bS.toNat ok2 := by
      dsimp only [Spec.SatisfiesVoterEligible, ok2]
      constructor
      · intro h
        have hLe := of_decide_eq_true h
        match bS.toNat, hLe with
        | 0, _ => exact Or.inl rfl
        | 1, _ => exact Or.inr rfl
        | n + 2, hLe2 =>
          exact False.elim (Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 1 < 2) (Nat.le_add_left 2 n)) hLe2)
      · intro h
        cases h with
        | inl h0 => rw [h0]; rfl
        | inr h1 => rw [h1]; rfl
    have hSat3 : Spec.SatisfiesAcceptsLeadership bS.toNat ok3 :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨⟨hRes2.1, hRes2.2.2.1, ok2, hSat2, hRes2.2.1, hRes2.2.2.2 _ rfl⟩,
           ⟨hRes3.1, hRes3.2.2.1, ok3, hSat3, hRes3.2.1, hRes3.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [.int .i8 false] = true →
      WellFormed (entryProgForBody Captured.program 2) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 3) { args := args } := by
    intro args hV
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
    have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
    have hC := hCore args hV
    rw [hEq] at hC ⊢
    exact ⟨hC.1.1, hC.2.1⟩
  refine ⟨fun args hV => (hWf args hV).1,
          fun args hV => (hWf args hV).2,
          ⟨2, Captured.body_2, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact hC.1⟩,
          ⟨3, Captured.body_3, rfl, by decide, fun args hV => by
            let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
            have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
            let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
            have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
            have hC := hCore args hV
            rw [hEq] at hC ⊢
            exact hC.2⟩⟩

/-! ## 4. `can_evict_draining_node` (`body_4`) -/

private noncomputable def evictSymArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i32 false),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i32 false)]

private noncomputable def treeEvict : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 evictSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_evict_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.CanEvictContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sState, .scalar sComp, .scalar sTot, .scalar sLead] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIN2IN5Evict
            sState.bits.toNat sComp.bits.toNat sTot.bits.toNat sLead.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bSt, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bComp, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bTot, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bLead, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, bSt⟩, .scalar ⟨.i32, false, bComp⟩,
        .scalar ⟨.i32, false, bTot⟩, .scalar ⟨.i32, false, bLead⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bSt.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bComp.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bTot.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bLead.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i8, false, bSt⟩
      | 1 => .scalar ⟨.i32, false, bComp⟩
      | 2 => .scalar ⟨.i32, false, bTot⟩
      | _ => .scalar ⟨.i32, false, bLead⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bSt rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bComp rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i32 bTot rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i32 bLead rfl hTr3
    have hMap : evictSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, bSt⟩, .scalar ⟨.i32, false, bComp⟩,
        .scalar ⟨.i32, false, bTot⟩, .scalar ⟨.i32, false, bLead⟩] := by
      dsimp only [evictSymArgs, List.map]
      rw [symVal_var_eval env 0 .i8 bSt rfl hTr0,
          symVal_var_eval env 1 .i32 bComp rfl hTr1,
          symVal_var_eval env 2 .i32 bTot rfl hTr2,
          symVal_var_eval env 3 .i32 bLead rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_4 (evictSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
    have hTrC3 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := by decide
    have hL0_32 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i32 := by decide
    have hTrC0_32 : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hSEq3 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bSt.toNat = 3) := by
      rw [hTrC3]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL3) hM0 hL3
    have hLEq0 : (SymBool.cmp .eq (.var 3 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bLead.toNat = 0) := by
      rw [hTrC0_32]
      exact symBool_cmp_eq_uint hEv3 (symScalar_lit_eval_uint env .i32 _ hL0_32) hM3 hL0_32
    let ok : Bool :=
      if bSt.toNat = 3 then
        if bTot.toNat ≤ bComp.toNat then decide (bLead.toNat = 0) else false
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeEvict := by
      dsimp only [treeEvict, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNot3 => ?_, fun hIs3 => ?_⟩
      · rw [hSEq3] at hNot3
        have p1 := of_decide_eq_false hNot3
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_false p1]
      · rw [hSEq3] at hIs3
        have p1 := of_decide_eq_true hIs3
        refine ⟨fun hNotGe => ?_, fun hGe => ?_⟩
        · rw [symBool_cmp_ge_uint hEv1 hEv2 hM1 hM2] at hNotGe
          have p2 := of_decide_eq_false hNotGe
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [ite_prop_true p1, ite_prop_false p2]
        · rw [symBool_cmp_ge_uint hEv1 hEv2 hM1 hM2] at hGe
          have p2 := of_decide_eq_true hGe
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hLEq0, ite_prop_true p1, ite_prop_true p2]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeEvict) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIN2IN5Evict bSt.toNat bComp.toNat bTot.toNat bLead.toNat ok := by
      dsimp only [Spec.SatisfiesIN2IN5Evict, ok]
      cases Decidable.em (bSt.toNat = 3) with
      | inr hN3 =>
        rw [ite_prop_false hN3]
        exact ⟨fun h => (by cases h), fun h => False.elim (hN3 h.1)⟩
      | inl h3 =>
        rw [ite_prop_true h3]
        cases Decidable.em (bTot.toNat ≤ bComp.toNat) with
        | inr hNGe =>
          rw [ite_prop_false hNGe]
          exact ⟨fun h => (by cases h), fun h => False.elim (hNGe h.2.1)⟩
        | inl hGe =>
          rw [ite_prop_true hGe]
          exact ⟨fun h => ⟨h3, hGe, of_decide_eq_true h⟩, fun h => decide_eq_true h.2.2⟩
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
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i32, false, b1⟩,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i32, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `can_promote_caught_up_learner` (`body_5`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treePromote : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 16
      (symProgEntry 5 Captured.body_5 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem promote_learner_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.PromoteLearnerContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sLearn, .scalar sLead] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesISF3LearnerPromote sLearn.bits.toNat sLead.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_5 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (bB.toNat ≤ bA.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treePromote := by
      dsimp only [treePromote, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 16) rfl rfl env hVE (t := treePromote) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesISF3LearnerPromote bA.toNat bB.toNat ok :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

/-! ## 6. `migration_within_concurrency_cap` (`body_6`) -/

private theorem migration_cap_iff (k n : Nat) :
    (k ≤ 1 ∨ k * 10 ≤ n) ↔ k ≤ Nat.max 1 (n / 10) := by
  have hMaxDef : Nat.max 1 (n / 10) = if 1 ≤ n / 10 then n / 10 else 1 := rfl
  rw [hMaxDef]
  cases Decidable.em (1 ≤ n / 10) with
  | inl h1 =>
    rw [ite_prop_true h1]
    constructor
    · intro h
      cases h with
      | inl hk1 => exact Nat.le_trans hk1 h1
      | inr hk10 =>
        have hEq : (k * 10) / 10 = k := Nat.mul_div_cancel k (by decide : 0 < 10)
        rw [← hEq]
        exact Nat.div_le_div_right hk10
    · intro hkDiv
      have hMul : k * 10 ≤ (n / 10) * 10 := Nat.mul_le_mul_right 10 hkDiv
      exact Or.inr (Nat.le_trans hMul (Nat.div_mul_le_self n 10))
  | inr h1 =>
    rw [ite_prop_false h1]
    constructor
    · intro h
      cases h with
      | inl hk1 => exact hk1
      | inr hk10 =>
        have hkDiv : k ≤ n / 10 := by
          have hEq : (k * 10) / 10 = k := Nat.mul_div_cancel k (by decide : 0 < 10)
          rw [← hEq]
          exact Nat.div_le_div_right hk10
        have hLt1 : n / 10 < 1 := Nat.lt_of_not_le h1
        exact Nat.le_of_lt (Nat.lt_of_le_of_lt hkDiv hLt1)
    · intro hk1
      exact Or.inl hk1

private noncomputable def twoU32Args : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false)]

private noncomputable def treeMigCap : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 32
      (symProgEntry 6 Captured.body_6 twoU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem migration_cap_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.MigrationCapContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sK, .scalar sN] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesISF4MigrationCap sK.bits.toNat sN.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bK, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bN, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i32, false, bK⟩, .scalar ⟨.i32, false, bN⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bK.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bN.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i32, false, bK⟩
      | _ => .scalar ⟨.i32, false, bN⟩
    have hEv0 := symScalar_var_eval env 0 .i32 bK rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i32 bN rfl hTr1
    have hMap : twoU32Args.map (SymVal.eval env) =
        [.scalar ⟨.i32, false, bK⟩, .scalar ⟨.i32, false, bN⟩] := by
      dsimp only [twoU32Args, List.map]
      rw [symVal_var_eval env 0 .i32 bK rfl hTr0,
          symVal_var_eval env 1 .i32 bN rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_6 (twoU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have h1Lt32 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i32 := by decide
    have h1Tr32 : truncateBitsComp .i32 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by decide
    have h10Lt64 : (BitVec.ofNat 128 10).toNat < intWidthModulus .i64 := by decide
    have h10Tr64 : truncateBitsComp .i64 (BitVec.ofNat 128 10) = BitVec.ofNat 128 10 := by decide
    have hKLe1 : (SymBool.cmp .le (.var 0 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 1)⟩)).eval env =
        decide (bK.toNat ≤ 1) := by
      rw [h1Tr32]; exact symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i32 _ h1Lt32) hM0 h1Lt32
    have hCastK := symScalar_cast_u32_to_u64 hEv0 hM0
    have hCastN := symScalar_cast_u32_to_u64 hEv1 hM1
    have hMK64 : bK.toNat < intWidthModulus .i64 := Nat.lt_trans hM0 (by decide)
    have hMN64 : bN.toNat < intWidthModulus .i64 := Nat.lt_trans hM1 (by decide)
    have hProdLt64 : bK.toNat * 10 < intWidthModulus .i64 := by
      have h1 : bK.toNat * 10 < intWidthModulus .i32 * 10 :=
        Nat.mul_lt_mul_of_pos_right hM0 (by decide)
      exact Nat.lt_trans h1 (by decide)
    have hMulEv : (SymScalar.binOp .mul (.cast .i64 false (.var 0 .i32 false))
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 10)⟩)).eval env =
        ⟨.i64, false, BitVec.ofNat 128 (bK.toNat * 10)⟩ := by
      rw [h10Tr64]
      exact symScalar_mul_uint hCastK (symScalar_lit_eval_uint env .i64 _ h10Lt64)
        hMK64 h10Lt64 hProdLt64
    have hProdToNat : (BitVec.ofNat 128 (bK.toNat * 10)).toNat = bK.toNat * 10 :=
      Nat.mod_eq_of_lt (Nat.lt_trans hProdLt64 (by decide))
    have hProdBvLt : (BitVec.ofNat 128 (bK.toNat * 10)).toNat < intWidthModulus .i64 := by
      rw [hProdToNat]; exact hProdLt64
    let ok : Bool := if bK.toNat ≤ 1 then true else decide (bK.toNat * 10 ≤ bN.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeMigCap := by
      dsimp only [treeMigCap, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hGt1 => ?_, fun hLe1 => ?_⟩
      · rw [hKLe1] at hGt1
        have p1 := of_decide_eq_false hGt1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [symBool_cmp_le_uint hMulEv hCastN hProdBvLt hMN64, hProdToNat, ite_prop_false p1]
      · rw [hKLe1] at hLe1
        have p1 := of_decide_eq_true hLe1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [ite_prop_true p1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeMigCap) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesISF4MigrationCap bK.toNat bN.toNat ok := by
      dsimp only [Spec.SatisfiesISF4MigrationCap, ok]
      rw [← migration_cap_iff bK.toNat bN.toNat]
      cases Decidable.em (bK.toNat ≤ 1) with
      | inl hLe =>
        rw [ite_prop_true hLe]
        exact ⟨fun _ => Or.inl hLe, fun _ => rfl⟩
      | inr hNotLe =>
        rw [ite_prop_false hNotLe]
        exact ⟨fun h => Or.inr (of_decide_eq_true h),
               fun h => by
                 cases h with
                 | inl h1 => exact False.elim (hNotLe h1)
                 | inr h2 => exact decide_eq_true h2⟩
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

/-! ## 7. `voter_removal_keeps_floor` (`body_7`) -/

private noncomputable def treeRemovalFloor : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 16
      (symProgEntry 7 Captured.body_7 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem removal_floor_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.RemovalFloorContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sHealthy, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIN3RemovalFloor sHealthy.bits.toNat sRf.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_7 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (bB.toNat ≤ bA.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeRemovalFloor := by
      dsimp only [treeRemovalFloor, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 16) rfl rfl env hVE (t := treeRemovalFloor) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIN3RemovalFloor bA.toNat bB.toNat ok :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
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

public theorem verify : Expected.claim := by
  have h0 := can_drain_proof
  have h1 := node_transition_proof
  have h23 := eligibility_proofs
  have h4 := can_evict_proof
  have h5 := promote_learner_proof
  have h6 := migration_cap_proof
  have h7 := removal_floor_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h23.2.2.1, h23.2.2.2, h4.2, h5.2, h6.2, h7.2⟩⟩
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
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => h23.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => h23.2.1 args hV⟩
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
