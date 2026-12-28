/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/rights_kernel.rs` (4/4 bodies, `I-Acc4`, ADR-059 D1):
  1. `entry_applies`: which entries of a rights list, or statements of a policy, count
     for a request. Without an identity: those for anyone, and all that deny.
  2. `list_step`: the first entry that applies decides.
  3. `policy_says`: a statement that denies wins, and one has to allow.
  4. `right_granted`: list, everything above, and the policy have to allow, unless the
     right is the admin's by office.

  It is the decision that `I-Acc2` (what is read), `I-Acc3` (what is changed) and
  `I-Acc5` (what is refused) say has to be asked. That it is asked, and of what, is not
  shown here: `BridgeRightsKernel` has it as hypotheses.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idEntryApplies : String := "rust-path-v1::entry_applies"
def idListStep : String := "rust-path-v1::list_step"
def idPolicySays : String := "rust-path-v1::policy_says"
def idRightGranted : String := "rust-path-v1::right_granted"

def SatisfiesIAcc4EntryApplies (hasIdentity forAnyone namesRequester allows hasRight ok : Bool) : Prop :=
  ok = true ↔ (hasRight = true ∧ (forAnyone = true ∨ (hasIdentity = true ∧ namesRequester = true) ∨
      (hasIdentity = false ∧ allows = false)))

def SatisfiesIAcc4ListStep (applies allows rest ok : Bool) : Prop :=
  ok = true ↔ ((applies = true ∧ allows = true) ∨ (applies = false ∧ rest = true))

def SatisfiesIAcc4PolicySays (someAllows someDenies ok : Bool) : Prop :=
  ok = true ↔ (someAllows = true ∧ someDenies = false)

def SatisfiesIAcc4RightGranted (byOffice listAllows letsThrough hasPolicy policyAllows ok : Bool) : Prop :=
  ok = true ↔ (byOffice = true ∨ (listAllows = true ∧ letsThrough = true ∧
      (hasPolicy = false ∨ policyAllows = true)))

/-- Non-vacuity witness: each rule once with each answer. -/
theorem rights_kernel_nonvacuous :
    SatisfiesIAcc4EntryApplies false false true true true false ∧
    SatisfiesIAcc4EntryApplies false false false false true true ∧
    SatisfiesIAcc4EntryApplies true false true true true true ∧
    SatisfiesIAcc4EntryApplies true false false false true false ∧
    SatisfiesIAcc4EntryApplies false true false true true true ∧
    SatisfiesIAcc4EntryApplies true true true true false false ∧
    SatisfiesIAcc4ListStep true false true false ∧
    SatisfiesIAcc4ListStep false false true true ∧
    SatisfiesIAcc4PolicySays true true false ∧
    SatisfiesIAcc4PolicySays true false true ∧
    SatisfiesIAcc4RightGranted true false false true false true ∧
    SatisfiesIAcc4RightGranted false true true true false false ∧
    SatisfiesIAcc4RightGranted false true false false false false ∧
    SatisfiesIAcc4RightGranted false true true false false true := by
  dsimp only [SatisfiesIAcc4EntryApplies, SatisfiesIAcc4ListStep, SatisfiesIAcc4PolicySays,
    SatisfiesIAcc4RightGranted]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide, by decide,
    by decide, by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def EntryAppliesContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEntryApplies ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasIdentity, .bool forAnyone, .bool namesRequester, .bool allows, .bool hasRight] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAcc4EntryApplies hasIdentity forAnyone namesRequester allows hasRight ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def ListStepContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idListStep ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool applies, .bool allows, .bool rest] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAcc4ListStep applies allows rest ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PolicySaysContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPolicySays ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool someAllows, .bool someDenies] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAcc4PolicySays someAllows someDenies ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def RightGrantedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRightGranted ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool byOffice, .bool listAllows, .bool letsThrough, .bool hasPolicy, .bool policyAllows] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIAcc4RightGranted byOffice listAllows letsThrough hasPolicy policyAllows ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  EntryAppliesContract p ∧ ListStepContract p ∧ PolicySaysContract p ∧ RightGrantedContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
