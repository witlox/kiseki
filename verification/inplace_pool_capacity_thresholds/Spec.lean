/-
  Declarative in-place Profile v2 specification for `crates/kiseki-chunk/src/device.rs`
  (6 callable bodies verified directly on live production source):
  1. `CapacityThresholds::nvme()` -> `(warning=75, critical=85, readonly=92, full=97)` (`ADR-024`)
  2. `CapacityThresholds::hdd()`  -> `(warning=85, critical=92, readonly=97, full=99)` (`ADR-024`)
  3. `CapacityThresholds::health(&self, used_pct)` -> 5-state `PoolHealth` (`I-C5` & `ADR-024`)
  4. `PoolHealth::accepts_client_placements(self)` <-> `Healthy ∨ Warning` (`I-C5`)
  5. `PoolHealth::accepts_internal_writes(self)`   <-> `Healthy ∨ Warning ∨ Critical` (`ADR-024`, `ADR-048`)
  6. `should_auto_evacuate_flags(...)`             <-> `(hasWear ∧ 90 < wear) ∨ (hasSectors ∧ 100 < sectors)` (`I-D3`)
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
def clientAdmitIdentity : String := "rust-path-v1::PoolHealth::accepts_client_placements"
def internalAdmitIdentity : String := "rust-path-v1::PoolHealth::accepts_internal_writes"
def autoEvacIdentity : String := "rust-path-v1::should_auto_evacuate_flags"

/-- Bidirectional relational specification of 5-state `PoolHealth` (`I-C5` & `ADR-024`):
    `0 = Healthy`, `1 = Warning`, `2 = Critical`, `3 = ReadOnly`, `4 = Full`. -/
def SatisfiesIC5AndADR024 (warn crit ro full used variantIdx : Nat) : Prop :=
  variantIdx < 5 ∧
  -- I-C5 client placement admission: accepted iff strictly below critical.
  ((variantIdx = 0 ∨ variantIdx = 1) ↔ used < crit) ∧
  -- ADR-024 internal compaction/repair headroom: accepted iff strictly below read-only.
  ((variantIdx = 0 ∨ variantIdx = 1 ∨ variantIdx = 2) ↔ used < ro) ∧
  -- ENOSPC boundary: Full iff at or above full.
  (variantIdx = 4 ↔ full ≤ used) ∧
  -- ReadOnly drain-only band [ro, full).
  (variantIdx = 3 ↔ (ro ≤ used ∧ used < full)) ∧
  -- Critical internal-headroom band [crit, ro).
  (variantIdx = 2 ↔ (crit ≤ used ∧ used < ro)) ∧
  -- Warning telemetry band [warn, crit).
  (variantIdx = 1 ↔ (warn ≤ used ∧ used < crit)) ∧
  -- Healthy normal operating band [0, warn).
  (variantIdx = 0 ↔ used < warn)

def SatisfiesClientPlacementGate (variantIdx : Nat) (admits : Bool) : Prop :=
  admits = true ↔ (variantIdx = 0 ∨ variantIdx = 1)

def SatisfiesInternalWriteGate (variantIdx : Nat) (admits : Bool) : Prop :=
  admits = true ↔ (variantIdx = 0 ∨ variantIdx = 1 ∨ variantIdx = 2)

def SatisfiesID3 (hasWear : Bool) (wearPct : Nat) (hasSectors : Bool) (sectors : Nat)
    (evac : Bool) : Prop :=
  evac = true ↔
    ((hasWear = true ∧ 90 < wearPct) ∨ (hasSectors = true ∧ 100 < sectors))

def IsU8Val (v : Val) (n : Nat) : Prop :=
  ∃ sv : ScalarVal,
    v = .scalar sv ∧
    sv.width = .i8 ∧
    sv.signed = false ∧
    sv.wf = true ∧
    sv.bits.toNat = n

/-- Non-vacuity witness: ADR-024 NVMe `(75, 85, 92, 97)` and HDD `(85, 92, 97, 99)`
    satisfy `warn ≤ crit ≤ ro ≤ full`, and `I-D3` distinguishes `90%` (`false`) from `91%` (`true`). -/
theorem adr024_and_id3_nonvacuous :
    (75 ≤ 85 ∧ 85 ≤ 92 ∧ 92 ≤ 97) ∧
    (85 ≤ 92 ∧ 92 ≤ 97 ∧ 97 ≤ 99) ∧
    SatisfiesID3 true 90 false 0 false ∧
    SatisfiesID3 true 91 false 0 true := by
  dsimp only [SatisfiesID3]
  refine ⟨⟨by decide, by decide, by decide⟩,
          ⟨by decide, by decide, by decide⟩,
          ⟨fun h => (by cases h), fun h => by cases h with | inl h1 => exact False.elim (Nat.lt_irrefl 90 h1.2) | inr h2 => cases h2.1⟩,
          ⟨fun _ => Or.inl ⟨rfl, by decide⟩, fun _ => rfl⟩⟩

noncomputable def constructorContract (p : Program) (defId : DefId) (body : Body)
    (expId : String) (wExp cExp rExp fExp : Nat) : Prop :=
  body.identity = expId ∧
  ∀ (q : Query),
    ValidEntryArgsV2 body q →
    WellFormedV2 (entryProgForBody p defId) q ∧
    (¬ DivergesV2 (entryProgForBody p defId) q) ∧
    ∃ vWarn vCrit vRo vFull : Val,
      IsU8Val vWarn wExp ∧
      IsU8Val vCrit cExp ∧
      IsU8Val vRo rExp ∧
      IsU8Val vFull fExp ∧
      BehaviorV2 (entryProgForBody p defId) q
        (.returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩) ∧
      SatisfiesPostV2 (entryProgForBody p defId) q
        (fun out => out = .returned ⟨.tuple [vWarn, vCrit, vRo, vFull], q.callerMem⟩)

noncomputable def healthContract (p : Program) (defId : DefId) (body : Body)
    (threshTy : MirTy) : Prop :=
  body.identity = healthIdentity ∧
  match Trusted.MirSemantics.getElem? body.locals 0 with
  | some (.enum ety) =>
    ∀ (q : Query),
      ValidEntryArgsV2 body q →
      WellFormedV2 (entryProgForBody p defId) q ∧
      (¬ DivergesV2 (entryProgForBody p defId) q) ∧
      ∀ (pv : PtrVal) (aid : AllocId) (sWarn sCrit sRo sFull sUsed : ScalarVal),
        q.args = [.ptr pv, .scalar sUsed] →
        pv.allocId = some aid →
        loadIndirectV2 (entryMemoryWithCaller q.callerMem) threshTy
          ⟨aid, pv.offsetBytes.toNat⟩ =
          .ok (some (.tuple [.scalar sWarn, .scalar sCrit, .scalar sRo, .scalar sFull])) →
        sWarn.bits.toNat ≤ sCrit.bits.toNat →
        sCrit.bits.toNat ≤ sRo.bits.toNat →
        sRo.bits.toNat ≤ sFull.bits.toNat →
        ∃ variantIdx : Nat,
          SatisfiesIC5AndADR024
            sWarn.bits.toNat sCrit.bits.toNat sRo.bits.toNat sFull.bits.toNat
            sUsed.bits.toNat variantIdx ∧
          BehaviorV2 (entryProgForBody p defId) q
            (.returned ⟨.enumVal ety variantIdx, q.callerMem⟩) ∧
          SatisfiesPostV2 (entryProgForBody p defId) q
            (fun out => out = .returned ⟨.enumVal ety variantIdx, q.callerMem⟩)
  | _ => False

noncomputable def healthGateContract (p : Program) (defId : DefId) (body : Body)
    (expId : String) (rel : Nat → Bool → Prop) : Prop :=
  body.identity = expId ∧
  ∀ (q : Query),
    ValidEntryArgsV2 body q →
    match q.args with
    | [.enumVal _ variantIdx] =>
      let ep := entryProgForBody p defId
      WellFormedV2 ep q ∧
      (¬ DivergesV2 ep q) ∧
      ∃ admits : Bool,
        rel variantIdx admits ∧
        BehaviorV2 ep q (.returned ⟨.bool admits, q.callerMem⟩) ∧
        SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool admits, q.callerMem⟩)
    | _ => False

noncomputable def autoEvacContract (p : Program) (defId : DefId) (body : Body) : Prop :=
  body.identity = autoEvacIdentity ∧
  ∀ (q : Query),
    ValidEntryArgsV2 body q →
    match q.args with
    | [.bool hasWear, .scalar sWear, .bool hasSec, .scalar sSec] =>
      let ep := entryProgForBody p defId
      WellFormedV2 ep q ∧
      (¬ DivergesV2 ep q) ∧
      ∃ evac : Bool,
        SatisfiesID3 hasWear sWear.bits.toNat hasSec sSec.bits.toNat evac ∧
        BehaviorV2 ep q (.returned ⟨.bool evac, q.callerMem⟩) ∧
        SatisfiesPostV2 ep q (fun out => out = .returned ⟨.bool evac, q.callerMem⟩)
    | _ => False

noncomputable def property (p : Program) : Prop :=
  (∃ d b, Trusted.MirSemantics.getElem? p.bodies d = some b ∧ b.identity = nvmeIdentity ∧
    match Trusted.MirSemantics.getElem? b.locals 0 with
    | some threshTy =>
      constructorContract p d b nvmeIdentity 75 85 92 97 ∧
      (∃ d1 b1, Trusted.MirSemantics.getElem? p.bodies d1 = some b1 ∧
        constructorContract p d1 b1 hddIdentity 85 92 97 99) ∧
      (∃ d2 b2, Trusted.MirSemantics.getElem? p.bodies d2 = some b2 ∧
        healthContract p d2 b2 threshTy)
    | none => False) ∧
  (∃ d3 b3, Trusted.MirSemantics.getElem? p.bodies d3 = some b3 ∧
    healthGateContract p d3 b3 clientAdmitIdentity SatisfiesClientPlacementGate) ∧
  (∃ d4 b4, Trusted.MirSemantics.getElem? p.bodies d4 = some b4 ∧
    healthGateContract p d4 b4 internalAdmitIdentity SatisfiesInternalWriteGate) ∧
  (∃ d5 b5, Trusted.MirSemantics.getElem? p.bodies d5 = some b5 ∧
    autoEvacContract p d5 b5)

noncomputable def specs : SpecsV2 := ⟨fun _ _ => True, property⟩

end Spec

end
