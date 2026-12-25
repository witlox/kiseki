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

/-! ## 1. `key_before` (`body_0`) -/

/-- One word of the comparison: the rest decides only if the words are equal. -/
private theorem word_spec {a b : Nat} {rest : Bool} {p : Prop} (h : rest = true ↔ p) :
    (cond (decide (a ≠ b)) (decide (a < b)) rest) = true ↔ (a < b ∨ (a = b ∧ p)) := by
  cases hNe : decide (a ≠ b) with
  | true =>
    have hne : a ≠ b := of_decide_eq_true hNe
    refine ⟨fun hc => Or.inl (of_decide_eq_true hc), fun hp => ?_⟩
    cases hp with
    | inl hlt => exact decide_eq_true hlt
    | inr hr => exact False.elim (hne hr.1)
  | false =>
    have heq : a = b := by
      cases Nat.decEq a b with
      | isTrue he => exact he
      | isFalse hn => exact False.elim ((of_decide_eq_false hNe) hn)
    refine ⟨fun hc => Or.inr ⟨heq, h.mp hc⟩, fun hp => ?_⟩
    cases hp with
    | inl hlt => exact False.elim (Nat.ne_of_lt hlt heq)
    | inr hr => exact h.mpr hr.2

private noncomputable def eightU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false),
   .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false),
   .scalar (.var 6 .i64 false), .scalar (.var 7 .i64 false)]

private noncomputable def treeKeyBefore : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 96
      (symProgEntry 0 Captured.body_0 eightU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem key_before_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.KeyBeforeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sA0, .scalar sA1, .scalar sA2, .scalar sA3,
         .scalar sB0, .scalar sB1, .scalar sB2, .scalar sB3] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL17KeyBefore
            sA0.bits.toNat sA1.bits.toNat sA2.bits.toNat sA3.bits.toNat
            sB0.bits.toNat sB1.bits.toNat sB2.bits.toNat sB3.bits.toNat ok ∧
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
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    let ⟨b6, hv6, hTr6⟩ := checkVal_int_iff.mp hc6
    let ⟨b7, hv7, hTr7⟩ := checkVal_int_iff.mp hc7
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i64, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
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
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | 4 => .scalar ⟨.i64, false, b4⟩
      | 5 => .scalar ⟨.i64, false, b5⟩
      | 6 => .scalar ⟨.i64, false, b6⟩
      | _ => .scalar ⟨.i64, false, b7⟩
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hEv5 := symScalar_var_eval env 5 .i64 b5 rfl hTr5
    have hEv6 := symScalar_var_eval env 6 .i64 b6 rfl hTr6
    have hEv7 := symScalar_var_eval env 7 .i64 b7 rfl hTr7
    have hMap : eightU64Args.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
        .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i64, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
      dsimp only [eightU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4,
          symVal_var_eval env 5 .i64 b5 rfl hTr5,
          symVal_var_eval env 6 .i64 b6 rfl hTr6,
          symVal_var_eval env 7 .i64 b7 rfl hTr7]
    have hVE : ValidEntryArgs Captured.body_0 (eightU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let c3 : Bool := decide (b3.toNat < b7.toNat)
    let c2 : Bool := cond (decide (b2.toNat ≠ b6.toNat)) (decide (b2.toNat < b6.toNat)) c3
    let c1 : Bool := cond (decide (b1.toNat ≠ b5.toNat)) (decide (b1.toNat < b5.toNat)) c2
    let ok : Bool := cond (decide (b0.toNat ≠ b4.toNat)) (decide (b0.toNat < b4.toNat)) c1
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeKeyBefore := by
      dsimp only [treeKeyBefore, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h0 => ?_, fun h0 => ?_⟩
      · rw [symBool_cmp_ne_uint hEv0 hEv4 hM0 hM4] at h0
        refine ⟨fun h1 => ?_, fun h1 => ?_⟩
        · rw [symBool_cmp_ne_uint hEv1 hEv5 hM1 hM5] at h1
          refine ⟨fun h2 => ?_, fun h2 => ?_⟩
          · rw [symBool_cmp_ne_uint hEv2 hEv6 hM2 hM6] at h2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok, c1, c2, c3]
            rw [symBool_cmp_lt_uint hEv3 hEv7 hM3 hM7, h0, h1, h2]; rfl
          · rw [symBool_cmp_ne_uint hEv2 hEv6 hM2 hM6] at h2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok, c1, c2]
            rw [symBool_cmp_lt_uint hEv2 hEv6 hM2 hM6, h0, h1, h2]; rfl
        · rw [symBool_cmp_ne_uint hEv1 hEv5 hM1 hM5] at h1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok, c1]
          rw [symBool_cmp_lt_uint hEv1 hEv5 hM1 hM5, h0, h1]; rfl
      · rw [symBool_cmp_ne_uint hEv0 hEv4 hM0 hM4] at h0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [symBool_cmp_lt_uint hEv0 hEv4 hM0 hM4, h0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 96) rfl rfl env hVE (t := treeKeyBefore) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL17KeyBefore
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat b5.toNat b6.toNat b7.toNat ok := by
      dsimp only [Spec.SatisfiesIL17KeyBefore]
      have s3 : c3 = true ↔ b3.toNat < b7.toNat := ⟨of_decide_eq_true, decide_eq_true⟩
      exact word_spec (word_spec (word_spec s3))
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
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
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩,
      .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩, .scalar ⟨.i64, false, b6⟩, .scalar ⟨.i64, false, b7⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hr7, hr8,
          hv0, hv1, hv2, hv3, hv4, hv5, hv6, hv7]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `key_in_range` (`body_1`) -/

private noncomputable def threeBoolArgs : List SymVal :=
  [.bool (.var 0), .bool (.var 1), .bool (.var 2)]

private noncomputable def treeInRange : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 48
      (symProgEntry 1 Captured.body_1 threeBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem in_range_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.KeyInRangeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.bool bs, .bool be, .bool te] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIL17InRange bs be te ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bs, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨be, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨te, hv2⟩ := checkVal_bool_iff.mp hc2
    have hArgsEq : args = [.bool bs, .bool be, .bool te] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool bs
      | 1 => .bool be
      | _ => .bool te
    have e0 := symBool_var_eval env 0 bs rfl
    have e1 := symBool_var_eval env 1 be rfl
    have e2 := symBool_var_eval env 2 te rfl
    have hMap : threeBoolArgs.map (SymVal.eval env) = [.bool bs, .bool be, .bool te] := by
      dsimp only [threeBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 bs rfl,
          symVal_bool_var_eval env 1 be rfl,
          symVal_bool_var_eval env 2 te rfl]
    have hVE : ValidEntryArgs Captured.body_1 (threeBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := (!bs) && (te || be)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeInRange := by
      dsimp only [treeInRange, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun h0 => ?_, fun h0 => ?_⟩
      · rw [e0] at h0
        refine ⟨fun h2 => ?_, fun h2 => ?_⟩
        · rw [e2] at h2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e1, h0, h2]; rfl
        · rw [e2] at h2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [h0, h2]; rfl
      · rw [e0] at h0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [h0]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 48) rfl rfl env hVE (t := treeInRange) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIL17InRange bs be te ok := by
      dsimp only [Spec.SatisfiesIL17InRange, ok]
      cases bs <;> cases be <;> cases te <;> decide
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨1, Captured.body_1, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  have hEq : args = [.bool b0, .bool b1, .bool b2] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`2/2` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := key_before_proof
  have h1 := in_range_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_, h0.2, h1.2⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => h0.1 args hV⟩
  | succ n =>
    cases n with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => h1.1 args hV⟩
    | succ _ => cases hFound

end Proof
