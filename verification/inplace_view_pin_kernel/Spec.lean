/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-common/src/view_pin_kernel.rs` (8/8 bodies, `I-V1..I-V4`, `I-CS2`,
  `I-K9`, `I-L4`, `ADR-040`):
  1. `clamp_pin_ttl_ms` (`I-V4`): bounded MVCC read-pin lifetime `min(req, max_ttl)`.
  2. `is_pin_expired` (`I-V4`): exact unbounded `acquired_at + ttl < now`.
  3. `pin_protects_sequence` (`I-V4`, `I-L4`): pin expiration immediately revokes
     snapshot protection (`¬expired ∧ candidate ≤ pin_pos`).
  4. `is_within_staleness_bound` (`I-V3`, `I-CS2`, `I-K9`): `now ≤ last_advanced + max_staleness`.
  5. `next_view_watermark` (`I-V2`): monotonic consistent-prefix watermark `max(curr, pos)`.
  6. `next_view_state_on_advance` (`I-V1`, `I-V2`): `Discarded (2)` absorbing,
     `Building (0) -> Active (1)` iff `0 < new_watermark`.
  7. `posix_read_floor_met` (`I-V3`): `required ≤ applied`.
  8. `pin_keeps_dropped` (`I-V4`): what lost its last reference after the pin was made is
     kept until the pin has expired (`¬expired ∧ pinned_at < dropped_at`).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idClampTtl : String := "rust-path-v1::clamp_pin_ttl_ms"
def idPinExpired : String := "rust-path-v1::is_pin_expired"
def idPinProtects : String := "rust-path-v1::pin_protects_sequence"
def idStalenessOk : String := "rust-path-v1::is_within_staleness_bound"
def idNextWatermark : String := "rust-path-v1::next_view_watermark"
def idNextViewState : String := "rust-path-v1::next_view_state_on_advance"
def idPosixReadFloor : String := "rust-path-v1::posix_read_floor_met"
def idPinKeeps : String := "rust-path-v1::pin_keeps_dropped"

def SatisfiesIV4ClampTtl (req maxTtl out : Nat) : Prop :=
  out ≤ maxTtl ∧
  (req ≤ maxTtl → out = req) ∧
  (maxTtl < req → out = maxTtl)

def SatisfiesIV4Expired (acquired ttl now : Nat) (exp : Bool) : Prop :=
  exp = true ↔ acquired + ttl < now

def SatisfiesIV4Protects (pinPos : Nat) (expired : Bool) (cand : Nat) (prot : Bool) : Prop :=
  (expired = true → prot = false) ∧
  (prot = true ↔ (expired = false ∧ cand ≤ pinPos))

def SatisfiesIV3Staleness (lastAdv now maxStale : Nat) (ok : Bool) : Prop :=
  ok = true ↔ now ≤ lastAdv + maxStale

def SatisfiesIV2Watermark (curr pos next : Nat) : Prop :=
  curr ≤ next ∧ pos ≤ next ∧ (next = curr ∨ next = pos)

def SatisfiesIV1State (state wm nextState : Nat) : Prop :=
  (state = 2 → nextState = 2) ∧
  (state = 1 → nextState = 1) ∧
  (state = 0 → ((wm = 0 → nextState = 0) ∧ (0 < wm → nextState = 1))) ∧
  (2 < state → nextState = 2)

/-- I-V3: a POSIX read is served iff the store has applied up to the
leader's barrier position. -/
def SatisfiesIV3ReadFloor (applied required : Nat) (ok : Bool) : Prop :=
  ok = true ↔ required ≤ applied

/-- I-V4: a pin keeps what lost its last reference after it was made, both by
the index of the shard's Raft log, until it has expired. -/
def SatisfiesIV4KeepsDropped (pinnedAt : Nat) (expired : Bool) (droppedAt : Nat) (keeps : Bool) : Prop :=
  keeps = true ↔ (expired = false ∧ pinnedAt < droppedAt)

theorem pin_keeps_nonvacuous :
    SatisfiesIV4KeepsDropped 10 false 11 true ∧ SatisfiesIV4KeepsDropped 10 false 10 false ∧
    SatisfiesIV4KeepsDropped 10 true 11 false := by
  dsimp only [SatisfiesIV4KeepsDropped]
  exact ⟨by decide, by decide, by decide⟩

theorem posix_read_floor_nonvacuous :
    SatisfiesIV3ReadFloor 10 10 true ∧ SatisfiesIV3ReadFloor 9 10 false := by
  dsimp only [SatisfiesIV3ReadFloor]
  exact ⟨by decide, by decide⟩

theorem view_pin_kernel_nonvacuous :
    SatisfiesIV4ClampTtl 600 300 300 ∧
    SatisfiesIV4ClampTtl 100 300 100 ∧
    SatisfiesIV4Expired 100 50 150 false ∧
    SatisfiesIV4Expired 100 50 151 true ∧
    SatisfiesIV4Protects 100 true 50 false ∧
    SatisfiesIV4Protects 100 false 50 true ∧
    SatisfiesIV3Staleness 100 120 20 true ∧
    SatisfiesIV3Staleness 100 121 20 false ∧
    SatisfiesIV2Watermark 40 55 55 ∧
    SatisfiesIV1State 0 1 1 ∧
    SatisfiesIV1State 2 50 2 := by
  dsimp only [SatisfiesIV4ClampTtl, SatisfiesIV4Expired, SatisfiesIV4Protects,
    SatisfiesIV3Staleness, SatisfiesIV2Watermark, SatisfiesIV1State]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def ClampTtlContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idClampTtl ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sReq, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIV4ClampTtl sReq.bits.toNat sMax.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def PinExpiredContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPinExpired ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sAcq, .scalar sTtl, .scalar sNow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exp : Bool,
          SatisfiesIV4Expired sAcq.bits.toNat sTtl.bits.toNat sNow.bits.toNat exp ∧
          Behavior ep q (.returned ⟨.bool exp, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exp, ⟨[]⟩⟩)
      | _ => False

noncomputable def PinProtectsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPinProtects ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPos, .bool exp, .scalar sCand] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ prot : Bool,
          SatisfiesIV4Protects sPos.bits.toNat exp sCand.bits.toNat prot ∧
          Behavior ep q (.returned ⟨.bool prot, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool prot, ⟨[]⟩⟩)
      | _ => False

noncomputable def StalenessOkContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idStalenessOk ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sLast, .scalar sNow, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIV3Staleness sLast.bits.toNat sNow.bits.toNat sMax.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextWatermarkContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextWatermark ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurr, .scalar sPos] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIV2Watermark sCurr.bits.toNat sPos.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextViewStateContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextViewState ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sState, .scalar sWm] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i8 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIV1State sState.bits.toNat sWm.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def PosixReadFloorContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPosixReadFloor ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sApplied, .scalar sRequired] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIV3ReadFloor sApplied.bits.toNat sRequired.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PinKeepsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPinKeeps ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPin, .bool exp, .scalar sDrop] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ keeps : Bool,
          SatisfiesIV4KeepsDropped sPin.bits.toNat exp sDrop.bits.toNat keeps ∧
          Behavior ep q (.returned ⟨.bool keeps, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool keeps, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  ClampTtlContract p ∧
  PinExpiredContract p ∧
  PinProtectsContract p ∧
  StalenessOkContract p ∧
  NextWatermarkContract p ∧
  NextViewStateContract p ∧
  PosixReadFloorContract p ∧
  PinKeepsContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
