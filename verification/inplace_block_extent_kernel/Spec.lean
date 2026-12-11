/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-block/src/extent_kernel.rs` (5/5 bodies, `ADR-029` / `I-C7`):
  1. `extent_end_fits(offset, length)` ↔ `offset + length ≤ u64::MAX` in unbounded `Nat`.
  2. `extent_end_saturating(offset, length)` equals `offset + length` when `offset + length ≤ u64::MAX`
     and `u64::MAX` otherwise (never trapping or wrapping).
  3. `extent_is_adjacent_before(offA, lenA, offB)` ↔ `offA + lenA = offB` in unbounded `Nat`.
  4. `extent_can_merge(offA, lenA, offB, lenB)` ↔ `(offA + lenA = offB ∨ offB + lenB = offA) ∧ lenA + lenB ≤ u64::MAX`.
  5. `extent_merged_offset(offA, lenA, offB)` returns `offA` when `offA + lenA = offB` and `offB`
     when `offB + lenB = offA` (preserving the exact interval union `[start, start + lenA + lenB)`).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idEndFits : String := "rust-path-v1::extent_end_fits"
def idEndSat : String := "rust-path-v1::extent_end_saturating"
def idAdjBefore : String := "rust-path-v1::extent_is_adjacent_before"
def idCanMerge : String := "rust-path-v1::extent_can_merge"
def idMergedOff : String := "rust-path-v1::extent_merged_offset"

def u64Max : Nat := 18446744073709551615

def SatisfiesEndFits (off len : Nat) (fits : Bool) : Prop :=
  fits = true ↔ off + len ≤ u64Max

def SatisfiesEndSaturating (off len endOff : Nat) : Prop :=
  (off + len ≤ u64Max → endOff = off + len) ∧
  (u64Max < off + len → endOff = u64Max)

def SatisfiesAdjacency (offA lenA offB : Nat) (adj : Bool) : Prop :=
  adj = true ↔ offA + lenA = offB

def SatisfiesCanMerge (offA lenA offB lenB : Nat) (canMerge : Bool) : Prop :=
  canMerge = true ↔
    ((offA + lenA = offB ∨ offB + lenB = offA) ∧ lenA + lenB ≤ u64Max)

def SatisfiesMergedOffset (offA lenA offB start : Nat) : Prop :=
  (offA + lenA = offB → start = offA) ∧
  (offA + lenA ≠ offB → start = offB)

/-- Non-vacuity witness including both normal 4 KiB extents and the `(u64::MAX, 1)` overflow edge. -/
theorem extent_kernel_nonvacuous :
    SatisfiesEndFits 0 4096 true ∧
    SatisfiesEndFits u64Max 1 false ∧
    SatisfiesEndSaturating u64Max 1 u64Max ∧
    SatisfiesAdjacency 0 4096 4096 true ∧
    SatisfiesAdjacency u64Max 1 0 false ∧
    SatisfiesCanMerge 4096 4096 0 4096 true := by
  dsimp only [SatisfiesEndFits, SatisfiesEndSaturating, SatisfiesAdjacency, SatisfiesCanMerge, u64Max]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h (by decide)⟩
  · exact ⟨fun h => absurd h (by decide), fun _ => rfl⟩
  · exact ⟨fun _ => rfl, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h (by decide)⟩
  · exact ⟨fun _ => ⟨Or.inr rfl, by decide⟩, fun _ => rfl⟩

noncomputable def EndFitsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEndFits ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOff, .scalar sLen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ fits : Bool,
          SatisfiesEndFits sOff.bits.toNat sLen.bits.toNat fits ∧
          Behavior ep q (.returned ⟨.bool fits, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool fits, ⟨[]⟩⟩)
      | _ => False

noncomputable def EndSatContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEndSat ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOff, .scalar sLen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sEnd : ScalarVal,
          sEnd.width = .i64 ∧ sEnd.signed = false ∧ sEnd.wf = true ∧
          SatisfiesEndSaturating sOff.bits.toNat sLen.bits.toNat sEnd.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sEnd, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sEnd, ⟨[]⟩⟩)
      | _ => False

noncomputable def AdjacencyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAdjBefore ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ adj : Bool,
          SatisfiesAdjacency sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat adj ∧
          Behavior ep q (.returned ⟨.bool adj, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool adj, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanMergeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanMerge ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB, .scalar sLenB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ canMerge : Bool,
          SatisfiesCanMerge
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat sLenB.bits.toNat
            canMerge ∧
          Behavior ep q (.returned ⟨.bool canMerge, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool canMerge, ⟨[]⟩⟩)
      | _ => False

noncomputable def MergedOffsetContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idMergedOff ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOffA, .scalar sLenA, .scalar sOffB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sStart : ScalarVal,
          sStart.width = .i64 ∧ sStart.signed = false ∧ sStart.wf = true ∧
          SatisfiesMergedOffset
            sOffA.bits.toNat sLenA.bits.toNat sOffB.bits.toNat sStart.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sStart, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sStart, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  EndFitsContract p ∧
  EndSatContract p ∧
  AdjacencyContract p ∧
  CanMergeContract p ∧
  MergedOffsetContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
