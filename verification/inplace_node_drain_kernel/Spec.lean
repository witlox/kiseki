/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-control/src/node_drain_kernel.rs` (7/7 bodies, `ADR-035`, `I-N1..I-N7`,
  `I-SF3`, `I-SF4`, `I-L12`):
  1. `can_drain_node` (`I-N4`): drain admitted iff `target_voter_shards = 0 ∨ rf ≤ candidates`.
  2. `node_state_transition_valid` (`I-N1`, `I-N7`): 5-state lifecycle with terminal
     `Evicted (4)` absorbency and `CancelDrain (3 -> 0)` as the sole reverse drain edge.
  3. `node_is_voter_replacement_eligible` (`I-N3`, `I-N4`, `I-L12`): `{Active (0), Degraded (1)}`.
  4. `node_accepts_new_leadership` (`I-N1`, `I-N2`): `Active (0)` only.
  5. `can_evict_draining_node` (`I-N2`, `I-N5`): requires `Draining (3)`, all voter
     replacements completed, and zero remaining shard leaderships.
  6. `can_promote_caught_up_learner` (`I-SF3`, `I-N3`): `leader_committed ≤ learner_applied`.
  7. `migration_within_concurrency_cap` (`I-SF4`, `I-N5`): `in_flight ≤ max(1, num_nodes / 10)`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idCanDrain : String := "rust-path-v1::can_drain_node"
def idNodeTrans : String := "rust-path-v1::node_state_transition_valid"
def idVoterElig : String := "rust-path-v1::node_is_voter_replacement_eligible"
def idAcceptsLead : String := "rust-path-v1::node_accepts_new_leadership"
def idCanEvict : String := "rust-path-v1::can_evict_draining_node"
def idPromoteLearner : String := "rust-path-v1::can_promote_caught_up_learner"
def idMigrationCap : String := "rust-path-v1::migration_within_concurrency_cap"
def idRemovalFloor : String := "rust-path-v1::voter_removal_keeps_floor"

def SatisfiesIN4 (candidates targetVoterShards rf : Nat) (canDrain : Bool) : Prop :=
  (canDrain = true ↔ (targetVoterShards = 0 ∨ rf ≤ candidates)) ∧
  (0 < targetVoterShards → rf = 3 → candidates < 3 → canDrain = false)

def SatisfiesIN1Transition (fromCode toCode : Nat) (valid : Bool) : Prop :=
  -- Evicted (4) is strictly terminal/absorbing.
  (fromCode = 4 → valid = false) ∧
  -- Evicted (4) is reachable ONLY from Draining (3).
  (toCode = 4 → (valid = true ↔ fromCode = 3)) ∧
  -- CancelDrain (3 -> 0) and Eviction (3 -> 4) are the ONLY exits from Draining (3).
  (fromCode = 3 → (valid = true ↔ (toCode = 0 ∨ toCode = 4))) ∧
  -- Self-transitions and out-of-range codes (> 4) are rejected.
  ((fromCode = toCode ∨ 4 < fromCode ∨ 4 < toCode) → valid = false) ∧
  -- Full 5-state transition relation.
  (valid = true ↔
    (fromCode ≤ 4 ∧ toCode ≤ 4 ∧ fromCode ≠ toCode ∧ fromCode ≠ 4 ∧
     (toCode = 4 → fromCode = 3) ∧
     (fromCode = 3 → (toCode = 0 ∨ toCode = 4)) ∧
     (fromCode = 2 → (toCode = 0 ∨ toCode = 3))))

def SatisfiesVoterEligible (stateCode : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (stateCode = 0 ∨ stateCode = 1)

def SatisfiesAcceptsLeadership (stateCode : Nat) (ok : Bool) : Prop :=
  ok = true ↔ stateCode = 0

def SatisfiesIN2IN5Evict (stateCode completed total remainingLeaders : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (stateCode = 3 ∧ total ≤ completed ∧ remainingLeaders = 0)

def SatisfiesISF3LearnerPromote (learnerSeq leaderSeq : Nat) (ok : Bool) : Prop :=
  ok = true ↔ leaderSeq ≤ learnerSeq

def SatisfiesISF4MigrationCap (inFlight numNodes : Nat) (ok : Bool) : Prop :=
  ok = true ↔ inFlight ≤ Nat.max 1 (numNodes / 10)

/-- `I-N3`: a draining voter may be removed only while at least `rf`
    healthy voters remain. -/
def SatisfiesIN3RemovalFloor (healthy rf : Nat) (ok : Bool) : Prop :=
  ok = true ↔ rf ≤ healthy

/-- Non-vacuity: the floor admits at RF and refuses one below. -/
theorem removal_floor_nonvacuous :
    SatisfiesIN3RemovalFloor 3 3 true ∧ SatisfiesIN3RemovalFloor 2 3 false := by
  dsimp only [SatisfiesIN3RemovalFloor]
  decide

/-- Non-vacuity witnesses across `RF=3` drain, `CancelDrain`, eviction, and `I-SF4` cap. -/
theorem node_drain_kernel_nonvacuous :
    SatisfiesIN4 2 4 3 false ∧
    SatisfiesIN4 3 4 3 true ∧
    SatisfiesIN1Transition 3 0 true ∧
    SatisfiesIN1Transition 4 0 false ∧
    SatisfiesVoterEligible 1 true ∧
    SatisfiesAcceptsLeadership 1 false ∧
    SatisfiesIN2IN5Evict 3 4 4 0 true ∧
    SatisfiesIN2IN5Evict 3 4 4 1 false ∧
    SatisfiesISF3LearnerPromote 100 100 true ∧
    SatisfiesISF4MigrationCap 1 3 true ∧
    SatisfiesISF4MigrationCap 3 25 false ∧
    SatisfiesISF4MigrationCap 2 25 true := by
  dsimp only [SatisfiesIN4, SatisfiesIN1Transition, SatisfiesVoterEligible,
    SatisfiesAcceptsLeadership, SatisfiesIN2IN5Evict, SatisfiesISF3LearnerPromote,
    SatisfiesISF4MigrationCap]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨⟨fun h => (by cases h), fun h => by cases h with | inl h => cases h | inr h => exact absurd h (by decide)⟩,
           fun _ _ _ => rfl⟩
  · exact ⟨⟨fun _ => Or.inr (by decide), fun _ => rfl⟩,
           fun _ _ h => absurd h (by decide)⟩
  · decide
  · decide
  · decide
  · decide
  · decide
  · decide
  · decide
  · decide
  · decide
  · decide

noncomputable def CanDrainContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanDrain ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCand, .scalar sShards, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ canDrain : Bool,
          SatisfiesIN4 sCand.bits.toNat sShards.bits.toNat sRf.bits.toNat canDrain ∧
          Behavior ep q (.returned ⟨.bool canDrain, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool canDrain, ⟨[]⟩⟩)
      | _ => False

noncomputable def NodeTransitionContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNodeTrans ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          SatisfiesIN1Transition sFrom.bits.toNat sTo.bits.toNat valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
      | _ => False

noncomputable def VoterEligibleContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idVoterElig ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sState] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesVoterEligible sState.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def AcceptsLeadershipContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAcceptsLead ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sState] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesAcceptsLeadership sState.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanEvictContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanEvict ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sState, .scalar sComp, .scalar sTot, .scalar sLead] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIN2IN5Evict
            sState.bits.toNat sComp.bits.toNat sTot.bits.toNat sLead.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PromoteLearnerContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPromoteLearner ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLearn, .scalar sLead] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesISF3LearnerPromote sLearn.bits.toNat sLead.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def MigrationCapContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idMigrationCap ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sInFlight, .scalar sNodes] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesISF4MigrationCap sInFlight.bits.toNat sNodes.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def RemovalFloorContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRemovalFloor ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sHealthy, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIN3RemovalFloor sHealthy.bits.toNat sRf.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  CanDrainContract p ∧
  NodeTransitionContract p ∧
  VoterEligibleContract p ∧
  AcceptsLeadershipContract p ∧
  CanEvictContract p ∧
  PromoteLearnerContract p ∧
  MigrationCapContract p ∧
  RemovalFloorContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
