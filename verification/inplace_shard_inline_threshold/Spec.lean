/-
  Declarative specification for `compute_shard_inline_threshold`
  derived strictly from `specs/invariants.md` (I-SF1), `ADR-030 §3`, and
  `specs/features/small-file-placement.feature` — NOT from the Rust implementation body.

  Sources:
  - `specs/invariants.md` (I-SF1):
      "Computation: clamp(min(voter_budgets) / file_count_estimate, INLINE_FLOOR, INLINE_CEILING)"
  - `specs/architecture/adr/030-dynamic-small-file-placement.md` §3:
      Default envelope `INLINE_FLOOR = 128 B <= INLINE_CEILING = 65536 B`; empty shards
      avoid division by zero (`file_count_estimate = 0` treated as `1` file).

  Note on spec-vs-code boundary:
  - Under well-ordered bounds (`floor_bytes <= ceiling_bytes`), the code satisfies all
    declarative I-SF1 invariants below (`floor <= result <= ceiling`, exact quotient in
    the interior, saturation at the bounds, and zero-file division safety).
  - If `floor_bytes > ceiling_bytes` (inverted bounds), no value `t` can satisfy
    `floor <= t <= ceiling` (the production code returns `floor_bytes > ceiling_bytes`
    without error). We therefore state `floor <= ceiling` as the explicit configuration
    precondition rather than echoing `min(ceiling).max(floor)` into the specification.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def targetIdentity : String := "rust-path-v1::compute_shard_inline_threshold"

/-- Declarative relational specification of I-SF1 / ADR-030 §3 over mathematical naturals.
    Notice this is purely relational (properties of `result`), NOT an operational copy of
    the Rust function body. -/
def SatisfiesISF1 (avail proj floor ceiling result : Nat) : Prop :=
  -- (1) Hard envelope invariant: threshold never leaves `[floor, ceiling]`.
  floor ≤ result ∧
  result ≤ ceiling ∧
  -- (2) Non-empty shard interior exactness: when `avail / proj` fits in `[floor, ceiling]`,
  --     the threshold equals the exact per-file budget `avail / proj`.
  (0 < proj → floor ≤ avail / proj → avail / proj ≤ ceiling → result = avail / proj) ∧
  -- (3) Lower-bound saturation: budget starvation clamps up to `floor`.
  (0 < proj → avail / proj ≤ floor → result = floor) ∧
  -- (4) Upper-bound saturation: abundant budget clamps down to `ceiling`.
  (0 < proj → ceiling ≤ avail / proj → result = ceiling) ∧
  -- (5) Empty-shard safety (`proj = 0`): never faults; treats budget against 1 file.
  (proj = 0 →
    (floor ≤ avail → avail ≤ ceiling → result = avail) ∧
    (avail ≤ floor → result = floor) ∧
    (ceiling ≤ avail → result = ceiling))

/-- Caller / configuration precondition from ADR-030: `INLINE_FLOOR <= INLINE_CEILING`
    (e.g., default `128 <= 65536`). Non-vacuous: satisfied by ADR-030 defaults. -/
def validConfigPre (q : Query) : Prop :=
  match q.args with
  | [.scalar _, .scalar _, .scalar sFloor, .scalar sCeil] =>
    sFloor.bits.toNat ≤ sCeil.bits.toNat
  | _ => False

/-- Non-vacuity witness (`spec-authoring` Step 4): ADR-030 default bounds
    (`avail = 100 MiB`, `proj = 1000`, `floor = 128`, `ceiling = 65536`) satisfy `validConfigPre`. -/
theorem default_adr030_config_satisfies_pre :
    validConfigPre
      { args := [
          .scalar ⟨.i64, false, BitVec.ofNat 128 104857600⟩,
          .scalar ⟨.i64, false, BitVec.ofNat 128 1000⟩,
          .scalar ⟨.i64, false, BitVec.ofNat 128 128⟩,
          .scalar ⟨.i64, false, BitVec.ofNat 128 65536⟩
        ] } := by
  unfold validConfigPre
  dsimp only
  decide

/-- Total correctness contract for `compute_shard_inline_threshold`:
    for every valid 4-tuple of `u64` inputs satisfying `floor_bytes <= ceiling_bytes`,
    execution terminates without fault/UB/abort, preserves caller memory unchanged,
    and returns a `u64` scalar `sOut` satisfying `SatisfiesISF1`. -/
noncomputable def property (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0 with
  | none => False
  | some body =>
    body.identity = targetIdentity ∧
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      validConfigPre q →
      match q.args with
      | [.scalar sAvail, .scalar sProj, .scalar sFloor, .scalar sCeil] =>
        WellFormedV2 (entryProgForBody p 0) q ∧
        (¬ DivergesV2 (entryProgForBody p 0) q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧
          sOut.signed = false ∧
          sOut.wf = true ∧
          SatisfiesISF1
            sAvail.bits.toNat sProj.bits.toNat sFloor.bits.toNat sCeil.bits.toNat
            sOut.bits.toNat ∧
          BehaviorV2 (entryProgForBody p 0) q
            (.returned ⟨.scalar sOut, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody p 0) q
            (fun out => out = .returned ⟨.scalar sOut, q.callerMem⟩)
      | _ => False

noncomputable def specs : SpecsV2 := ⟨fun _ _ => True, property⟩

end Spec

end
