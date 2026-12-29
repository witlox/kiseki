/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-chunk/src/reclaim_fence_kernel.rs` (2/2 bodies, `I-C2`, `I-C2b`,
  ADR-051 rev 2 Alternative C):
  1. `reclaim_permitted(holds, behind)` (`I-C2b`): `holds = 0 ∧ ¬behind`. Any
     retention hold in the replicated state, or a node behind its leader,
     refuses reclaim.
  2. `can_gc_chunk_with_hold(refcount, is_held)` (`I-C2`, `I-C2b`):
     `refcount = 0 ∧ ¬isHeld`. What the sweep of a chunk store asks per chunk.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idReclaimPermitted : String := "rust-path-v1::reclaim_permitted"
def idCanGcHold : String := "rust-path-v1::can_gc_chunk_with_hold"

def SatisfiesIC2bReclaimFence (holds : Nat) (behind ok : Bool) : Prop :=
  (behind = true → ok = false) ∧
  (ok = true ↔ (holds = 0 ∧ behind = false))

def SatisfiesIC2bChunkGc (refcount : Nat) (isHeld ok : Bool) : Prop :=
  (isHeld = true → ok = false) ∧
  (ok = true ↔ (refcount = 0 ∧ isHeld = false))

/-- Non-vacuity witness: no hold and caught up admits; a hold refuses. -/
theorem reclaim_fence_kernel_nonvacuous :
    SatisfiesIC2bReclaimFence 0 false true ∧
    SatisfiesIC2bReclaimFence 1 false false ∧
    SatisfiesIC2bReclaimFence 0 true false ∧
    SatisfiesIC2bChunkGc 0 true false ∧
    SatisfiesIC2bChunkGc 1 false false ∧
    SatisfiesIC2bChunkGc 0 false true := by
  dsimp only [SatisfiesIC2bReclaimFence, SatisfiesIC2bChunkGc]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def ReclaimPermittedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idReclaimPermitted ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sHolds, .bool behind] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIC2bReclaimFence sHolds.bits.toNat behind ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanGcHoldContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanGcHold ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sRef, .bool isHeld] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIC2bChunkGc sRef.bits.toNat isHeld ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  ReclaimPermittedContract p ∧
  CanGcHoldContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
