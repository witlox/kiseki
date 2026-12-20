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

private noncomputable def oneU8Args : List SymVal := [.scalar (.var 0 .i8 false)]

/-! ## 1. `is_ascii_byte` (`body_0`) -/

private noncomputable def treeIsAscii : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 32
      (symProgEntry 0 Captured.body_0 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem is_ascii_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.IsAsciiContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING1Ascii sB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_0 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat ≤ 127)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeIsAscii := by
      dsimp only [treeIsAscii, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL127 : (BitVec.ofNat 128 127).toNat < intWidthModulus .i8 := by decide
      have hBv127 : (BitVec.ofNat 128 127).toNat = 127 := rfl
      have hTr127 : truncateBitsComp .i8 (BitVec.ofNat 128 127) = BitVec.ofNat 128 127 := rfl
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      have hCmp := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL127) hM0 hL127
      rw [hTr127, hCmp, hBv127]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeIsAscii) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING1Ascii b0.toNat ok := ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `is_ascii_lowercase_byte` (`body_1`) -/

private noncomputable def treeIsAsciiLower : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 48
      (symProgEntry 1 Captured.body_1 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem is_ascii_lower_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.IsAsciiLowerContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING1AsciiLower sB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_1 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      (!decide (127 < b0.toNat)) && (decide (b0.toNat < 65) || decide (90 < b0.toNat))
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeIsAsciiLower := by
      dsimp only [treeIsAsciiLower, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL127 : (BitVec.ofNat 128 127).toNat < intWidthModulus .i8 := by decide
      have hL65 : (BitVec.ofNat 128 65).toNat < intWidthModulus .i8 := by decide
      have hL90 : (BitVec.ofNat 128 90).toNat < intWidthModulus .i8 := by decide
      have hBv127 : (BitVec.ofNat 128 127).toNat = 127 := rfl
      have hBv65 : (BitVec.ofNat 128 65).toNat = 65 := rfl
      have hBv90 : (BitVec.ofNat 128 90).toNat = 90 := rfl
      have hTr127 : truncateBitsComp .i8 (BitVec.ofNat 128 127) = BitVec.ofNat 128 127 := rfl
      have hTr65 : truncateBitsComp .i8 (BitVec.ofNat 128 65) = BitVec.ofNat 128 65 := rfl
      have hTr90 : truncateBitsComp .i8 (BitVec.ofNat 128 90) = BitVec.ofNat 128 90 := rfl
      refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
      · have hC127 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL127) hM0 hL127
        rw [hTr127, hC127, hBv127] at hFGt
        refine ⟨fun hFLt => ?_, fun hTLt => ?_⟩
        · have hC65 := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL65) hM0 hL65
          rw [hTr65, hC65, hBv65] at hFLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          have hC90 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL90) hM0 hL90
          rw [hFGt, hFLt, hTr90, hC90, hBv90]; rfl
        · have hC65 := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL65) hM0 hL65
          rw [hTr65, hC65, hBv65] at hTLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFGt, hTLt]; rfl
      · have hC127 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL127) hM0 hL127
        rw [hTr127, hC127, hBv127] at hTGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTGt]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeIsAsciiLower) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING1AsciiLower b0.toNat ok := by
      dsimp only [Spec.SatisfiesING1AsciiLower, ok]
      cases h1 : decide (127 < b0.toNat) with
      | true =>
        exact ⟨fun h => (by cases h),
               fun h => False.elim (Nat.not_lt_of_ge h.1 (of_decide_eq_true h1))⟩
      | false =>
        have hLe127 : b0.toNat ≤ 127 := Nat.le_of_not_lt (of_decide_eq_false h1)
        cases h2 : decide (b0.toNat < 65) with
        | true =>
          exact ⟨fun _ => ⟨hLe127, Or.inl (of_decide_eq_true h2)⟩, fun _ => rfl⟩
        | false =>
          cases h3 : decide (90 < b0.toNat) with
          | true =>
            exact ⟨fun _ => ⟨hLe127, Or.inr (of_decide_eq_true h3)⟩, fun _ => rfl⟩
          | false =>
            refine ⟨fun h => (by cases h), fun h => ?_⟩
            cases h.2 with
            | inl hL => exact False.elim ((of_decide_eq_false h2) hL)
            | inr hR => exact False.elim ((of_decide_eq_false h3) hR)
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. `decode_hex_nibble` (`body_2`) -/

private noncomputable def treeHexNibble : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 80
      (symProgEntry 2 Captured.body_2 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hex_nibble_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.HexNibbleContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesING1HexNibble sB.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_2 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if (decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true then b0.toNat - 48
      else if (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true then b0.toNat - 55
      else if (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true then b0.toNat - 87
      else 255
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOutLtM : outNat < intWidthModulus .i8 := by
      dsimp only [outNat]
      cases hD1 : (decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        cases hD2 : (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          cases hD3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sOut) treeHexNibble := by
      dsimp only [treeHexNibble, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL48 : (BitVec.ofNat 128 48).toNat < intWidthModulus .i8 := by decide
      have hL57 : (BitVec.ofNat 128 57).toNat < intWidthModulus .i8 := by decide
      have hL65 : (BitVec.ofNat 128 65).toNat < intWidthModulus .i8 := by decide
      have hL70 : (BitVec.ofNat 128 70).toNat < intWidthModulus .i8 := by decide
      have hL97 : (BitVec.ofNat 128 97).toNat < intWidthModulus .i8 := by decide
      have hL102 : (BitVec.ofNat 128 102).toNat < intWidthModulus .i8 := by decide
      have hL55 : (BitVec.ofNat 128 55).toNat < intWidthModulus .i8 := by decide
      have hL87 : (BitVec.ofNat 128 87).toNat < intWidthModulus .i8 := by decide
      have hBv48 : (BitVec.ofNat 128 48).toNat = 48 := rfl
      have hBv57 : (BitVec.ofNat 128 57).toNat = 57 := rfl
      have hBv65 : (BitVec.ofNat 128 65).toNat = 65 := rfl
      have hBv70 : (BitVec.ofNat 128 70).toNat = 70 := rfl
      have hBv97 : (BitVec.ofNat 128 97).toNat = 97 := rfl
      have hBv102 : (BitVec.ofNat 128 102).toNat = 102 := rfl
      have hBv55 : (BitVec.ofNat 128 55).toNat = 55 := rfl
      have hBv87 : (BitVec.ofNat 128 87).toNat = 87 := rfl
      have hTr48 : truncateBitsComp .i8 (BitVec.ofNat 128 48) = BitVec.ofNat 128 48 := rfl
      have hTr57 : truncateBitsComp .i8 (BitVec.ofNat 128 57) = BitVec.ofNat 128 57 := rfl
      have hTr65 : truncateBitsComp .i8 (BitVec.ofNat 128 65) = BitVec.ofNat 128 65 := rfl
      have hTr70 : truncateBitsComp .i8 (BitVec.ofNat 128 70) = BitVec.ofNat 128 70 := rfl
      have hTr97 : truncateBitsComp .i8 (BitVec.ofNat 128 97) = BitVec.ofNat 128 97 := rfl
      have hTr102 : truncateBitsComp .i8 (BitVec.ofNat 128 102) = BitVec.ofNat 128 102 := rfl
      have hTr55 : truncateBitsComp .i8 (BitVec.ofNat 128 55) = BitVec.ofNat 128 55 := rfl
      have hTr87 : truncateBitsComp .i8 (BitVec.ofNat 128 87) = BitVec.ofNat 128 87 := rfl
      have hC48 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL48) hM0 hL48
      have hC57 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL57) hM0 hL57
      have hC65 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL65) hM0 hL65
      have hC70 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL70) hM0 hL70
      have hC97 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL97) hM0 hL97
      have hC102 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL102) hM0 hL102
      refine ⟨fun hF48 => ?_, fun hT48 => ?_⟩
      · rw [hTr48, hC48, hBv48] at hF48
        have hN1 : ¬ ((decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true) := by
          rw [hF48]; intro h; cases h
        refine ⟨fun hF65 => ?_, fun hT65 => ?_⟩
        · rw [hTr65, hC65, hBv65] at hF65
          have hN2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
            rw [hF65]; intro h; cases h
          refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
          · rw [hTr97, hC97, hBv97] at hF97
            have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
              rw [hF97]; intro h; cases h
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
            rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
          · rw [hTr97, hC97, hBv97] at hT97
            refine ⟨fun hF102 => ?_, fun hT102 => ?_⟩
            · rw [hTr102, hC102, hBv102] at hF102
              have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                rw [hT97, hF102]; decide
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
            · rw [hTr102, hC102, hBv102] at hT102
              have hY3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true := by
                rw [hT97, hT102]; rfl
              have hLe87 : (BitVec.ofNat 128 87).toNat ≤ b0.toNat :=
                Nat.le_trans (by decide : 87 ≤ 97) (of_decide_eq_true hT97)
              have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL87) hM0 hL87 hLe87
              rw [hBv87] at hSub
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, sOut, outNat]
              rw [hTr87, hSub, ite_prop_false hN1, ite_prop_false hN2, ite_prop_true hY3]
        · rw [hTr65, hC65, hBv65] at hT65
          refine ⟨fun hF70 => ?_, fun hT70 => ?_⟩
          · rw [hTr70, hC70, hBv70] at hF70
            have hN2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
              rw [hT65, hF70]; decide
            refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
            · rw [hTr97, hC97, hBv97] at hF97
              have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                rw [hF97]; intro h; cases h
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
            · rw [hTr97, hC97, hBv97] at hT97
              refine ⟨fun hF102 => ?_, fun hT102 => ?_⟩
              · rw [hTr102, hC102, hBv102] at hF102
                have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                  rw [hT97, hF102]; decide
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
              · rw [hTr102, hC102, hBv102] at hT102
                have hY3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true := by
                  rw [hT97, hT102]; rfl
                have hLe87 : (BitVec.ofNat 128 87).toNat ≤ b0.toNat :=
                  Nat.le_trans (by decide : 87 ≤ 97) (of_decide_eq_true hT97)
                have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL87) hM0 hL87 hLe87
                rw [hBv87] at hSub
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, sOut, outNat]
                rw [hTr87, hSub, ite_prop_false hN1, ite_prop_false hN2, ite_prop_true hY3]
          · rw [hTr70, hC70, hBv70] at hT70
            have hY2 : (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true := by
              rw [hT65, hT70]; rfl
            have hLe55 : (BitVec.ofNat 128 55).toNat ≤ b0.toNat :=
              Nat.le_trans (by decide : 55 ≤ 65) (of_decide_eq_true hT65)
            have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL55) hM0 hL55 hLe55
            rw [hBv55] at hSub
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sOut, outNat]
            rw [hTr55, hSub, ite_prop_false hN1, ite_prop_true hY2]
      · rw [hTr48, hC48, hBv48] at hT48
        refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
        · rw [hTr57, hC57, hBv57] at hF57
          have hN1 : ¬ ((decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true) := by
            rw [hT48, hF57]; decide
          refine ⟨fun hF65 => ?_, fun hT65 => ?_⟩
          · rw [hTr65, hC65, hBv65] at hF65
            have hN2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
              rw [hF65]; intro h; cases h
            refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
            · rw [hTr97, hC97, hBv97] at hF97
              have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                rw [hF97]; intro h; cases h
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
            · rw [hTr97, hC97, hBv97] at hT97
              refine ⟨fun hF102 => ?_, fun hT102 => ?_⟩
              · rw [hTr102, hC102, hBv102] at hF102
                have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                  rw [hT97, hF102]; decide
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
              · rw [hTr102, hC102, hBv102] at hT102
                have hY3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true := by
                  rw [hT97, hT102]; rfl
                have hLe87 : (BitVec.ofNat 128 87).toNat ≤ b0.toNat :=
                  Nat.le_trans (by decide : 87 ≤ 97) (of_decide_eq_true hT97)
                have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL87) hM0 hL87 hLe87
                rw [hBv87] at hSub
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, sOut, outNat]
                rw [hTr87, hSub, ite_prop_false hN1, ite_prop_false hN2, ite_prop_true hY3]
          · rw [hTr65, hC65, hBv65] at hT65
            refine ⟨fun hF70 => ?_, fun hT70 => ?_⟩
            · rw [hTr70, hC70, hBv70] at hF70
              have hN2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
                rw [hT65, hF70]; decide
              refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
              · rw [hTr97, hC97, hBv97] at hF97
                have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                  rw [hF97]; intro h; cases h
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
              · rw [hTr97, hC97, hBv97] at hT97
                refine ⟨fun hF102 => ?_, fun hT102 => ?_⟩
                · rw [hTr102, hC102, hBv102] at hF102
                  have hN3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
                    rw [hT97, hF102]; decide
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                  rw [ite_prop_false hN1, ite_prop_false hN2, ite_prop_false hN3]; rfl
                · rw [hTr102, hC102, hBv102] at hT102
                  have hY3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true := by
                    rw [hT97, hT102]; rfl
                  have hLe87 : (BitVec.ofNat 128 87).toNat ≤ b0.toNat :=
                    Nat.le_trans (by decide : 87 ≤ 97) (of_decide_eq_true hT97)
                  have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL87) hM0 hL87 hLe87
                  rw [hBv87] at hSub
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, sOut, outNat]
                  rw [hTr87, hSub, ite_prop_false hN1, ite_prop_false hN2, ite_prop_true hY3]
            · rw [hTr70, hC70, hBv70] at hT70
              have hY2 : (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true := by
                rw [hT65, hT70]; rfl
              have hLe55 : (BitVec.ofNat 128 55).toNat ≤ b0.toNat :=
                Nat.le_trans (by decide : 55 ≤ 65) (of_decide_eq_true hT65)
              have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL55) hM0 hL55 hLe55
              rw [hBv55] at hSub
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, sOut, outNat]
              rw [hTr55, hSub, ite_prop_false hN1, ite_prop_true hY2]
        · rw [hTr57, hC57, hBv57] at hT57
          have hY1 : (decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true := by
            rw [hT48, hT57]; rfl
          have hLe48 : (BitVec.ofNat 128 48).toNat ≤ b0.toNat := of_decide_eq_true hT48
          have hSub := symScalar_sub_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL48) hM0 hL48 hLe48
          rw [hBv48] at hSub
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat]
          rw [hTr48, hSub, ite_prop_true hY1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeHexNibble) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING1HexNibble b0.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesING1HexNibble, outNat]
      refine ⟨fun ⟨hLo, hHi⟩ => ?_, fun ⟨hLo, hHi⟩ => ?_, fun ⟨hLo, hHi⟩ => ?_, fun ⟨hN1, hN2, hN3⟩ => ?_⟩
      · have hY1 : (decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true := by
          rw [decide_eq_true hLo, decide_eq_true hHi]; rfl
        rw [ite_prop_true hY1]
        have hSubLe : b0.toNat - 48 ≤ 57 - 48 := Nat.sub_le_sub_right hHi 48
        exact ⟨rfl, Nat.lt_of_le_of_lt hSubLe (by decide : 57 - 48 < 16)⟩
      · have hF1 : ¬ ((decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true) := by
          have hGt57 : ¬ (b0.toNat ≤ 57) := Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 57 < 65) hLo)
          rw [decide_eq_false hGt57, Bool.and_false]; decide
        have hY2 : (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true := by
          rw [decide_eq_true hLo, decide_eq_true hHi]; rfl
        rw [ite_prop_false hF1, ite_prop_true hY2]
        have hSubLe : b0.toNat - 55 ≤ 70 - 55 := Nat.sub_le_sub_right hHi 55
        exact ⟨rfl, Nat.lt_of_le_of_lt hSubLe (by decide : 70 - 55 < 16)⟩
      · have hF1 : ¬ ((decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true) := by
          have hGt57 : ¬ (b0.toNat ≤ 57) := Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 57 < 97) hLo)
          rw [decide_eq_false hGt57, Bool.and_false]; decide
        have hF2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
          have hGt70 : ¬ (b0.toNat ≤ 70) := Nat.not_le_of_gt (Nat.lt_of_lt_of_le (by decide : 70 < 97) hLo)
          rw [decide_eq_false hGt70, Bool.and_false]; decide
        have hY3 : (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true := by
          rw [decide_eq_true hLo, decide_eq_true hHi]; rfl
        rw [ite_prop_false hF1, ite_prop_false hF2, ite_prop_true hY3]
        have hSubLe : b0.toNat - 87 ≤ 102 - 87 := Nat.sub_le_sub_right hHi 87
        exact ⟨rfl, Nat.lt_of_le_of_lt hSubLe (by decide : 102 - 87 < 16)⟩
      · have hF1 : ¬ ((decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) = true) := by
          intro h
          cases hA : decide (48 ≤ b0.toNat) with
          | false => rw [hA] at h; cases h
          | true =>
            cases hB : decide (b0.toNat ≤ 57) with
            | false => rw [hA, hB] at h; cases h
            | true => exact hN1 ⟨of_decide_eq_true hA, of_decide_eq_true hB⟩
        have hF2 : ¬ ((decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 70)) = true) := by
          intro h
          cases hA : decide (65 ≤ b0.toNat) with
          | false => rw [hA] at h; cases h
          | true =>
            cases hB : decide (b0.toNat ≤ 70) with
            | false => rw [hA, hB] at h; cases h
            | true => exact hN2 ⟨of_decide_eq_true hA, of_decide_eq_true hB⟩
        have hF3 : ¬ ((decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 102)) = true) := by
          intro h
          cases hA : decide (97 ≤ b0.toNat) with
          | false => rw [hA] at h; cases h
          | true =>
            cases hB : decide (b0.toNat ≤ 102) with
            | false => rw [hA, hB] at h; cases h
            | true => exact hN3 ⟨of_decide_eq_true hA, of_decide_eq_true hB⟩
        rw [ite_prop_false hF1, ite_prop_false hF2, ite_prop_false hF3]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `is_rfc3986_unreserved_byte` (`body_3`) -/

private noncomputable def treeUnreserved : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 96
      (symProgEntry 3 Captured.body_3 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem unreserved_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.UnreservedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ unres : Bool,
          Spec.SatisfiesING1Unreserved sB.bits.toNat unres ∧
          Behavior ep q (.returned ⟨.bool unres, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool unres, ⟨[]⟩⟩)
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
    have hMap : oneU8Args.map (SymVal.eval env) = [.scalar ⟨.i8, false, b0⟩] := by
      dsimp only [oneU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0]
    have hVE : ValidEntryArgs Captured.body_3 (oneU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let unres : Bool :=
      (decide (65 ≤ b0.toNat) && decide (b0.toNat ≤ 90)) ||
      (decide (97 ≤ b0.toNat) && decide (b0.toNat ≤ 122)) ||
      (decide (48 ≤ b0.toNat) && decide (b0.toNat ≤ 57)) ||
      decide (b0.toNat = 45) || decide (b0.toNat = 46) ||
      decide (b0.toNat = 95) || decide (b0.toNat = 126)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool unres) treeUnreserved := by
      dsimp only [treeUnreserved, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL65 : (BitVec.ofNat 128 65).toNat < intWidthModulus .i8 := by decide
      have hL90 : (BitVec.ofNat 128 90).toNat < intWidthModulus .i8 := by decide
      have hL97 : (BitVec.ofNat 128 97).toNat < intWidthModulus .i8 := by decide
      have hL122 : (BitVec.ofNat 128 122).toNat < intWidthModulus .i8 := by decide
      have hL48 : (BitVec.ofNat 128 48).toNat < intWidthModulus .i8 := by decide
      have hL57 : (BitVec.ofNat 128 57).toNat < intWidthModulus .i8 := by decide
      have hL45 : (BitVec.ofNat 128 45).toNat < intWidthModulus .i8 := by decide
      have hL46 : (BitVec.ofNat 128 46).toNat < intWidthModulus .i8 := by decide
      have hL95 : (BitVec.ofNat 128 95).toNat < intWidthModulus .i8 := by decide
      have hL126 : (BitVec.ofNat 128 126).toNat < intWidthModulus .i8 := by decide
      have hBv65 : (BitVec.ofNat 128 65).toNat = 65 := rfl
      have hBv90 : (BitVec.ofNat 128 90).toNat = 90 := rfl
      have hBv97 : (BitVec.ofNat 128 97).toNat = 97 := rfl
      have hBv122 : (BitVec.ofNat 128 122).toNat = 122 := rfl
      have hBv48 : (BitVec.ofNat 128 48).toNat = 48 := rfl
      have hBv57 : (BitVec.ofNat 128 57).toNat = 57 := rfl
      have hBv45 : (BitVec.ofNat 128 45).toNat = 45 := rfl
      have hBv46 : (BitVec.ofNat 128 46).toNat = 46 := rfl
      have hBv95 : (BitVec.ofNat 128 95).toNat = 95 := rfl
      have hBv126 : (BitVec.ofNat 128 126).toNat = 126 := rfl
      have hTr65 : truncateBitsComp .i8 (BitVec.ofNat 128 65) = BitVec.ofNat 128 65 := rfl
      have hTr90 : truncateBitsComp .i8 (BitVec.ofNat 128 90) = BitVec.ofNat 128 90 := rfl
      have hTr97 : truncateBitsComp .i8 (BitVec.ofNat 128 97) = BitVec.ofNat 128 97 := rfl
      have hTr122 : truncateBitsComp .i8 (BitVec.ofNat 128 122) = BitVec.ofNat 128 122 := rfl
      have hTr48 : truncateBitsComp .i8 (BitVec.ofNat 128 48) = BitVec.ofNat 128 48 := rfl
      have hTr57 : truncateBitsComp .i8 (BitVec.ofNat 128 57) = BitVec.ofNat 128 57 := rfl
      have hTr45 : truncateBitsComp .i8 (BitVec.ofNat 128 45) = BitVec.ofNat 128 45 := rfl
      have hTr46 : truncateBitsComp .i8 (BitVec.ofNat 128 46) = BitVec.ofNat 128 46 := rfl
      have hTr95 : truncateBitsComp .i8 (BitVec.ofNat 128 95) = BitVec.ofNat 128 95 := rfl
      have hTr126 : truncateBitsComp .i8 (BitVec.ofNat 128 126) = BitVec.ofNat 128 126 := rfl
      have hC65 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL65) hM0 hL65
      have hC90 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL90) hM0 hL90
      have hC97 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL97) hM0 hL97
      have hC122 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL122) hM0 hL122
      have hC48 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL48) hM0 hL48
      have hC57 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL57) hM0 hL57
      have hE45 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL45) hM0 hL45
      have hE46 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL46) hM0 hL46
      have hE95 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL95) hM0 hL95
      have hE126 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL126) hM0 hL126
      refine ⟨fun hF65 => ?_, fun hT65 => ?_⟩
      · rw [hTr65, hC65, hBv65] at hF65
        refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
        · rw [hTr97, hC97, hBv97] at hF97
          refine ⟨fun hF48 => ?_, fun hT48 => ?_⟩
          · rw [hTr48, hC48, hBv48] at hF48
            refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
            · rw [hTr45, hE45, hBv45] at hF45
              refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
              · rw [hTr46, hE46, hBv46] at hF46
                refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                · rw [hTr95, hE95, hBv95] at hF95
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, unres]
                  rw [hF65, hF97, hF48, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                · rw [hTr95, hE95, hBv95] at hT95
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hF65, hF97, hF48, hF45, hF46, hT95]; rfl
              · rw [hTr46, hE46, hBv46] at hT46
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hF65, hF97, hF48, hF45, hT46]; rfl
            · rw [hTr45, hE45, hBv45] at hT45
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, unres]
              rw [hF65, hF97, hF48, hT45]; rfl
          · rw [hTr48, hC48, hBv48] at hT48
            refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
            · rw [hTr57, hC57, hBv57] at hF57
              refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
              · rw [hTr45, hE45, hBv45] at hF45
                refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                · rw [hTr46, hE46, hBv46] at hF46
                  refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                  · rw [hTr95, hE95, hBv95] at hF95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, unres]
                    rw [hF65, hF97, hT48, hF57, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                  · rw [hTr95, hE95, hBv95] at hT95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hF65, hF97, hT48, hF57, hF45, hF46, hT95]; rfl
                · rw [hTr46, hE46, hBv46] at hT46
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hF65, hF97, hT48, hF57, hF45, hT46]; rfl
              · rw [hTr45, hE45, hBv45] at hT45
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hF65, hF97, hT48, hF57, hT45]; rfl
            · rw [hTr57, hC57, hBv57] at hT57
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, unres]
              rw [hF65, hF97, hT48, hT57]; rfl
        · rw [hTr97, hC97, hBv97] at hT97
          refine ⟨fun hF122 => ?_, fun hT122 => ?_⟩
          · rw [hTr122, hC122, hBv122] at hF122
            refine ⟨fun hF48 => ?_, fun hT48 => ?_⟩
            · rw [hTr48, hC48, hBv48] at hF48
              refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
              · rw [hTr45, hE45, hBv45] at hF45
                refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                · rw [hTr46, hE46, hBv46] at hF46
                  refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                  · rw [hTr95, hE95, hBv95] at hF95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, unres]
                    rw [hF65, hT97, hF122, hF48, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                  · rw [hTr95, hE95, hBv95] at hT95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hF65, hT97, hF122, hF48, hF45, hF46, hT95]; rfl
                · rw [hTr46, hE46, hBv46] at hT46
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hF65, hT97, hF122, hF48, hF45, hT46]; rfl
              · rw [hTr45, hE45, hBv45] at hT45
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hF65, hT97, hF122, hF48, hT45]; rfl
            · rw [hTr48, hC48, hBv48] at hT48
              refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
              · rw [hTr57, hC57, hBv57] at hF57
                refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
                · rw [hTr45, hE45, hBv45] at hF45
                  refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                  · rw [hTr46, hE46, hBv46] at hF46
                    refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                    · rw [hTr95, hE95, hBv95] at hF95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, unres]
                      rw [hF65, hT97, hF122, hT48, hF57, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                    · rw [hTr95, hE95, hBv95] at hT95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymBool.eval, unres]
                      rw [hF65, hT97, hF122, hT48, hF57, hF45, hF46, hT95]; rfl
                  · rw [hTr46, hE46, hBv46] at hT46
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hF65, hT97, hF122, hT48, hF57, hF45, hT46]; rfl
                · rw [hTr45, hE45, hBv45] at hT45
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hF65, hT97, hF122, hT48, hF57, hT45]; rfl
              · rw [hTr57, hC57, hBv57] at hT57
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hF65, hT97, hF122, hT48, hT57]; rfl
          · rw [hTr122, hC122, hBv122] at hT122
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, unres]
            rw [hF65, hT97, hT122]; rfl
      · rw [hTr65, hC65, hBv65] at hT65
        refine ⟨fun hF90 => ?_, fun hT90 => ?_⟩
        · rw [hTr90, hC90, hBv90] at hF90
          refine ⟨fun hF97 => ?_, fun hT97 => ?_⟩
          · rw [hTr97, hC97, hBv97] at hF97
            refine ⟨fun hF48 => ?_, fun hT48 => ?_⟩
            · rw [hTr48, hC48, hBv48] at hF48
              refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
              · rw [hTr45, hE45, hBv45] at hF45
                refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                · rw [hTr46, hE46, hBv46] at hF46
                  refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                  · rw [hTr95, hE95, hBv95] at hF95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, unres]
                    rw [hT65, hF90, hF97, hF48, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                  · rw [hTr95, hE95, hBv95] at hT95
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hT65, hF90, hF97, hF48, hF45, hF46, hT95]; rfl
                · rw [hTr46, hE46, hBv46] at hT46
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hT65, hF90, hF97, hF48, hF45, hT46]; rfl
              · rw [hTr45, hE45, hBv45] at hT45
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hT65, hF90, hF97, hF48, hT45]; rfl
            · rw [hTr48, hC48, hBv48] at hT48
              refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
              · rw [hTr57, hC57, hBv57] at hF57
                refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
                · rw [hTr45, hE45, hBv45] at hF45
                  refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                  · rw [hTr46, hE46, hBv46] at hF46
                    refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                    · rw [hTr95, hE95, hBv95] at hF95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, unres]
                      rw [hT65, hF90, hF97, hT48, hF57, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                    · rw [hTr95, hE95, hBv95] at hT95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymBool.eval, unres]
                      rw [hT65, hF90, hF97, hT48, hF57, hF45, hF46, hT95]; rfl
                  · rw [hTr46, hE46, hBv46] at hT46
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hT65, hF90, hF97, hT48, hF57, hF45, hT46]; rfl
                · rw [hTr45, hE45, hBv45] at hT45
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hT65, hF90, hF97, hT48, hF57, hT45]; rfl
              · rw [hTr57, hC57, hBv57] at hT57
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymBool.eval, unres]
                rw [hT65, hF90, hF97, hT48, hT57]; rfl
          · rw [hTr97, hC97, hBv97] at hT97
            refine ⟨fun hF122 => ?_, fun hT122 => ?_⟩
            · rw [hTr122, hC122, hBv122] at hF122
              refine ⟨fun hF48 => ?_, fun hT48 => ?_⟩
              · rw [hTr48, hC48, hBv48] at hF48
                refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
                · rw [hTr45, hE45, hBv45] at hF45
                  refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                  · rw [hTr46, hE46, hBv46] at hF46
                    refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                    · rw [hTr95, hE95, hBv95] at hF95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, unres]
                      rw [hT65, hF90, hT97, hF122, hF48, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                    · rw [hTr95, hE95, hBv95] at hT95
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymBool.eval, unres]
                      rw [hT65, hF90, hT97, hF122, hF48, hF45, hF46, hT95]; rfl
                  · rw [hTr46, hE46, hBv46] at hT46
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hT65, hF90, hT97, hF122, hF48, hF45, hT46]; rfl
                · rw [hTr45, hE45, hBv45] at hT45
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hT65, hF90, hT97, hF122, hF48, hT45]; rfl
              · rw [hTr48, hC48, hBv48] at hT48
                refine ⟨fun hF57 => ?_, fun hT57 => ?_⟩
                · rw [hTr57, hC57, hBv57] at hF57
                  refine ⟨fun hF45 => ?_, fun hT45 => ?_⟩
                  · rw [hTr45, hE45, hBv45] at hF45
                    refine ⟨fun hF46 => ?_, fun hT46 => ?_⟩
                    · rw [hTr46, hE46, hBv46] at hF46
                      refine ⟨fun hF95 => ?_, fun hT95 => ?_⟩
                      · rw [hTr95, hE95, hBv95] at hF95
                        refine ⟨rfl, ?_⟩
                        dsimp only [SymVal.eval, unres]
                        rw [hT65, hF90, hT97, hF122, hT48, hF57, hF45, hF46, hF95, hTr126, hE126, hBv126]; rfl
                      · rw [hTr95, hE95, hBv95] at hT95
                        refine ⟨rfl, ?_⟩
                        dsimp only [SymVal.eval, SymBool.eval, unres]
                        rw [hT65, hF90, hT97, hF122, hT48, hF57, hF45, hF46, hT95]; rfl
                    · rw [hTr46, hE46, hBv46] at hT46
                      refine ⟨rfl, ?_⟩
                      dsimp only [SymVal.eval, SymBool.eval, unres]
                      rw [hT65, hF90, hT97, hF122, hT48, hF57, hF45, hT46]; rfl
                  · rw [hTr45, hE45, hBv45] at hT45
                    refine ⟨rfl, ?_⟩
                    dsimp only [SymVal.eval, SymBool.eval, unres]
                    rw [hT65, hF90, hT97, hF122, hT48, hF57, hT45]; rfl
                · rw [hTr57, hC57, hBv57] at hT57
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymBool.eval, unres]
                  rw [hT65, hF90, hT97, hF122, hT48, hT57]; rfl
            · rw [hTr122, hC122, hBv122] at hT122
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, unres]
              rw [hT65, hF90, hT97, hT122]; rfl
        · rw [hTr90, hC90, hBv90] at hT90
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, unres]
          rw [hT65, hT90]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeUnreserved) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hAndIff : ∀ (P Q : Prop) [Decidable P] [Decidable Q],
        (decide P && decide Q) = true ↔ (P ∧ Q) := by
      intro P Q _ _
      cases hP : decide P with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false hP) h.1)⟩
      | true =>
        exact ⟨fun hQ => ⟨of_decide_eq_true hP, of_decide_eq_true hQ⟩,
               fun h => decide_eq_true h.2⟩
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
    have hSat : Spec.SatisfiesING1Unreserved b0.toNat unres := by
      dsimp only [Spec.SatisfiesING1Unreserved, unres]
      refine ⟨fun h => ?_, fun h => ?_⟩
      · cases (hOrIff _ _).mp h with
        | inr h7 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (of_decide_eq_true h7))))))
        | inl h16 =>
          cases (hOrIff _ _).mp h16 with
          | inr h6 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h6))))))
          | inl h15 =>
            cases (hOrIff _ _).mp h15 with
            | inr h5 => exact Or.inr (Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h5)))))
            | inl h14 =>
              cases (hOrIff _ _).mp h14 with
              | inr h4 => exact Or.inr (Or.inr (Or.inr (Or.inl (of_decide_eq_true h4))))
              | inl h13 =>
                cases (hOrIff _ _).mp h13 with
                | inr h3 => exact Or.inr (Or.inr (Or.inl ((hAndIff _ _).mp h3)))
                | inl h12 =>
                  cases (hOrIff _ _).mp h12 with
                  | inr h2 => exact Or.inr (Or.inl ((hAndIff _ _).mp h2))
                  | inl h1 => exact Or.inl ((hAndIff _ _).mp h1)
      · cases h with
        | inl h1 =>
          rw [(hAndIff _ _).mpr h1]; rfl
        | inr hRest =>
          cases hRest with
          | inl h2 =>
            rw [(hAndIff _ _).mpr h2, Bool.or_true]; rfl
          | inr hRest2 =>
            cases hRest2 with
            | inl h3 =>
              rw [(hAndIff _ _).mpr h3, Bool.or_true]; rfl
            | inr hRest3 =>
              cases hRest3 with
              | inl h4 =>
                rw [decide_eq_true h4, Bool.or_true]; rfl
              | inr hRest4 =>
                cases hRest4 with
                | inl h5 =>
                  rw [decide_eq_true h5, Bool.or_true]; rfl
                | inr hRest5 =>
                  cases hRest5 with
                  | inl h6 =>
                    rw [decide_eq_true h6, Bool.or_true]; rfl
                  | inr h7 =>
                    rw [decide_eq_true h7, Bool.or_true]
    exact ⟨hRes.1, hRes.2.2.1, unres, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `decoded_percent_byte_admissible` (`body_4`) -/

private noncomputable def percentAdmArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false), .bool (.var 2)]

private noncomputable def treePercentAdm : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 48
      (symProgEntry 4 Captured.body_4 percentAdmArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem percent_adm_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.PercentAdmContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sHi, .scalar sLo, .bool unres] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING1PercentAdm sHi.bits.toNat sLo.bits.toNat unres ok ∧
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
    let ⟨unres, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool unres] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .scalar ⟨.i8, false, b1⟩
      | _ => .bool unres
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i8 b1 rfl hTr1
    have e2 := symBool_var_eval env 2 unres rfl
    have hMap : percentAdmArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool unres] := by
      dsimp only [percentAdmArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_var_eval env 1 .i8 b1 rfl hTr1,
          symVal_bool_var_eval env 2 unres rfl]
    have hVE : ValidEntryArgs Captured.body_4 (percentAdmArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat < 16) && decide (b1.toNat < 16) && (!unres)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treePercentAdm := by
      dsimp only [treePercentAdm, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL16 : (BitVec.ofNat 128 16).toNat < intWidthModulus .i8 := by decide
      have hBv16 : (BitVec.ofNat 128 16).toNat = 16 := rfl
      have hTr16 : truncateBitsComp .i8 (BitVec.ofNat 128 16) = BitVec.ofNat 128 16 := rfl
      refine ⟨fun hFHi => ?_, fun hTHi => ?_⟩
      · have hC0 := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL16) hM0 hL16
        rw [hTr16, hC0, hBv16] at hFHi
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFHi]; rfl
      · have hC0 := symBool_cmp_lt_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL16) hM0 hL16
        rw [hTr16, hC0, hBv16] at hTHi
        refine ⟨fun hFLo => ?_, fun hTLo => ?_⟩
        · have hC1 := symBool_cmp_lt_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL16) hM1 hL16
          rw [hTr16, hC1, hBv16] at hFLo
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTHi, hFLo]; rfl
        · have hC1 := symBool_cmp_lt_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL16) hM1 hL16
          rw [hTr16, hC1, hBv16] at hTLo
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTHi, hTLo]
          exact congrArg (fun x => Val.bool (!x)) e2
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treePercentAdm) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING1PercentAdm b0.toNat b1.toNat unres ok := by
      dsimp only [Spec.SatisfiesING1PercentAdm, ok]
      cases h1 : decide (b0.toNat < 16) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        cases h2 : decide (b1.toNat < 16) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h2) h.2.1)⟩
        | true =>
          cases unres with
          | true =>
            exact ⟨fun h => (by cases h), fun h => (by cases h.2.2)⟩
          | false =>
            exact ⟨fun _ => ⟨of_decide_eq_true h1, of_decide_eq_true h2, rfl⟩, fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨unres, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩, .bool unres] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `tenant_san_count_unique` (`body_5`) -/

private noncomputable def oneU32Args : List SymVal := [.scalar (.var 0 .i32 false)]

private noncomputable def treeSanUnique : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 oneU32Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem san_unique_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.SanUniqueContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sCnt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING21SanUnique sCnt.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_5 (oneU32Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool ok) treeSanUnique := by
      dsimp only [treeSanUnique, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i32 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1 : truncateBitsComp .i32 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      have hCmp := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL1) hM0 hL1
      rw [hTr1, hCmp, hBv1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSanUnique) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING21SanUnique b0.toNat ok := by
      dsimp only [Spec.SatisfiesING21SanUnique, ok]
      refine ⟨fun h0 => ?_, fun h2 => ?_, ⟨of_decide_eq_true, decide_eq_true⟩⟩
      · rw [h0]; rfl
      · exact decide_eq_false (fun h1 => Nat.not_le_of_gt (by rw [h1]; decide : b0.toNat < 2) h2)
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i32, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `idempotency_key_len_valid` (`body_6`) -/

private noncomputable def oneU64Args : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeIdempLen : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 48
      (symProgEntry 6 Captured.body_6 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem idemp_len_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.IdempLenContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sLen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesING1IdempLen sLen.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_6 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (1 ≤ b0.toNat) && decide (b0.toNat ≤ 64)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ok) treeIdempLen := by
      dsimp only [treeIdempLen, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i64 := by decide
      have hL64 : (BitVec.ofNat 128 64).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv64 : (BitVec.ofNat 128 64).toNat = 64 := rfl
      have hTr1 : truncateBitsComp .i64 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr64 : truncateBitsComp .i64 (BitVec.ofNat 128 64) = BitVec.ofNat 128 64 := rfl
      refine ⟨fun hFLo => ?_, fun hTLo => ?_⟩
      · have hC1 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1
        rw [hTr1, hC1, hBv1] at hFLo
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFLo]; rfl
      · have hC1 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL1) hM0 hL1
        rw [hTr1, hC1, hBv1] at hTLo
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        have hC64 := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL64) hM0 hL64
        rw [hTLo, hTr64, hC64, hBv64]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeIdempLen) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesING1IdempLen b0.toNat ok := by
      dsimp only [Spec.SatisfiesING1IdempLen, ok]
      cases h1 : decide (1 ≤ b0.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `spiffe_domain_and_path_nonempty` (`body_7`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeSpiffeNonempty : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 48
      (symProgEntry 7 Captured.body_7 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem spiffe_nonempty_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.SpiffeNonemptyContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sDom, .scalar sPath] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAuth3Spiffe sDom.bits.toNat sPath.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_7 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (0 < b0.toNat) && decide (0 < b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeSpiffeNonempty := by
      dsimp only [treeSpiffeNonempty, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFDom => ?_, fun hTDom => ?_⟩
      · have hC0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hC0, hBv0] at hFDom
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFDom]; rfl
      · have hC0 := symBool_cmp_gt_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hC0, hBv0] at hTDom
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        have hC1 := symBool_cmp_gt_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL0) hM1 hL0
        rw [hTDom, hTr0_64, hC1, hBv0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeSpiffeNonempty) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAuth3Spiffe b0.toNat b1.toNat ok := by
      dsimp only [Spec.SatisfiesIAuth3Spiffe, ok]
      cases h1 : decide (0 < b0.toNat) with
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
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
    rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `fabric_binding_admitted` (`body_8`) -/

private noncomputable def fabricBindingArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .bool (.var 1), .bool (.var 2)]

private noncomputable def treeFabricBinding : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 48
      (symProgEntry 8 Captured.body_8 fabricBindingArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem fabric_binding_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.FabricBindingContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sM, .bool isIp, .bool prod] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIAuth1FabricBinding sM.bits.toNat isIp prod ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨isIp, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨prod, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.scalar ⟨.i32, false, b0⟩, .bool isIp, .bool prod] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i32, false, b0⟩
      | 1 => .bool isIp
      | _ => .bool prod
    have hEv0 := symScalar_var_eval env 0 .i32 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 isIp rfl
    have e2 := symBool_var_eval env 2 prod rfl
    have hMap : fabricBindingArgs.map (SymVal.eval env) = [
        .scalar ⟨.i32, false, b0⟩, .bool isIp, .bool prod] := by
      dsimp only [fabricBindingArgs, List.map]
      rw [symVal_var_eval env 0 .i32 b0 rfl hTr0,
          symVal_bool_var_eval env 1 isIp rfl,
          symVal_bool_var_eval env 2 prod rfl]
    have hVE : ValidEntryArgs Captured.body_8 (fabricBindingArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 1) && !(isIp && prod)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .bool ok) treeFabricBinding := by
      dsimp only [treeFabricBinding, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i32 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1 : truncateBitsComp .i32 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFEq => ?_, fun hTEq => ?_⟩
      · have hCmp := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL1) hM0 hL1
        rw [hTr1, hCmp, hBv1] at hFEq
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFEq]; rfl
      · have hCmp := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i32 _ hL1) hM0 hL1
        rw [hTr1, hCmp, hBv1] at hTEq
        refine ⟨fun hFIp => ?_, fun hTIp => ?_⟩
        · rw [e1] at hFIp
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTEq, hFIp]; rfl
        · rw [e1] at hTIp
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTEq, hTIp]
          exact congrArg (fun x => Val.bool (!x)) e2
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeFabricBinding) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIAuth1FabricBinding b0.toNat isIp prod ok := by
      dsimp only [Spec.SatisfiesIAuth1FabricBinding, ok]
      cases h1 : decide (b0.toNat = 1) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        cases isIp with
        | false =>
          exact ⟨fun _ => ⟨of_decide_eq_true h1, fun h => (by cases h.1)⟩, fun _ => rfl⟩
        | true =>
          cases prod with
          | true =>
            exact ⟨fun h => (by cases h), fun h => False.elim (h.2 ⟨rfl, rfl⟩)⟩
          | false =>
            exact ⟨fun _ => ⟨of_decide_eq_true h1, fun h => (by cases h.2)⟩, fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨isIp, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨prod, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.scalar ⟨.i32, false, b0⟩, .bool isIp, .bool prod] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`9/9` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := is_ascii_proof
  have h1 := is_ascii_lower_proof
  have h2 := hex_nibble_proof
  have h3 := unreserved_proof
  have h4 := percent_adm_proof
  have h5 := san_unique_proof
  have h6 := idemp_len_proof
  have h7 := spiffe_nonempty_proof
  have h8 := fabric_binding_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2, h7.2, h8.2⟩⟩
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
                  | succ _ => cases hFound

end Proof
