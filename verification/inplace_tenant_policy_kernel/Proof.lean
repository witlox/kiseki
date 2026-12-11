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

/-! ## 1. `is_same_tenant_u128` (`body_0`) -/

private noncomputable def fourU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeSameTenant : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 64
      (symProgEntry 0 Captured.body_0 fourU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem same_tenant_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.SameTenantContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sAHi, .scalar sALo, .scalar sTHi, .scalar sTLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ same : Bool,
          Spec.SatisfiesIT1SameTenant
            sAHi.bits.toNat sALo.bits.toNat sTHi.bits.toNat sTLo.bits.toNat same ∧
          Behavior ep q (.returned ⟨.bool same, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool same, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_0 (fourU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let same : Bool := decide (b0.toNat = b2.toNat) && decide (b1.toNat = b3.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool same) treeSameTenant := by
      dsimp only [treeSameTenant, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFHi => ?_, fun hTHi => ?_⟩
      · rw [symBool_cmp_eq_uint hEv0 hEv2 hM0 hM2] at hFHi
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, same]
        rw [hFHi]; rfl
      · rw [symBool_cmp_eq_uint hEv0 hEv2 hM0 hM2] at hTHi
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, same]
        rw [hTHi, symBool_cmp_eq_uint hEv1 hEv3 hM1 hM3]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeSameTenant) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIT1SameTenant b0.toNat b1.toNat b2.toNat b3.toNat same := by
      dsimp only [Spec.SatisfiesIT1SameTenant, same]
      cases h1 : decide (b0.toNat = b2.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, same, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `access_request_transition_valid` (`body_1`) -/

private noncomputable def twoU8Args : List SymVal :=
  [.scalar (.var 0 .i8 false), .scalar (.var 1 .i8 false)]

private noncomputable def treeAccessTrans : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 64
      (symProgEntry 1 Captured.body_1 twoU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem access_trans_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.AccessTransitionContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIT4Transition sFrom.bits.toNat sTo.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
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
    have hMap : twoU8Args.map (SymVal.eval env) =
        [.scalar ⟨.i8, false, b0⟩, .scalar ⟨.i8, false, b1⟩] := by
      dsimp only [twoU8Args, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0, symVal_var_eval env 1 .i8 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_1 (twoU8Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b0.toNat = 0) then (decide (b1.toNat = 1) || decide (b1.toNat = 2))
      else if decide (b0.toNat = 1) then decide (b1.toNat = 3)
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeAccessTrans := by
      dsimp only [treeAccessTrans, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hL3 : (BitVec.ofNat 128 3).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hBv3 : (BitVec.ofNat 128 3).toNat = 3 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      have hTr3_8 : truncateBitsComp .i8 (BitVec.ofNat 128 3) = BitVec.ofNat 128 3 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hF0
        have hn0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hF0]; decide
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hF1
          have hn1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hF1]; decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_false hn0, ite_prop_false hn1]
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hT1
          have hEq3 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL3) hM1 hL3
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hTr3_8, hEq3, hBv3, ite_prop_false hn0, ite_prop_true hT1]
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hT0
        refine ⟨fun hFTo1 => ?_, fun hTTo1 => ?_⟩
        · have hEqTo1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
          rw [hTr1_8, hEqTo1, hBv1] at hFTo1
          have hEqTo2 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hTr2_8, hEqTo2, hBv2, ite_prop_true hT0, hFTo1]; rfl
        · have hEqTo1 := symBool_cmp_eq_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL1) hM1 hL1
          rw [hTr1_8, hEqTo1, hBv1] at hTTo1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [ite_prop_true hT0, hTTo1]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeAccessTrans) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIT4Transition b0.toNat b1.toNat ok := by
      dsimp only [Spec.SatisfiesIT4Transition, ok]
      refine ⟨fun hTerm => ?_, ?_⟩
      · cases hTerm with
        | inl h2 => rw [h2]; rfl
        | inr h3 => rw [h3]; rfl
      · cases h0 : decide (b0.toNat = 0) with
        | true =>
          rw [ite_prop_true rfl]
          have hp0 := of_decide_eq_true h0
          cases ht1 : decide (b1.toNat = 1) with
          | true =>
            exact ⟨fun _ => Or.inl ⟨hp0, Or.inl (of_decide_eq_true ht1)⟩, fun _ => rfl⟩
          | false =>
            have hnt1 := of_decide_eq_false ht1
            exact ⟨fun ht2 => Or.inl ⟨hp0, Or.inr (of_decide_eq_true ht2)⟩,
                   fun h => by
                     cases h with
                     | inl hA =>
                       cases hA.2 with
                       | inl h1 => exact False.elim (hnt1 h1)
                       | inr h2 => exact decide_eq_true h2
                     | inr hB =>
                       have h01 : 0 = 1 := hp0.symm.trans hB.1
                       exact False.elim (by cases h01)⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hn0 := of_decide_eq_false h0
          cases h1 : decide (b0.toNat = 1) with
          | true =>
            rw [ite_prop_true rfl]
            have hp1 := of_decide_eq_true h1
            exact ⟨fun ht3 => Or.inr ⟨hp1, of_decide_eq_true ht3⟩,
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hn0 hA.1)
                     | inr hB => exact decide_eq_true hB.2⟩
          | false =>
            rw [ite_prop_false (by decide)]
            have hn1 := of_decide_eq_false h1
            exact ⟨fun h => (by cases h),
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hn0 hA.1)
                     | inr hB => exact False.elim (hn1 hB.1)⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 3. `access_grant_is_active` (`body_2`) -/

private noncomputable def grantArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .bool (.var 1),
   .scalar (.var 2 .i32 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeGrantActive : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 64
      (symProgEntry 2 Captured.body_2 grantArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem access_active_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.AccessActiveContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sStatus, .bool sameT, .scalar sHours, .scalar sElapsed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ active : Bool,
          Spec.SatisfiesIT4GrantActive
            sStatus.bits.toNat sameT sHours.bits.toNat sElapsed.bits.toNat active ∧
          Behavior ep q (.returned ⟨.bool active, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool active, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨sameT, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .bool sameT,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .bool sameT
      | 2 => .scalar ⟨.i32, false, b2⟩
      | _ => .scalar ⟨.i64, false, b3⟩
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 sameT rfl
    have hEv2 := symScalar_var_eval env 2 .i32 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hMap : grantArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .bool sameT,
        .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      dsimp only [grantArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_bool_var_eval env 1 sameT rfl,
          symVal_var_eval env 2 .i32 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3]
    have hVE : ValidEntryArgs Captured.body_2 (grantArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let active : Bool :=
      decide (b0.toNat = 1) && sameT && decide (b3.toNat < b2.toNat * 3600)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool active) treeGrantActive := by
      dsimp only [treeGrantActive, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1_8 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL3600 : (BitVec.ofNat 128 3600).toNat < intWidthModulus .i64 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv3600 : (BitVec.ofNat 128 3600).toNat = 3600 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr3600 : truncateBitsComp .i64 (BitVec.ofNat 128 3600) = BitVec.ofNat 128 3600 := rfl
      refine ⟨fun hFNe => ?_, fun hTNe => ?_⟩
      · have hNe := symBool_cmp_ne_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1_8) hM0 hL1_8
        rw [hTr1_8, hNe, hBv1] at hFNe
        have hEq1 : b0.toNat = 1 :=
          match Nat.decEq b0.toNat 1 with
          | isTrue h => h
          | isFalse h => False.elim ((of_decide_eq_false hFNe) h)
        have hDec1 : decide (b0.toNat = 1) = true := decide_eq_true hEq1
        refine ⟨fun hFSame => ?_, fun hTSame => ?_⟩
        · rw [e1] at hFSame
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, active]
          rw [hDec1, hFSame]; rfl
        · rw [e1] at hTSame
          have hCast2 := symScalar_cast_u32_to_u64 hEv2 hM2
          have hM2_64 : b2.toNat < intWidthModulus .i64 := Nat.lt_trans hM2 (by decide)
          have hProdLt : b2.toNat * (BitVec.ofNat 128 3600).toNat < intWidthModulus .i64 := by
            rw [hBv3600]
            have hLe : b2.toNat ≤ 4294967295 := Nat.le_of_lt_succ hM2
            exact Nat.lt_of_le_of_lt (Nat.mul_le_mul_right 3600 hLe) (by decide)
          have hMul := symScalar_mul_uint hCast2 (symScalar_lit_eval_uint env .i64 _ hL3600)
            hM2_64 hL3600 hProdLt
          rw [hBv3600] at hMul
          have hProdToNat : (BitVec.ofNat 128 (b2.toNat * 3600)).toNat = b2.toNat * 3600 := by
            rw [hBv3600] at hProdLt
            exact Nat.mod_eq_of_lt (Nat.lt_trans hProdLt (by decide))
          have hProdM : (BitVec.ofNat 128 (b2.toNat * 3600)).toNat < intWidthModulus .i64 := by
            rw [hProdToNat]; rw [hBv3600] at hProdLt; exact hProdLt
          have hLt := symBool_cmp_lt_uint hEv3 hMul hM3 hProdM
          rw [hProdToNat] at hLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, active]
          rw [hTr3600, hLt, hDec1, hTSame]; rfl
      · have hNe := symBool_cmp_ne_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1_8) hM0 hL1_8
        rw [hTr1_8, hNe, hBv1] at hTNe
        have hDecF : decide (b0.toNat = 1) = false :=
          decide_eq_false (of_decide_eq_true hTNe)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, active]
        rw [hDecF]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeGrantActive) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIT4GrantActive b0.toNat sameT b2.toNat b3.toNat active := by
      dsimp only [Spec.SatisfiesIT4GrantActive, active]
      refine ⟨fun hNe1 => ?_, fun hSameF => ?_, ?_⟩
      · rw [decide_eq_false hNe1]; rfl
      · rw [hSameF]; cases decide (b0.toNat = 1) <;> rfl
      · cases h1 : decide (b0.toNat = 1) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
        | true =>
          cases sameT with
          | false =>
            exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
          | true =>
            exact ⟨fun hLt => ⟨of_decide_eq_true h1, rfl, of_decide_eq_true hLt⟩,
                   fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, active, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨2, Captured.body_2, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .bool b1,
      .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. `quota_child_within_parent` (`body_3`) -/

private noncomputable def sixU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false), .scalar (.var 5 .i64 false)]

private noncomputable def treeQuotaChild : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 sixU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem quota_child_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.QuotaChildContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar pCap, .scalar pIops, .scalar pMeta, .scalar cCap, .scalar cIops, .scalar cMeta] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIT2QuotaHierarchy
            pCap.bits.toNat pIops.bits.toNat pMeta.bits.toNat
            cCap.bits.toNat cIops.bits.toNat cMeta.bits.toNat ok ∧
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
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    let ⟨b5, hv5, hTr5⟩ := checkVal_int_iff.mp hc5
    have hArgsEq : args = [
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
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
        .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
      dsimp only [sixU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4,
          symVal_var_eval env 5 .i64 b5 rfl hTr5]
    have hVE : ValidEntryArgs Captured.body_3 (sixU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      decide (b3.toNat ≤ b0.toNat) && decide (b4.toNat ≤ b1.toNat) && decide (b5.toNat ≤ b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool ok) treeQuotaChild := by
      dsimp only [treeQuotaChild, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFCap => ?_, fun hTCap => ?_⟩
      · rw [symBool_cmp_le_uint hEv3 hEv0 hM3 hM0] at hFCap
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFCap]; rfl
      · rw [symBool_cmp_le_uint hEv3 hEv0 hM3 hM0] at hTCap
        refine ⟨fun hFIops => ?_, fun hTIops => ?_⟩
        · rw [symBool_cmp_le_uint hEv4 hEv1 hM4 hM1] at hFIops
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTCap, hFIops]; rfl
        · rw [symBool_cmp_le_uint hEv4 hEv1 hM4 hM1] at hTIops
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [hTCap, hTIops, symBool_cmp_le_uint hEv5 hEv2 hM5 hM2]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeQuotaChild) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIT2QuotaHierarchy
        b0.toNat b1.toNat b2.toNat b3.toNat b4.toNat b5.toNat ok := by
      dsimp only [Spec.SatisfiesIT2QuotaHierarchy, ok]
      cases h1 : decide (b3.toNat ≤ b0.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        cases h2 : decide (b4.toNat ≤ b1.toNat) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h2) h.2.1)⟩
        | true =>
          exact ⟨fun h3 => ⟨of_decide_eq_true h1, of_decide_eq_true h2, of_decide_eq_true h3⟩,
                 fun h => decide_eq_true h.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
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
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
      .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩, .scalar ⟨.i64, false, b5⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `quota_op_admitted` (`body_4`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeQuotaOp : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 64
      (symProgEntry 4 Captured.body_4 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem quota_op_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.QuotaOpContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sUsed, .scalar sDelta, .scalar sCeil] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIT2QuotaOp sUsed.bits.toNat sDelta.bits.toNat sCeil.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_4 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat + b1.toNat ≤ b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .bool ok) treeQuotaOp := by
      dsimp only [treeQuotaOp, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hFGt
        have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_not_lt (of_decide_eq_false hFGt)
        have hSub := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
        have hSubToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat = b2.toNat - b0.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_trans hM2 (by decide)))
        have hSubM : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        have hCmp := symBool_cmp_le_uint hEv1 hSub hM1 hSubM
        rw [hSubToNat] at hCmp
        have hIff : decide (b1.toNat ≤ b2.toNat - b0.toNat) = decide (b0.toNat + b1.toNat ≤ b2.toNat) := by
          cases hD : decide (b0.toNat + b1.toNat ≤ b2.toNat) with
          | true =>
            have hp := of_decide_eq_true hD
            have hp' : b1.toNat + b0.toNat ≤ b2.toNat := by rw [Nat.add_comm]; exact hp
            exact decide_eq_true (Nat.le_sub_of_add_le hp')
          | false =>
            have hn := of_decide_eq_false hD
            exact decide_eq_false (fun hSub =>
              hn (by
                have hAdd := Nat.add_le_of_le_sub hLe hSub
                rw [Nat.add_comm] at hAdd
                exact hAdd))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hCmp, hIff]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hTGt
        have hGt := of_decide_eq_true hTGt
        have hDecF : decide (b0.toNat + b1.toNat ≤ b2.toNat) = false :=
          decide_eq_false (fun h =>
            Nat.not_le_of_gt (Nat.lt_of_lt_of_le hGt (Nat.le_add_right _ _)) h)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hDecF]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeQuotaOp) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIT2QuotaOp b0.toNat b1.toNat b2.toNat ok := by
      dsimp only [Spec.SatisfiesIT2QuotaOp, ok]
      exact ⟨of_decide_eq_true, decide_eq_true⟩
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
      .scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩] := by
    rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 6. `effective_staleness_ms` (`body_5`) -/

private noncomputable def u64BoolArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .bool (.var 1)]

private noncomputable def treeEffStaleness : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 u64BoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem eff_staleness_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.EffectiveStalenessContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sPref, .bool hasHipaa] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesIK9Staleness sPref.bits.toNat hasHipaa sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨hasH, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool hasH] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .bool hasH
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 hasH rfl
    have hMap : u64BoolArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool hasH] := by
      dsimp only [u64BoolArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_bool_var_eval env 1 hasH rfl]
    have hVE : ValidEntryArgs Captured.body_5 (u64BoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if hasH then (if decide (2000 ≤ b0.toNat) then b0.toNat else 2000) else b0.toNat
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOfToNat0 : BitVec.ofNat 128 b0.toNat = b0 :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b0.isLt)
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases hasH with
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        exact hM0
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        cases decide (2000 ≤ b0.toNat) with
        | true => rw [ite_prop_true (rfl : true = true)]; exact hM0
        | false => rw [ite_prop_false (by decide : ¬ (false = true))]; decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .scalar sOut) treeEffStaleness := by
      dsimp only [treeEffStaleness, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hL2000 : (BitVec.ofNat 128 2000).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv2000 : (BitVec.ofNat 128 2000).toNat = 2000 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr2000 : truncateBitsComp .i64 (BitVec.ofNat 128 2000) = BitVec.ofNat 128 2000 := rfl
      refine ⟨fun hFH => ?_, fun hTH => ?_⟩
      · rw [e1] at hFH
        refine ⟨fun hFGe0 => ?_, fun hTGe0 => ?_⟩
        · have hGe0 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
          rw [hTr0_64, hGe0, hBv0] at hFGe0
          exact False.elim ((of_decide_eq_false hFGe0) (Nat.zero_le _))
        · refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat]
          rw [hEv0, hFH, ite_prop_false (by decide : ¬ (false = true)), hOfToNat0]
      · rw [e1] at hTH
        refine ⟨fun hFGe2 => ?_, fun hTGe2 => ?_⟩
        · have hGe2 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL2000) hM0 hL2000
          rw [hTr2000, hGe2, hBv2000] at hFGe2
          have hn2 : ¬ (decide (2000 ≤ b0.toNat) = true) := by rw [hFGe2]; decide
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
          rw [ite_prop_true hTH, ite_prop_false hn2]; rfl
        · have hGe2 := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL2000) hM0 hL2000
          rw [hTr2000, hGe2, hBv2000] at hTGe2
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat]
          rw [hEv0, ite_prop_true hTH, ite_prop_true hTGe2, hOfToNat0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeEffStaleness) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK9Staleness b0.toNat hasH sOut.bits.toNat := by
      rw [hOutToNat]
      dsimp only [Spec.SatisfiesIK9Staleness, outNat]
      cases hasH with
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        exact ⟨Nat.le_refl _, fun h => (by cases h), fun _ => rfl⟩
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        have hMaxDef : Nat.max b0.toNat 2000 = if b0.toNat ≤ 2000 then 2000 else b0.toNat := rfl
        cases hGe : decide (2000 ≤ b0.toNat) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          have hp := of_decide_eq_true hGe
          refine ⟨Nat.le_refl _, fun _ => ⟨hp, ?_⟩, fun h => (by cases h)⟩
          rw [hMaxDef]
          cases Decidable.em (b0.toNat ≤ 2000) with
          | inl hLe =>
            rw [ite_prop_true hLe]
            exact Nat.le_antisymm hLe hp
          | inr hNLe =>
            rw [ite_prop_false hNLe]
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hn := of_decide_eq_false hGe
          have hLt : b0.toNat < 2000 := Nat.lt_of_not_le hn
          refine ⟨Nat.le_of_lt hLt, fun _ => ⟨Nat.le_refl _, ?_⟩, fun h => (by cases h)⟩
          rw [hMaxDef, ite_prop_true (Nat.le_of_lt hLt)]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 7. `compression_allowed` (`body_6`) -/

private noncomputable def oneBoolArgs : List SymVal := [.bool (.var 0)]

private noncomputable def treeCompression : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 32
      (symProgEntry 6 Captured.body_6 oneBoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem compression_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.CompressionAllowedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.bool hasHipaa] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK14Compression hasHipaa ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨hasH, hv0⟩ := checkVal_bool_iff.mp hc0
    have hArgsEq : args = [.bool hasH] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    let env : SymEnv := fun _ => .bool hasH
    have hMap : oneBoolArgs.map (SymVal.eval env) = [.bool hasH] := by
      dsimp only [oneBoolArgs, List.map]
      rw [symVal_bool_var_eval env 0 hasH rfl]
    have hVE : ValidEntryArgs Captured.body_6 (oneBoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool (!hasH)) treeCompression := by
      dsimp only [treeCompression, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      exact ⟨rfl, rfl⟩
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeCompression) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK14Compression hasH (!hasH) := by
      dsimp only [Spec.SatisfiesIK14Compression]
      cases hasH <;> decide
    exact ⟨hRes.1, hRes.2.2.1, !hasH, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  have hEq : args = [.bool b0] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 8. `cache_ttl_valid_secs` (`body_7`) -/

private noncomputable def oneU64Args : List SymVal := [.scalar (.var 0 .i64 false)]

private noncomputable def treeCacheTtl : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 oneU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem cache_ttl_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.CacheTtlContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sSecs] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIK15CacheTtl sSecs.bits.toNat ok ∧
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
    have hVE : ValidEntryArgs Captured.body_7 (oneU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (5 ≤ b0.toNat) && decide (b0.toNat ≤ 300)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeCacheTtl := by
      dsimp only [treeCacheTtl, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL5 : (BitVec.ofNat 128 5).toNat < intWidthModulus .i64 := by decide
      have hL300 : (BitVec.ofNat 128 300).toNat < intWidthModulus .i64 := by decide
      have hBv5 : (BitVec.ofNat 128 5).toNat = 5 := rfl
      have hBv300 : (BitVec.ofNat 128 300).toNat = 300 := rfl
      have hTr5 : truncateBitsComp .i64 (BitVec.ofNat 128 5) = BitVec.ofNat 128 5 := rfl
      have hTr300 : truncateBitsComp .i64 (BitVec.ofNat 128 300) = BitVec.ofNat 128 300 := rfl
      refine ⟨fun hFLo => ?_, fun hTLo => ?_⟩
      · have hGe := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL5) hM0 hL5
        rw [hTr5, hGe, hBv5] at hFLo
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFLo]; rfl
      · have hGe := symBool_cmp_ge_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL5) hM0 hL5
        rw [hTr5, hGe, hBv5] at hTLo
        have hLe := symBool_cmp_le_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL300) hM0 hL300
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [hTr300, hLe, hBv300, hTLo]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCacheTtl) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIK15CacheTtl b0.toNat ok := by
      dsimp only [Spec.SatisfiesIK15CacheTtl, ok]
      cases h1 : decide (5 ≤ b0.toNat) with
      | false =>
        exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.1)⟩
      | true =>
        exact ⟨fun h2 => ⟨of_decide_eq_true h1, of_decide_eq_true h2⟩,
               fun h => decide_eq_true h.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i64, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `can_gc_chunk_with_hold` (`body_8`) -/

private noncomputable def treeCanGcHold : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 64
      (symProgEntry 8 Captured.body_8 u64BoolArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_gc_hold_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.CanGcHoldContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.scalar sRef, .bool isHeld] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesIC2bChunkGc sRef.bits.toNat isHeld ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
    let ⟨b0, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨isHeld, hv1⟩ := checkVal_bool_iff.mp hc1
    have hArgsEq : args = [.scalar ⟨.i64, false, b0⟩, .bool isHeld] := by
      rw [hr0, hr1, hr2, hv0, hv1]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i64, false, b0⟩
      | _ => .bool isHeld
    have hEv0 := symScalar_var_eval env 0 .i64 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 isHeld rfl
    have hMap : u64BoolArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .bool isHeld] := by
      dsimp only [u64BoolArgs, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_bool_var_eval env 1 isHeld rfl]
    have hVE : ValidEntryArgs Captured.body_8 (u64BoolArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat = 0) && (!isHeld)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .bool ok) treeCanGcHold := by
      dsimp only [treeCanGcHold, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i64 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hTr0_64 : truncateBitsComp .i64 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      refine ⟨fun hFRef => ?_, fun hTRef => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hFRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hFRef]; rfl
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i64 _ hL0) hM0 hL0
        rw [hTr0_64, hEq0, hBv0] at hTRef
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hTRef]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeCanGcHold) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesIC2bChunkGc b0.toNat isHeld ok := by
      dsimp only [Spec.SatisfiesIC2bChunkGc, ok]
      refine ⟨fun hHeld => ?_, ?_⟩
      · rw [hHeld]; cases decide (b0.toNat = 0) <;> rfl
      · cases h0 : decide (b0.toNat = 0) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h0) h.1)⟩
        | true =>
          cases isHeld with
          | true => exact ⟨fun h => (by cases h), fun h => (by cases h.2)⟩
          | false => exact ⟨fun _ => ⟨of_decide_eq_true h0, rfl⟩, fun _ => rfl⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  have hr2 : r1 = [] := checkArgsMatch_nil_iff.mp hm1
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .bool b1] := by rw [hr0, hr1, hr2, hv0, hv1]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`9/9` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := same_tenant_proof
  have h1 := access_trans_proof
  have h2 := access_active_proof
  have h3 := quota_child_proof
  have h4 := quota_op_proof
  have h5 := eff_staleness_proof
  have h6 := compression_proof
  have h7 := cache_ttl_proof
  have h8 := can_gc_hold_proof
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
