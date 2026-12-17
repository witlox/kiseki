/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-crypto/src/key_epoch_dedup_kernel.rs` (9/9 bodies, `I-K5`, `I-K6`,
  `I-K10`, `I-K16`, `I-K20`, `I-X2`, `I-C2b`, `ADR-011`, `ADR-028`):
  1. `epoch_admissible_in_window` (`I-K5`, `I-K6`): dual-epoch rotation window
     `[min_retained, current]` with `0 < epoch` and crypto-shred fence `shredded_before ≤ epoch`.
  2. `next_rotated_epoch` (`I-K6`): strictly monotonic `epoch + 1` up to `u64::MAX`.
  3. `rewrap_ready_for_atomic_switch` (`I-K6`, `I-K20`): atomic cutover iff
     `¬cancelled ∧ failed = 0 ∧ total ≤ completed`.
  4. `rewrap_progress_is_done` (`I-K6`): exact unbounded `cancelled ∨ total ≤ completed + failed`.
  5. `can_shred_with_compliance` (`I-K5`, ADR-010 §3–4): shred admitted iff no tag implies
     retention, or a hold is active, or the audited override is given.
  6. `dedup_mode_admissible` (`I-K10`, `I-X2`): `TenantIsolated (1)` strictly requires tenant HMAC key.
  7. `circuit_breaker_allows_request` (`I-K16`, `ADR-028`): exact unbounded probe interval
     `last_failure + probe_interval ≤ now` in `Open (1)`, single-probe lock in `HalfOpen (2)`.
  8. `chunk_id_keyed` (`I-K10`): the chunk ID is keyed exactly for `TenantIsolated (1)`.
  9. `master_epoch_kept` (`I-K6`): a node keeps an epoch iff it is current or retained.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def u64Max : Nat := 18446744073709551615

def idEpochWindow : String := "rust-path-v1::epoch_admissible_in_window"
def idNextEpoch : String := "rust-path-v1::next_rotated_epoch"
def idRewrapSwitch : String := "rust-path-v1::rewrap_ready_for_atomic_switch"
def idRewrapDone : String := "rust-path-v1::rewrap_progress_is_done"
def idCanShred : String := "rust-path-v1::can_shred_with_compliance"
def idDedupMode : String := "rust-path-v1::dedup_mode_admissible"
def idCircuitAllow : String := "rust-path-v1::circuit_breaker_allows_request"
def idChunkIdKeyed : String := "rust-path-v1::chunk_id_keyed"
def idEpochKept : String := "rust-path-v1::master_epoch_kept"

def SatisfiesIK6EpochWindow (ep curr minRet shredBefore : Nat) (ok : Bool) : Prop :=
  (ep < shredBefore → ok = false) ∧
  (ok = true ↔ (0 < ep ∧ ep ≤ curr ∧ minRet ≤ ep ∧ shredBefore ≤ ep))

def SatisfiesIK6NextEpoch (curr next : Nat) : Prop :=
  (curr < u64Max → next = curr + 1 ∧ curr < next) ∧
  (curr = u64Max → next = u64Max)

def SatisfiesIK20AtomicSwitch (completed failed total : Nat) (cancelled ok : Bool) : Prop :=
  ok = true ↔ (cancelled = false ∧ failed = 0 ∧ total ≤ completed)

def SatisfiesIK6RewrapDone (completed failed total : Nat) (cancelled done : Bool) : Prop :=
  done = true ↔ (cancelled = true ∨ total ≤ completed + failed)

def SatisfiesIK5ShredCompliance (retention holdActive override ok : Bool) : Prop :=
  ok = true ↔ (retention = false ∨ holdActive = true ∨ override = true)

def SatisfiesIK10DedupMode (policyCode : Nat) (hasKey ok : Bool) : Prop :=
  (policyCode = 1 → hasKey = false → ok = false) ∧
  (ok = true ↔ (policyCode = 0 ∨ (policyCode = 1 ∧ hasKey = true)))

def SatisfiesIK10ChunkIdKeyed (policyCode : Nat) (keyed : Bool) : Prop :=
  keyed = true ↔ policyCode = 1

def SatisfiesIK6EpochKept (epoch current : Nat) (retained kept : Bool) : Prop :=
  kept = true ↔ (epoch = current ∨ retained = true)

def SatisfiesIK16CircuitAllow (state now lastFail probe : Nat) (ok : Bool) : Prop :=
  (state = 0 → ok = true) ∧
  (state = 2 → ok = false) ∧
  (ok = true ↔ (state = 0 ∨ (state = 1 ∧ lastFail + probe ≤ now)))

theorem key_epoch_dedup_nonvacuous :
    SatisfiesIK6EpochWindow 2 3 2 2 true ∧
    SatisfiesIK6EpochWindow 1 3 1 2 false ∧
    SatisfiesIK6NextEpoch 5 6 ∧
    SatisfiesIK20AtomicSwitch 100 0 100 false true ∧
    SatisfiesIK20AtomicSwitch 100 1 100 false false ∧
    SatisfiesIK6RewrapDone 60 40 100 false true ∧
    SatisfiesIK5ShredCompliance true false false false ∧
    SatisfiesIK5ShredCompliance true true false true ∧
    SatisfiesIK10DedupMode 1 false false ∧
    SatisfiesIK10DedupMode 1 true true ∧
    SatisfiesIK16CircuitAllow 1 150 100 30 true ∧
    SatisfiesIK16CircuitAllow 2 150 100 30 false ∧
    SatisfiesIK10ChunkIdKeyed 1 true ∧
    SatisfiesIK10ChunkIdKeyed 0 false ∧
    SatisfiesIK6EpochKept 2 3 true true ∧
    SatisfiesIK6EpochKept 2 3 false false := by
  dsimp only [SatisfiesIK6EpochWindow, SatisfiesIK6NextEpoch, SatisfiesIK20AtomicSwitch,
    SatisfiesIK6RewrapDone, SatisfiesIK5ShredCompliance, SatisfiesIK10DedupMode,
    SatisfiesIK16CircuitAllow, SatisfiesIK10ChunkIdKeyed, SatisfiesIK6EpochKept, u64Max]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide⟩

noncomputable def EpochWindowContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEpochWindow ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sEp, .scalar sCurr, .scalar sMin, .scalar sShred] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK6EpochWindow
            sEp.bits.toNat sCurr.bits.toNat sMin.bits.toNat sShred.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextEpochContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextEpoch ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIK6NextEpoch sCurr.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def RewrapSwitchContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRewrapSwitch ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sComp, .scalar sFail, .scalar sTot, .bool canc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK20AtomicSwitch
            sComp.bits.toNat sFail.bits.toNat sTot.bits.toNat canc ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def RewrapDoneContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRewrapDone ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sComp, .scalar sFail, .scalar sTot, .bool canc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ done : Bool,
          SatisfiesIK6RewrapDone
            sComp.bits.toNat sFail.bits.toNat sTot.bits.toNat canc done ∧
          Behavior ep q (.returned ⟨.bool done, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool done, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanShredContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanShred ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool retention, .bool holdActive, .bool override] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK5ShredCompliance retention holdActive override ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def DedupModeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDedupMode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPol, .bool hasKey] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK10DedupMode sPol.bits.toNat hasKey ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CircuitAllowContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCircuitAllow ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt, .scalar sNow, .scalar sLast, .scalar sProbe] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK16CircuitAllow
            sSt.bits.toNat sNow.bits.toNat sLast.bits.toNat sProbe.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def ChunkIdKeyedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idChunkIdKeyed ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPol] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ keyed : Bool,
          SatisfiesIK10ChunkIdKeyed sPol.bits.toNat keyed ∧
          Behavior ep q (.returned ⟨.bool keyed, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool keyed, ⟨[]⟩⟩)
      | _ => False

noncomputable def EpochKeptContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEpochKept ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sE, .scalar sC, .bool retained] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ kept : Bool,
          SatisfiesIK6EpochKept sE.bits.toNat sC.bits.toNat retained kept ∧
          Behavior ep q (.returned ⟨.bool kept, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool kept, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  EpochWindowContract p ∧
  NextEpochContract p ∧
  RewrapSwitchContract p ∧
  RewrapDoneContract p ∧
  CanShredContract p ∧
  DedupModeContract p ∧
  CircuitAllowContract p ∧
  ChunkIdKeyedContract p ∧
  EpochKeptContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
