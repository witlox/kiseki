/-
  Declarative specification for `check_version(reader_version: u32, writer_version: u32)`
  in `crates/kiseki-common/src/versioning.rs`, derived strictly from:
  - `specs/architecture/adr/004-schema-versioning-and-upgrade.md` (ADR-004: Schema Versioning & Rolling Upgrade)
  - `specs/invariants.md` (I-CP3: Rolling upgrade format compatibility)

  Domain laws formalized (`SatisfiesADR004`):
  1. Fail-closed rejection of newer writers: data written by a newer format version
     (`reader < writer`) is rejected (`VersionCheck::Incompatible`, variant 2) if and only if
     `reader < writer` — an older node never accepts an unknown newer wire format.
  2. Same-version compatibility: `VersionCheck::Compatible` (variant 0) is returned
     if and only if `reader = writer`.
  3. Rolling-upgrade backward/forward read compatibility: `VersionCheck::ForwardCompatible`
     (variant 1) is returned if and only if `writer < reader` (a newer node reading data
     written by an older node during or after a rolling upgrade).
  4. Diagnostic payload fidelity: whenever `ForwardCompatible` or `Incompatible` is returned,
     the attached `{ reader, writer }` fields preserve the exact `(reader_version, writer_version)`
     pair without transposition.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def targetIdentity : String := "rust-path-v1::check_version"

/-- Declarative relational specification of ADR-004 / I-CP3 version negotiation.
    `VersionCheck` variants:
    - `0` = `Compatible` (unit struct payload `.tuple []`)
    - `1` = `ForwardCompatible { reader: u32, writer: u32 }`
    - `2` = `Incompatible { reader: u32, writer: u32 }` -/
def SatisfiesADR004 (sReader sWriter : ScalarVal) (retVal : Val) : Prop :=
  let r := sReader.bits.toNat
  let w := sWriter.bits.toNat
  -- (1) Fail-closed rejection iff writer is newer than reader.
  (r < w ↔ ∃ p, retVal = .adtVal 2 p) ∧
  -- (2) Exact match iff reader and writer versions are equal.
  (r = w ↔ retVal = .adtVal 0 (.tuple [])) ∧
  -- (3) Degraded/forward-compatible acceptance iff reader is strictly newer than writer.
  (w < r ↔ ∃ p, retVal = .adtVal 1 p) ∧
  -- (4) Payload fidelity: diagnostic variants carry `(reader, writer)` unswapped.
  (∀ idx p, (idx = 1 ∨ idx = 2) → retVal = .adtVal idx p →
    p = .tuple [.scalar sReader, .scalar sWriter])

/-- Non-vacuity witness: concrete ADR-004 v1 -> v2 rolling upgrade pairs
    `(1, 1)`, `(2, 1)`, and `(1, 2)` satisfy `SatisfiesADR004`. -/
theorem adr004_rolling_upgrade_examples :
    let v1 : ScalarVal := ⟨.i32, false, BitVec.ofNat 128 1⟩
    let v2 : ScalarVal := ⟨.i32, false, BitVec.ofNat 128 2⟩
    SatisfiesADR004 v1 v1 (.adtVal 0 (.tuple [])) ∧
    SatisfiesADR004 v2 v1 (.adtVal 1 (.tuple [.scalar v2, .scalar v1])) ∧
    SatisfiesADR004 v1 v2 (.adtVal 2 (.tuple [.scalar v1, .scalar v2])) := by
  dsimp only [SatisfiesADR004]
  refine ⟨?_, ?_, ?_⟩
  · refine ⟨⟨fun h => absurd h (Nat.lt_irrefl _), fun ⟨_, h⟩ => by cases h⟩,
            ⟨fun _ => rfl, fun _ => rfl⟩,
            ⟨fun h => absurd h (Nat.lt_irrefl _), fun ⟨_, h⟩ => by cases h⟩,
            fun idx _ hIdx hEq => by cases hEq; cases hIdx with | inl h => cases h | inr h => cases h⟩
  · refine ⟨⟨fun h => absurd h (by decide), fun ⟨_, h⟩ => by cases h⟩,
            ⟨fun h => absurd h (by decide), fun h => by cases h⟩,
            ⟨fun _ => ⟨_, rfl⟩, fun _ => by decide⟩,
            fun _ _ _ hEq => by cases hEq; rfl⟩
  · refine ⟨⟨fun _ => ⟨_, rfl⟩, fun _ => by decide⟩,
            ⟨fun h => absurd h (by decide), fun h => by cases h⟩,
            ⟨fun h => absurd h (by decide), fun ⟨_, h⟩ => by cases h⟩,
            fun _ _ _ hEq => by cases hEq; rfl⟩

/-- Total correctness contract for `check_version`:
    for all valid `u32` arguments `(reader_version, writer_version)` and any valid
    caller memory, `check_version` terminates without fault/UB/abort, leaves
    caller memory unchanged, and returns a `VersionCheck` value satisfying `SatisfiesADR004`. -/
noncomputable def property (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    body.identity = targetIdentity ∧
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      match q.args with
      | [.scalar sReader, .scalar sWriter] =>
        WellFormedV2 (entryProgForBody p 0) q ∧
        (¬ DivergesV2 (entryProgForBody p 0) q) ∧
        ∃ retVal : Val,
          SatisfiesADR004 sReader sWriter retVal ∧
          BehaviorV2 (entryProgForBody p 0) q
            (.returned ⟨retVal, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody p 0) q
            (fun out => out = .returned ⟨retVal, q.callerMem⟩)
      | _ => False

noncomputable def specs : SpecsV2 := ⟨fun _ _ => True, property⟩

end Spec

end
