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
    have hEq : Int.ofNat b1.toNat = Int.ofNat b2.toNat := congrArg Int.ofNat (of_decide_eq_true hCmp)
    exact int_beq_iff_eq.mpr hEq
  | false =>
    have hNe : b1.toNat ≠ b2.toNat := of_decide_eq_false hCmp
    cases hBeq : (Int.ofNat b1.toNat == Int.ofNat b2.toNat) with
    | false => rfl
    | true => exact False.elim (hNe (Int.ofNat.inj (int_beq_iff_eq.mp hBeq)))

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

/-! ## 1. `shard_code_accepts_writes` (`I-O6` / `F-O6`, `body_0`) -/

private noncomputable def u8SymArgs : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeAccepts : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 32
      (symProgEntry 0 Captured.body_0 u8SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem shard_accepts_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.ShardAcceptsWritesContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ accepts : Bool,
          Spec.SatisfiesIO6 sCode.bits.toNat accepts ∧
          Behavior ep q (.returned ⟨.bool accepts, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool accepts, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨bCode, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, bCode⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCode.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, bCode⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bCode rfl hTr0
    have hMap : u8SymArgs.map (SymVal.eval env) = [.scalar ⟨.i8, false, bCode⟩] := by
      dsimp only [u8SymArgs, List.map]
      rw [symVal_var_eval env 0 .i8 bCode rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_0 (u8SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have h0Lt : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
    have h3Lt : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
    have h4Lt : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
    have h0Tr : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have h3Tr : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := by decide
    have h4Tr : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := by decide
    have hC0 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (bCode.toNat = 0) := by
      rw [h0Tr]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ h0Lt) hM0 h0Lt
    have hC3 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bCode.toNat = 3) := by
      rw [h3Tr]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ h3Lt) hM0 h3Lt
    have hC4 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bCode.toNat = 4) := by
      rw [h4Tr]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ h4Lt) hM0 h4Lt
    let accepts : Bool := decide (bCode.toNat = 0 ∨ bCode.toNat = 3 ∨ bCode.toNat = 4)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool accepts) treeAccepts := by
      dsimp only [treeAccepts, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNe0 => ?_, fun hEq0 => ?_⟩
      · rw [hC0] at hNe0
        have hN0 : bCode.toNat ≠ 0 := of_decide_eq_false hNe0
        refine ⟨fun hNe3 => ?_, fun hEq3 => ?_⟩
        · rw [hC3] at hNe3
          have hN3 : bCode.toNat ≠ 3 := of_decide_eq_false hNe3
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, accepts]
          rw [hC4]
          cases Decidable.em (bCode.toNat = 4) with
          | inl h4 => rw [decide_eq_true h4, decide_eq_true (Or.inr (Or.inr h4))]
          | inr hN4 =>
            rw [decide_eq_false hN4,
                decide_eq_false (fun h => by cases h with | inl h => exact hN0 h | inr h => cases h with | inl h => exact hN3 h | inr h => exact hN4 h)]
        · rw [hC3] at hEq3
          have h3 : bCode.toNat = 3 := of_decide_eq_true hEq3
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, accepts]
          rw [decide_eq_true (Or.inr (Or.inl h3))]
      · rw [hC0] at hEq0
        have h0 : bCode.toNat = 0 := of_decide_eq_true hEq0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, accepts]
        rw [decide_eq_true (Or.inl h0)]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeAccepts) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIO6 bCode.toNat accepts := by
      dsimp only [Spec.SatisfiesIO6, accepts]
      refine ⟨fun h6 => ?_, fun hRej => ?_, ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩⟩
      · rw [h6]; decide
      · cases hRej with
        | inl h1 => rw [h1]; decide
        | inr hRest => cases hRest with
          | inl h2 => rw [h2]; decide
          | inr h5 => rw [h5]; decide
    exact ⟨hRes.1, hRes.2.2.1, accepts, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `shard_code_is_busy` (`F-O6`, `body_1`) -/

private noncomputable def treeBusy : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 u8SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem shard_busy_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.ShardIsBusyContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ busy : Bool,
          Spec.SatisfiesFO6Busy sCode.bits.toNat busy ∧
          Behavior ep q (.returned ⟨.bool busy, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool busy, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨bCode, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, bCode⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCode.toNat < intWidthModulus .i8 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, bCode⟩
    have hEv0 := symScalar_var_eval env 0 .i8 bCode rfl hTr0
    have hMap : u8SymArgs.map (SymVal.eval env) = [.scalar ⟨.i8, false, bCode⟩] := by
      dsimp only [u8SymArgs, List.map]
      rw [symVal_var_eval env 0 .i8 bCode rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_1 (u8SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have h3Lt : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
    have h4Lt : (BitVec.ofNat 128 4).toNat < intWidthModulus .i8 := by decide
    have h3Tr : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := by decide
    have h4Tr : truncateBitsComp .i8 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := by decide
    have hC3 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 3)⟩)).eval env =
        decide (bCode.toNat = 3) := by
      rw [h3Tr]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ h3Lt) hM0 h3Lt
    have hC4 : (SymBool.cmp .eq (.var 0 .i8 false)
        (.lit ⟨.i8, false, truncateBitsComp .i8 (BitVec.ofNat 128 4)⟩)).eval env =
        decide (bCode.toNat = 4) := by
      rw [h4Tr]; exact symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ h4Lt) hM0 h4Lt
    let busy : Bool := decide (bCode.toNat = 3 ∨ bCode.toNat = 4)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool busy) treeBusy := by
      dsimp only [treeBusy, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNe3 => ?_, fun hEq3 => ?_⟩
      · rw [hC3] at hNe3
        have hN3 : bCode.toNat ≠ 3 := of_decide_eq_false hNe3
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, busy]
        rw [hC4]
        cases Decidable.em (bCode.toNat = 4) with
        | inl h4 => rw [decide_eq_true h4, decide_eq_true (Or.inr h4)]
        | inr hN4 =>
          rw [decide_eq_false hN4,
              decide_eq_false (fun h => by cases h with | inl h => exact hN3 h | inr h => exact hN4 h)]
      · rw [hC3] at hEq3
        have h3 : bCode.toNat = 3 := of_decide_eq_true hEq3
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, busy]
        rw [decide_eq_true (Or.inl h3)]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeBusy) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesFO6Busy bCode.toNat busy :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, busy, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `is_delta_gc_eligible` (`I-L4` & `I-A4`, `body_2`) -/

private noncomputable def gcSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeGc : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 gcSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem watermark_gc_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.WatermarkGcContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sSeq, .scalar sNfs, .scalar sS3, .scalar sAudit] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ eligible : Bool,
          Spec.SatisfiesIL4AndIA4
            sSeq.bits.toNat sNfs.bits.toNat sS3.bits.toNat sAudit.bits.toNat
            eligible ∧
          Behavior ep q (.returned ⟨.bool eligible, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool eligible, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bSeq, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bNfs, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bS3, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bAud, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bSeq⟩, .scalar ⟨.i64, false, bNfs⟩,
        .scalar ⟨.i64, false, bS3⟩, .scalar ⟨.i64, false, bAud⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bSeq.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bNfs.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bS3.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    have hM3 : bAud.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bSeq⟩
      | 1 => .scalar ⟨.i64, false, bNfs⟩
      | 2 => .scalar ⟨.i64, false, bS3⟩
      | _ => .scalar ⟨.i64, false, bAud⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bSeq rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bNfs rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bS3 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bAud rfl hTr3
    have hMap : gcSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bSeq⟩, .scalar ⟨.i64, false, bNfs⟩,
        .scalar ⟨.i64, false, bS3⟩, .scalar ⟨.i64, false, bAud⟩] := by
      dsimp only [gcSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bSeq rfl hTr0,
          symVal_var_eval env 1 .i64 bNfs rfl hTr1,
          symVal_var_eval env 2 .i64 bS3 rfl hTr2,
          symVal_var_eval env 3 .i64 bAud rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_2 (gcSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let gcBound :=
      if bNfs.toNat ≤ bS3.toNat then
        if bNfs.toNat ≤ bAud.toNat then bNfs.toNat else bAud.toNat
      else
        if bS3.toNat ≤ bAud.toNat then bS3.toNat else bAud.toNat
    let eligible : Bool := decide (bSeq.toNat < gcBound)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool eligible) treeGc := by
      dsimp only [treeGc, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLe1 => ?_, fun hLe1 => ?_⟩
      · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at hNotLe1
        have hNfsGtS3 : ¬ (bNfs.toNat ≤ bS3.toNat) := of_decide_eq_false hNotLe1
        refine ⟨fun hNotLe2 => ?_, fun hLe2 => ?_⟩
        · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hNotLe2
          have hS3GtAud : ¬ (bS3.toNat ≤ bAud.toNat) := of_decide_eq_false hNotLe2
          refine ⟨rfl, ?_⟩
          have hGb : gcBound = bAud.toNat := by
            dsimp only [gcBound]; rw [ite_prop_false hNfsGtS3, ite_prop_false hS3GtAud]
          dsimp only [SymVal.eval, eligible]
          rw [symBool_cmp_lt_uint hEv0 hEv3 hM0 hM3, hGb]
        · rw [symBool_cmp_le_uint hEv2 hEv3 hM2 hM3] at hLe2
          have hS3LeAud : bS3.toNat ≤ bAud.toNat := of_decide_eq_true hLe2
          refine ⟨rfl, ?_⟩
          have hGb : gcBound = bS3.toNat := by
            dsimp only [gcBound]; rw [ite_prop_false hNfsGtS3, ite_prop_true hS3LeAud]
          dsimp only [SymVal.eval, eligible]
          rw [symBool_cmp_lt_uint hEv0 hEv2 hM0 hM2, hGb]
      · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at hLe1
        have hNfsLeS3 : bNfs.toNat ≤ bS3.toNat := of_decide_eq_true hLe1
        refine ⟨fun hNotLe2 => ?_, fun hLe2 => ?_⟩
        · rw [symBool_cmp_le_uint hEv1 hEv3 hM1 hM3] at hNotLe2
          have hNfsGtAud : ¬ (bNfs.toNat ≤ bAud.toNat) := of_decide_eq_false hNotLe2
          refine ⟨rfl, ?_⟩
          have hGb : gcBound = bAud.toNat := by
            dsimp only [gcBound]; rw [ite_prop_true hNfsLeS3, ite_prop_false hNfsGtAud]
          dsimp only [SymVal.eval, eligible]
          rw [symBool_cmp_lt_uint hEv0 hEv3 hM0 hM3, hGb]
        · rw [symBool_cmp_le_uint hEv1 hEv3 hM1 hM3] at hLe2
          have hNfsLeAud : bNfs.toNat ≤ bAud.toNat := of_decide_eq_true hLe2
          refine ⟨rfl, ?_⟩
          have hGb : gcBound = bNfs.toNat := by
            dsimp only [gcBound]; rw [ite_prop_true hNfsLeS3, ite_prop_true hNfsLeAud]
          dsimp only [SymVal.eval, eligible]
          rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1, hGb]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeGc) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hBoundIff : bSeq.toNat < gcBound ↔
        (bSeq.toNat < bNfs.toNat ∧ bSeq.toNat < bS3.toNat ∧ bSeq.toNat < bAud.toNat) := by
      cases Decidable.em (bNfs.toNat ≤ bS3.toNat) with
      | inl h1 =>
        cases Decidable.em (bNfs.toNat ≤ bAud.toNat) with
        | inl h2 =>
          have hGb : gcBound = bNfs.toNat := by
            dsimp only [gcBound]; rw [ite_prop_true h1, ite_prop_true h2]
          rw [hGb]
          exact ⟨fun h => ⟨h, Nat.lt_of_lt_of_le h h1, Nat.lt_of_lt_of_le h h2⟩, fun h => h.1⟩
        | inr h2 =>
          have hGb : gcBound = bAud.toNat := by
            dsimp only [gcBound]; rw [ite_prop_true h1, ite_prop_false h2]
          rw [hGb]
          have hAudLe : bAud.toNat ≤ bNfs.toNat := Nat.le_of_lt (Nat.lt_of_not_le h2)
          exact ⟨fun h => ⟨Nat.lt_of_lt_of_le h hAudLe, Nat.lt_of_lt_of_le h (Nat.le_trans hAudLe h1), h⟩,
                 fun h => h.2.2⟩
      | inr h1 =>
        have hS3Le : bS3.toNat ≤ bNfs.toNat := Nat.le_of_lt (Nat.lt_of_not_le h1)
        cases Decidable.em (bS3.toNat ≤ bAud.toNat) with
        | inl h2 =>
          have hGb : gcBound = bS3.toNat := by
            dsimp only [gcBound]; rw [ite_prop_false h1, ite_prop_true h2]
          rw [hGb]
          exact ⟨fun h => ⟨Nat.lt_of_lt_of_le h hS3Le, h, Nat.lt_of_lt_of_le h h2⟩, fun h => h.2.1⟩
        | inr h2 =>
          have hGb : gcBound = bAud.toNat := by
            dsimp only [gcBound]; rw [ite_prop_false h1, ite_prop_false h2]
          rw [hGb]
          have hAudLe : bAud.toNat ≤ bS3.toNat := Nat.le_of_lt (Nat.lt_of_not_le h2)
          exact ⟨fun h => ⟨Nat.lt_of_lt_of_le h (Nat.le_trans hAudLe hS3Le), Nat.lt_of_lt_of_le h hAudLe, h⟩,
                 fun h => h.2.2⟩
    have hSat : Spec.SatisfiesIL4AndIA4
        bSeq.toNat bNfs.toNat bS3.toNat bAud.toNat eligible := by
      dsimp only [Spec.SatisfiesIL4AndIA4, eligible]
      refine ⟨?_, ?_⟩
      · exact ⟨fun h => hBoundIff.mp (of_decide_eq_true h),
               fun h => decide_eq_true (hBoundIff.mpr h)⟩
      · intro hBlock
        apply decide_eq_false
        intro hLt
        have hAll := hBoundIff.mp hLt
        cases hBlock with
        | inl h => exact Nat.not_lt_of_ge h hAll.1
        | inr hRest =>
          cases hRest with
          | inl h => exact Nat.not_lt_of_ge h hAll.2.1
          | inr h => exact Nat.not_lt_of_ge h hAll.2.2
    exact ⟨hRes.1, hRes.2.2.1, eligible, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `is_consumer_stalled` (`I-L4`, `body_3`) -/

private noncomputable def stalledSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeStalled : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 stalledSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem consumer_stalled_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.ConsumerStalledContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sCons, .scalar sMax, .scalar sThresh] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ stalled : Bool,
          Spec.SatisfiesIL4Stalled
            sCons.bits.toNat sMax.bits.toNat sThresh.bits.toNat
            stalled ∧
          Behavior ep q (.returned ⟨.bool stalled, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool stalled, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bCons, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bMax, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bThresh, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bCons⟩,
        .scalar ⟨.i64, false, bMax⟩,
        .scalar ⟨.i64, false, bThresh⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bCons.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bMax.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bThresh.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bCons⟩
      | 1 => .scalar ⟨.i64, false, bMax⟩
      | _ => .scalar ⟨.i64, false, bThresh⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bCons rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bMax rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bThresh rfl hTr2
    have hMap : stalledSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bCons⟩,
        .scalar ⟨.i64, false, bMax⟩,
        .scalar ⟨.i64, false, bThresh⟩] := by
      dsimp only [stalledSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bCons rfl hTr0,
          symVal_var_eval env 1 .i64 bMax rfl hTr1,
          symVal_var_eval env 2 .i64 bThresh rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_3 (stalledSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let stalled : Bool := decide (bCons.toNat + bThresh.toNat < bMax.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool stalled) treeStalled := by
      dsimp only [treeStalled, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLe => ?_, fun hLe => ?_⟩
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hNotLe
        have hConsLt : bCons.toNat < bMax.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotLe)
        have hConsLe : bCons.toNat ≤ bMax.toNat := Nat.le_of_lt hConsLt
        have hDiffLt128 : bMax.toNat - bCons.toNat < Nat.pow 2 128 :=
          Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1) (by decide)
        have hDiffToNat : (BitVec.ofNat 128 (bMax.toNat - bCons.toNat)).toNat =
            bMax.toNat - bCons.toNat := Nat.mod_eq_of_lt hDiffLt128
        have hDiffMod : (BitVec.ofNat 128 (bMax.toNat - bCons.toNat)).toNat <
            intWidthModulus .i64 := by
          rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, stalled]
        rw [symBool_cmp_gt_uint
              (symScalar_sub_uint hEv1 hEv0 hM1 hM0 hConsLe) hEv2 hDiffMod hM2,
            hDiffToNat]
        apply congrArg Val.bool
        cases Decidable.em (bCons.toNat + bThresh.toNat < bMax.toNat) with
        | inl hSumLt =>
          have hSubGt : bThresh.toNat < bMax.toNat - bCons.toNat := by
            have h1 := Nat.sub_lt_sub_right (Nat.le_add_right bCons.toNat bThresh.toNat) hSumLt
            rw [Nat.add_sub_cancel_left] at h1
            exact h1
          rw [decide_eq_true hSubGt, decide_eq_true hSumLt]
        | inr hNotSumLt =>
          have hNotSubGt : ¬ (bThresh.toNat < bMax.toNat - bCons.toNat) := by
            intro hSubGt
            have h1 := Nat.add_lt_add_left hSubGt bCons.toNat
            rw [Nat.add_comm bCons.toNat (bMax.toNat - bCons.toNat), Nat.sub_add_cancel hConsLe] at h1
            exact hNotSumLt h1
          rw [decide_eq_false hNotSubGt, decide_eq_false hNotSumLt]
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hLe
        have hMaxLe : bMax.toNat ≤ bCons.toNat := of_decide_eq_true hLe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, stalled]
        have hNotLt : ¬ (bCons.toNat + bThresh.toNat < bMax.toNat) :=
          Nat.not_lt_of_ge (Nat.le_trans hMaxLe (Nat.le_add_right _ _))
        rw [decide_eq_false hNotLt]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeStalled) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL4Stalled bCons.toNat bMax.toNat bThresh.toNat stalled :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, stalled, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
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

/-! ## 5. `intent_quorum_met` (`I-CS1`, `body_4`) -/

private noncomputable def quorumSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeQuorum : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 64
      (symProgEntry 4 Captured.body_4 quorumSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem intent_quorum_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.IntentQuorumContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sD, .scalar sM, .scalar sV] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ met : Bool,
          Spec.SatisfiesICS1IntentQuorum sD.bits.toNat sM.bits.toNat sV.bits.toNat met ∧
          Behavior ep q (.returned ⟨.bool met, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool met, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bD, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bM, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bV, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bD.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bM.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bV.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bD⟩
      | 1 => .scalar ⟨.i64, false, bM⟩
      | _ => .scalar ⟨.i64, false, bV⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bD rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bM rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bV rfl hTr2
    have hMap : quorumSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      dsimp only [quorumSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bD rfl hTr0,
          symVal_var_eval env 1 .i64 bM rfl hTr1,
          symVal_var_eval env 2 .i64 bV rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_4 (quorumSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let met : Bool := decide (bM.toNat ≤ bD.toNat ∧
      (bV.toNat ≤ bD.toNat ∨ bV.toNat - bD.toNat < bD.toNat))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool met) treeQuorum := by
      dsimp only [treeQuorum, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLt => ?_, fun hLt => ?_⟩
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hNotLt
        have hMle : bM.toNat ≤ bD.toNat := Nat.le_of_not_lt (of_decide_eq_false hNotLt)
        refine ⟨fun hNotLe => ?_, fun hLe => ?_⟩
        · rw [symBool_cmp_le_uint hEv2 hEv0 hM2 hM0] at hNotLe
          have hDlt : bD.toNat < bV.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotLe)
          have hDle : bD.toNat ≤ bV.toNat := Nat.le_of_lt hDlt
          have hDiffLt128 : bV.toNat - bD.toNat < Nat.pow 2 128 :=
            Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2) (by decide)
          have hDiffToNat : (BitVec.ofNat 128 (bV.toNat - bD.toNat)).toNat =
              bV.toNat - bD.toNat := Nat.mod_eq_of_lt hDiffLt128
          have hDiffMod : (BitVec.ofNat 128 (bV.toNat - bD.toNat)).toNat <
              intWidthModulus .i64 := by
            rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, met]
          rw [symBool_cmp_lt_uint
                (symScalar_sub_uint hEv2 hEv0 hM2 hM0 hDle) hEv0 hDiffMod hM0,
              hDiffToNat]
          apply congrArg Val.bool
          have hNotVle : ¬ bV.toNat ≤ bD.toNat := Nat.not_le_of_lt hDlt
          cases Decidable.em (bV.toNat - bD.toNat < bD.toNat) with
          | inl hS =>
            rw [decide_eq_true hS, decide_eq_true ⟨hMle, Or.inr hS⟩]
          | inr hS =>
            rw [decide_eq_false hS]
            refine (decide_eq_false ?_).symm
            intro h
            cases h.2 with
            | inl h2 => exact hNotVle h2
            | inr h2 => exact hS h2
        · rw [symBool_cmp_le_uint hEv2 hEv0 hM2 hM0] at hLe
          have hVle : bV.toNat ≤ bD.toNat := of_decide_eq_true hLe
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, met]
          rw [decide_eq_true ⟨hMle, Or.inl hVle⟩]
      · rw [symBool_cmp_lt_uint hEv0 hEv1 hM0 hM1] at hLt
        have hDltM : bD.toNat < bM.toNat := of_decide_eq_true hLt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, met]
        rw [decide_eq_false (fun h => Nat.lt_irrefl _ (Nat.lt_of_lt_of_le hDltM h.1))]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeQuorum) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICS1IntentQuorum bD.toNat bM.toNat bV.toNat met :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, met, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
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

/-! ## 6. `watermark_admits` (`I-X3`, `body_5`) -/

private noncomputable def admitsSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeAdmits : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 admitsSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem watermark_admits_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.WatermarkAdmitsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sD, .scalar sM, .scalar sV] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ met : Bool,
          Spec.SatisfiesIX3Admits sD.bits.toNat sM.bits.toNat sV.bits.toNat met ∧
          Behavior ep q (.returned ⟨.bool met, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool met, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bD, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bM, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bV, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bD.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bM.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bV.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bD⟩
      | 1 => .scalar ⟨.i64, false, bM⟩
      | _ => .scalar ⟨.i64, false, bV⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bD rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bM rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bV rfl hTr2
    have hMap : admitsSymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bD⟩,
        .scalar ⟨.i64, false, bM⟩,
        .scalar ⟨.i64, false, bV⟩] := by
      dsimp only [admitsSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bD rfl hTr0,
          symVal_var_eval env 1 .i64 bM rfl hTr1,
          symVal_var_eval env 2 .i64 bV rfl hTr2]
    have hVE : ValidEntryArgs Captured.body_5 (admitsSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let met : Bool := decide (bM.toNat < bD.toNat ∧ bD.toNat ≤ bV.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool met) treeAdmits := by
      dsimp only [treeAdmits, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotLe => ?_, fun hLe => ?_⟩
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hNotLe
        have hCurLt : bM.toNat < bD.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotLe)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, met]
        rw [symBool_cmp_le_uint hEv0 hEv2 hM0 hM2]
        apply congrArg Val.bool
        cases Decidable.em (bD.toNat ≤ bV.toNat) with
        | inl hP => rw [decide_eq_true hP, decide_eq_true ⟨hCurLt, hP⟩]
        | inr hP => rw [decide_eq_false hP, decide_eq_false (fun h => hP h.2)]
      · rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1] at hLe
        have hCLe : bD.toNat ≤ bM.toNat := of_decide_eq_true hLe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, met]
        rw [decide_eq_false (fun h => Nat.lt_irrefl _ (Nat.lt_of_lt_of_le h.1 hCLe))]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeAdmits) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIX3Admits bD.toNat bM.toNat bV.toNat met :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes.1, hRes.2.2.1, met, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 7. `chunk_tombstones` (`I-C2`, `body_6`) -/

private noncomputable def tombArgs : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeTomb : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 32
      (symProgEntry 6 Captured.body_6 tombArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem chunk_tombstones_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.ChunkTombstoneContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sRc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ tomb : Bool,
          Spec.SatisfiesIC2Tombstone sRc.bits.toNat tomb ∧
          Behavior ep q (.returned ⟨.bool tomb, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool tomb, ⟨[]⟩⟩)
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
    have hMap : tombArgs.map (SymVal.eval env) = [.scalar ⟨.i64, false, b0⟩] := by
      dsimp only [tombArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_6 (tombArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let tomb : Bool := decide (b0.toNat = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool tomb) treeTomb := by
      dsimp only [treeTomb, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr1_8 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval]
      rw [hTr1_8, hEq1, hBv1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeTomb) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC2Tombstone b0.toNat tomb := by
      dsimp only [Spec.SatisfiesIC2Tombstone, tomb]
      exact ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, tomb, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `split_admits` (`I-O6`, `ADR-034` §5, `body_7`) -/

private noncomputable def splitArgs : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeSplit : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 32
      (symProgEntry 7 Captured.body_7 splitArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem split_admits_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.SplitAdmitsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ adm : Bool,
          Spec.SatisfiesSplitAdmits sCode.bits.toNat adm ∧
          Behavior ep q (.returned ⟨.bool adm, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool adm, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    have hArgsEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun _ => .scalar ⟨.i8, false, b0⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hMap : splitArgs.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [splitArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_7 (splitArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let adm : Bool := decide (b0.toNat = 0)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool adm) treeSplit := by
      dsimp only [treeSplit, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hBv1 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval]
      rw [hTr1_8, hEq1, hBv1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSplit) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesSplitAdmits b0.toNat adm := by
      dsimp only [Spec.SatisfiesSplitAdmits, adm]
      refine ⟨fun h6 => decide_eq_false (fun h0 => ?_),
        fun h34 => decide_eq_false (fun h0 => ?_), of_decide_eq_true, decide_eq_true⟩
      · rw [h6] at h0; cases h0
      · cases h34 with
        | inl h3 => rw [h3] at h0; cases h0
        | inr h4 => rw [h4] at h0; cases h0
    exact ⟨hRes.1, hRes.2.2.1, adm, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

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

/-! ## 9. `next_delta_sequence` (`I-L3`, `body_8`) -/

private noncomputable def oneU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false)]

private noncomputable def treeNextDeltaSeq : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 48
      (symProgEntry 8 Captured.body_8 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem next_delta_seq_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.NextDeltaSeqContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sTip] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          Spec.SatisfiesIL3NextSeq sTip.bits.toNat sNext.bits.toNat ∧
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
    have hVE : ValidEntryArgs Captured.body_8 (oneU64Args.map (SymVal.eval env)) := by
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
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .scalar sNext) treeNextDeltaSeq := by
      dsimp only [treeNextDeltaSeq, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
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
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeNextDeltaSeq) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL3NextSeq b0.toNat sNext.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIL3NextSeq, outNat]
      refine ⟨fun hLt => ?_, fun hEq => ?_⟩
      · rw [ite_prop_true (decide_eq_true hLt)]
        exact ⟨rfl, Nat.lt_succ_self _⟩
      · rw [hEq, ite_prop_false (by decide)]
    exact ⟨hRes.1, hRes.2.2.1, sNext, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 10. `hydrator_admits` (`I-V2`, `I-CP1`, `body_9`) -/

private noncomputable def hydArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeHyd : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 9) [] 32
      (symProgEntry 9 Captured.body_9 hydArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hydrator_admits_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_9 args →
      WellFormed (entryProgForBody Captured.program 9) { args := args }) ∧
    Spec.HydratorAdmitsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_9 args →
      match args with
      | [.scalar sA, .scalar sS] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 9
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ adm : Bool,
          Spec.SatisfiesIV2Admits sA.bits.toNat sS.bits.toNat adm ∧
          Behavior ep q (.returned ⟨.bool adm, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool adm, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨bA, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bS, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bS⟩] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bA.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bS.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bA⟩
      | _ => .scalar ⟨.i64, false, bS⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bA rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bS rfl hTr1
    have hMap : hydArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bS⟩] := by
      dsimp only [hydArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bA rfl hTr0, symVal_var_eval env 1 .i64 bS rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_9 (hydArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let adm : Bool := decide (bS.toNat = bA.toNat + 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 9) env
        (fun v => v = .bool adm) treeHyd := by
      dsimp only [treeHyd, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1' : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hNotLe => ?_, fun hLe => ?_⟩
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hNotLe
        have hLt : bA.toNat < bS.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotLe)
        have hAle : bA.toNat ≤ bS.toNat := Nat.le_of_lt hLt
        have hDiffLt128 : bS.toNat - bA.toNat < Nat.pow 2 128 :=
          Nat.lt_trans (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1) (by decide)
        have hDiffToNat : (BitVec.ofNat 128 (bS.toNat - bA.toNat)).toNat =
            bS.toNat - bA.toNat := Nat.mod_eq_of_lt hDiffLt128
        have hDiffMod : (BitVec.ofNat 128 (bS.toNat - bA.toNat)).toNat <
            intWidthModulus .i64 := by
          rw [hDiffToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
        have hEq1 := symBool_cmp_eq_uint
          (symScalar_sub_uint hEv1 hEv0 hM1 hM0 hAle)
          (symScalar_lit_eval_uint env .i64 _ hL1) hDiffMod hL1
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, adm]
        rw [hTr1', hEq1, hBv1, hDiffToNat]
        apply congrArg Val.bool
        cases Decidable.em (bS.toNat = bA.toNat + 1) with
        | inl h =>
          have hSub : bS.toNat - bA.toNat = 1 := by rw [h, Nat.add_sub_cancel_left]
          rw [decide_eq_true hSub, decide_eq_true h]
        | inr h =>
          have hSub : ¬ (bS.toNat - bA.toNat = 1) := by
            intro h1
            apply h
            have h2 := Nat.sub_add_cancel hAle
            rw [h1, Nat.add_comm] at h2
            exact h2.symm
          rw [decide_eq_false hSub, decide_eq_false h]
      · rw [symBool_cmp_le_uint hEv1 hEv0 hM1 hM0] at hLe
        have hSle : bS.toNat ≤ bA.toNat := of_decide_eq_true hLe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, adm]
        have hNe : ¬ (bS.toNat = bA.toNat + 1) := by
          intro h
          rw [h] at hSle
          exact Nat.not_succ_le_self _ hSle
        rw [decide_eq_false hNe]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 9)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeHyd) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIV2Admits bA.toNat bS.toNat adm := by
      dsimp only [Spec.SatisfiesIV2Admits, adm]
      exact ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, adm, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨9, Captured.body_9, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨bA, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨bS, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bS⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 11. `intent_follows` (`I-L16`, `body_10`) -/

private noncomputable def followsArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false)]

private noncomputable def treeFollows : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 10) [] 64
      (symProgEntry 10 Captured.body_10 followsArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem intent_follows_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_10 args →
      WellFormed (entryProgForBody Captured.program 10) { args := args }) ∧
    Spec.IntentFollowsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_10 args →
      match args with
      | [.scalar sPm, .scalar sPl, .scalar sPn, .scalar sM, .scalar sL, .scalar sN] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 10
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL16Follows sPm.bits.toNat sPl.bits.toNat sPn.bits.toNat
            sM.bits.toNat sL.bits.toNat sN.bits.toNat ok ∧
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
    let ⟨bPm, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bPl, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bPn, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨bM, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨bL, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨bN, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    have hArgsEq : args = [.scalar ⟨.i64, false, bPm⟩, .scalar ⟨.i64, false, bPl⟩, .scalar ⟨.i64, false, bPn⟩,
        .scalar ⟨.i64, false, bM⟩, .scalar ⟨.i64, false, bL⟩, .scalar ⟨.i64, false, bN⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    have hM5 := toNat_lt_modulus_of_trunc hTr5
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bPm⟩
      | 1 => .scalar ⟨.i64, false, bPl⟩
      | 2 => .scalar ⟨.i64, false, bPn⟩
      | 3 => .scalar ⟨.i64, false, bM⟩
      | 4 => .scalar ⟨.i64, false, bL⟩
      | _ => .scalar ⟨.i64, false, bN⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bPm rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bPl rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bPn rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 bM rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 bL rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 bN rfl hTr5
    have hMap : followsArgs.map (SymVal.eval env) = [.scalar ⟨.i64, false, bPm⟩, .scalar ⟨.i64, false, bPl⟩, .scalar ⟨.i64, false, bPn⟩,
        .scalar ⟨.i64, false, bM⟩, .scalar ⟨.i64, false, bL⟩, .scalar ⟨.i64, false, bN⟩] := by
      dsimp only [followsArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bPm rfl hTr0,
          symVal_var_eval env 1 .i64 bPl rfl hTr1,
          symVal_var_eval env 2 .i64 bPn rfl hTr2,
          symVal_var_eval env 3 .i64 bM rfl hTr3,
          symVal_var_eval env 4 .i64 bL rfl hTr4,
          symVal_var_eval env 5 .i64 bN rfl hTr5]
    have hVE : ValidEntryArgs Captured.body_10 (followsArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (bPm.toNat < bM.toNat ∨ (bPm.toNat = bM.toNat ∧ (bPl.toNat < bL.toNat ∨
      (bPl.toNat = bL.toNat ∧ bPn.toNat < bN.toNat))))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 10) env
        (fun v => v = .bool ok) treeFollows := by
      dsimp only [treeFollows, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNGt => ?_, fun hGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv3 hEv0 hM3 hM0] at hNGt
        have hNGt := of_decide_eq_false hNGt
        refine ⟨fun hNLt => ?_, fun hLt => ?_⟩
        · rw [symBool_cmp_lt_uint hEv3 hEv0 hM3 hM0] at hNLt
          have hEqM : bPm.toNat = bM.toNat :=
            Nat.le_antisymm (Nat.le_of_not_lt (of_decide_eq_false hNLt)) (Nat.le_of_not_lt hNGt)
          refine ⟨fun hNGt2 => ?_, fun hGt2 => ?_⟩
          · rw [symBool_cmp_gt_uint hEv4 hEv1 hM4 hM1] at hNGt2
            have hNGt2 := of_decide_eq_false hNGt2
            refine ⟨fun hNLt2 => ?_, fun hLt2 => ?_⟩
            · rw [symBool_cmp_lt_uint hEv4 hEv1 hM4 hM1] at hNLt2
              have hEqL : bPl.toNat = bL.toNat :=
                Nat.le_antisymm (Nat.le_of_not_lt (of_decide_eq_false hNLt2))
                  (Nat.le_of_not_lt hNGt2)
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [symBool_cmp_gt_uint hEv5 hEv2 hM5 hM2]
              apply congrArg Val.bool
              cases Decidable.em (bPn.toNat < bN.toNat) with
              | inl h =>
                rw [decide_eq_true h, decide_eq_true (Or.inr ⟨hEqM, Or.inr ⟨hEqL, h⟩⟩)]
              | inr h =>
                rw [decide_eq_false h]
                refine (decide_eq_false ?_).symm
                intro hAll
                cases hAll with
                | inl h1 => exact hNGt h1
                | inr h1 =>
                  cases h1.2 with
                  | inl h2 => exact hNGt2 h2
                  | inr h2 => exact h h2.2
            · rw [symBool_cmp_lt_uint hEv4 hEv1 hM4 hM1] at hLt2
              have hLt2 := of_decide_eq_true hLt2
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              refine congrArg Val.bool (decide_eq_false ?_).symm
              intro hAll
              cases hAll with
              | inl h1 => exact hNGt h1
              | inr h1 =>
                cases h1.2 with
                | inl h2 => exact hNGt2 h2
                | inr h2 => exact absurd hLt2 (h2.1 ▸ Nat.lt_irrefl _)
          · rw [symBool_cmp_gt_uint hEv4 hEv1 hM4 hM1] at hGt2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            exact congrArg Val.bool
              (decide_eq_true (Or.inr ⟨hEqM, Or.inl (of_decide_eq_true hGt2)⟩)).symm
        · rw [symBool_cmp_lt_uint hEv3 hEv0 hM3 hM0] at hLt
          have hLt := of_decide_eq_true hLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          refine congrArg Val.bool (decide_eq_false ?_).symm
          intro hAll
          cases hAll with
          | inl h1 => exact hNGt h1
          | inr h1 => exact absurd hLt (h1.1 ▸ Nat.lt_irrefl _)
      · rw [symBool_cmp_gt_uint hEv3 hEv0 hM3 hM0] at hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        exact congrArg Val.bool (decide_eq_true (Or.inl (of_decide_eq_true hGt))).symm
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 10)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeFollows) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL16Follows bPm.toNat bPl.toNat bPn.toNat
        bM.toNat bL.toNat bN.toNat ok := by
      dsimp only [Spec.SatisfiesIL16Follows, ok]
      exact ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨10, Captured.body_10, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨bPm, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨bPl, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨bPn, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨bM, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨bL, hv4, _⟩ := checkVal_int_iff.mp hc4
  let ⟨bN, hv5, _⟩ := checkVal_int_iff.mp hc5
  have hEq : args = [.scalar ⟨.i64, false, bPm⟩, .scalar ⟨.i64, false, bPl⟩, .scalar ⟨.i64, false, bPn⟩,
        .scalar ⟨.i64, false, bM⟩, .scalar ⟨.i64, false, bL⟩, .scalar ⟨.i64, false, bN⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 12. `intent_enters` (`I-L16`, `body_11`) -/

private theorem symBool_var_eval (env : SymEnv) (id : Nat) (b : Bool)
    (hEnv : env id = .bool b) :
    (SymBool.var id).eval env = b := by
  dsimp only [SymBool.eval]
  rw [hEnv]

private noncomputable def entersArgs : List SymVal := [.bool (.var 0), .bool (.var 1)]

private noncomputable def treeEnters : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 11) [] 64
      (symProgEntry 11 Captured.body_11 entersArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem intent_enters_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_11 args →
      WellFormed (entryProgForBody Captured.program 11) { args := args }) ∧
    Spec.IntentEntersContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_11 args →
      match args with
      | [.bool below, .bool inLog] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 11
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL16Enters below inLog ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨below, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨inLog, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.bool below, .bool inLog] := by rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool below
      | _ => .bool inLog
    have e0 := symBool_var_eval env 0 below rfl
    have e1 := symBool_var_eval env 1 inLog rfl
    have hMap : entersArgs.map (SymVal.eval env) = [.bool below, .bool inLog] := rfl
    have hVE : ValidEntryArgs Captured.body_11 (entersArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!below) && (!inLog)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 11) env
        (fun v => v = .bool ok) treeEnters := by
      dsimp only [treeEnters, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hF => ?_, fun hT => ?_⟩
      · rw [e0] at hF
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hF]; rfl
      · rw [e0] at hT
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hT]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 11)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeEnters) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL16Enters below inLog ok := by
      dsimp only [Spec.SatisfiesIL16Enters, ok]
      cases below <;> cases inLog <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨11, Captured.body_11, rfl, by decide, hCore⟩⟩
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

public theorem verify : Expected.claim := by
  have hA := shard_accepts_proof
  have hB := shard_busy_proof
  have hG := watermark_gc_proof
  have hS := consumer_stalled_proof
  have hQ := intent_quorum_proof
  have hW := watermark_admits_proof
  have hT := chunk_tombstones_proof
  have hSp := split_admits_proof
  have hN := next_delta_seq_proof
  have hH := hydrator_admits_proof
  have hF := intent_follows_proof
  have hE := intent_enters_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, ⟨hA.2, hB.2, hG.2, hS.2, hQ.2, hW.2, hT.2, hSp.2, hN.2, hH.2,
    hF.2, hE.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hA.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hB.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hG.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hS.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hQ.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => hW.1 args hV⟩
            | succ d6 =>
              cases d6 with
              | zero =>
                have hEq : Captured.body_6 = body := Option.some.inj hFound
                subst hEq; exact ⟨hFound, by decide, fun args hV _ => hT.1 args hV⟩
              | succ d7 =>
                cases d7 with
                | zero =>
                  have hEq : Captured.body_7 = body := Option.some.inj hFound
                  subst hEq; exact ⟨hFound, by decide, fun args hV _ => hSp.1 args hV⟩
                | succ d8 =>
                  cases d8 with
                  | zero =>
                    have hEq : Captured.body_8 = body := Option.some.inj hFound
                    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hN.1 args hV⟩
                  | succ d9 =>
                    cases d9 with
                    | zero =>
                      have hEq : Captured.body_9 = body := Option.some.inj hFound
                      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hH.1 args hV⟩
                    | succ d10 =>
                      cases d10 with
                      | zero =>
                        have hEq : Captured.body_10 = body := Option.some.inj hFound
                        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hF.1 args hV⟩
                      | succ d11 =>
                        cases d11 with
                        | zero =>
                          have hEq : Captured.body_11 = body := Option.some.inj hFound
                          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hE.1 args hV⟩
                        | succ _ => cases hFound

end Proof
