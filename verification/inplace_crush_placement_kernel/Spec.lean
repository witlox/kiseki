/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-chunk/src/crush_placement_kernel.rs` (8/8 bodies):
  1. `can_place_fragments` (`I-D4`): admissible iff `0 < n_fragments ∧ n_fragments ≤ online_devices`.
  2. `lift_removed_device_slot` (`I-D4` sampling-without-replacement distinctness):
     for every pool size `online` and valid draw `removed < online`, `next + 1 < online`,
     the lifted physical device index satisfies `lifted < online ∧ lifted ≠ removed`
     (guaranteeing no two fragments of the same chunk ever collide on the same device).
  3. `classify_write_band_code` (`I-C3`, `ADR-024`): 3-tier size-band routing
     (`0 = Inline`, `1 = Replicated`, `2 = Erasure`).
  4. `effective_pool_inline_threshold` (`ADR-030`, `I-C3`): `[floor, ceiling]` clamping.
  5. `can_change_pool_durability` (`I-C4`, `I-C6`): allowed iff `used_bytes = 0`.
  6. `device_transition_valid` (`I-D2`, `I-D5`): 6-state `DeviceState` lifecycle with
     terminal `Removed (4)` absorbency and mandatory `Evacuating (3) -> Removed (4)` gate.
  7. `can_remove_device_state` (`I-D5`): `RemoveDevice` allowed iff `state = Removed (4) ∧ chunk_count = 0`.
  8. `chunk_write_durable` (`I-L5`): a chunk write is durable iff its acks reach both
     `min_acks` and `min_fragments` (the EC read minimum; 0 for replication).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idCanPlace : String := "rust-path-v1::can_place_fragments"
def idLiftSlot : String := "rust-path-v1::lift_removed_device_slot"
def idWriteBand : String := "rust-path-v1::classify_write_band_code"
def idEffInline : String := "rust-path-v1::effective_pool_inline_threshold"
def idChangeDur : String := "rust-path-v1::can_change_pool_durability"
def idDevTrans : String := "rust-path-v1::device_transition_valid"
def idCanRemove : String := "rust-path-v1::can_remove_device_state"
def idChunkDurable : String := "rust-path-v1::chunk_write_durable"

def u64Max : Nat := 18446744073709551615

def SatisfiesID4CanPlace (nFrags online : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (0 < nFrags ∧ nFrags ≤ online)

def SatisfiesID4LiftDistinct (removed next lifted : Nat) : Prop :=
  (∀ online : Nat, online ≤ u64Max → removed < online → next + 1 < online →
    lifted < online ∧ lifted ≠ removed) ∧
  (next < removed → lifted = next) ∧
  (removed ≤ next → next < u64Max → lifted = next + 1 ∧ lifted ≠ removed)

def SatisfiesIC3WriteBand (dataSize inlineThresh repCeil band : Nat) : Prop :=
  (band = 0 ↔ dataSize ≤ inlineThresh) ∧
  (band = 1 ↔ (inlineThresh < dataSize ∧ dataSize ≤ repCeil)) ∧
  (band = 2 ↔ (inlineThresh < dataSize ∧ repCeil < dataSize))

def SatisfiesEffectiveInlineClamp (cfg floor ceil eff : Nat) : Prop :=
  (floor ≤ ceil →
    floor ≤ eff ∧
    eff ≤ ceil ∧
    (cfg < floor → eff = floor) ∧
    (ceil < cfg → eff = ceil) ∧
    (floor ≤ cfg → cfg ≤ ceil → eff = cfg)) ∧
  (ceil < floor → eff = floor)

def SatisfiesIC6DurabilityChange (usedBytes : Nat) (ok : Bool) : Prop :=
  ok = true ↔ usedBytes = 0

def SatisfiesID2Transition (fromCode toCode : Nat) (valid : Bool) : Prop :=
  -- Removed (4) is strictly terminal/absorbing.
  (fromCode = 4 → valid = false) ∧
  -- Removed (4) can ONLY be entered from Evacuating (3) (never bypassing evacuation).
  (toCode = 4 → (valid = true ↔ fromCode = 3)) ∧
  -- Self-transitions and out-of-range discriminants are rejected.
  ((fromCode = toCode ∨ 5 < fromCode ∨ 5 < toCode) → valid = false) ∧
  -- Full transition relation.
  (valid = true ↔
    (fromCode ≤ 5 ∧ toCode ≤ 5 ∧ fromCode ≠ toCode ∧ fromCode ≠ 4 ∧
     (toCode = 4 → fromCode = 3) ∧
     (fromCode = 3 → (toCode = 0 ∨ toCode = 4 ∨ toCode = 5)) ∧
     (fromCode = 5 → (toCode = 0 ∨ toCode = 3))))

def SatisfiesID5CanRemove (stateCode chunkCount : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (stateCode = 4 ∧ chunkCount = 0)

/-- Constructive non-vacuity witness for EC-4+2 (`6` fragments), 3-tier bands, and `I-D2`/`I-D5`. -/
def SatisfiesIL5ChunkDurable (acks minAcks minFragments : Nat) (met : Bool) : Prop :=
  met = true ↔ (minAcks ≤ acks ∧ minFragments ≤ acks)

/-- Non-vacuity: 2 acks meet `min_acks = 2`; 1 does not; 4 miss an EC minimum of 5. -/
theorem chunk_durable_nonvacuous :
    SatisfiesIL5ChunkDurable 2 2 0 true ∧ SatisfiesIL5ChunkDurable 1 2 0 false ∧
    SatisfiesIL5ChunkDurable 4 2 5 false := by
  dsimp only [SatisfiesIL5ChunkDurable]
  exact ⟨by decide, by decide, by decide⟩

theorem crush_placement_kernel_nonvacuous :
    SatisfiesID4CanPlace 6 6 true ∧
    SatisfiesID4CanPlace 6 5 false ∧
    SatisfiesID4LiftDistinct 2 2 3 ∧
    SatisfiesIC3WriteBand 16384 16384 4194304 0 ∧
    SatisfiesIC3WriteBand 65536 16384 4194304 1 ∧
    SatisfiesIC3WriteBand 16777216 16384 4194304 2 ∧
    SatisfiesIC6DurabilityChange 0 true ∧
    SatisfiesID2Transition 3 4 true ∧
    SatisfiesID2Transition 0 4 false ∧
    SatisfiesID5CanRemove 4 0 true ∧
    SatisfiesID5CanRemove 3 0 false := by
  dsimp only [SatisfiesID4CanPlace, SatisfiesID4LiftDistinct, SatisfiesIC3WriteBand,
    SatisfiesIC6DurabilityChange, SatisfiesID2Transition, SatisfiesID5CanRemove, u64Max]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h.2 (by decide)⟩
  · refine ⟨fun online _ _ hNext => ⟨hNext, by decide⟩,
            fun h => absurd h (by decide),
            fun _ _ => ⟨rfl, by decide⟩⟩
  · exact ⟨⟨fun _ => by decide, fun _ => rfl⟩,
           ⟨fun h => (by cases h), fun h => absurd h.1 (by decide)⟩,
           ⟨fun h => (by cases h), fun h => absurd h.1 (by decide)⟩⟩
  · exact ⟨⟨fun h => (by cases h), fun h => absurd h (by decide)⟩,
           ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩,
           ⟨fun h => (by cases h), fun h => absurd h.2 (by decide)⟩⟩
  · exact ⟨⟨fun h => (by cases h), fun h => absurd h (by decide)⟩,
           ⟨fun h => (by cases h), fun h => absurd h.2 (by decide)⟩,
           ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩⟩
  · exact ⟨fun _ => rfl, fun _ => rfl⟩
  · refine ⟨fun h => (by cases h),
            fun _ => ⟨fun _ => rfl, fun _ => rfl⟩,
            fun h => by cases h with | inl h => cases h | inr h => cases h with | inl h => exact absurd h (by decide) | inr h => exact absurd h (by decide),
            ⟨fun _ => ⟨by decide, by decide, by decide, by decide, fun _ => rfl, fun _ => Or.inr (Or.inl rfl), fun h => (by cases h)⟩,
             fun _ => rfl⟩⟩
  · refine ⟨fun h => (by cases h),
            fun _ => ⟨fun h => (by cases h), fun h => (by cases h)⟩,
            fun _ => rfl,
            ⟨fun h => (by cases h), fun h => absurd (h.2.2.2.2.1 rfl) (by decide)⟩⟩
  · exact ⟨fun _ => ⟨rfl, rfl⟩, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h.1 (by decide)⟩

noncomputable def CanPlaceContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanPlace ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrags, .scalar sOnline] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesID4CanPlace sFrags.bits.toNat sOnline.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def LiftSlotContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idLiftSlot ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sRem, .scalar sNext] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sLift : ScalarVal,
          sLift.width = .i64 ∧ sLift.signed = false ∧ sLift.wf = true ∧
          SatisfiesID4LiftDistinct sRem.bits.toNat sNext.bits.toNat sLift.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sLift, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sLift, ⟨[]⟩⟩)
      | _ => False

noncomputable def WriteBandContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWriteBand ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSize, .scalar sInl, .scalar sRep] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sBand : ScalarVal,
          sBand.width = .i8 ∧ sBand.signed = false ∧ sBand.wf = true ∧
          SatisfiesIC3WriteBand sSize.bits.toNat sInl.bits.toNat sRep.bits.toNat sBand.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sBand, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sBand, ⟨[]⟩⟩)
      | _ => False

noncomputable def EffectiveInlineContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEffInline ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCfg, .scalar sFloor, .scalar sCeil] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sEff : ScalarVal,
          sEff.width = .i64 ∧ sEff.signed = false ∧ sEff.wf = true ∧
          SatisfiesEffectiveInlineClamp
            sCfg.bits.toNat sFloor.bits.toNat sCeil.bits.toNat sEff.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sEff, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sEff, ⟨[]⟩⟩)
      | _ => False

noncomputable def ChangeDurabilityContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idChangeDur ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sUsed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIC6DurabilityChange sUsed.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def DeviceTransitionContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDevTrans ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ valid : Bool,
          SatisfiesID2Transition sFrom.bits.toNat sTo.bits.toNat valid ∧
          Behavior ep q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanRemoveDeviceContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanRemove ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sState, .scalar sChunks] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesID5CanRemove sState.bits.toNat sChunks.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def ChunkDurableContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idChunkDurable ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sA, .scalar sM, .scalar sF] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ met : Bool,
          SatisfiesIL5ChunkDurable sA.bits.toNat sM.bits.toNat sF.bits.toNat met ∧
          Behavior ep q (.returned ⟨.bool met, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool met, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  CanPlaceContract p ∧
  LiftSlotContract p ∧
  WriteBandContract p ∧
  EffectiveInlineContract p ∧
  ChangeDurabilityContract p ∧
  DeviceTransitionContract p ∧
  CanRemoveDeviceContract p ∧
  ChunkDurableContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
