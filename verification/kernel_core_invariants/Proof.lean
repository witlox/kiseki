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
    b.toNat ≤ Spec.u64Max := by
  have hLt : b.toNat < 18446744073709551616 := toNat_lt_modulus_of_trunc h
  exact Nat.le_of_lt_succ hLt

private theorem toNat_le_u32Max {b : BitVec 128} (h : truncateBits .i32 b = b) :
    b.toNat ≤ Spec.u32Max := by
  have hLt : b.toNat < 4294967296 := toNat_lt_modulus_of_trunc h
  exact Nat.le_of_lt_succ hLt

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
  | true =>
    have hNat : b2.toNat < b1.toNat := of_decide_eq_true hCmp
    have hInt : Int.ofNat b1.toNat > Int.ofNat b2.toNat := Int.ofNat_lt.mpr hNat
    exact decide_eq_true hInt
  | false =>
    have hNat : ¬ (b2.toNat < b1.toNat) := of_decide_eq_false hCmp
    have hInt : ¬ (Int.ofNat b1.toNat > Int.ofNat b2.toNat) := fun h => hNat (Int.ofNat_lt.mp h)
    exact decide_eq_false hInt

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
  | false =>
    exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_lt.mp h))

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
  | false =>
    exact decide_eq_false (fun h => (of_decide_eq_false hCmp) (Int.ofNat_le.mp h))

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
    have hEv0 : (SymScalar.var 0 .i64 false).eval env = ⟨.i64, false, bPhys⟩ :=
      symScalar_var_eval env 0 .i64 bPhys rfl hTrPhys
    have hEv1 : (SymScalar.var 1 .i32 false).eval env = ⟨.i32, false, bLog⟩ :=
      symScalar_var_eval env 1 .i32 bLog rfl hTrLog
    have hEv2 : (SymScalar.var 2 .i64 false).eval env = ⟨.i64, false, bNow⟩ :=
      symScalar_var_eval env 2 .i64 bNow rfl hTrNow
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
    -- Prove metadata and `Spec.SatisfiesIT5` across the 4 disjoint domain cases:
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

/-! ## 2. Multi-Consumer + Audit Watermark GC (`I-L4` & `I-A4`, `body_3`) -/

private noncomputable def gcSymArgs : List SymVal :=
  [.scalar (.var 0 .i64 false), .scalar (.var 1 .i64 false),
   .scalar (.var 2 .i64 false), .scalar (.var 3 .i64 false)]

private noncomputable def treeGc : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 3) [] 64
      (symProgEntry 3 Captured.body_3 gcSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem watermark_gc_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_3 args →
      WellFormed (entryProgForBody Captured.program 3) { args := args }) ∧
    Spec.WatermarkGcContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_3 args →
      match args with
      | [.scalar sSeq, .scalar sNfs, .scalar sS3, .scalar sAudit] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 3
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
    have hVE : ValidEntryArgs Captured.body_3 (gcSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    let gcBound :=
      if bNfs.toNat ≤ bS3.toNat then
        if bNfs.toNat ≤ bAud.toNat then bNfs.toNat else bAud.toNat
      else
        if bS3.toNat ≤ bAud.toNat then bS3.toNat else bAud.toNat
    let eligible : Bool := decide (bSeq.toNat < gcBound)
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 3) env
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
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 3)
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
  have hEq : args = [.scalar ⟨.i64, false, b0⟩, .scalar ⟨.i64, false, b1⟩,
      .scalar ⟨.i64, false, b2⟩, .scalar ⟨.i64, false, b3⟩] := by
    rw [hr0, hr1, hr2, hr3, hr4, hv0, hv1, hv2, hv3]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 3. Shard Lifecycle Write Admission (`I-O6` / `F-O6`, `body_4`) -/

private abbrev shardEnumTy : EnumTy :=
  { id := 1132519497,
    discrWidth := .isize,
    discrSigned := true,
    tagRepr := .scalar .i8 false,
    discriminants := [0, 1, 2, 3, 4, 5, 6] }

private theorem shard_variant_exec (idx : Nat) (expected : Bool)
    (hVE : ValidEntryArgs Captured.body_4 [.enumVal shardEnumTy idx])
    (hTree : symProgExecTree (entryProgForBody Captured.program 4) [] 16
      (symProgEntry 4 Captured.body_4 [.conc (.enumVal shardEnumTy idx)]) =
      some (.ret (.conc (.bool expected)) [])) :
    let q : Query := { args := [.enumVal shardEnumTy idx] }
    let ep := entryProgForBody Captured.program 4
    WellFormed ep q ∧ (¬ Diverges ep q) ∧
    Behavior ep q (.returned ⟨.bool expected, ⟨[]⟩⟩) ∧
    SatisfiesPost ep q (fun out => out = .returned ⟨.bool expected, ⟨[]⟩⟩) := by
  let env : SymEnv := fun _ => .unit
  have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 4)
    (args := [.conc (.enumVal shardEnumTy idx)]) (expected := .bool expected)
    rfl rfl env hVE hTree ⟨rfl, rfl⟩
  dsimp only [List.map, SymVal.eval] at hRes
  exact ⟨hRes.1, hRes.2.2.1, hRes.2.1, hRes.2.2.2 _ rfl⟩

private theorem shard_writes_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_4 args →
      WellFormed (entryProgForBody Captured.program 4) { args := args }) ∧
    Spec.ShardWriteAdmissionContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_4 args →
      match args with
      | [.enumVal _ variantIdx] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 4
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ accepts : Bool,
          Spec.SatisfiesIO6 variantIdx accepts ∧
          Behavior ep q (.returned ⟨.bool accepts, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool accepts, ⟨[]⟩⟩)
      | _ => False := by
    intro args hMatch
    let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hMatch
    have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
    let ⟨_, ⟨⟨idx, hLt7⟩, hv0⟩⟩ := checkVal_enum_iff.mp hc0
    have hArgsEq : args = [.enumVal shardEnumTy idx] := by rw [hr0, hr1, hv0]
    rw [hArgsEq] at hMatch ⊢
    dsimp only
    change idx < 7 at hLt7
    cases idx with
    | zero =>
      have hEx := shard_variant_exec 0 true hMatch rfl
      refine ⟨hEx.1, hEx.2.1, true, ?_, hEx.2.2.1, hEx.2.2.2⟩
      exact ⟨fun h => (by cases h),
             fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
             ⟨fun _ => Or.inl rfl, fun _ => rfl⟩⟩
    | succ i1 =>
      cases i1 with
      | zero =>
        have hEx := shard_variant_exec 1 false hMatch rfl
        refine ⟨hEx.1, hEx.2.1, false, ?_, hEx.2.2.1, hEx.2.2.2⟩
        exact ⟨fun h => (by cases h), fun _ => rfl,
               ⟨fun h => (by cases h), fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h)⟩⟩
      | succ i2 =>
        cases i2 with
        | zero =>
          have hEx := shard_variant_exec 2 false hMatch rfl
          refine ⟨hEx.1, hEx.2.1, false, ?_, hEx.2.2.1, hEx.2.2.2⟩
          exact ⟨fun h => (by cases h), fun _ => rfl,
                 ⟨fun h => (by cases h), fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h)⟩⟩
        | succ i3 =>
          cases i3 with
          | zero =>
            have hEx := shard_variant_exec 3 true hMatch rfl
            refine ⟨hEx.1, hEx.2.1, true, ?_, hEx.2.2.1, hEx.2.2.2⟩
            exact ⟨fun h => (by cases h),
                   fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
                   ⟨fun _ => Or.inr (Or.inl rfl), fun _ => rfl⟩⟩
          | succ i4 =>
            cases i4 with
            | zero =>
              have hEx := shard_variant_exec 4 true hMatch rfl
              refine ⟨hEx.1, hEx.2.1, true, ?_, hEx.2.2.1, hEx.2.2.2⟩
              exact ⟨fun h => (by cases h),
                     fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
                     ⟨fun _ => Or.inr (Or.inr rfl), fun _ => rfl⟩⟩
            | succ i5 =>
              cases i5 with
              | zero =>
                have hEx := shard_variant_exec 5 false hMatch rfl
                refine ⟨hEx.1, hEx.2.1, false, ?_, hEx.2.2.1, hEx.2.2.2⟩
                exact ⟨fun h => (by cases h), fun _ => rfl,
                       ⟨fun h => (by cases h), fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h)⟩⟩
              | succ i6 =>
                cases i6 with
                | zero =>
                  have hEx := shard_variant_exec 6 false hMatch rfl
                  refine ⟨hEx.1, hEx.2.1, false, ?_, hEx.2.2.1, hEx.2.2.2⟩
                  exact ⟨fun _ => rfl, fun _ => rfl,
                         ⟨fun h => (by cases h), fun h => (by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h)⟩⟩
                | succ n =>
                  exact False.elim (Nat.not_lt_zero n (Nat.lt_of_add_lt_add_right hLt7))
  refine ⟨?_, ⟨4, Captured.body_4, rfl, by decide, hCore⟩⟩
  intro args hV
  let ⟨v0, r0, hr0, hc0, hm0⟩ := checkArgsMatch_cons_iff.mp hV
  have hr1 : r0 = [] := checkArgsMatch_nil_iff.mp hm0
  let ⟨_, ⟨⟨idx, _⟩, hv0⟩⟩ := checkVal_enum_iff.mp hc0
  have hEq : args = [.enumVal shardEnumTy idx] := by rw [hr0, hr1, hv0]
  have hC := hCore args hV
  rw [hEq] at hC ⊢
  exact hC.1

/-! ## 4. Node Drain `REPLICATION_FACTOR` Floor (`I-N4`, `body_5`) -/

private noncomputable def drainSymArgs : List SymVal :=
  [.scalar (.var 0 .i32 false), .scalar (.var 1 .i32 false), .scalar (.var 2 .i32 false)]

private noncomputable def treeDrain : SymPathTree :=
  match symProgExecTree (entryProgForBody Captured.program 5) [] 32
      (symProgEntry 5 Captured.body_5 drainSymArgs) with
  | some t => t
  | none => .ret (.conc .unit) []

private theorem node_drain_proof :
    (∀ args : List Val, ValidEntryArgs Captured.body_5 args →
      WellFormed (entryProgForBody Captured.program 5) { args := args }) ∧
    Spec.NodeDrainContract Captured.program := by
  have hCore : ∀ (args : List Val),
      ValidEntryArgs Captured.body_5 args →
      match args with
      | [.scalar sCand, .scalar sShards, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody Captured.program 5
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ canDrain : Bool,
          Spec.SatisfiesIN4
            sCand.bits.toNat sShards.bits.toNat sRf.bits.toNat
            canDrain ∧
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
    have hVE : ValidEntryArgs Captured.body_5 (drainSymArgs.map (SymVal.eval env)) := by
      rw [hMap]; exact hMatch
    have hZeroTr : truncateBitsComp .i32 (BitVec.ofNat 128 0) = BitVec.ofNat 128 0 := by decide
    have hCShardsGt0 : (SymBool.cmp .gt (.var 1 .i32 false)
        (.lit ⟨.i32, false, truncateBitsComp .i32 (BitVec.ofNat 128 0)⟩)).eval env =
        decide (0 < bShards.toNat) := by
      rw [hZeroTr]
      exact symBool_cmp_gt_uint hEv1
        (symScalar_lit_eval_uint env .i32 (BitVec.ofNat 128 0) hZeroLt)
        hM1 hZeroLt
    let canDrain : Bool :=
      if 0 < bShards.toNat then decide (¬ (bCand.toNat < bRf.toNat)) else true
    have hHolds : SymTreeHolds (entryProgForBody Captured.program 5) env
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
    have hRes := symProgExecTree_entry_eq_behavior (p := Captured.program) (defId := 5)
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
  refine ⟨?_, ⟨5, Captured.body_5, rfl, by decide, hCore⟩⟩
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

/-! ## 5. Top-Level Whole-Crate Verification (`Expected.claim` = `CrateTheorem`) -/

public theorem verify : Expected.claim := by
  have hHlc := hlc_cluster_proof
  have hGc := watermark_gc_proof
  have hShard := shard_writes_proof
  have hDrain := node_drain_proof
  refine ⟨rfl, rfl, rfl, rfl, rfl, by decide, ?_,
          ⟨hHlc.2.2.2, hGc.2, hShard.2, hDrain.2⟩⟩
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
          subst hEq; exact ⟨hFound, by decide, fun args hV _ => hGc.1 args hV⟩
        | succ d4 =>
          cases d4 with
          | zero =>
            have hEq : Captured.body_4 = body := Option.some.inj hFound
            subst hEq; exact ⟨hFound, by decide, fun args hV _ => hShard.1 args hV⟩
          | succ d5 =>
            cases d5 with
            | zero =>
              have hEq : Captured.body_5 = body := Option.some.inj hFound
              subst hEq; exact ⟨hFound, by decide, fun args hV _ => hDrain.1 args hV⟩
            | succ _ => cases hFound

end Proof
