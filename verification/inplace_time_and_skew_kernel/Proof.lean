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

private abbrev u64Ty : MirTy := .int .i64 false
private abbrev u32Ty : MirTy := .int .i32 false

private theorem toNat_lt_modulus_of_trunc {w : IntWidth} {b : BitVec 128}
    (h : truncateBits w b = b) : b.toNat < intWidthModulus w := by
  rw [← h, toNat_truncateBits]
  exact Nat.mod_lt _ (intWidth_modulus_pos w)

private theorem toNat_le_u64Max {b : BitVec 128} (h : truncateBits .i64 b = b) :
    b.toNat ≤ Spec.u64Max :=
  Nat.le_of_lt_succ (toNat_lt_modulus_of_trunc h)

private theorem toNat_le_u32Max {b : BitVec 128} (h : truncateBits .i32 b = b) :
    b.toNat ≤ Spec.u32Max :=
  Nat.le_of_lt_succ (toNat_lt_modulus_of_trunc h)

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

private theorem symScalar_add_one_uint {env : SymEnv} {l : SymScalar}
    {w : IntWidth} {b oneBits : BitVec 128}
    (hL : l.eval env = ⟨w, false, b⟩)
    (hOneEq : oneBits = BitVec.ofNat 128 1)
    (h1 : b.toNat + 1 < intWidthModulus w) :
    (SymScalar.binOp .add l (.lit ⟨w, false, oneBits⟩)).eval env =
      ⟨w, false, BitVec.ofNat 128 (b.toNat + 1)⟩ := by
  subst hOneEq
  have hB : b.toNat < intWidthModulus w := Nat.lt_of_succ_lt h1
  have hOneLt : (BitVec.ofNat 128 1).toNat < intWidthModulus w := by
    change 1 < intWidthModulus w
    cases w <;> decide
  have hOneTr : truncateBitsComp w (BitVec.ofNat 128 1) = BitVec.ofNat 128 1 := by
    rw [truncateBitsComp_eq, truncateBits_of_toNat_lt hOneLt]
  have hOneToNat : (BitVec.ofNat 128 1).toNat = 1 := rfl
  dsimp only [SymScalar.eval]
  rw [hL, hOneTr, evalBinOpComp_eq, evalBinOp_add_unsigned_eq w hB hOneLt,
      hOneToNat, Anneal.MirSymExec.Internal.nat_mod_eq_of_lt h1]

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

/-! ## 1. HLC `I-T5` Cluster (`body_0`, `body_1`, `body_2`) -/

private noncomputable def hlcSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i32 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeHlcValid : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 0) [] 24
      (symProgEntry 0 Captured.body_0 hlcSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeHlcPhys : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 1) [] 32
      (symProgEntry 1 Captured.body_1 hlcSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeHlcLog : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 2) [] 32
      (symProgEntry 2 Captured.body_2 hlcSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem hlc_cluster_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_0 args →
      WellFormed (entryProgForBody Captured.program 0) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_1 args →
      WellFormed (entryProgForBody Captured.program 1) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_2 args →
      WellFormed (entryProgForBody Captured.program 2) { args := args }) ∧
    Spec.HlcClusterContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [u64Ty, u32Ty, u64Ty] = true →
      match args with
      | [.scalar sPhys, .scalar sLog, .scalar sNow] =>
        let q : Query := { args := args }
        let epV := entryProgForBody Captured.program 0
        let epP := entryProgForBody Captured.program 1
        let epL := entryProgForBody Captured.program 2
        WellFormed epV q ∧ (¬ Diverges epV q) ∧
        WellFormed epP q ∧ (¬ Diverges epP q) ∧
        WellFormed epL q ∧ (¬ Diverges epL q) ∧
        ∃ (valid : Bool) (sPhys' sLog' : ScalarVal),
          sPhys'.width = .i64 ∧ sPhys'.signed = false ∧ sPhys'.wf = true ∧
          sLog'.width = .i32 ∧ sLog'.signed = false ∧ sLog'.wf = true ∧
          Spec.SatisfiesIT5 sPhys.bits.toNat sLog.bits.toNat sNow.bits.toNat
            valid sPhys'.bits.toNat sLog'.bits.toNat ∧
          Behavior epV q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost epV q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          Behavior epP q (.returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          SatisfiesPost epP q (fun out => out = .returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          Behavior epL q (.returned ⟨.scalar sLog', ⟨[]⟩⟩) ∧
          SatisfiesPost epL q (fun out => out = .returned ⟨.scalar sLog', ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨bPhys, hv1, hTrPhys⟩ := checkVal_int_iff.mp hc1
    let ⟨bLog, hv2, hTrLog⟩ := checkVal_int_iff.mp hc2
    let ⟨bNow, hv3, hTrNow⟩ := checkVal_int_iff.mp hc3
    have hArgsEq : args = [.scalar ⟨.i64, false, bPhys⟩, .scalar ⟨.i32, false, bLog⟩, .scalar ⟨.i64, false, bNow⟩] := by
      rw [hr1, hr2, hr3, hr4, hv1, hv2, hv3]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hPhysMod : bPhys.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTrPhys
    have hLogMod : bLog.toNat < intWidthModulus .i32 := toNat_lt_modulus_of_trunc hTrLog
    have hNowMod : bNow.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTrNow
    have hPhysLe : bPhys.toNat ≤ Spec.u64Max := toNat_le_u64Max hTrPhys
    have hLogLe : bLog.toNat ≤ Spec.u32Max := toNat_le_u32Max hTrLog
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bPhys⟩
      | 1 => .scalar ⟨.i32, false, bLog⟩
      | _ => .scalar ⟨.i64, false, bNow⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bPhys rfl hTrPhys
    have hEv1 := symScalar_var_eval env 1 .i32 bLog rfl hTrLog
    have hEv2 := symScalar_var_eval env 2 .i64 bNow rfl hTrNow
    have hMap : hlcSymArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bPhys⟩, .scalar ⟨.i32, false, bLog⟩, .scalar ⟨.i64, false, bNow⟩] := by
      dsimp only [hlcSymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bPhys rfl hTrPhys,
          symVal_var_eval env 1 .i32 bLog rfl hTrLog,
          symVal_var_eval env 2 .i64 bNow rfl hTrNow]
    have hVE0 : ValidEntryArgs Captured.body_0 (hlcSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE1 : ValidEntryArgs Captured.body_1 (hlcSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE2 : ValidEntryArgs Captured.body_2 (hlcSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hU32MaxLt : (BitVec.ofNat 128 4294967295).toNat < intWidthModulus .i32 := by decide
    have hU64MaxLt : (BitVec.ofNat 128 18446744073709551615).toNat < intWidthModulus .i64 := by decide
    have hU32MaxTr : truncateBitsComp .i32 (BitVec.ofNat 128 4294967295) =
        BitVec.ofNat 128 4294967295 := by decide
    have hU64MaxTr : truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615) =
        BitVec.ofNat 128 18446744073709551615 := by decide
    have hC1 : (SymBool.cmp .gt (.var 2 .i64 false) (.var 0 .i64 false)).eval env =
        decide (bPhys.toNat < bNow.toNat) :=
      symBool_cmp_gt_uint hEv2 hEv0 hNowMod hPhysMod
    have hC2 : (SymBool.cmp .lt (.var 1 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 4294967295)⟩)).eval env =
        decide (bLog.toNat < Spec.u32Max) := by
      rw [hU32MaxTr]
      exact symBool_cmp_lt_uint hEv1
        (symScalar_lit_eval_uint env .i32 (BitVec.ofNat 128 4294967295) hU32MaxLt)
        hLogMod hU32MaxLt
    have hC3 : (SymBool.cmp .lt (.var 0 .i64 false)
        (.lit ⟨.i64, false, truncateBitsComp .i64 (BitVec.ofNat 128 18446744073709551615)⟩)).eval env =
        decide (bPhys.toNat < Spec.u64Max) := by
      rw [hU64MaxTr]
      exact symBool_cmp_lt_uint hEv0
        (symScalar_lit_eval_uint env .i64 (BitVec.ofNat 128 18446744073709551615) hU64MaxLt)
        hPhysMod hU64MaxLt
    let valid : Bool :=
      if bPhys.toNat < bNow.toNat then true
      else if bLog.toNat < Spec.u32Max then true
      else decide (bPhys.toNat < Spec.u64Max)
    let sPhys' : ScalarVal :=
      if bPhys.toNat < bNow.toNat then ⟨.i64, false, bNow⟩
      else if bLog.toNat < Spec.u32Max then ⟨.i64, false, bPhys⟩
      else if bPhys.toNat < Spec.u64Max then ⟨.i64, false, BitVec.ofNat 128 (bPhys.toNat + 1)⟩
      else ⟨.i64, false, bPhys⟩
    let sLog' : ScalarVal :=
      if bPhys.toNat < bNow.toNat then ⟨.i32, false, BitVec.ofNat 128 0⟩
      else if bLog.toNat < Spec.u32Max then ⟨.i32, false, BitVec.ofNat 128 (bLog.toNat + 1)⟩
      else if bPhys.toNat < Spec.u64Max then ⟨.i32, false, BitVec.ofNat 128 0⟩
      else ⟨.i32, false, bLog⟩
    have hHolds0 : SymTreeHolds (entryProgForBody Captured.program 0) env
        (fun v => v = .bool valid) treeHlcValid := by
      dsimp only [treeHlcValid, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [hC1] at hNotGt
        have hPGeN : ¬ (bPhys.toNat < bNow.toNat) := of_decide_eq_false hNotGt
        refine ⟨fun hNotLog => ?_, fun hLogLt => ?_⟩
        · rw [hC2] at hNotLog
          have hLGe : ¬ (bLog.toNat < Spec.u32Max) := of_decide_eq_false hNotLog
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, valid]
          rw [hC3, ite_prop_false hPGeN, ite_prop_false hLGe]
        · rw [hC2] at hLogLt
          have hLLt : bLog.toNat < Spec.u32Max := of_decide_eq_true hLogLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, valid]
          rw [ite_prop_false hPGeN, ite_prop_true hLLt]
      · rw [hC1] at hGt
        have hPLtN : bPhys.toNat < bNow.toNat := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, valid]
        rw [ite_prop_true hPLtN]
    have hHolds1 : SymTreeHolds (entryProgForBody Captured.program 1) env
        (fun v => v = .scalar sPhys') treeHlcPhys := by
      dsimp only [treeHlcPhys, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [hC1] at hNotGt
        have hPGeN : ¬ (bPhys.toNat < bNow.toNat) := of_decide_eq_false hNotGt
        refine ⟨fun hNotLog => ?_, fun hLogLt => ?_⟩
        · rw [hC2] at hNotLog
          have hLGe : ¬ (bLog.toNat < Spec.u32Max) := of_decide_eq_false hNotLog
          refine ⟨fun hNotPhys => ?_, fun hPhysLt => ?_⟩
          · rw [hC3] at hNotPhys
            have hPGe : ¬ (bPhys.toNat < Spec.u64Max) := of_decide_eq_false hNotPhys
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sPhys']
            rw [hEv0, ite_prop_false hPGeN, ite_prop_false hLGe, ite_prop_false hPGe]
          · rw [hC3] at hPhysLt
            have hPLt : bPhys.toNat < Spec.u64Max := of_decide_eq_true hPhysLt
            have hAdd1Lt : bPhys.toNat + 1 < intWidthModulus .i64 := Nat.succ_lt_succ hPLt
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sPhys']
            rw [symScalar_add_one_uint hEv0 (by decide) hAdd1Lt,
                ite_prop_false hPGeN, ite_prop_false hLGe, ite_prop_true hPLt]
        · rw [hC2] at hLogLt
          have hLLt : bLog.toNat < Spec.u32Max := of_decide_eq_true hLogLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sPhys']
          rw [hEv0, ite_prop_false hPGeN, ite_prop_true hLLt]
      · rw [hC1] at hGt
        have hPLtN : bPhys.toNat < bNow.toNat := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sPhys']
        rw [hEv2, ite_prop_true hPLtN]
    have hHolds2 : SymTreeHolds (entryProgForBody Captured.program 2) env
        (fun v => v = .scalar sLog') treeHlcLog := by
      dsimp only [treeHlcLog, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGt => ?_, fun hGt => ?_⟩
      · rw [hC1] at hNotGt
        have hPGeN : ¬ (bPhys.toNat < bNow.toNat) := of_decide_eq_false hNotGt
        refine ⟨fun hNotLog => ?_, fun hLogLt => ?_⟩
        · rw [hC2] at hNotLog
          have hLGe : ¬ (bLog.toNat < Spec.u32Max) := of_decide_eq_false hNotLog
          refine ⟨fun hNotPhys => ?_, fun hPhysLt => ?_⟩
          · rw [hC3] at hNotPhys
            have hPGe : ¬ (bPhys.toNat < Spec.u64Max) := of_decide_eq_false hNotPhys
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sLog']
            rw [hEv1, ite_prop_false hPGeN, ite_prop_false hLGe, ite_prop_false hPGe]
          · rw [hC3] at hPhysLt
            have hPLt : bPhys.toNat < Spec.u64Max := of_decide_eq_true hPhysLt
            refine ⟨rfl, ?_⟩
            dsimp only [SymVal.eval, sLog']
            rw [ite_prop_false hPGeN, ite_prop_false hLGe, ite_prop_true hPLt]
            rfl
        · rw [hC2] at hLogLt
          have hLLt : bLog.toNat < Spec.u32Max := of_decide_eq_true hLogLt
          have hAdd1Lt : bLog.toNat + 1 < intWidthModulus .i32 := Nat.succ_lt_succ hLLt
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sLog']
          rw [symScalar_add_one_uint hEv1 (by decide) hAdd1Lt,
              ite_prop_false hPGeN, ite_prop_true hLLt]
      · rw [hC1] at hGt
        have hPLtN : bPhys.toNat < bNow.toNat := of_decide_eq_true hGt
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sLog']
        rw [ite_prop_true hPLtN]
        rfl
    have hRes0 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 0)
      (cuts := []) (fuel := 24) rfl rfl env hVE0 (t := treeHlcValid) rfl hHolds0
    have hRes1 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 1)
      (cuts := []) (fuel := 32) rfl rfl env hVE1 (t := treeHlcPhys) rfl hHolds1
    have hRes2 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 2)
      (cuts := []) (fuel := 32) rfl rfl env hVE2 (t := treeHlcLog) rfl hHolds2
    dsimp only at hRes0 hRes1 hRes2
    rw [hMap] at hRes0 hRes1 hRes2
    have hDom :
        sPhys'.width = .i64 ∧ sPhys'.signed = false ∧ sPhys'.wf = true ∧
        sLog'.width = .i32 ∧ sLog'.signed = false ∧ sLog'.wf = true ∧
        Spec.SatisfiesIT5 bPhys.toNat bLog.toNat bNow.toNat
          valid sPhys'.bits.toNat sLog'.bits.toNat := by
      unfold valid sPhys' sLog'
      cases Decidable.em (bPhys.toNat < bNow.toNat) with
      | inl hGt =>
        rw [ite_prop_true hGt, ite_prop_true hGt, ite_prop_true hGt]
        have hWfNow : ScalarVal.wf ⟨.i64, false, bNow⟩ = true := beq_iff_eq.mpr hTrNow
        refine ⟨rfl, rfl, hWfNow, rfl, rfl, by decide, ?_⟩
        dsimp only [Spec.SatisfiesIT5]
        refine ⟨⟨fun _ hEx => absurd hGt (Nat.not_lt_of_ge hEx.2.2), fun _ => rfl⟩,
                fun _ => Or.inl hGt,
                fun _ => ⟨Nat.le_refl _, Nat.le_of_lt hGt⟩,
                fun h => (by cases h)⟩
      | inr hNotGt =>
        rw [ite_prop_false hNotGt, ite_prop_false hNotGt, ite_prop_false hNotGt]
        have hNowLe : bNow.toNat ≤ bPhys.toNat := Nat.le_of_not_lt hNotGt
        cases Decidable.em (bLog.toNat < Spec.u32Max) with
        | inl hLogLt =>
          rw [ite_prop_true hLogLt, ite_prop_true hLogLt, ite_prop_true hLogLt]
          have hWfPhys : ScalarVal.wf ⟨.i64, false, bPhys⟩ = true := beq_iff_eq.mpr hTrPhys
          have hAdd1Lt128 : bLog.toNat + 1 < Nat.pow 2 128 :=
            Nat.lt_trans (Nat.succ_lt_succ hLogLt) (by decide)
          have hAdd1ToNat : (BitVec.ofNat 128 (bLog.toNat + 1)).toNat = bLog.toNat + 1 :=
            Nat.mod_eq_of_lt hAdd1Lt128
          have hAdd1Mod : (BitVec.ofNat 128 (bLog.toNat + 1)).toNat < intWidthModulus .i32 := by
            rw [hAdd1ToNat]; exact Nat.succ_lt_succ hLogLt
          have hWfLog' : ScalarVal.wf ⟨.i32, false, BitVec.ofNat 128 (bLog.toNat + 1)⟩ = true :=
            beq_iff_eq.mpr (truncateBits_of_toNat_lt hAdd1Mod)
          refine ⟨rfl, rfl, hWfPhys, rfl, rfl, hWfLog', ?_⟩
          dsimp only [Spec.SatisfiesIT5]
          rw [hAdd1ToNat]
          refine ⟨⟨fun _ hEx => absurd hLogLt (by rw [hEx.2.1]; exact Nat.lt_irrefl _), fun _ => rfl⟩,
                  fun _ => Or.inr ⟨rfl, Nat.lt_succ_self _⟩,
                  fun _ => ⟨hNowLe, Nat.le_refl _⟩,
                  fun h => (by cases h)⟩
        | inr hNotLogLt =>
          rw [ite_prop_false hNotLogLt, ite_prop_false hNotLogLt, ite_prop_false hNotLogLt]
          have hLogEq : bLog.toNat = Spec.u32Max :=
            Nat.le_antisymm hLogLe (Nat.le_of_not_lt hNotLogLt)
          cases Decidable.em (bPhys.toNat < Spec.u64Max) with
          | inl hPhysLt =>
            rw [decide_eq_true hPhysLt, ite_prop_true hPhysLt, ite_prop_true hPhysLt]
            have hAdd1Lt128 : bPhys.toNat + 1 < Nat.pow 2 128 :=
              Nat.lt_trans (Nat.succ_lt_succ hPhysLt) (by decide)
            have hAdd1ToNat : (BitVec.ofNat 128 (bPhys.toNat + 1)).toNat = bPhys.toNat + 1 :=
              Nat.mod_eq_of_lt hAdd1Lt128
            have hAdd1Mod : (BitVec.ofNat 128 (bPhys.toNat + 1)).toNat < intWidthModulus .i64 := by
              rw [hAdd1ToNat]; exact Nat.succ_lt_succ hPhysLt
            have hWfPhys' : ScalarVal.wf ⟨.i64, false, BitVec.ofNat 128 (bPhys.toNat + 1)⟩ = true :=
              beq_iff_eq.mpr (truncateBits_of_toNat_lt hAdd1Mod)
            refine ⟨rfl, rfl, hWfPhys', rfl, rfl, by decide, ?_⟩
            dsimp only [Spec.SatisfiesIT5]
            rw [hAdd1ToNat]
            refine ⟨⟨fun _ hEx => absurd hPhysLt (by rw [hEx.1]; exact Nat.lt_irrefl _), fun _ => rfl⟩,
                    fun _ => Or.inl (Nat.lt_succ_self _),
                    fun _ => ⟨Nat.le_trans hNowLe (Nat.le_succ _), Nat.le_succ _⟩,
                    fun h => (by cases h)⟩
          | inr hNotPhysLt =>
            rw [decide_eq_false hNotPhysLt, ite_prop_false hNotPhysLt, ite_prop_false hNotPhysLt]
            have hPhysEq : bPhys.toNat = Spec.u64Max :=
              Nat.le_antisymm hPhysLe (Nat.le_of_not_lt hNotPhysLt)
            have hWfPhys : ScalarVal.wf ⟨.i64, false, bPhys⟩ = true := beq_iff_eq.mpr hTrPhys
            have hWfLog : ScalarVal.wf ⟨.i32, false, bLog⟩ = true := beq_iff_eq.mpr hTrLog
            refine ⟨rfl, rfl, hWfPhys, rfl, rfl, hWfLog, ?_⟩
            dsimp only [Spec.SatisfiesIT5]
            refine ⟨⟨fun h => (by cases h), fun hNot => False.elim (hNot ⟨hPhysEq, hLogEq, hNowLe⟩)⟩,
                    fun h => (by cases h),
                    fun h => (by cases h),
                    fun _ => ⟨rfl, rfl⟩⟩
    exact ⟨hRes0.1, hRes0.2.2.1, hRes1.1, hRes1.2.2.1, hRes2.1, hRes2.2.2.1,
      valid, sPhys', sLog', hDom.1, hDom.2.1, hDom.2.2.1, hDom.2.2.2.1,
      hDom.2.2.2.2.1, hDom.2.2.2.2.2.1, hDom.2.2.2.2.2.2,
      hRes0.2.1, hRes0.2.2.2 _ rfl,
      hRes1.2.1, hRes1.2.2.2 _ rfl,
      hRes2.2.1, hRes2.2.2.2 _ rfl⟩
  have hWfAll : ∀ args : List Val, checkArgsMatch args [u64Ty, u32Ty, u64Ty] = true →
      WellFormed (entryProgForBody Captured.program 0) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 1) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 2) { args := args } := by
    intro args hM
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hM
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    let ⟨v3, r3, hr3, hc3, hm3⟩ := checkArgsMatch_cons_iff.mp hm2
    have hr4 : r3 = [] := checkArgsMatch_nil_iff.mp hm3
    let ⟨b1, hv1, _⟩ := checkVal_int_iff.mp hc1
    let ⟨b2, hv2, _⟩ := checkVal_int_iff.mp hc2
    let ⟨b3, hv3, _⟩ := checkVal_int_iff.mp hc3
    have hEq : args = [.scalar ⟨.i64, false, b1⟩, .scalar ⟨.i32, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
      rw [hr1, hr2, hr3, hr4, hv1, hv2, hv3]
    have hC := hCore args hM
    rw [hEq] at hC ⊢
    exact ⟨hC.1, hC.2.2.1, hC.2.2.2.2.1⟩
  refine ⟨fun args hV => (hWfAll args hV).1,
          fun args hV => (hWfAll args hV).2.1,
          fun args hV => (hWfAll args hV).2.2,
          ⟨0, 1, 2, Captured.body_0, Captured.body_1, Captured.body_2,
           rfl, rfl, rfl, by decide, by decide, by decide,
           fun args hV _ _ => hCore args hV⟩⟩

/-! ## 2. `skew_abs_ms` (`I-T6`, `body_3`) -/

private noncomputable def skew2SymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false)]

private noncomputable def treeSkewAbs : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 32
      (symProgEntry 3 Captured.body_3 skew2SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem skew_abs_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.SkewAbsContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sA, .scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          Spec.SatisfiesSkewAbs sA.bits.toNat sB.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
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
    have hMap : skew2SymArgs.map (SymVal.eval env) =
        [.scalar ⟨.i64, false, bA⟩, .scalar ⟨.i64, false, bB⟩] := by
      dsimp only [skew2SymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bA rfl hTr0,
          symVal_var_eval env 1 .i64 bB rfl hTr1]
    have hVE : ValidEntryArgs Captured.body_3 (skew2SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let dist : Nat := (bA.toNat - bB.toNat) + (bB.toNat - bA.toNat)
    let sOut : ScalarVal := ⟨.i64, false, BitVec.ofNat 128 dist⟩
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
        (fun v => v = .scalar sOut) treeSkewAbs := by
      dsimp only [treeSkewAbs, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotGe => ?_, fun hGe => ?_⟩
      · rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1] at hNotGe
        have hALtB : bA.toNat < bB.toNat := Nat.lt_of_not_le (of_decide_eq_false hNotGe)
        have hALeB : bA.toNat ≤ bB.toNat := Nat.le_of_lt hALtB
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, dist]
        rw [symScalar_sub_uint hEv1 hEv0 hM1 hM0 hALeB, Nat.sub_eq_zero_of_le hALeB, Nat.zero_add]
      · rw [symBool_cmp_ge_uint hEv0 hEv1 hM0 hM1] at hGe
        have hBLeA : bB.toNat ≤ bA.toNat := of_decide_eq_true hGe
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sOut, dist]
        rw [symScalar_sub_uint hEv0 hEv1 hM0 hM1 hBLeA, Nat.sub_eq_zero_of_le hBLeA, Nat.add_zero]
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
      (cuts := []) (fuel := 32) rfl rfl env hVE (t := treeSkewAbs) rfl hHolds
    dsimp only at hRes
    rw [hMap] at hRes
    have hDistMod : dist < intWidthModulus .i64 := by
      dsimp only [dist]
      cases Nat.le_total bA.toNat bB.toNat with
      | inl hLe =>
        rw [Nat.sub_eq_zero_of_le hLe, Nat.zero_add]
        exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM1
      | inr hGe =>
        rw [Nat.sub_eq_zero_of_le hGe, Nat.add_zero]
        exact Nat.lt_of_le_of_lt (Nat.sub_le _ _) hM0
    have hDistLt128 : dist < Nat.pow 2 128 := Nat.lt_trans hDistMod (by decide)
    have hOutToNat : sOut.bits.toNat = dist := Nat.mod_eq_of_lt hDistLt128
    have hOutMod : sOut.bits.toNat < intWidthModulus .i64 := by rw [hOutToNat]; exact hDistMod
    have hWfOut : sOut.wf = true := beq_iff_eq.mpr (truncateBits_of_toNat_lt hOutMod)
    have hSat : Spec.SatisfiesSkewAbs bA.toNat bB.toNat sOut.bits.toNat := by
      dsimp only [Spec.SatisfiesSkewAbs]
      rw [hOutToNat]
      dsimp only [dist]
      refine ⟨rfl, ?_, ?_, ?_⟩
      · cases Nat.le_total bA.toNat bB.toNat with
        | inl hLe =>
          rw [Nat.sub_eq_zero_of_le hLe, Nat.zero_add]
          exact ⟨fun h0 => Nat.le_antisymm hLe (Nat.le_of_sub_eq_zero h0),
                 fun hEq => by rw [hEq, Nat.sub_self]⟩
        | inr hGe =>
          rw [Nat.sub_eq_zero_of_le hGe, Nat.add_zero]
          exact ⟨fun h0 => Nat.le_antisymm (Nat.le_of_sub_eq_zero h0) hGe,
                 fun hEq => by rw [hEq, Nat.sub_self]⟩
      · intro hBLeA
        rw [Nat.sub_eq_zero_of_le hBLeA, Nat.add_zero, Nat.sub_add_cancel hBLeA]
      · intro hALeB
        rw [Nat.sub_eq_zero_of_le hALeB, Nat.zero_add, Nat.sub_add_cancel hALeB]
    exact ⟨hRes.1, hRes.2.2.1, sOut, rfl, rfl, hWfOut, hSat, hRes.2.1, hRes.2.2.2 _ rfl⟩
  refine ⟨?_, ⟨3, Captured.body_3, rfl, by decide, hCore⟩⟩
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

/-! ## 3. `classify_skew_code` & `should_refuse_skew_writes` (`I-T6`, `body_4`, `body_5`) -/

private noncomputable def skew3SymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false), .scalar (.var 2 .i64 false)]

private noncomputable def treeClassify : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 4) [] 32
      (symProgEntry 4 Captured.body_4 skew3SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private noncomputable def treeRefuse : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 64
      (symProgEntry 5 Captured.body_5 skew3SymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem skew_classify_and_refuse_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.SkewClassifyContract Captured.program ∧
    Spec.SkewRefuseContract Captured.program := by
  have hCore : ∀ (args : List Val),
      checkArgsMatch args [u64Ty, u64Ty, u64Ty] = true →
      match args with
      | [.scalar sSkew, .scalar sSoft, .scalar sHard] =>
        let q : Query := { args := args }
        let epC := entryProgForBody Captured.program 4
        let epR := entryProgForBody Captured.program 5
        WellFormed epC q ∧ (¬ Diverges epC q) ∧
        WellFormed epR q ∧ (¬ Diverges epR q) ∧
        (∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          Spec.SatisfiesIT6Classify
            sSkew.bits.toNat sSoft.bits.toNat sHard.bits.toNat sCode.bits.toNat ∧
          Behavior epC q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost epC q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)) ∧
        (∃ refuse : Bool,
          Spec.SatisfiesIT6Refuse
            sSkew.bits.toNat sSoft.bits.toNat sHard.bits.toNat refuse ∧
          Behavior epR q (.returned ⟨.bool refuse, ⟨[]⟩⟩) ∧
          SatisfiesPost epR q (fun out => out = .returned ⟨.bool refuse, ⟨[]⟩⟩))
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    let ⟨v1, r1, hr1, hc1, hm1⟩ := checkArgsMatch_cons_iff.mp hm0
    let ⟨v2, r2, hr2, hc2, hm2⟩ := checkArgsMatch_cons_iff.mp hm1
    have hr3 : r2 = [] := checkArgsMatch_nil_iff.mp hm2
    let ⟨bSkew, hv0, hTr0⟩ := checkVal_int_iff.mp hc0
    let ⟨bSoft, hv1, hTr1⟩ := checkVal_int_iff.mp hc1
    let ⟨bHard, hv2, hTr2⟩ := checkVal_int_iff.mp hc2
    have hArgsEq : args = [
        .scalar ⟨.i64, false, bSkew⟩,
        .scalar ⟨.i64, false, bSoft⟩,
        .scalar ⟨.i64, false, bHard⟩] := by
      rw [hr0, hr1, hr2, hr3, hv0, hv1, hv2]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    have hM0 : bSkew.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr0
    have hM1 : bSoft.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr1
    have hM2 : bHard.toNat < intWidthModulus .i64 := toNat_lt_modulus_of_trunc hTr2
    let env : SymEnv := fun i =>
      match i with
      | 0 => .scalar ⟨.i64, false, bSkew⟩
      | 1 => .scalar ⟨.i64, false, bSoft⟩
      | _ => .scalar ⟨.i64, false, bHard⟩
    have hEv0 := symScalar_var_eval env 0 .i64 bSkew rfl hTr0
    have hEv1 := symScalar_var_eval env 1 .i64 bSoft rfl hTr1
    have hEv2 := symScalar_var_eval env 2 .i64 bHard rfl hTr2
    have hMap : skew3SymArgs.map (SymVal.eval env) = [
        .scalar ⟨.i64, false, bSkew⟩,
        .scalar ⟨.i64, false, bSoft⟩,
        .scalar ⟨.i64, false, bHard⟩] := by
      dsimp only [skew3SymArgs, List.map]
      rw [symVal_var_eval env 0 .i64 bSkew rfl hTr0,
          symVal_var_eval env 1 .i64 bSoft rfl hTr1,
          symVal_var_eval env 2 .i64 bHard rfl hTr2]
    have hVE4 : ValidEntryArgs Captured.body_4 (skew3SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hVE5 : ValidEntryArgs Captured.body_5 (skew3SymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let sCode : ScalarVal :=
      if bHard.toNat < bSkew.toNat then ⟨.i8, false, BitVec.ofNat 128 2⟩
      else if bSoft.toNat < bSkew.toNat then ⟨.i8, false, BitVec.ofNat 128 1⟩
      else ⟨.i8, false, BitVec.ofNat 128 0⟩
    let refuse : Bool := decide (bHard.toNat < bSkew.toNat)
    have hHolds4 : SymTreeHolds (entryProgForBody Captured.program 4) env
        (fun v => v = .scalar sCode) treeClassify := by
      dsimp only [treeClassify, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotHard => ?_, fun hHard => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hNotHard
        have hLeHard : ¬ (bHard.toNat < bSkew.toNat) := of_decide_eq_false hNotHard
        refine ⟨fun hNotSoft => ?_, fun hSoft => ?_⟩
        · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hNotSoft
          have hLeSoft : ¬ (bSoft.toNat < bSkew.toNat) := of_decide_eq_false hNotSoft
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sCode]
          rw [ite_prop_false hLeHard, ite_prop_false hLeSoft]
          rfl
        · rw [symBool_cmp_gt_uint hEv0 hEv1 hM0 hM1] at hSoft
          have hGtSoft : bSoft.toNat < bSkew.toNat := of_decide_eq_true hSoft
          refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, sCode]
          rw [ite_prop_false hLeHard, ite_prop_true hGtSoft]
          rfl
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hHard
        have hGtHard : bHard.toNat < bSkew.toNat := of_decide_eq_true hHard
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, sCode]
        rw [ite_prop_true hGtHard]
        rfl
    have hHolds5 : SymTreeHolds (entryProgForBody Captured.program 5) env
        (fun v => v = .bool refuse) treeRefuse := by
      dsimp only [treeRefuse, symProgExecTree, symProgExecTreeStep, SymTreeHolds]
      refine ⟨fun hNotHard => ?_, fun hHard => ?_⟩
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hNotHard
        have hLeHard : ¬ (bHard.toNat < bSkew.toNat) := of_decide_eq_false hNotHard
        refine ⟨fun _ => ?_, fun _ => ?_⟩
        · refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, SymScalar.eval, refuse]
          rw [decide_eq_false hLeHard]
          exact congrArg Val.bool (by decide)
        · refine ⟨rfl, ?_⟩
          dsimp only [SymVal.eval, SymBool.eval, SymScalar.eval, refuse]
          rw [decide_eq_false hLeHard]
          exact congrArg Val.bool (by decide)
      · rw [symBool_cmp_gt_uint hEv0 hEv2 hM0 hM2] at hHard
        have hGtHard : bHard.toNat < bSkew.toNat := of_decide_eq_true hHard
        refine ⟨rfl, ?_⟩
        dsimp only [SymVal.eval, SymBool.eval, SymScalar.eval, refuse]
        rw [decide_eq_true hGtHard]
        exact congrArg Val.bool (by decide)
    have hRes4 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
      (cuts := []) (fuel := 32) rfl rfl env hVE4 (t := treeClassify) rfl hHolds4
    have hRes5 := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
      (cuts := []) (fuel := 64) rfl rfl env hVE5 (t := treeRefuse) rfl hHolds5
    dsimp only at hRes4 hRes5
    rw [hMap] at hRes4 hRes5
    have hDom4 :
        sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
        Spec.SatisfiesIT6Classify bSkew.toNat bSoft.toNat bHard.toNat sCode.bits.toNat := by
      unfold sCode
      cases Decidable.em (bHard.toNat < bSkew.toNat) with
      | inl hGtHard =>
        rw [ite_prop_true hGtHard]
        refine ⟨rfl, rfl, by decide, ?_⟩
        dsimp only [Spec.SatisfiesIT6Classify]
        have hTwo : (BitVec.ofNat 128 2).toNat = 2 := rfl
        rw [hTwo]
        refine ⟨⟨fun _ => rfl, fun _ => hGtHard⟩, fun hSoftLeHard => ?_⟩
        have hGtSoft : bSoft.toNat < bSkew.toNat := Nat.lt_of_le_of_lt hSoftLeHard hGtHard
        exact ⟨⟨fun h => (by cases h), fun hLe => absurd hGtSoft (Nat.not_lt_of_ge hLe)⟩,
               ⟨fun h => (by cases h), fun h => absurd hGtHard (Nat.not_lt_of_ge h.2)⟩⟩
      | inr hNotGtHard =>
        rw [ite_prop_false hNotGtHard]
        have hLeHard : bSkew.toNat ≤ bHard.toNat := Nat.le_of_not_lt hNotGtHard
        cases Decidable.em (bSoft.toNat < bSkew.toNat) with
        | inl hGtSoft =>
          rw [ite_prop_true hGtSoft]
          refine ⟨rfl, rfl, by decide, ?_⟩
          dsimp only [Spec.SatisfiesIT6Classify]
          have hOne : (BitVec.ofNat 128 1).toNat = 1 := rfl
          rw [hOne]
          exact ⟨⟨fun h => False.elim (hNotGtHard h), fun h => (by cases h)⟩,
                 fun _ => ⟨⟨fun h => (by cases h), fun hLe => absurd hGtSoft (Nat.not_lt_of_ge hLe)⟩,
                           ⟨fun _ => ⟨hGtSoft, hLeHard⟩, fun _ => rfl⟩⟩⟩
        | inr hNotGtSoft =>
          rw [ite_prop_false hNotGtSoft]
          have hLeSoft : bSkew.toNat ≤ bSoft.toNat := Nat.le_of_not_lt hNotGtSoft
          refine ⟨rfl, rfl, by decide, ?_⟩
          dsimp only [Spec.SatisfiesIT6Classify]
          have hZero : (BitVec.ofNat 128 0).toNat = 0 := rfl
          rw [hZero]
          exact ⟨⟨fun h => False.elim (hNotGtHard h), fun h => (by cases h)⟩,
                 fun _ => ⟨⟨fun _ => hLeSoft, fun _ => rfl⟩,
                           ⟨fun h => (by cases h), fun h => False.elim (hNotGtSoft h.1)⟩⟩⟩
    have hSat5 : Spec.SatisfiesIT6Refuse bSkew.toNat bSoft.toNat bHard.toNat refuse :=
      ⟨fun h => of_decide_eq_true h, fun h => decide_eq_true h⟩
    exact ⟨hRes4.1, hRes4.2.2.1, hRes5.1, hRes5.2.2.1,
           ⟨sCode, hDom4.1, hDom4.2.1, hDom4.2.2.1, hDom4.2.2.2, hRes4.2.1, hRes4.2.2.2 _ rfl⟩,
           ⟨refuse, hSat5, hRes5.2.1, hRes5.2.2.2 _ rfl⟩⟩
  have hWf : ∀ args : List Val, checkArgsMatch args [u64Ty, u64Ty, u64Ty] = true →
      WellFormed (entryProgForBody Captured.program 4) { args := args } ∧
      WellFormed (entryProgForBody Captured.program 5) { args := args } := by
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
    exact ⟨hC.1, hC.2.2.1⟩
  refine ⟨fun args hV => (hWf args hV).1,
          fun args hV => (hWf args hV).2,
          ⟨4, Captured.body_4, rfl, by decide, fun args hV => by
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
            exact ⟨hC.1, hC.2.1, hC.2.2.2.2.1⟩⟩,
          ⟨5, Captured.body_5, rfl, by decide, fun args hV => by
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
            exact ⟨hC.2.2.1, hC.2.2.2.1, hC.2.2.2.2.2⟩⟩⟩

public theorem verify : Expected.claim := by
  have hHlc := hlc_cluster_proof
  have hAbs := skew_abs_proof
  have hCR := skew_classify_and_refuse_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨hHlc.2.2.2, hAbs.2, hCR.2.2.1, hCR.2.2.2⟩⟩
  intro defId body hFound
  cases defId with
  | zero =>
    have hEq : Captured.body_0 = body := Option.some.inj hFound
    subst hEq; exact ⟨hFound, by decide, fun args hV _ => hHlc.1 args hV⟩
  | succ d1 =>
    cases d1 with
    | zero =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst hEq; exact ⟨hFound, by decide, fun args hV _ => hHlc.2.1 args hV⟩
    | succ d2 =>
      cases d2 with
      | zero =>
        have hEq : Captured.body_2 = body := Option.some.inj hFound
        subst hEq; exact ⟨hFound, by decide, fun args hV _ => hHlc.2.2.1 args hV⟩
      | succ d3 =>
        cases d3 with
        | zero =>
          have hEq : Captured.body_3 = body := Option.some.inj hFound
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hAbs.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hCR.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => hCR.2.1 args hV⟩
            | succ _ => cases hFound

end Proof
