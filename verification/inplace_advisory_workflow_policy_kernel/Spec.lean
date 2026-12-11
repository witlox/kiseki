/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/advisory_policy_kernel.rs` (9/9 bodies, `I-WA1`,
  `I-WA6`, `I-WA7`, `I-WA10`, `I-WA12`, `I-WA13`, `I-WA14`, `I-WA15`, `I-WA18`, `I-WA19`):
  1. `budget_child_within_parent` (`I-WA7`): 4D monotonic budget narrowing.
  2. `advisory_opt_out_transition_valid` (`I-WA12`): 3-state opt-out FSM + admin reversal.
  3. `advisory_state_allows_declare` (`I-WA12`): new `DeclareWorkflow` gate (`Enabled` only).
  4. `advisory_state_allows_existing_hints` (`I-WA12`): in-flight hint gate (`Enabled | Draining`).
  5. `phase_advance_is_monotonic` (`I-WA13`): strict CAS monotonicity on `phase_id`.
  6. `phase_ring_should_evict` (`I-WA13`): bounded last-`K` phase ring eviction trigger.
  7. `workflow_ttl_is_expired` (`I-WA10`): workflow capability TTL GC predicate.
  8. `hint_within_capability_bounds` (`I-WA1`, `I-WA14`, `I-WA18`): retention-hold, priority-cap,
     and prospective profile-revocation containment.
  9. `uniform_scope_error_code` (`I-WA6`, `I-WA15`, `I-WA19`): anti-oracle indistinguishability
     mapping both missing and unauthorized targets to code `14` (`SCOPE_NOT_FOUND`).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idBudgetChild : String := "rust-path-v1::budget_child_within_parent"
def idOptOutTrans : String := "rust-path-v1::advisory_opt_out_transition_valid"
def idAllowsDecl : String := "rust-path-v1::advisory_state_allows_declare"
def idAllowsHints : String := "rust-path-v1::advisory_state_allows_existing_hints"
def idPhaseMono : String := "rust-path-v1::phase_advance_is_monotonic"
def idPhaseEvict : String := "rust-path-v1::phase_ring_should_evict"
def idWfTtl : String := "rust-path-v1::workflow_ttl_is_expired"
def idCapBounds : String := "rust-path-v1::hint_within_capability_bounds"
def idScopeCode : String := "rust-path-v1::uniform_scope_error_code"

def SatisfiesIWA7BudgetChild
    (pH pF pP pB cH cF cP cB : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (cH ≤ pH ∧ cF ≤ pF ∧ cP ≤ pP ∧ cB ≤ pB)

def SatisfiesIWA12Transition
    (fromC toC : Nat) (isAdmin isRev ok : Bool) : Prop :=
  (isRev = true → (ok = true ↔ (fromC = 2 ∧ toC = 0))) ∧
  (isRev = false →
    (ok = true ↔
      ((fromC = 0 ∧ (toC = 1 ∨ (isAdmin = true ∧ toC = 2))) ∨
       (fromC = 1 ∧ toC = 2))))

def SatisfiesIWA12AllowsDeclare (stateC : Nat) (ok : Bool) : Prop :=
  ok = true ↔ stateC = 0

def SatisfiesIWA12AllowsHints (stateC : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (stateC = 0 ∨ stateC = 1)

def SatisfiesIWA13PhaseMono (curr req : Nat) (ok : Bool) : Prop :=
  ok = true ↔ curr < req

def SatisfiesIWA13PhaseEvict (lenAfter maxHist : Nat) (evict : Bool) : Prop :=
  evict = true ↔ maxHist < lenAfter

def SatisfiesIWA10WfTtl (ttl elapsed : Nat) (expired : Bool) : Prop :=
  expired = true ↔ (0 < ttl ∧ ttl < elapsed)

def SatisfiesIWA14CapBounds
    (hasHold isTemp : Bool) (reqP maxP : Nat) (profOk ok : Bool) : Prop :=
  (hasHold = true ∧ isTemp = true → ok = false) ∧
  (ok = true ↔ ((hasHold = false ∨ isTemp = false) ∧ reqP ≤ maxP ∧ profOk = true))

def SatisfiesIWA6ScopeCode (existsT ownsT : Bool) (code : Nat) : Prop :=
  (existsT = true ∧ ownsT = true → code = 0) ∧
  ((existsT = false ∨ ownsT = false) → code = 14)

/-- Transitivity of `I-WA7` 4D hint-budget narrowing (`Cluster >= Org >= Project >= Workload`). -/
theorem advisory_budget_hierarchy_transitive
    {a1 a2 a3 a4 b1 b2 b3 b4 c1 c2 c3 c4 : Nat}
    (hAB : SatisfiesIWA7BudgetChild a1 a2 a3 a4 b1 b2 b3 b4 true)
    (hBC : SatisfiesIWA7BudgetChild b1 b2 b3 b4 c1 c2 c3 c4 true) :
    SatisfiesIWA7BudgetChild a1 a2 a3 a4 c1 c2 c3 c4 true := by
  have ⟨h1, h2, h3, h4⟩ := hAB.mp rfl
  have ⟨h5, h6, h7, h8⟩ := hBC.mp rfl
  exact ⟨fun _ => ⟨Nat.le_trans h5 h1, Nat.le_trans h6 h2, Nat.le_trans h7 h3, Nat.le_trans h8 h4⟩,
         fun _ => rfl⟩

/-- Anti-oracle indistinguishability (`I-WA6`): an existing target owned by another
    workload (`exists=true, owns=false`) produces the exact same error code (`14`)
    as an absent target (`exists=false, owns=false`). -/
theorem scope_error_indistinguishable
    {cUnauth cAbsent : Nat}
    (hUnauth : SatisfiesIWA6ScopeCode true false cUnauth)
    (hAbsent : SatisfiesIWA6ScopeCode false false cAbsent) :
    cUnauth = cAbsent := by
  rw [hUnauth.2 (Or.inr rfl), hAbsent.2 (Or.inl rfl)]

/-- Non-vacuity witnesses across all 9 workflow-policy & anti-oracle invariants. -/
theorem advisory_workflow_policy_nonvacuous :
    SatisfiesIWA7BudgetChild 1000 64 16 10000 500 32 8 5000 true ∧
    SatisfiesIWA12Transition 0 1 false false true ∧
    SatisfiesIWA12Transition 0 2 false false false ∧
    SatisfiesIWA12Transition 0 2 true false true ∧
    SatisfiesIWA12Transition 2 0 false true true ∧
    SatisfiesIWA12Transition 1 0 true true false ∧
    SatisfiesIWA12AllowsDeclare 0 true ∧
    SatisfiesIWA12AllowsDeclare 1 false ∧
    SatisfiesIWA12AllowsHints 1 true ∧
    SatisfiesIWA12AllowsHints 2 false ∧
    SatisfiesIWA13PhaseMono 5 6 true ∧
    SatisfiesIWA13PhaseMono 5 5 false ∧
    SatisfiesIWA13PhaseEvict 65 64 true ∧
    SatisfiesIWA10WfTtl 3600 3601 true ∧
    SatisfiesIWA14CapBounds true true 0 2 true false ∧
    SatisfiesIWA14CapBounds true false 1 2 true true ∧
    SatisfiesIWA6ScopeCode true true 0 ∧
    SatisfiesIWA6ScopeCode true false 14 ∧
    SatisfiesIWA6ScopeCode false false 14 := by
  dsimp only [SatisfiesIWA7BudgetChild, SatisfiesIWA12Transition,
    SatisfiesIWA12AllowsDeclare, SatisfiesIWA12AllowsHints, SatisfiesIWA13PhaseMono,
    SatisfiesIWA13PhaseEvict, SatisfiesIWA10WfTtl, SatisfiesIWA14CapBounds,
    SatisfiesIWA6ScopeCode]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide⟩

noncomputable def BudgetChildContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idBudgetChild ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar pH, .scalar pF, .scalar pP, .scalar pB,
         .scalar cH, .scalar cF, .scalar cP, .scalar cB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA7BudgetChild
            pH.bits.toNat pF.bits.toNat pP.bits.toNat pB.bits.toNat
            cH.bits.toNat cF.bits.toNat cP.bits.toNat cB.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def OptOutTransContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idOptOutTrans ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrom, .scalar sTo, .bool isAdm, .bool isRev] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA12Transition sFrom.bits.toNat sTo.bits.toNat isAdm isRev ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def AllowsDeclareContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAllowsDecl ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA12AllowsDeclare sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def AllowsHintsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAllowsHints ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA12AllowsHints sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PhaseMonoContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPhaseMono ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurr, .scalar sReq] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA13PhaseMono sCurr.bits.toNat sReq.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PhaseEvictContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPhaseEvict ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLen, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ev : Bool,
          SatisfiesIWA13PhaseEvict sLen.bits.toNat sMax.bits.toNat ev ∧
          Behavior ep q (.returned ⟨.bool ev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ev, ⟨[]⟩⟩)
      | _ => False

noncomputable def WfTtlContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWfTtl ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sTtl, .scalar sEl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exp : Bool,
          SatisfiesIWA10WfTtl sTtl.bits.toNat sEl.bits.toNat exp ∧
          Behavior ep q (.returned ⟨.bool exp, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exp, ⟨[]⟩⟩)
      | _ => False

noncomputable def CapBoundsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCapBounds ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasH, .bool isT, .scalar sReqP, .scalar sMaxP, .bool profOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA14CapBounds hasH isT sReqP.bits.toNat sMaxP.bits.toNat profOk ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def ScopeCodeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idScopeCode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool exT, .bool ownT] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIWA6ScopeCode exT ownT sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  BudgetChildContract p ∧
  OptOutTransContract p ∧
  AllowsDeclareContract p ∧
  AllowsHintsContract p ∧
  PhaseMonoContract p ∧
  PhaseEvictContract p ∧
  WfTtlContract p ∧
  CapBoundsContract p ∧
  ScopeCodeContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
