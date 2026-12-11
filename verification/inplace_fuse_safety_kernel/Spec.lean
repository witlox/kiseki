/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-fuse/src/fuse_safety_kernel.rs` (9/9 `fn` bodies, 20/20 crate items,
  `I-FUSE-1`, `I-FUSE-2`, `I-FUSE-3`, `I-FUSE-3.1`, `I-FUSE-4`, `I-FUSE-7`, `I-FUSE-8`,
  `ADR-043`):
  1. `reply_can_finalize` (`I-FUSE-1`): consume-once reply token guard.
  2. `reply_drop_action` (`I-FUSE-1`, `I-FUSE-2`): `Consumed -> NoOp`, `Pending -> EIO + counter`.
  3. `classify_bridge_outcome` (`I-FUSE-3.1`, `I-FUSE-4`): cancel -> `EINTR` (`3`), timeout -> `EIO` (`2`).
  4. `bridge_outcome_releases_slot` (`I-FUSE-4`, `I-FUSE-7`): zero in-flight slot leak across all outcomes.
  5. `zero_on_cancel_should_zeroize` (`I-FUSE-4`): `ZeroOnCancel` wipes plaintext iff not disarmed.
  6. `bridge_slot_claim_admitted` (`I-FUSE-7`): `max_pending_ops` cap (`in_flight < cap`, else `EAGAIN`).
  7. `bridge_next_pending_on_release` (`I-FUSE-7`): idempotent, underflow-free slot release.
  8. `classify_session_exit` (`I-FUSE-8`): session thread exit (`Graceful`, `Errno`, `Panic`).
  9. `watchdog_crash_action` (`I-FUSE-8`): single-retry `auto_remount` then mandatory `AbortProcess`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idCanFinalize : String := "rust-path-v1::reply_can_finalize"
def idDropAction : String := "rust-path-v1::reply_drop_action"
def idBridgeOutcome : String := "rust-path-v1::classify_bridge_outcome"
def idOutcomeReleases : String := "rust-path-v1::bridge_outcome_releases_slot"
def idZeroOnCancel : String := "rust-path-v1::zero_on_cancel_should_zeroize"
def idSlotClaim : String := "rust-path-v1::bridge_slot_claim_admitted"
def idSlotRelease : String := "rust-path-v1::bridge_next_pending_on_release"
def idSessionExit : String := "rust-path-v1::classify_session_exit"
def idWatchdog : String := "rust-path-v1::watchdog_crash_action"

def SatisfiesIFuse1CanFinalize (isPending ok : Bool) : Prop :=
  ok = true ↔ isPending = true

def SatisfiesIFuse2DropAction (isPending : Bool) (act : Nat) : Prop :=
  act ≤ 1 ∧
  (isPending = false → act = 0) ∧
  (isPending = true → act = 1)

def SatisfiesIFuse4BridgeOutcome
    (cancelled timedOut handlerOk : Bool) (out : Nat) : Prop :=
  out ≤ 3 ∧
  (cancelled = true → out = 3) ∧
  (cancelled = false ∧ timedOut = true → out = 2) ∧
  (cancelled = false ∧ timedOut = false ∧ handlerOk = true → out = 0) ∧
  (cancelled = false ∧ timedOut = false ∧ handlerOk = false → out = 1)

def SatisfiesIFuse7OutcomeReleases (out : Nat) (rel : Bool) : Prop :=
  rel = true ↔ out ≤ 3

def SatisfiesIFuse4ZeroOnCancel (disarmed shouldZero : Bool) : Prop :=
  shouldZero = true ↔ disarmed = false

def SatisfiesIFuse7SlotClaim (inFlight cap : Nat) (ok : Bool) : Prop :=
  (cap ≤ inFlight → ok = false) ∧
  (ok = true ↔ inFlight < cap)

def SatisfiesIFuse7SlotRelease
    (inFlight : Nat) (wasPresent : Bool) (next : Nat) : Prop :=
  next ≤ inFlight ∧
  (wasPresent = true ∧ 0 < inFlight → next = inFlight - 1 ∧ next < inFlight) ∧
  (wasPresent = false ∨ inFlight = 0 → next = inFlight)

def SatisfiesIFuse8SessionExit (panicked rcZero : Bool) (cls : Nat) : Prop :=
  cls ≤ 2 ∧
  (panicked = true → cls = 2) ∧
  (panicked = false ∧ rcZero = true → cls = 0) ∧
  (panicked = false ∧ rcZero = false → cls = 1)

def SatisfiesIFuse8Watchdog
    (exitCls : Nat) (propMode autoRemount alreadyAttempted : Bool) (act : Nat) : Prop :=
  act ≤ 3 ∧
  (exitCls = 0 → act = 0) ∧
  (exitCls ≠ 0 ∧ propMode = true → act = 1) ∧
  (exitCls ≠ 0 ∧ propMode = false ∧ autoRemount = true ∧ alreadyAttempted = false → act = 2) ∧
  (exitCls ≠ 0 ∧ propMode = false ∧ (autoRemount = false ∨ alreadyAttempted = true) → act = 3)

/-- Universal slot-leak freedom (`I-FUSE-4` + `I-FUSE-7`): every classified
    bridge outcome — including mid-await task cancellation — releases its
    reserved `in_flight` slot. -/
theorem every_bridge_outcome_releases_slot
    {cancelled timedOut handlerOk : Bool} {out : Nat} {rel : Bool}
    (hOut : SatisfiesIFuse4BridgeOutcome cancelled timedOut handlerOk out)
    (hRel : SatisfiesIFuse7OutcomeReleases out rel) :
    rel = true :=
  hRel.mpr hOut.1

/-- Bounded single-remount law (`I-FUSE-8`): once one auto-remount has been
    attempted (`alreadyAttempted = true`), any subsequent session-thread crash
    in default mode unconditionally aborts the process (`act = 3`). -/
theorem second_crash_always_aborts
    {exitCls act : Nat} {autoRemount : Bool}
    (hCrash : exitCls ≠ 0)
    (hW : SatisfiesIFuse8Watchdog exitCls false autoRemount true act) :
    act = 3 :=
  hW.2.2.2.2 ⟨hCrash, rfl, Or.inr rfl⟩

/-- Non-vacuity witnesses across all 9 FUSE wrapper safety invariants. -/
theorem fuse_safety_kernel_nonvacuous :
    SatisfiesIFuse1CanFinalize true true ∧
    SatisfiesIFuse1CanFinalize false false ∧
    SatisfiesIFuse2DropAction false 0 ∧
    SatisfiesIFuse2DropAction true 1 ∧
    SatisfiesIFuse4BridgeOutcome true false false 3 ∧
    SatisfiesIFuse4BridgeOutcome false true false 2 ∧
    SatisfiesIFuse4BridgeOutcome false false true 0 ∧
    SatisfiesIFuse4BridgeOutcome false false false 1 ∧
    SatisfiesIFuse7OutcomeReleases 3 true ∧
    SatisfiesIFuse4ZeroOnCancel false true ∧
    SatisfiesIFuse4ZeroOnCancel true false ∧
    SatisfiesIFuse7SlotClaim 1023 1024 true ∧
    SatisfiesIFuse7SlotClaim 1024 1024 false ∧
    SatisfiesIFuse7SlotRelease 10 true 9 ∧
    SatisfiesIFuse7SlotRelease 0 true 0 ∧
    SatisfiesIFuse8SessionExit false true 0 ∧
    SatisfiesIFuse8SessionExit true false 2 ∧
    SatisfiesIFuse8Watchdog 1 false true false 2 ∧
    SatisfiesIFuse8Watchdog 1 false true true 3 := by
  dsimp only [SatisfiesIFuse1CanFinalize, SatisfiesIFuse2DropAction,
    SatisfiesIFuse4BridgeOutcome, SatisfiesIFuse7OutcomeReleases,
    SatisfiesIFuse4ZeroOnCancel, SatisfiesIFuse7SlotClaim,
    SatisfiesIFuse7SlotRelease, SatisfiesIFuse8SessionExit,
    SatisfiesIFuse8Watchdog]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide⟩

noncomputable def CanFinalizeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanFinalize ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool pend] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIFuse1CanFinalize pend ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def DropActionContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDropAction ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool pend] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIFuse2DropAction pend sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def BridgeOutcomeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idBridgeOutcome ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool canc, .bool tmo, .bool hOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIFuse4BridgeOutcome canc tmo hOk sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def OutcomeReleasesContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idOutcomeReleases ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOut] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ rel : Bool,
          SatisfiesIFuse7OutcomeReleases sOut.bits.toNat rel ∧
          Behavior ep q (.returned ⟨.bool rel, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool rel, ⟨[]⟩⟩)
      | _ => False

noncomputable def ZeroOnCancelContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idZeroOnCancel ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool dis] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ z : Bool,
          SatisfiesIFuse4ZeroOnCancel dis z ∧
          Behavior ep q (.returned ⟨.bool z, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool z, ⟨[]⟩⟩)
      | _ => False

noncomputable def SlotClaimContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSlotClaim ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCur, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIFuse7SlotClaim sCur.bits.toNat sCap.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SlotReleaseContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSlotRelease ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCur, .bool pres] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIFuse7SlotRelease sCur.bits.toNat pres sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def SessionExitContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSessionExit ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool pan, .bool rcZ] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIFuse8SessionExit pan rcZ sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def WatchdogContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWatchdog ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCls, .bool propM, .bool autoR, .bool alr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIFuse8Watchdog sCls.bits.toNat propM autoR alr sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  CanFinalizeContract p ∧
  DropActionContract p ∧
  BridgeOutcomeContract p ∧
  OutcomeReleasesContract p ∧
  ZeroOnCancelContract p ∧
  SlotClaimContract p ∧
  SlotReleaseContract p ∧
  SessionExitContract p ∧
  WatchdogContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
