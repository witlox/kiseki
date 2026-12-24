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

/-! ## 1. `can_serve_chunk_from_cache` (`body_0`) -/

private noncomputable def canServeArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .bool (.var 1), .bool (.var 2), .bool (.var 3)]

private noncomputable def treeCanServe : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 80
      (symProgEntry 0 Captured.body_0 canServeArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem can_serve_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    Spec.CanServeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_0 args →
      match args with
      | [.scalar sM, .bool ver, .bool shr, .bool crc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 0
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesICC1CanServe sM.bits.toNat ver shr crc ok ∧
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
    let ⟨ver, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨shr, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨crc, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .bool ver, .bool shr, .bool crc] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .bool ver
      | 2 => .bool shr
      | _ => .bool crc
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 ver rfl
    have e2 := symBool_var_eval env 2 shr rfl
    have e3 := symBool_var_eval env 3 crc rfl
    have hMap : canServeArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .bool ver, .bool shr, .bool crc] := by
      dsimp only [canServeArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_bool_var_eval env 1 ver rfl,
          symVal_bool_var_eval env 2 shr rfl,
          symVal_bool_var_eval env 3 crc rfl]
    have hVE : ValidEntryArgs Captured.body_0 (canServeArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      (decide (b0.toNat = 0) || decide (b0.toNat = 1)) && ver && (!shr) && crc
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool ok) treeCanServe := by
      dsimp only [treeCanServe, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      refine ⟨fun hFM0 => ?_, fun hTM0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hFM0
        refine ⟨fun hFM1 => ?_, fun hTM1 => ?_⟩
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hFM1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hFM0, hFM1]; rfl
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hTM1
          refine ⟨fun hFVer => ?_, fun hTVer => ?_⟩
          · rw [e1] at hFVer
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hFM0, hTM1, hFVer]; rfl
          · rw [e1] at hTVer
            refine ⟨fun hFShr => ?_, fun hTShr => ?_⟩
            · rw [e2] at hFShr
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [e3, hFM0, hTM1, hTVer, hFShr]; rfl
            · rw [e2] at hTShr
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [hFM0, hTM1, hTVer, hTShr]; rfl
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hTM0
        refine ⟨fun hFVer => ?_, fun hTVer => ?_⟩
        · rw [e1] at hFVer
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hTM0, hFVer]; rfl
        · rw [e1] at hTVer
          refine ⟨fun hFShr => ?_, fun hTShr => ?_⟩
          · rw [e2] at hFShr
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [e3, hTM0, hTVer, hFShr]; rfl
          · rw [e2] at hTShr
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hTM0, hTVer, hTShr]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeCanServe) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC1CanServe b0.toNat ver shr crc ok := by
      dsimp only [Spec.SatisfiesICC1CanServe, ok]
      refine ⟨fun h2 => ?_, fun hShr => ?_, fun hCrc => ?_, ?_⟩
      · rw [h2]; rfl
      · rw [hShr]
        cases (decide (b0.toNat = 0) || decide (b0.toNat = 1)) <;> cases ver <;> rfl
      · rw [hCrc]
        cases ((decide (b0.toNat = 0) || decide (b0.toNat = 1)) && ver && !shr) <;> rfl
      · cases h0 : decide (b0.toNat = 0) with
        | true =>
          have hp0 := of_decide_eq_true h0
          cases ver with
          | false => exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
          | true =>
            cases shr with
            | true => exact ⟨fun h => (by cases h), fun h => (by cases h.2.2.1)⟩
            | false => exact ⟨fun hC => ⟨Or.inl hp0, rfl, rfl, hC⟩, fun h => h.2.2.2⟩
        | false =>
          have hn0 := of_decide_eq_false h0
          cases h1 : decide (b0.toNat = 1) with
          | false =>
            have hn1 := of_decide_eq_false h1
            exact ⟨fun h => (by cases h),
                   fun h => by
                     cases h.1 with
                     | inl p0 => exact False.elim (hn0 p0)
                     | inr p1 => exact False.elim (hn1 p1)⟩
          | true =>
            have hp1 := of_decide_eq_true h1
            cases ver with
            | false => exact ⟨fun h => (by cases h), fun h => (by cases h.2.1)⟩
            | true =>
              cases shr with
              | true => exact ⟨fun h => (by cases h), fun h => (by cases h.2.2.1)⟩
              | false => exact ⟨fun hC => ⟨Or.inr hp1, rfl, rfl, hC⟩, fun h => h.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨0, Captured.body_0, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .bool b1, .bool b2, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 2. `metadata_entry_is_fresh` (`body_1`) -/

private noncomputable def twoU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeMetaFresh : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem meta_fresh_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    Spec.MetaFreshContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_1 args →
      match args with
      | [.scalar sEl, .scalar sTtl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 1
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesICC3Fresh sEl.bits.toNat sTtl.bits.toNat ok ∧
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
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_1 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool := decide (b0.toNat ≤ b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .bool ok) treeMetaFresh := by
      dsimp only [treeMetaFresh, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, ok]
      rw [symBool_cmp_le_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeMetaFresh) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC3Fresh b0.toNat b1.toNat ok :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 3. `disconnect_requires_cache_wipe` (`body_2`) -/

private noncomputable def treeDiscWipe : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem disc_wipe_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.DiscWipeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_2 args →
      match args with
      | [.scalar sEl, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 2
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ wipe : Bool,
          Spec.SatisfiesICC6DisconnectWipe sEl.bits.toNat sMax.bits.toNat wipe ∧
          Behavior ep q (.returned ⟨.bool wipe, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool wipe, ⟨[]⟩⟩)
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
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_2 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let wipe : Bool := decide (b1.toNat < b0.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .bool wipe) treeDiscWipe := by
      dsimp only [treeDiscWipe, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, wipe]
      rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeDiscWipe) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC6DisconnectWipe b0.toNat b1.toNat wipe :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, wipe, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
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

/-! ## 4. `key_health_requires_cache_wipe` (`body_3`) -/

private noncomputable def oneU8Args : List SymVal := [.scalar (.var 0 .i8 false)]

private noncomputable def treeKeyWipe : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 oneU8Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem key_wipe_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.KeyWipeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ wipe : Bool,
          Spec.SatisfiesICC12KeyWipe sSt.bits.toNat wipe ∧
          Behavior ep q (.returned ⟨.bool wipe, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool wipe, ⟨[]⟩⟩)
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
    let wipe : Bool := decide (b0.toNat = 1)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .bool wipe) treeKeyWipe := by
      dsimp only [treeKeyWipe, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
      refine ⟨rfl, ?_⟩
      dsimp only [SymVal.eval, wipe]
      rw [hTr1_8, hEq1, hBv1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeKeyWipe) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC12KeyWipe b0.toNat wipe :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, wipe, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  have hEq : args = [.scalar ⟨.i8, false, b0⟩] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 5. `shred_detection_latency_bound_ms` (`body_4`) -/

private noncomputable def treeShredBound : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 64
      (symProgEntry 4 Captured.body_4 twoU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem shred_bound_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.ShredBoundContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.scalar sH, .scalar sD] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesICC12ShredBound sH.bits.toNat sD.bits.toNat sOut.bits.toNat ∧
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
    have hMap : twoU64Args.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩] := by
      dsimp only [twoU64Args, List.map]
      rw [symVal_var_eval env 0 .i64 b0 rfl hTr0, symVal_var_eval env 1 .i64 b1 rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_4 (twoU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if b1.toNat * 1000 ≤ 18446744073709551615 then
        (if b1.toNat * 1000 ≤ b0.toNat then b0.toNat else b1.toNat * 1000)
      else 18446744073709551615
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 outNat⟩
    have hOfToNat0 : BitVec.ofNat 128 b0.toNat = b0 :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b0.isLt)
    have hOutLtM : outNat < intWidthModulus .i64 := by
      dsimp only [outNat]
      cases Decidable.em (b1.toNat * 1000 ≤ 18446744073709551615) with
      | inl hCap =>
        rw [ite_prop_true hCap]
        cases Decidable.em (b1.toNat * 1000 ≤ b0.toNat) with
        | inl h => rw [ite_prop_true h]; exact hM0
        | inr h => rw [ite_prop_false h]; exact Nat.lt_of_le_of_lt hCap (by decide)
      | inr hCap => rw [ite_prop_false hCap]; decide
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i64 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sOut) treeShredBound := by
      dsimp only [treeShredBound, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hLCap : (BitVec.ofNat 128 18446744073709551).toNat < intWidthModulus .i64 := by decide
      have hL1000 : (BitVec.ofNat 128 1000).toNat < intWidthModulus .i64 := by decide
      have hBvCap : (BitVec.ofNat 128 18446744073709551).toNat = 18446744073709551 := rfl
      have hBv1000 : (BitVec.ofNat 128 1000).toNat = 1000 := rfl
      have hTrCap : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551) =
          BitVec.ofNat 128 18446744073709551 := rfl
      have hTr1000 : truncateBitsComp .i64 (BitVec.ofNat 128 1000) = BitVec.ofNat 128 1000 := rfl
      refine ⟨fun hFCap => ?_, fun hTCap => ?_⟩
      · have hFCap' : false = decide (b1.toNat ≤ 18446744073709551) :=
          hFCap.symm.trans
            ((symBool_cmp_le_uint (b2 := BitVec.ofNat 128 18446744073709551) hEv1 rfl hM1 hLCap).trans
              (by rw [hBvCap]))
        have hGtCap : 18446744073709551 < b1.toNat := Nat.lt_of_not_le (of_decide_eq_false hFCap'.symm)
        have hGeCap1 : 18446744073709552 ≤ b1.toNat := hGtCap
        have hNotCap : ¬ b1.toNat * 1000 ≤ 18446744073709551615 :=
          Nat.not_le_of_lt
            (Nat.lt_of_lt_of_le (by decide : 18446744073709551615 < 18446744073709552 * 1000)
              (Nat.mul_le_mul_right 1000 hGeCap1))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, outNat]
        rw [ite_prop_false hNotCap]
        rfl
      · have hTCap' : true = decide (b1.toNat ≤ 18446744073709551) :=
          hTCap.symm.trans
            ((symBool_cmp_le_uint (b2 := BitVec.ofNat 128 18446744073709551) hEv1 rfl hM1 hLCap).trans
              (by rw [hBvCap]))
        have hLeCap := of_decide_eq_true hTCap'.symm
        have hProdLt : b1.toNat * (BitVec.ofNat 128 1000).toNat < intWidthModulus .i64 := by
          rw [hBv1000]
          exact Nat.lt_of_le_of_lt (Nat.mul_le_mul_right 1000 hLeCap) (by decide)
        have hMul := symScalar_mul_uint hEv1 (symScalar_lit_eval_uint env .i64 _ hL1000)
          hM1 hL1000 hProdLt
        rw [hBv1000] at hMul
        have hProdToNat : (BitVec.ofNat 128 (b1.toNat * 1000)).toNat = b1.toNat * 1000 := by
          rw [hBv1000] at hProdLt
          exact Nat.mod_eq_of_lt (Nat.lt_trans hProdLt (by decide))
        have hProdM : (BitVec.ofNat 128 (b1.toNat * 1000)).toNat < intWidthModulus .i64 := by
          rw [hProdToNat]; rw [hBv1000] at hProdLt; exact hProdLt
        have hCap : b1.toNat * 1000 ≤ 18446744073709551615 :=
          Nat.le_trans (Nat.mul_le_mul_right 1000 hLeCap) (by decide)
        refine ⟨fun hFMax => ?_, fun hTMax => ?_⟩
        · have hCmp := symBool_cmp_le_uint hMul hEv0 hProdM hM0
          rw [hTr1000, hCmp, hProdToNat] at hFMax
          have hnMax := of_decide_eq_false hFMax
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat]
          rw [hTr1000, hMul, ite_prop_true hCap, ite_prop_false hnMax]
        · have hCmp := symBool_cmp_le_uint hMul hEv0 hProdM hM0
          rw [hTr1000, hCmp, hProdToNat] at hTMax
          have hpMax := of_decide_eq_true hTMax
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sOut, outNat]
          rw [hEv0, ite_prop_true hCap, ite_prop_true hpMax, hOfToNat0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeShredBound) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC12ShredBound b0.toNat b1.toNat sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨fun h => ?_, fun h => ?_⟩
      · dsimp only [outNat]
        rw [ite_prop_true h]
      · dsimp only [outNat]
        rw [ite_prop_false (Nat.not_le_of_lt h)]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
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

/-! ## 6. `l2_entry_fits_capacity` (`body_5`) -/

private noncomputable def threeU64Args : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeL2Fits : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem l2_fits_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.L2FitsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sC, .scalar sL, .scalar sM] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ fits : Bool,
          Spec.SatisfiesICC13L2Fits sC.bits.toNat sL.bits.toNat sM.bits.toNat fits ∧
          Behavior ep q (.returned ⟨.bool fits, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool fits, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_5 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let fits : Bool := decide (b0.toNat + b1.toNat + 4 ≤ b2.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool fits) treeL2Fits := by
      dsimp only [treeL2Fits, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL4 : (BitVec.ofNat 128 4).toNat < intWidthModulus .i64 := by decide
      have hBv4 : (BitVec.ofNat 128 4).toNat = 4 := rfl
      have hTr4 : truncateBitsComp .i64 (BitVec.ofNat 128 4) = BitVec.ofNat 128 4 := rfl
      refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hFGt
        have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_not_lt (of_decide_eq_false hFGt)
        have hSub1 := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
        have hRemToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat = b2.toNat - b0.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_trans hM2 (by decide)))
        have hRemM : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
          rw [hRemToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        refine ⟨fun hFLt4 => ?_, fun hTLt4 => ?_⟩
        · have hLt4 := symBool_cmp_lt_uint hSub1 (symScalar_lit_eval_uint env .i64 _ hL4) hRemM hL4
          rw [hTr4, hLt4, hRemToNat, hBv4] at hFLt4
          have hGe4 : 4 ≤ b2.toNat - b0.toNat := Nat.le_of_not_lt (of_decide_eq_false hFLt4)
          have hGe4Bv : (BitVec.ofNat 128 4).toNat ≤ (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat := by
            rw [hBv4, hRemToNat]; exact hGe4
          have hSub2 := symScalar_sub_uint hSub1 (symScalar_lit_eval_uint env .i64 _ hL4)
            hRemM hL4 hGe4Bv
          rw [hRemToNat, hBv4] at hSub2
          have hRem2ToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat - 4)).toNat =
              b2.toNat - b0.toNat - 4 :=
            Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _)
              (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_trans hM2 (by decide))))
          have hRem2M : (BitVec.ofNat 128 (b2.toNat - b0.toNat - 4)).toNat < intWidthModulus .i64 := by
            rw [hRem2ToNat]
            exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2)
          have hCmp := symBool_cmp_le_uint hEv1 hSub2 hM1 hRem2M
          rw [hRem2ToNat] at hCmp
          have hIff : decide (b1.toNat ≤ b2.toNat - b0.toNat - 4) =
              decide (b0.toNat + b1.toNat + 4 ≤ b2.toNat) := by
            cases hD : decide (b0.toNat + b1.toNat + 4 ≤ b2.toNat) with
            | true =>
              have hp := of_decide_eq_true hD
              have hp1 : (b1.toNat + 4) + b0.toNat ≤ b2.toNat := by
                have e : (b1.toNat + 4) + b0.toNat = b0.toNat + b1.toNat + 4 := by
                  rw [Nat.add_comm (b1.toNat + 4), Nat.add_assoc]
                rw [e]; exact hp
              have hp2 : b1.toNat + 4 ≤ b2.toNat - b0.toNat := Nat.le_sub_of_add_le hp1
              exact decide_eq_true (Nat.le_sub_of_add_le hp2)
            | false =>
              have hn := of_decide_eq_false hD
              exact decide_eq_false (fun hSub =>
                hn (by
                  have s1 : b1.toNat + 4 ≤ b2.toNat - b0.toNat := Nat.add_le_of_le_sub hGe4 hSub
                  have s2 : (b1.toNat + 4) + b0.toNat ≤ b2.toNat := Nat.add_le_of_le_sub hLe s1
                  have e : (b1.toNat + 4) + b0.toNat = b0.toNat + b1.toNat + 4 := by
                    rw [Nat.add_comm (b1.toNat + 4), Nat.add_assoc]
                  rw [← e]; exact s2))
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, fits]
          rw [hTr4, hCmp, hIff]
        · have hLt4 := symBool_cmp_lt_uint hSub1 (symScalar_lit_eval_uint env .i64 _ hL4) hRemM hL4
          rw [hTr4, hLt4, hRemToNat, hBv4] at hTLt4
          have hpLt4 := of_decide_eq_true hTLt4
          have hDecF : decide (b0.toNat + b1.toNat + 4 ≤ b2.toNat) = false :=
            decide_eq_false (fun h => by
              have e : 4 + b0.toNat ≤ b0.toNat + b1.toNat + 4 := by
                rw [Nat.add_comm 4 b0.toNat]
                exact Nat.add_le_add_right (Nat.le_add_right _ _) 4
              have h4Sub : 4 ≤ b2.toNat - b0.toNat := Nat.le_sub_of_add_le (Nat.le_trans e h)
              exact Nat.not_le_of_gt hpLt4 h4Sub)
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, fits]
          rw [hDecF]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hTGt
        have hGt := of_decide_eq_true hTGt
        have hDecF : decide (b0.toNat + b1.toNat + 4 ≤ b2.toNat) = false :=
          decide_eq_false (fun h =>
            Nat.not_le_of_gt
              (Nat.lt_of_lt_of_le hGt
                (Nat.le_trans (Nat.le_add_right _ _) (Nat.le_add_right _ _))) h)
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, fits]
        rw [hDecF]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeL2Fits) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC13L2Fits b0.toNat b1.toNat b2.toNat fits :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, fits, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

/-! ## 7. `l1_needs_eviction` (`body_6`) -/

private noncomputable def treeL1Evict : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 6) [] 64
      (symProgEntry 6 Captured.body_6 threeU64Args) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem l1_evict_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_6 args →
      WellFormed (entryProgForBody Captured.program 6) { args := args }) ∧
    Spec.L1EvictContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_6 args →
      match args with
      | [.scalar sC, .scalar sL, .scalar sM] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 6
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ev : Bool,
          Spec.SatisfiesL1Evict sC.bits.toNat sL.bits.toNat sM.bits.toNat ev ∧
          Behavior ep q (.returned ⟨.bool ev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ev, ⟨[]⟩⟩)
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
    have hVE : ValidEntryArgs Captured.body_6 (threeU64Args.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ev : Bool := decide (b2.toNat < b0.toNat + b1.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 6) env
        (fun v => v = .bool ev) treeL1Evict := by
      dsimp only [treeL1Evict, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hFGt => ?_, fun hTGt => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hFGt
        have hLe : b0.toNat ≤ b2.toNat := Nat.le_of_not_lt (of_decide_eq_false hFGt)
        have hSub := symScalar_sub_uint hEv2 hEv0 hM2 hM0 hLe
        have hSubToNat : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat = b2.toNat - b0.toNat :=
          Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt (Nat.sub_le _ _) (Nat.lt_trans hM2 (by decide)))
        have hSubM : (BitVec.ofNat 128 (b2.toNat - b0.toNat)).toNat < intWidthModulus .i64 := by
          rw [hSubToNat]; exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM2
        have hCmp := symBool_cmp_gt_uint hEv1 hSub hM1 hSubM
        rw [hSubToNat] at hCmp
        have hIff : decide (b2.toNat - b0.toNat < b1.toNat) =
            decide (b2.toNat < b0.toNat + b1.toNat) := by
          cases hD : decide (b2.toNat < b0.toNat + b1.toNat) with
          | true =>
            have hp := of_decide_eq_true hD
            exact decide_eq_true (Nat.lt_of_not_le (fun hSub => by
              have hAdd := Nat.add_le_of_le_sub hLe hSub
              rw [Nat.add_comm] at hAdd
              exact Nat.not_lt_of_ge hAdd hp))
          | false =>
            have hn := of_decide_eq_false hD
            have hLeSum := Nat.le_of_not_lt hn
            have hLeSum' : b1.toNat + b0.toNat ≤ b2.toNat := by
              rw [Nat.add_comm]; exact hLeSum
            exact decide_eq_false (Nat.not_lt_of_ge (Nat.le_sub_of_add_le hLeSum'))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ev]
        rw [hCmp, hIff]
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hTGt
        have hGt := of_decide_eq_true hTGt
        have hDecT : decide (b2.toNat < b0.toNat + b1.toNat) = true :=
          decide_eq_true (Nat.lt_of_lt_of_le hGt (Nat.le_add_right _ _))
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ev]
        rw [hDecT]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 6)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeL1Evict) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesL1Evict b0.toNat b1.toNat b2.toNat ev :=
      ⟨of_decide_eq_true, decide_eq_true⟩
    exact ⟨hRes.1, hRes.2.2.1, ev, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨6, Captured.body_6, rfl, by decide, hCore⟩⟩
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

/-! ## 8. `is_cache_mode_allowed` (`body_7`) -/

private noncomputable def modeAllowedArgs : List SymVal :=
  [.scalar (.var 0 .i8 false), .bool (.var 1), .bool (.var 2), .bool (.var 3)]

private noncomputable def treeModeAllowed : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 7) [] 64
      (symProgEntry 7 Captured.body_7 modeAllowedArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem mode_allowed_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_7 args →
      WellFormed (entryProgForBody Captured.program 7) { args := args }) ∧
    Spec.ModeAllowedContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_7 args →
      match args with
      | [.scalar sM, .bool aP, .bool aO, .bool aB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 7
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesICC9ModeAllowed sM.bits.toNat aP aO aB ok ∧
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
    let ⟨aP, hv1⟩ := checkVal_bool_iff.mp hc1
    let ⟨aO, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨aB, hv3⟩ := checkVal_bool_iff.mp hc3
    have hArgsEq : args = [
        .scalar ⟨.i8, false, b0⟩, .bool aP, .bool aO, .bool aB] := by
      rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 := toNat_lt_modulus_of_trunc hTr0
    let env : SymEnv := fun n =>
      match n with
      | 0 => .scalar ⟨.i8, false, b0⟩
      | 1 => .bool aP
      | 2 => .bool aO
      | _ => .bool aB
    have hEv0 := symScalar_var_eval env 0 .i8 b0 rfl hTr0
    have e1 := symBool_var_eval env 1 aP rfl
    have e2 := symBool_var_eval env 2 aO rfl
    have e3 := symBool_var_eval env 3 aB rfl
    have hMap : modeAllowedArgs.map (SymVal.eval env) = [
        .scalar ⟨.i8, false, b0⟩, .bool aP, .bool aO, .bool aB] := by
      dsimp only [modeAllowedArgs, List.map]
      rw [symVal_var_eval env 0 .i8 b0 rfl hTr0,
          symVal_bool_var_eval env 1 aP rfl,
          symVal_bool_var_eval env 2 aO rfl,
          symVal_bool_var_eval env 3 aB rfl]
    have hVE : ValidEntryArgs Captured.body_7 (modeAllowedArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      if decide (b0.toNat = 0) then aP
      else if decide (b0.toNat = 1) then aO
      else if decide (b0.toNat = 2) then aB
      else false
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 7) env
        (fun v => v = .bool ok) treeModeAllowed := by
      dsimp only [treeModeAllowed, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL0 : (BitVec.ofNat 128 0).toNat < intWidthModulus .i8 := by decide
      have hL1 : (BitVec.ofNat 128 1).toNat < intWidthModulus .i8 := by decide
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hBv0 : (BitVec.ofNat 128 0).toNat = 0 := rfl
      have hBv1 : (BitVec.ofNat 128 1).toNat = 1 := rfl
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hTr0_8 : truncateBitsComp .i8 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := rfl
      have hTr1_8 : truncateBitsComp .i8 (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hF0
        have hn0 : ¬ (decide (b0.toNat = 0) = true) := by rw [hF0]; decide
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hF1
          have hn1 : ¬ (decide (b0.toNat = 1) = true) := by rw [hF1]; decide
          refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
          · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
            rw [hTr2_8, hEq2, hBv2] at hF2
            have hn2 : ¬ (decide (b0.toNat = 2) = true) := by rw [hF2]; decide
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [ite_prop_false hn0, ite_prop_false hn1, ite_prop_false hn2]
          · have hEq2 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL2) hM0 hL2
            rw [hTr2_8, hEq2, hBv2] at hT2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, ok]
            rw [e3, ite_prop_false hn0, ite_prop_false hn1, ite_prop_true hT2]
        · have hEq1 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL1) hM0 hL1
          rw [hTr1_8, hEq1, hBv1] at hT1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, ok]
          rw [e2, ite_prop_false hn0, ite_prop_true hT1]
      · have hEq0 := symBool_cmp_eq_uint hEv0 (symScalar_lit_eval_uint env .i8 _ hL0) hM0 hL0
        rw [hTr0_8, hEq0, hBv0] at hT0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, ok]
        rw [e1, ite_prop_true hT0]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 7)
      (cuts := []) (fuel := 64) rfl rfl env hVE (t := treeModeAllowed) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC9ModeAllowed b0.toNat aP aO aB ok := by
      dsimp only [Spec.SatisfiesICC9ModeAllowed, ok]
      cases h0 : decide (b0.toNat = 0) with
      | true =>
        rw [ite_prop_true (rfl : true = true)]
        have hp0 := of_decide_eq_true h0
        exact ⟨fun h => Or.inl ⟨hp0, h⟩,
               fun h => by
                 cases h with
                 | inl hA => exact hA.2
                 | inr hRest =>
                   cases hRest with
                   | inl hB =>
                     have e : 0 = 1 := hp0.symm.trans hB.1
                     cases e
                   | inr hC =>
                     have e : 0 = 2 := hp0.symm.trans hC.1
                     cases e⟩
      | false =>
        rw [ite_prop_false (by decide : ¬ (false = true))]
        have hn0 := of_decide_eq_false h0
        cases h1 : decide (b0.toNat = 1) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          have hp1 := of_decide_eq_true h1
          exact ⟨fun h => Or.inr (Or.inl ⟨hp1, h⟩),
                 fun h => by
                   cases h with
                   | inl hA => exact False.elim (hn0 hA.1)
                   | inr hRest =>
                     cases hRest with
                     | inl hB => exact hB.2
                     | inr hC =>
                       have e : 1 = 2 := hp1.symm.trans hC.1
                       cases e⟩
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          have hn1 := of_decide_eq_false h1
          cases h2 : decide (b0.toNat = 2) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            have hp2 := of_decide_eq_true h2
            exact ⟨fun h => Or.inr (Or.inr ⟨hp2, h⟩),
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hn0 hA.1)
                     | inr hRest =>
                       cases hRest with
                       | inl hB => exact False.elim (hn1 hB.1)
                       | inr hC => exact hC.2⟩
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            have hn2 := of_decide_eq_false h2
            exact ⟨fun h => (by cases h),
                   fun h => by
                     cases h with
                     | inl hA => exact False.elim (hn0 hA.1)
                     | inr hRest =>
                       cases hRest with
                       | inl hB => exact False.elim (hn1 hB.1)
                       | inr hC => exact False.elim (hn2 hC.1)⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨7, Captured.body_7, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
  let ⟨b0, hv0, _⟩ := checkVal_int_iff.mp hc0
  let ⟨b1, hv1⟩ := checkVal_bool_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3⟩ := checkVal_bool_iff.mp hc3
  have hEq : args = [
      .scalar ⟨.i8, false, b0⟩, .bool b1, .bool b2, .bool b3] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 9. `resolve_effective_cache_mode` (`body_8`) -/

private noncomputable def effModeArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i8 false), .bool (.var 2),
   .scalar (.var 3 .i8 false), .bool (.var 4), .bool (.var 5)]

private noncomputable def treeEffMode : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 8) [] 80
      (symProgEntry 8 Captured.body_8 effModeArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem eff_mode_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_8 args →
      WellFormed (entryProgForBody Captured.program 8) { args := args }) ∧
    Spec.EffModeContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_8 args →
      match args with
      | [.bool en, .scalar reqM, .bool reqOk, .scalar defM, .bool defOk, .bool allowO] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 8
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesICC9EffectiveMode
            en reqM.bits.toNat reqOk defM.bits.toNat defOk allowO sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
    let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
    have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
    let ⟨en, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨reqOk, hv2⟩ := checkVal_bool_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨defOk, hv4⟩ := checkVal_bool_iff.mp hc4
    let ⟨allowO, hv5⟩ := checkVal_bool_iff.mp hc5
    have hArgsEq : args = [
        .bool en, .scalar ⟨.i8, false, b1⟩, .bool reqOk,
        .scalar ⟨.i8, false, b3⟩, .bool defOk, .bool allowO] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool en
      | 1 => .scalar ⟨.i8, false, b1⟩
      | 2 => .bool reqOk
      | 3 => .scalar ⟨.i8, false, b3⟩
      | 4 => .bool defOk
      | _ => .bool allowO
    have e0 := symBool_var_eval env 0 en rfl
    have hEv1 := symScalar_var_eval env 1 .i8 b1 rfl hTr1
    have e2 := symBool_var_eval env 2 reqOk rfl
    have hEv3 := symScalar_var_eval env 3 .i8 b3 rfl hTr3
    have e4 := symBool_var_eval env 4 defOk rfl
    have e5 := symBool_var_eval env 5 allowO rfl
    have hMap : effModeArgs.map (SymVal.eval env) = [
        .bool en, .scalar ⟨.i8, false, b1⟩, .bool reqOk,
        .scalar ⟨.i8, false, b3⟩, .bool defOk, .bool allowO] := by
      dsimp only [effModeArgs, List.map]
      rw [symVal_bool_var_eval env 0 en rfl,
          symVal_var_eval env 1 .i8 b1 rfl hTr1,
          symVal_bool_var_eval env 2 reqOk rfl,
          symVal_var_eval env 3 .i8 b3 rfl hTr3,
          symVal_bool_var_eval env 4 defOk rfl,
          symVal_bool_var_eval env 5 allowO rfl]
    have hVE : ValidEntryArgs Captured.body_8 (effModeArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let outNat : Nat :=
      if !en then 2
      else if reqOk && decide (b1.toNat ≤ 2) then b1.toNat
      else if defOk && decide (b3.toNat ≤ 2) then b3.toNat
      else if allowO then 1 else 2
    let sOut : ScalarVal := ⟨.i8, false, BitVec.ofNat 128 outNat⟩
    have hOfToNat1 : BitVec.ofNat 128 b1.toNat = b1 :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b1.isLt)
    have hOfToNat3 : BitVec.ofNat 128 b3.toNat = b3 :=
      bitVec_eq_of_toNat_eq (Nat.mod_eq_of_lt b3.isLt)
    have hOutLe2 : outNat ≤ 2 := by
      dsimp only [outNat]
      cases en with
      | false => rw [ite_prop_true (by decide : (!false) = true)]; decide
      | true =>
        rw [ite_prop_false (by decide : ¬ ((!true) = true))]
        cases hR : (reqOk && decide (b1.toNat ≤ 2)) with
        | true =>
          rw [ite_prop_true (rfl : true = true)]
          cases reqOk with
          | false => cases hR
          | true => exact of_decide_eq_true hR
        | false =>
          rw [ite_prop_false (by decide : ¬ (false = true))]
          cases hD : (defOk && decide (b3.toNat ≤ 2)) with
          | true =>
            rw [ite_prop_true (rfl : true = true)]
            cases defOk with
            | false => cases hD
            | true => exact of_decide_eq_true hD
          | false =>
            rw [ite_prop_false (by decide : ¬ (false = true))]
            cases allowO <;> decide
    have hOutLtM : outNat < intWidthModulus .i8 := Nat.lt_of_le_of_lt hOutLe2 (by decide)
    have hOutToNat : sOut.bits.toNat = outNat :=
      Nat.mod_eq_of_lt (Nat.lt_trans hOutLtM (by decide))
    have hOutWf : sOut.wf = true := by
      dsimp only [ScalarVal.wf, sOut]
      have hBLt : (BitVec.ofNat 128 outNat).toNat < intWidthModulus .i8 := by
        rw [hOutToNat]; exact hOutLtM
      exact beq_iff_eq.mpr (truncateBits_of_toNat_lt hBLt)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 8) env
        (fun v => v = .scalar sOut) treeEffMode := by
      dsimp only [treeEffMode, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL2 : (BitVec.ofNat 128 2).toNat < intWidthModulus .i8 := by decide
      have hBv2 : (BitVec.ofNat 128 2).toNat = 2 := rfl
      have hTr2_8 : truncateBitsComp .i8 (BitVec.ofNat 128 2) = BitVec.ofNat 128 2 := rfl
      refine ⟨fun hFEn => ?_, fun hTEn => ?_⟩
      · rw [e0] at hFEn
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
        rw [hFEn, ite_prop_true (by decide : (!false) = true)]; rfl
      · rw [e0] at hTEn
        have hnNotEn : ¬ ((!en) = true) := by rw [hTEn]; decide
        refine ⟨fun hFReqOk => ?_, fun hTReqOk => ?_⟩
        · rw [e2] at hFReqOk
          have hnReq : ¬ ((reqOk && decide (b1.toNat ≤ 2)) = true) := by
            rw [hFReqOk]; intro h; cases h
          refine ⟨fun hFDefOk => ?_, fun hTDefOk => ?_⟩
          · rw [e4] at hFDefOk
            have hnDef : ¬ ((defOk && decide (b3.toNat ≤ 2)) = true) := by
              rw [hFDefOk]; intro h; cases h
            refine ⟨fun hFAl => ?_, fun hTAl => ?_⟩
            · rw [e5] at hFAl
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                  hFAl, ite_prop_false (by decide : ¬ (false = true))]; rfl
            · rw [e5] at hTAl
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
              rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                  ite_prop_true hTAl]; rfl
          · rw [e4] at hTDefOk
            refine ⟨fun hFDefLe => ?_, fun hTDefLe => ?_⟩
            · have hLe3 := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i8 _ hL2) hM3 hL2
              rw [hTr2_8, hLe3, hBv2] at hFDefLe
              have hnDef : ¬ ((defOk && decide (b3.toNat ≤ 2)) = true) := by
                rw [hTDefOk, hFDefLe]; decide
              refine ⟨fun hFAl => ?_, fun hTAl => ?_⟩
              · rw [e5] at hFAl
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                    hFAl, ite_prop_false (by decide : ¬ (false = true))]; rfl
              · rw [e5] at hTAl
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                    ite_prop_true hTAl]; rfl
            · have hLe3 := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i8 _ hL2) hM3 hL2
              rw [hTr2_8, hLe3, hBv2] at hTDefLe
              have hpDef : (defOk && decide (b3.toNat ≤ 2)) = true := by rw [hTDefOk, hTDefLe]; rfl
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, sOut, outNat]
              rw [hEv3, ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_true hpDef, hOfToNat3]
        · rw [e2] at hTReqOk
          refine ⟨fun hFReqLe => ?_, fun hTReqLe => ?_⟩
          · have hLe1 := symBool_cmp_le_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
            rw [hTr2_8, hLe1, hBv2] at hFReqLe
            have hnReq : ¬ ((reqOk && decide (b1.toNat ≤ 2)) = true) := by
              rw [hTReqOk, hFReqLe]; decide
            refine ⟨fun hFDefOk => ?_, fun hTDefOk => ?_⟩
            · rw [e4] at hFDefOk
              have hnDef : ¬ ((defOk && decide (b3.toNat ≤ 2)) = true) := by
                rw [hFDefOk]; intro h; cases h
              refine ⟨fun hFAl => ?_, fun hTAl => ?_⟩
              · rw [e5] at hFAl
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                    hFAl, ite_prop_false (by decide : ¬ (false = true))]; rfl
              · rw [e5] at hTAl
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                    ite_prop_true hTAl]; rfl
            · rw [e4] at hTDefOk
              refine ⟨fun hFDefLe => ?_, fun hTDefLe => ?_⟩
              · have hLe3 := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i8 _ hL2) hM3 hL2
                rw [hTr2_8, hLe3, hBv2] at hFDefLe
                have hnDef : ¬ ((defOk && decide (b3.toNat ≤ 2)) = true) := by
                  rw [hTDefOk, hFDefLe]; decide
                refine ⟨fun hFAl => ?_, fun hTAl => ?_⟩
                · rw [e5] at hFAl
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                  rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                      hFAl, ite_prop_false (by decide : ¬ (false = true))]; rfl
                · rw [e5] at hTAl
                  refine ⟨rfl, ?_⟩
                  dsimp only [SymVal.eval, SymScalar.eval, sOut, outNat]
                  rw [ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_false hnDef,
                      ite_prop_true hTAl]; rfl
              · have hLe3 := symBool_cmp_le_uint hEv3 (symScalar_lit_eval_uint env .i8 _ hL2) hM3 hL2
                rw [hTr2_8, hLe3, hBv2] at hTDefLe
                have hpDef : (defOk && decide (b3.toNat ≤ 2)) = true := by rw [hTDefOk, hTDefLe]; rfl
                refine ⟨rfl, ?_⟩
                dsimp only [SymVal.eval, sOut, outNat]
                rw [hEv3, ite_prop_false hnNotEn, ite_prop_false hnReq, ite_prop_true hpDef, hOfToNat3]
          · have hLe1 := symBool_cmp_le_uint hEv1 (symScalar_lit_eval_uint env .i8 _ hL2) hM1 hL2
            rw [hTr2_8, hLe1, hBv2] at hTReqLe
            have hpReq : (reqOk && decide (b1.toNat ≤ 2)) = true := by rw [hTReqOk, hTReqLe]; rfl
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sOut, outNat]
            rw [hEv1, ite_prop_false hnNotEn, ite_prop_true hpReq, hOfToNat1]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 8)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeEffMode) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC9EffectiveMode
        en b1.toNat reqOk b3.toNat defOk allowO sOut.bits.toNat := by
      rw [hOutToNat]
      refine ⟨hOutLe2, ?_, ?_, ?_, ?_⟩
      · intro hEnF
        dsimp only [outNat]
        rw [hEnF]; rfl
      · intro ⟨hEnT, hROk, hRLe⟩
        dsimp only [outNat]
        rw [hEnT, hROk, decide_eq_true hRLe]; rfl
      · intro ⟨hEnT, hNReq, hDOk, hDLe⟩
        dsimp only [outNat]
        have hnR : ¬ ((reqOk && decide (b1.toNat ≤ 2)) = true) := by
          cases reqOk with
          | false => intro h; cases h
          | true =>
            cases hL : decide (b1.toNat ≤ 2) with
            | false => intro h; cases h
            | true => exact False.elim (hNReq ⟨rfl, of_decide_eq_true hL⟩)
        rw [hEnT, ite_prop_false (by decide : ¬ ((!true) = true)),
            ite_prop_false hnR, hDOk, decide_eq_true hDLe]; rfl
      · intro ⟨hEnT, hNReq, hNDef⟩
        dsimp only [outNat]
        have hnR : ¬ ((reqOk && decide (b1.toNat ≤ 2)) = true) := by
          cases reqOk with
          | false => intro h; cases h
          | true =>
            cases hL : decide (b1.toNat ≤ 2) with
            | false => intro h; cases h
            | true => exact False.elim (hNReq ⟨rfl, of_decide_eq_true hL⟩)
        have hnD : ¬ ((defOk && decide (b3.toNat ≤ 2)) = true) := by
          cases defOk with
          | false => intro h; cases h
          | true =>
            cases hL : decide (b3.toNat ≤ 2) with
            | false => intro h; cases h
            | true => exact False.elim (hNDef ⟨rfl, of_decide_eq_true hL⟩)
        rw [hEnT, ite_prop_false (by decide : ¬ ((!true) = true)),
            ite_prop_false hnR, ite_prop_false hnD]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hOutWf, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨8, Captured.body_8, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  let ⟨v5, r5, hr5, hc5, hm5⟩ := checkArgsMatch_cons_iff.mp hm4
  have hr6 : r5 = [] := checkArgsMatch_nil_iff.mp hm5
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2⟩ := checkVal_bool_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4⟩ := checkVal_bool_iff.mp hc4
  let ⟨b5, hv5⟩ := checkVal_bool_iff.mp hc5
  have hEq : args = [
      .bool b0, .scalar ⟨.i8, false, b1⟩, .bool b2,
      .scalar ⟨.i8, false, b3⟩, .bool b4, .bool b5] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hr6, hv0, hv1, hv2, hv3, hv4, hv5]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 10. `staging_within_bounds` (`body_9`) -/

private noncomputable def stagingArgs : List SymVal :=
  [.bool (.var 0), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false),
   .scalar (.var 3 .i64 false), .scalar (.var 4 .i64 false)]

private noncomputable def treeStaging : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 9) [] 80
      (symProgEntry 9 Captured.body_9 stagingArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem staging_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_9 args →
      WellFormed (entryProgForBody Captured.program 9) { args := args }) ∧
    Spec.StagingContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_9 args →
      match args with
      | [.bool en, .scalar sD, .scalar sMaxD, .scalar sF, .scalar sMaxF] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 9
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          Spec.SatisfiesICC11Staging
            en sD.bits.toNat sMaxD.bits.toNat sF.bits.toNat sMaxF.bits.toNat ok ∧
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
    let ⟨en, hv0⟩ := checkVal_bool_iff.mp hc0
    let ⟨b1, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, hTr3⟩ := checkVal_int_iff.mp hc3
    let ⟨b4, hv4, hTr4⟩ := checkVal_int_iff.mp hc4
    have hArgsEq : args = [
        .bool en, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
      rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM1 := toNat_lt_modulus_of_trunc hTr1
    have hM2 := toNat_lt_modulus_of_trunc hTr2
    have hM3 := toNat_lt_modulus_of_trunc hTr3
    have hM4 := toNat_lt_modulus_of_trunc hTr4
    let env : SymEnv := fun n =>
      match n with
      | 0 => .bool en
      | 1 => .scalar ⟨.i64, false, b1⟩
      | 2 => .scalar ⟨.i64, false, b2⟩
      | 3 => .scalar ⟨.i64, false, b3⟩
      | _ => .scalar ⟨.i64, false, b4⟩
    have e0 := symBool_var_eval env 0 en rfl
    have hEv1 := symScalar_var_eval env 1 .i64 b1 rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 b2 rfl hTr2
    have hEv3 := symScalar_var_eval env 3 .i64 b3 rfl hTr3
    have hEv4 := symScalar_var_eval env 4 .i64 b4 rfl hTr4
    have hMap : stagingArgs.map (SymVal.eval env) = [
        .bool en, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
        .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
      dsimp only [stagingArgs, List.map]
      rw [symVal_bool_var_eval env 0 en rfl,
          symVal_var_eval env 1 .i64 b1 rfl hTr1,
          symVal_var_eval env 2 .i64 b2 rfl hTr2,
          symVal_var_eval env 3 .i64 b3 rfl hTr3,
          symVal_var_eval env 4 .i64 b4 rfl hTr4]
    have hVE : ValidEntryArgs Captured.body_9 (stagingArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let ok : Bool :=
      en && decide (b2.toNat ≤ 10) && decide (b1.toNat ≤ b2.toNat) &&
      decide (b4.toNat ≤ 100000) && decide (b3.toNat ≤ b4.toNat)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 9) env
        (fun v => v = .bool ok) treeStaging := by
      dsimp only [treeStaging, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      have hL10 : (BitVec.ofNat 128 10).toNat < intWidthModulus .i64 := by decide
      have hL100k : (BitVec.ofNat 128 100000).toNat < intWidthModulus .i64 := by decide
      have hBv10 : (BitVec.ofNat 128 10).toNat = 10 := rfl
      have hBv100k : (BitVec.ofNat 128 100000).toNat = 100000 := rfl
      have hTr10 : truncateBitsComp .i64 (BitVec.ofNat 128 10) = BitVec.ofNat 128 10 := rfl
      have hTr100k : truncateBitsComp .i64 (BitVec.ofNat 128 100000) = BitVec.ofNat 128 100000 := rfl
      refine ⟨fun hF0 => ?_, fun hT0 => ?_⟩
      · rw [e0] at hF0
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, ok]
        rw [hF0]; rfl
      · rw [e0] at hT0
        refine ⟨fun hF1 => ?_, fun hT1 => ?_⟩
        · have hC1 := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL10) hM2 hL10
          rw [hTr10, hC1, hBv10] at hF1
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, ok]
          rw [hT0, hF1]; rfl
        · have hC1 := symBool_cmp_le_uint hEv2 (symScalar_lit_eval_uint env .i64 _ hL10) hM2 hL10
          rw [hTr10, hC1, hBv10] at hT1
          refine ⟨fun hF2 => ?_, fun hT2 => ?_⟩
          · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at hF2
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, SymBool.eval, ok]
            rw [hT0, hT1, hF2]; rfl
          · rw [symBool_cmp_le_uint hEv1 hEv2 hM1 hM2] at hT2
            refine ⟨fun hF3 => ?_, fun hT3 => ?_⟩
            · have hC3 := symBool_cmp_le_uint hEv4 (symScalar_lit_eval_uint env .i64 _ hL100k) hM4 hL100k
              rw [hTr100k, hC3, hBv100k] at hF3
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, SymBool.eval, ok]
              rw [hT0, hT1, hT2, hF3]; rfl
            · have hC3 := symBool_cmp_le_uint hEv4 (symScalar_lit_eval_uint env .i64 _ hL100k) hM4 hL100k
              rw [hTr100k, hC3, hBv100k] at hT3
              refine ⟨rfl, ?_⟩
              dsimp only [SymVal.eval, ok]
              rw [hT0, hT1, hT2, hT3, symBool_cmp_le_uint hEv3 hEv4 hM3 hM4]; rfl
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 9)
      (cuts := []) (fuel := 80) rfl rfl env hVE (t := treeStaging) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hSat : Spec.SatisfiesICC11Staging en b1.toNat b2.toNat b3.toNat b4.toNat ok := by
      dsimp only [Spec.SatisfiesICC11Staging, ok]
      cases en with
      | false => exact ⟨fun h => (by cases h), fun h => (by cases h.1)⟩
      | true =>
        cases h1 : decide (b2.toNat ≤ 10) with
        | false =>
          exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h1) h.2.1)⟩
        | true =>
          cases h2 : decide (b1.toNat ≤ b2.toNat) with
          | false =>
            exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h2) h.2.2.1)⟩
          | true =>
            cases h3 : decide (b4.toNat ≤ 100000) with
            | false =>
              exact ⟨fun h => (by cases h), fun h => False.elim ((of_decide_eq_false h3) h.2.2.2.1)⟩
            | true =>
              exact ⟨fun h4 => ⟨rfl, of_decide_eq_true h1, of_decide_eq_true h2,
                                of_decide_eq_true h3, of_decide_eq_true h4⟩,
                     fun h => decide_eq_true h.2.2.2.2⟩
    exact ⟨hRes.1, hRes.2.2.1, ok, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨9, Captured.body_9, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
  let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
  let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
  let ⟨v4, r4, hr4, hc4, hm4⟩ := checkArgsMatch_cons_iff.mp hm3
  have hr5 : r4 = [] := checkArgsMatch_nil_iff.mp hm4
  let ⟨b0, hv0⟩ := checkVal_bool_iff.mp hc0
  let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
  let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
  let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
  let ⟨b4, hv4, _⟩ := checkVal_int_iff.mp hc4
  have hEq : args = [
      .bool b0, .scalar ⟨.i64, false, b1⟩, .scalar ⟨.i64, false, b2⟩,
      .scalar ⟨.i64, false, b3⟩, .scalar ⟨.i64, false, b4⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hr5, hv0, hv1, hv2, hv3, hv4]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## Top-Level CrateTheorem (`10/10` bodies) -/

public theorem verify : Expected.claim := by
  have h0 := can_serve_proof
  have h1 := meta_fresh_proof
  have h2 := disc_wipe_proof
  have h3 := key_wipe_proof
  have h4 := shred_bound_proof
  have h5 := l2_fits_proof
  have h6 := l1_evict_proof
  have h7 := mode_allowed_proof
  have h8 := eff_mode_proof
  have h9 := staging_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨h0.2, h1.2, h2.2, h3.2, h4.2, h5.2, h6.2, h7.2, h8.2, h9.2⟩⟩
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
                    | succ _ => cases hFound

end Proof
