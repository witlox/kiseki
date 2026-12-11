/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/inline_budget_kernel.rs` (5/5 bodies, `ADR-030`, `I-SF2`, `I-SF7`):
  1. `is_system_disk_hard_breached(used, hard)` (`I-SF2`): `true ↔ hard < used`.
  2. `is_system_disk_soft_reached(used, soft)` (`I-SF2`): `true ↔ soft ≤ used`.
  3. `select_threshold_under_disk_pressure(hardBreached, computed, floor)` (`I-SF2`):
     forces `INLINE_FLOOR` immediately on hard-limit breach; preserves `computed` otherwise.
  4. `classify_threshold_reason_code(...)` (`I-SF2`):
     deterministic priority classification `EmergencyFloor (3)` > `SoftLimitApproaching (1)` > `Normal (0)`.
  5. `effective_inline_threshold_under_mbps(currMbps, limitMbps, configured, floor)` (`I-SF7`):
     drops effective threshold to `INLINE_FLOOR` whenever `limitMbps < currMbps`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idHardBreached : String := "rust-path-v1::is_system_disk_hard_breached"
def idSoftReached : String := "rust-path-v1::is_system_disk_soft_reached"
def idSelectThresh : String := "rust-path-v1::select_threshold_under_disk_pressure"
def idClassifyReason : String := "rust-path-v1::classify_threshold_reason_code"
def idRateDrop : String := "rust-path-v1::effective_inline_threshold_under_mbps"

def SatisfiesISF2Hard (used hard : Nat) (breached : Bool) : Prop :=
  breached = true ↔ hard < used

def SatisfiesISF2Soft (used soft : Nat) (reached : Bool) : Prop :=
  reached = true ↔ soft ≤ used

def SatisfiesISF2Select (hardBreached : Bool) (computed floor out : Nat) : Prop :=
  (hardBreached = true → out = floor) ∧
  (hardBreached = false → out = computed)

def SatisfiesISF2Reason (hardBreached softReached : Bool) (thresh floor code : Nat) : Prop :=
  (hardBreached = true → code = 3) ∧
  (hardBreached = false → softReached = true → code = 1) ∧
  (hardBreached = false → softReached = false →
    (thresh = floor → code = 3) ∧
    (thresh ≠ floor → code = 0))

def SatisfiesISF7RateDrop (currMbps limitMbps configured floor out : Nat) : Prop :=
  (limitMbps < currMbps → out = floor) ∧
  (currMbps ≤ limitMbps → out = configured)

/-- Non-vacuity witness for `ADR-030` defaults (`soft = 50%`, `hard = 75%`, `floor = 128`, `10 MB/s`). -/
theorem inline_budget_kernel_nonvacuous :
    SatisfiesISF2Hard 950000 900000 true ∧
    SatisfiesISF2Soft 800000 800000 true ∧
    SatisfiesISF2Select true 16384 128 128 ∧
    SatisfiesISF2Reason false true 8000 128 1 ∧
    SatisfiesISF7RateDrop 15 10 16384 128 128 ∧
    SatisfiesISF7RateDrop 10 10 16384 128 16384 := by
  dsimp only [SatisfiesISF2Hard, SatisfiesISF2Soft, SatisfiesISF2Select,
    SatisfiesISF2Reason, SatisfiesISF7RateDrop]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩
  · exact ⟨fun _ => rfl, fun h => (by cases h)⟩
  · exact ⟨fun h => (by cases h), fun _ _ => rfl, fun _ h => (by cases h)⟩
  · exact ⟨fun _ => rfl, fun h => absurd h (by decide)⟩
  · exact ⟨fun h => absurd h (by decide), fun _ => rfl⟩

noncomputable def HardBreachedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHardBreached ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sUsed, .scalar sHard] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ breached : Bool,
          SatisfiesISF2Hard sUsed.bits.toNat sHard.bits.toNat breached ∧
          Behavior ep q (.returned ⟨.bool breached, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool breached, ⟨[]⟩⟩)
      | _ => False

noncomputable def SoftReachedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSoftReached ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sUsed, .scalar sSoft] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ reached : Bool,
          SatisfiesISF2Soft sUsed.bits.toNat sSoft.bits.toNat reached ∧
          Behavior ep q (.returned ⟨.bool reached, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool reached, ⟨[]⟩⟩)
      | _ => False

noncomputable def SelectThresholdContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSelectThresh ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hardBreached, .scalar sComp, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesISF2Select hardBreached sComp.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def ClassifyReasonContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idClassifyReason ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hardBreached, .bool softReached, .scalar sThresh, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          SatisfiesISF2Reason
            hardBreached softReached sThresh.bits.toNat sFloor.bits.toNat sCode.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)
      | _ => False

noncomputable def RateDropContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRateDrop ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurr, .scalar sLim, .scalar sCfg, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesISF7RateDrop
            sCurr.bits.toNat sLim.bits.toNat sCfg.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  HardBreachedContract p ∧
  SoftReachedContract p ∧
  SelectThresholdContract p ∧
  ClassifyReasonContract p ∧
  RateDropContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
