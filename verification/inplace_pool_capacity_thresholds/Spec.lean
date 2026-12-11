/-
  Declarative specification for `CapacityThresholds::{nvme, hdd, health}`
  in `crates/kiseki-chunk/src/device.rs`, derived strictly from:
  - `specs/invariants.md` (I-C5: Pool capacity thresholds)
  - `specs/features/device-management.feature` (Pool Capacity Management scenarios, lines 79-111)
  - `specs/architecture/adr/024-device-management-and-capacity.md`

  Domain invariants formalized:
  1. `CapacityThresholds::nvme()` returns `(warning=75, critical=85, full=97)` (`75 < 85 < 97`).
  2. `CapacityThresholds::hdd()` returns `(warning=85, critical=92, full=99)` (`85 < 92 < 99`).
  3. Under well-ordered thresholds (`warning_pct <= critical_pct <= full_pct`),
     `CapacityThresholds::health(&self, used_pct)` satisfies the relational I-C5 laws:
     - Write-admission iff strictly below critical (`Healthy` or `Warning` <-> `used_pct < critical_pct`).
     - `ENOSPC` iff at or above full (`Full` <-> `full_pct <= used_pct`).
     - Placement rejection without `ENOSPC` iff in `[critical_pct, full_pct)` (`Critical`).
     - Warning alert while admitting writes iff in `[warning_pct, critical_pct)` (`Warning`).
     - Normal healthy operation iff `< warning_pct` (`Healthy`).

  Documented Spec-vs-Code Discrepancy (ADR-024 vs `device.rs` / `device-management.feature`):
  - `ADR-024` (lines 99-154) defines a 5-state pool capacity lifecycle that includes an
    intermediate `ReadOnly` state (`92%` NVMe / `97%` HDD) between `Critical` and `Full`
    where in-flight writes drain and new writes are rejected.
  - `crates/kiseki-chunk/src/device.rs` (`PoolHealth`) and `specs/features/device-management.feature`
    implement the 4-state model (`Healthy = 0`, `Warning = 1`, `Critical = 2`, `Full = 3`),
    collapsing `[critical_pct, full_pct)` into `Critical`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def nvmeIdentity : String := "rust-path-v1::CapacityThresholds::nvme"
def hddIdentity : String := "rust-path-v1::CapacityThresholds::hdd"
def healthIdentity : String := "rust-path-v1::CapacityThresholds::health"

/-- Pure declarative relational specification of I-C5 pool health classification.
    Variant indices of `PoolHealth`:
    `0 = Healthy`, `1 = Warning`, `2 = Critical`, `3 = Full`.
    Notice this specifies bidirectional domain equivalences (`↔`) for each operational
    regime rather than echoing the sequential `if/else if` branching of the Rust code. -/
def SatisfiesIC5 (warn crit full used variantIdx : Nat) : Prop :=
  variantIdx < 4 ∧
  -- I-C5 Write-admission boundary: new placements accepted iff below critical threshold.
  ((variantIdx = 0 ∨ variantIdx = 1) ↔ used < crit) ∧
  -- I-C5 ENOSPC boundary: pool reports Full (ENOSPC) iff at or above full threshold.
  (variantIdx = 3 ↔ full ≤ used) ∧
  -- Critical placement-rejection window `[crit, full)`.
  (variantIdx = 2 ↔ (crit ≤ used ∧ used < full)) ∧
  -- Warning alert window `[warn, crit)`.
  (variantIdx = 1 ↔ (warn ≤ used ∧ used < crit)) ∧
  -- Healthy operating window `[0, warn)`.
  (variantIdx = 0 ↔ used < warn)

/-- Helper predicate matching a `u8` `ScalarVal` with natural value `n`. -/
def IsU8Val (v : Val) (n : Nat) : Prop :=
  ∃ sv : ScalarVal,
    v = .scalar sv ∧
    sv.width = .i8 ∧
    sv.signed = false ∧
    sv.wf = true ∧
    sv.bits.toNat = n

/-- Non-vacuity witness: ADR-024 NVMe `(75, 85, 97)` and HDD `(85, 92, 99)` thresholds
    satisfy the ordered-threshold domain precondition `warn ≤ crit ∧ crit ≤ full`. -/
theorem adr024_device_classes_ordered :
    (75 ≤ 85 ∧ 85 ≤ 97) ∧ (85 ≤ 92 ∧ 92 ≤ 99) := by
  decide

/-- Contract for 0-argument constructor bodies (`nvme()` and `hdd()`). -/
noncomputable def constructorContract (p : Program) (defId : DefId) (body : Body)
    (expId : String) (wExp cExp fExp : Nat) : Prop :=
  body.identity = expId ∧
  ∀ (q : Query),
    ValidEntryArgsV2 body q →
    WellFormedV2 (entryProgForBody p defId) q ∧
    (¬ DivergesV2 (entryProgForBody p defId) q) ∧
    ∃ vWarn vCrit vFull : Val,
      IsU8Val vWarn wExp ∧
      IsU8Val vCrit cExp ∧
      IsU8Val vFull fExp ∧
      BehaviorV2 (entryProgForBody p defId) q
        (.returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩) ∧
      SatisfiesPostV2 (entryProgForBody p defId) q
        (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vFull], q.callerMem⟩)

/-- Contract for `CapacityThresholds::health(&self, used_pct: u8) -> PoolHealth`. -/
noncomputable def healthContract (p : Program) (defId : DefId) (body : Body)
    (threshTy : MirTy) : Prop :=
  body.identity = healthIdentity ∧
  match Trusted.MirSemantics.getElem? body.locals 0 with
  | some (.enum ety) =>
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      WellFormedV2 (entryProgForBody p defId) q ∧
      (¬ DivergesV2 (entryProgForBody p defId) q) ∧
      ∀ (pv : PtrVal) (aid : AllocId) (sWarn sCrit sFull sUsed : ScalarVal),
        q.args = [.ptr pv, .scalar sUsed] →
        pv.allocId = some aid →
        loadIndirectV2 (entryMemoryWithCaller q.callerMem) threshTy
          ⟨aid, pv.offsetBytes.toNat⟩ =
          .ok (some (.tuple [.scalar sWarn, .scalar sCrit, .scalar sFull])) →
        sWarn.bits.toNat ≤ sCrit.bits.toNat →
        sCrit.bits.toNat ≤ sFull.bits.toNat →
        ∃ variantIdx : Nat,
          SatisfiesIC5
            sWarn.bits.toNat sCrit.bits.toNat sFull.bits.toNat
            sUsed.bits.toNat variantIdx ∧
          BehaviorV2 (entryProgForBody p defId) q
            (.returned ⟨.enumVal ety variantIdx, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody p defId) q
            (fun out => out = .returned ⟨.enumVal ety variantIdx, q.callerMem⟩)
  | _ => False

noncomputable def property (p : Program) : Prop :=
  match Trusted.MirSemantics.getElem? p.bodies 0,
        Trusted.MirSemantics.getElem? p.bodies 1,
        Trusted.MirSemantics.getElem? p.bodies 2 with
  | some b0, some b1, some b2 =>
    match Trusted.MirSemantics.getElem? b0.locals 0 with
    | some threshTy =>
      constructorContract p 0 b0 nvmeIdentity 75 85 97 ∧
      constructorContract p 1 b1 hddIdentity 85 92 99 ∧
      healthContract p 2 b2 threshTy
    | none => False
  | _, _, _ => False

noncomputable def specs : SpecsV2 := ⟨fun _ _ => True, property⟩

end Spec

end
