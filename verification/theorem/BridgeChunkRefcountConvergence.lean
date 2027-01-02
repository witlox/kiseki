/-
  Phase 23b, rule 6: bridge for
  `verification/protocols/ChunkRefcountConvergence.lean`.

  The module has no compositions, no GC step and no notion of durability:
  it is one replicated chunk row and the events that update it, with the
  decision function `isGcEligible`. A forward map from the module into an
  `Exec` would have to invent the shards whose references the refcount
  counts, and a GC step — and with no shards `I_C2` would hold vacuously.
  So the bridge is a refinement *relation* instead: an abstract execution
  `E` and, per instant and chunk, the row the implementation holds, which is
  the module's replay `applyTrace {} evs` of that chunk's event history.
  `Coupled E K` states how the two correspond:

  * `valid`  — no chunk has seen more decrements than increments (the
               module theorem's precondition);
  * `refs`   — a chunk the current state or an intent references has more
               increments than decrements in its history. This is stated
               over event *counts*, not over the row's fields, because the
               row's fields depend on arrival order (GH #241's parked
               decrements) and the counts do not;
  * `holds`  — a chunk under an abstract retention hold has a nonzero hold
               counter in its row;
  * `gc`     — a chunk stops being durable only when its row is
               `isGcEligible`: the module's decision function is the guard
               on deletion.

  These four are obligations on the implementation; the module proves none
  of them. What the module supplies is `gc_eligible_iff_zero_net_refs_and_no_holds`:
  an eligible row has equal increment and decrement counts whatever order
  they arrived in. That is what turns `gc` and `refs` into `I_C2`.

  `I_C2b` needs less: the hold half of the same theorem, which is also
  immediate from `isGcEligible`'s definition. For `I_C2b` the module
  contributes its decision function, not a proof.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import ChunkRefcountConvergence

namespace Kiseki.Theorem.BridgeChunkRefcountConvergence

open Kiseki.Protocols.ChunkRefcountConvergence (ChunkEvent ReplicatedChunkRow applyTrace
  countAdds countDecs isGcEligible gc_eligible_iff_zero_net_refs_and_no_holds)

/-- Each chunk's event history at each instant, as the implementation's
    replicated state machine has received it. -/
structure ChunkRows where
  evs : Nat → ChunkId → List ChunkEvent

/-- The row the implementation holds: the module's replay of the history. -/
def ChunkRows.row (K : ChunkRows) (t : Nat) (c : ChunkId) : ReplicatedChunkRow :=
  applyTrace {} (K.evs t c)

/-- The refinement relation between an abstract execution and the rows. -/
structure Coupled (E : Exec) (K : ChunkRows) : Prop where
  valid : ∀ t c, countDecs (K.evs t c) ≤ countAdds (K.evs t c)
  refs : ∀ t c, ((E.sys t).refsCurrent c ∨ (E.sys t).refsIntent c) →
    countDecs (K.evs t c) < countAdds (K.evs t c)
  holds : ∀ t c, c ∈ (E.sys t).holds → (K.row t c).retentionHolds ≠ 0
  gc : ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    isGcEligible (K.row t c) = true

theorem eligible_created (row : ReplicatedChunkRow) (h : isGcEligible row = true) :
    row.created = true := by
  cases hc : row.created with
  | true => rfl
  | false =>
    unfold isGcEligible at h
    rw [hc] at h
    cases h

/-- What a deletion in a coupled execution implies about the chunk's row,
    through `gc_eligible_iff_zero_net_refs_and_no_holds`. -/
theorem deleted_balanced {E : Exec} {K : ChunkRows} (hC : Coupled E K) {t : Nat} {c : ChunkId}
    (hd : (E.sys t).durable c = true) (hnd : (E.sys (t + 1)).durable c = false) :
    countAdds (K.evs t c) = countDecs (K.evs t c) ∧ (K.row t c).retentionHolds = 0 := by
  have he := hC.gc t c hd hnd
  exact (gc_eligible_iff_zero_net_refs_and_no_holds (K.evs t c) (hC.valid t c)
    (eligible_created _ he)).mp he

/-- **`I-C2` from `gc_eligible_iff_zero_net_refs_and_no_holds`.** In an
    execution coupled to the module's rows, no chunk the current state or an
    intent references stops being durable. -/
theorem bridge_I_C2 {E : Exec} {K : ChunkRows} (hC : Coupled E K) : I_C2 E := by
  intro t c hd hnd
  have hb := (deleted_balanced hC hd hnd).1
  refine ⟨fun hr => ?_, fun hi => ?_⟩
  · have hlt := hC.refs t c (Or.inl hr)
    omega
  · have hlt := hC.refs t c (Or.inr hi)
    omega

/-- **`I-C2b` from the hold half of the same theorem** (equivalently, from
    `isGcEligible`'s definition). No held chunk stops being durable. -/
theorem bridge_I_C2b {E : Exec} {K : ChunkRows} (hC : Coupled E K) : I_C2b E := by
  intro t c hd hnd hh
  exact hC.holds t c hh (deleted_balanced hC hd hnd).2

/-! ## The relation does not forbid deletion

A relation no execution with a deletion satisfies would make both bridges
vacuous. One that does: chunk 0 is created, released, and deleted at 0 → 1. -/

def witCfg : Cfg where
  rf := fun _ _ => 1
  rf_pos := fun _ _ => Nat.le_refl 1
  backpressure := fun _ => false
  tenantExport := fun _ r => r

def witSys (t : Nat) : Sys :=
  { now := t, shards := fun _ => {}, map := fun _ => (0, 0),
    durable := fun c => (t == 0) && (c == 0), holds := [], pins := [], derived := [],
    sysKeys := [], tenantKey := fun _ => .live, copies := fun _ => 1, cpLog := [], audit := [] }

def witExec : Exec := ⟨witCfg, witSys, fun _ => .noop⟩

def witRows : ChunkRows := ⟨fun _ _ => [.createOrDedup 0, .decRef]⟩

theorem coupled_admits_deletion :
    Coupled witExec witRows ∧
      (witExec.sys 0).durable 0 = true ∧ (witExec.sys 1).durable 0 = false :=
  ⟨{ valid := fun _ _ => Nat.le_refl _
     refs := by
       intro t c h
       cases h with
       | inl hr => obtain ⟨_, hu, _, _⟩ := hr; cases hu
       | inr hi => obtain ⟨_, _, hd, _⟩ := hi; cases hd
     holds := by intro _ _ h; cases h
     gc := by
       intro t _ hd _
       cases t with
       | zero => rfl
       | succ _ => cases hd }, rfl, rfl⟩

end Kiseki.Theorem.BridgeChunkRefcountConvergence
