/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/time_kernel.rs` (6/6 bodies):
  1. `I-T5` Hybrid Logical Clock (`hlc_tick_valid`, `hlc_tick_phys`, `hlc_tick_logical`):
     - Ceiling exhaustion iff `(phys = u64::MAX ∧ log = u32::MAX ∧ now ≤ phys)`.
     - Strict lexicographic monotonicity `(phys, log) < (phys', log')` on every valid tick.
     - Wall-clock & physical non-regression (`now ≤ phys' ∧ phys ≤ phys'`).
  2. `I-T6` Peer Clock Skew Detection (`skew_abs_ms`, `classify_skew_code`, `should_refuse_skew_writes`):
     - `skew_abs_ms(a, b)` equals exact mathematical distance `(a - b) + (b - a)` (symmetric,
       zero iff `a = b`, overflow/underflow-free across all `u64^2`).
     - Under `soft ≤ hard`, `classify_skew_code(skew, soft, hard)` partitions `Nat` into
       `0 (Normal)` iff `skew ≤ soft`, `1 (Warning)` iff `soft < skew ∧ skew ≤ hard`,
       and `2 (Critical)` iff `hard < skew`.
     - `should_refuse_skew_writes` returns `true` iff `hard < skew`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idHlcValid : String := "rust-path-v1::hlc_tick_valid"
def idHlcPhys : String := "rust-path-v1::hlc_tick_phys"
def idHlcLogical : String := "rust-path-v1::hlc_tick_logical"
def idSkewAbs : String := "rust-path-v1::skew_abs_ms"
def idClassifySkew : String := "rust-path-v1::classify_skew_code"
def idRefuseSkew : String := "rust-path-v1::should_refuse_skew_writes"

def u64Max : Nat := 18446744073709551615
def u32Max : Nat := 4294967295

def SatisfiesIT5 (phys log now : Nat) (valid : Bool) (phys' log' : Nat) : Prop :=
  (valid = true ↔ ¬ (phys = u64Max ∧ log = u32Max ∧ now ≤ phys)) ∧
  (valid = true → (phys < phys' ∨ (phys = phys' ∧ log < log'))) ∧
  (valid = true → now ≤ phys' ∧ phys ≤ phys') ∧
  (valid = false → phys' = phys ∧ log' = log)

/-- Exact mathematical distance `|a - b|` over `Nat` expressed symmetrically as `(a - b) + (b - a)`. -/
def SatisfiesSkewAbs (a b dist : Nat) : Prop :=
  dist = (a - b) + (b - a) ∧
  (dist = 0 ↔ a = b) ∧
  (b ≤ a → dist + b = a) ∧
  (a ≤ b → dist + a = b)

def SatisfiesIT6Classify (skew soft hard code : Nat) : Prop :=
  (hard < skew ↔ code = 2) ∧
  (soft ≤ hard →
    (code = 0 ↔ skew ≤ soft) ∧
    (code = 1 ↔ (soft < skew ∧ skew ≤ hard)))

def SatisfiesIT6Refuse (skew _soft hard : Nat) (refuse : Bool) : Prop :=
  refuse = true ↔ hard < skew

/-- Non-vacuity witness for `I-T5` and `I-T6` defaults (`soft = 500ms`, `hard = 5000ms`). -/
theorem it5_it6_nonvacuity_witnesses :
    SatisfiesIT5 1000 5 1050 true 1050 0 ∧
    SatisfiesSkewAbs 1000 1600 600 ∧
    SatisfiesIT6Classify 500 500 5000 0 ∧
    SatisfiesIT6Classify 501 500 5000 1 ∧
    SatisfiesIT6Classify 6000 500 5000 2 ∧
    SatisfiesIT6Refuse 6000 500 5000 true := by
  dsimp only [SatisfiesIT5, SatisfiesSkewAbs, SatisfiesIT6Classify, SatisfiesIT6Refuse, u64Max, u32Max]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
  · refine ⟨⟨fun _ h => absurd h.1 (by decide), fun _ => rfl⟩,
            fun _ => Or.inl (by decide),
            fun _ => ⟨by decide, by decide⟩,
            fun h => (by cases h)⟩
  · refine ⟨by decide, ⟨fun h => absurd h (by decide), fun h => absurd h (by decide)⟩,
            fun h => absurd h (by decide), fun _ => by decide⟩
  · refine ⟨⟨fun h => absurd h (by decide), fun h => (by cases h)⟩,
            fun _ => ⟨⟨fun _ => by decide, fun _ => rfl⟩,
                      ⟨fun h => (by cases h), fun h => absurd h.1 (Nat.lt_irrefl _)⟩⟩⟩
  · refine ⟨⟨fun h => absurd h (by decide), fun h => (by cases h)⟩,
            fun _ => ⟨⟨fun h => (by cases h), fun h => absurd h (by decide)⟩,
                      ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩⟩⟩
  · refine ⟨⟨fun _ => rfl, fun _ => by decide⟩,
            fun _ => ⟨⟨fun h => (by cases h), fun h => absurd h (by decide)⟩,
                      ⟨fun h => (by cases h), fun h => absurd h.2 (by decide)⟩⟩⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩

noncomputable def HlcClusterContract (p : Program) : Prop :=
  ∃ (dValid dPhys dLog : DefId) (bValid bPhys bLog : Body),
    Trusted.MirSemantics.getElem? p.bodies dValid = some bValid ∧
    Trusted.MirSemantics.getElem? p.bodies dPhys = some bPhys ∧
    Trusted.MirSemantics.getElem? p.bodies dLog = some bLog ∧
    bValid.identity = idHlcValid ∧
    bPhys.identity = idHlcPhys ∧
    bLog.identity = idHlcLogical ∧
    ∀ (args : List Val),
      ValidEntryArgs bValid args →
      ValidEntryArgs bPhys args →
      ValidEntryArgs bLog args →
      match args with
      | [.scalar sPhys, .scalar sLog, .scalar sNow] =>
        let q : Query := { args := args }
        let epV := entryProgForBody p dValid
        let epP := entryProgForBody p dPhys
        let epL := entryProgForBody p dLog
        WellFormed epV q ∧ (¬ Diverges epV q) ∧
        WellFormed epP q ∧ (¬ Diverges epP q) ∧
        WellFormed epL q ∧ (¬ Diverges epL q) ∧
        ∃ (valid : Bool) (sPhys' sLog' : ScalarVal),
          sPhys'.width = .i64 ∧ sPhys'.signed = false ∧ sPhys'.wf = true ∧
          sLog'.width = .i32 ∧ sLog'.signed = false ∧ sLog'.wf = true ∧
          SatisfiesIT5 sPhys.bits.toNat sLog.bits.toNat sNow.bits.toNat
            valid sPhys'.bits.toNat sLog'.bits.toNat ∧
          Behavior epV q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost epV q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          Behavior epP q (.returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          SatisfiesPost epP q (fun out => out = .returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          Behavior epL q (.returned ⟨.scalar sLog', ⟨[]⟩⟩) ∧
          SatisfiesPost epL q (fun out => out = .returned ⟨.scalar sLog', ⟨[]⟩⟩)
      | _ => False

noncomputable def SkewAbsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSkewAbs ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sA, .scalar sB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesSkewAbs sA.bits.toNat sB.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def SkewClassifyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idClassifySkew ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSkew, .scalar sSoft, .scalar sHard] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          SatisfiesIT6Classify
            sSkew.bits.toNat sSoft.bits.toNat sHard.bits.toNat sCode.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)
      | _ => False

noncomputable def SkewRefuseContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRefuseSkew ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSkew, .scalar sSoft, .scalar sHard] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ refuse : Bool,
          SatisfiesIT6Refuse
            sSkew.bits.toNat sSoft.bits.toNat sHard.bits.toNat refuse ∧
          Behavior ep q (.returned ⟨.bool refuse, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool refuse, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  HlcClusterContract p ∧
  SkewAbsContract p ∧
  SkewClassifyContract p ∧
  SkewRefuseContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
