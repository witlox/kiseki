/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-audit/src/audit_retention_kernel.rs` (3/3 bodies, `I-A8`, `ADR-009`):
  1. `horizon_moves`: a horizon only advances, not past what the node handed over, and not to
     what was owed less than a window ago, which begins anew when the node was away.
  2. `retention_has_ended`: all before a time has been kept for as long as it has to be.
  3. `record_may_leave`: no hold, confirmed if there is a receiver, and past its retention, or
     of a deferred class while there is more than there may be.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idHorizonMoves : String := "rust-path-v1::horizon_moves"
def idRetentionEnded : String := "rust-path-v1::retention_has_ended"
def idRecordMayLeave : String := "rust-path-v1::record_may_leave"

def SatisfiesIA8Horizon (fromMs toMs handedMs awayMs nowMs windowMs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (fromMs < toMs ∧ toMs ≤ handedMs ∧ awayMs + windowMs ≤ nowMs ∧
    toMs + windowMs ≤ nowMs)

def SatisfiesIA8Ended (toMs nowMs keptMs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ toMs + keptMs ≤ nowMs

def SatisfiesIA8Leave (held hasReceiver confirmed ended deferred over ok : Bool) : Prop :=
  ok = true ↔ (held = false ∧ (hasReceiver = true → confirmed = true) ∧
    (ended = true ∨ (deferred = true ∧ over = true)))

/-- Non-vacuity: each decision is made both ways. -/
theorem audit_retention_kernel_nonvacuous :
    SatisfiesIA8Horizon 1 5 5 5 15 10 true ∧ SatisfiesIA8Horizon 1 5 5 6 15 10 false ∧
    SatisfiesIA8Ended 5 15 10 true ∧ SatisfiesIA8Ended 5 14 10 false ∧
    SatisfiesIA8Leave false true true false true true true ∧
    SatisfiesIA8Leave false true false true false false false ∧
    SatisfiesIA8Leave true false false true false false false := by
  dsimp only [SatisfiesIA8Horizon, SatisfiesIA8Ended, SatisfiesIA8Leave]
  decide

noncomputable def HorizonMovesContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHorizonMoves ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrom, .scalar sTo, .scalar sHanded, .scalar sAway, .scalar sNow, .scalar sWindow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIA8Horizon sFrom.bits.toNat sTo.bits.toNat sHanded.bits.toNat sAway.bits.toNat sNow.bits.toNat sWindow.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def RetentionEndedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRetentionEnded ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sTo, .scalar sNow, .scalar sKept] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIA8Ended sTo.bits.toNat sNow.bits.toNat sKept.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def RecordMayLeaveContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRecordMayLeave ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool held, .bool hasReceiver, .bool confirmed, .bool ended, .bool deferred, .bool over] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIA8Leave held hasReceiver confirmed ended deferred over ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  HorizonMovesContract p ∧
  RetentionEndedContract p ∧
  RecordMayLeaveContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
