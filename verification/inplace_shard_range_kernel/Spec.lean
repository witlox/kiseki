/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/shard_range_kernel.rs` (2/2 bodies, `I-L17`,
  `I-L14`, ADR-033 §3a, ADR-034 §2a):
  1. `key_before(a0..a3, b0..b3)` (`I-L17`): the order of two 256-bit keys, given as four
     big-endian words, the first word that differs deciding.
  2. `key_in_range(before_start, before_end, to_the_end)` (`I-L17`): the range is
     `[start, end)`, and `[start, ..]` when it reaches the end of the key space.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idKeyBefore : String := "rust-path-v1::key_before"
def idKeyInRange : String := "rust-path-v1::key_in_range"

def SatisfiesIL17KeyBefore (a0 a1 a2 a3 b0 b1 b2 b3 : Nat) (before : Bool) : Prop :=
  before = true ↔
    (a0 < b0 ∨ (a0 = b0 ∧ (a1 < b1 ∨ (a1 = b1 ∧ (a2 < b2 ∨ (a2 = b2 ∧ a3 < b3))))))

def SatisfiesIL17InRange (beforeStart beforeEnd toTheEnd ok : Bool) : Prop :=
  ok = true ↔ (beforeStart = false ∧ (toTheEnd = true ∨ beforeEnd = true))

/-- Non-vacuity witness: each word decides once, equal keys are not before each
    other, and the end of a range is exclusive unless the range has none. -/
theorem shard_range_kernel_nonvacuous :
    SatisfiesIL17KeyBefore 1 9 9 9 2 0 0 0 true ∧
    SatisfiesIL17KeyBefore 1 1 9 9 1 2 0 0 true ∧
    SatisfiesIL17KeyBefore 1 1 3 0 1 1 2 9 false ∧
    SatisfiesIL17KeyBefore 1 1 1 1 1 1 1 2 true ∧
    SatisfiesIL17KeyBefore 1 1 1 1 1 1 1 1 false ∧
    SatisfiesIL17InRange false true false true ∧
    SatisfiesIL17InRange false false false false ∧
    SatisfiesIL17InRange false false true true ∧
    SatisfiesIL17InRange true true true false := by
  dsimp only [SatisfiesIL17KeyBefore, SatisfiesIL17InRange]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide, by decide,
    by decide, by decide⟩

noncomputable def KeyBeforeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idKeyBefore ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sA0, .scalar sA1, .scalar sA2, .scalar sA3,
         .scalar sB0, .scalar sB1, .scalar sB2, .scalar sB3] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL17KeyBefore
            sA0.bits.toNat sA1.bits.toNat sA2.bits.toNat sA3.bits.toNat
            sB0.bits.toNat sB1.bits.toNat sB2.bits.toNat sB3.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def KeyInRangeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idKeyInRange ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool beforeStart, .bool beforeEnd, .bool toTheEnd] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL17InRange beforeStart beforeEnd toTheEnd ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  KeyBeforeContract p ∧ KeyInRangeContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
