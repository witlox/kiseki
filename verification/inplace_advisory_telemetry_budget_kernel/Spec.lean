/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-advisory/src/telemetry_budget_kernel.rs` (5/5 bodies,
  `I-WA7`, `I-WA8`, `I-WA15`, `I-WA16`, `I-WA17`):
  1. `select_telemetry_size_bucket` (`I-WA15`): fixed power-of-two padded wire sizes `{128, 256, 512, 1024}`.
  2. `batched_audit_should_emit` (`I-WA8`): per-window sampling completeness whenever any event occurs.
  3. `hint_payload_admissible` (`I-WA16`): prefetch tuple hard rejection (`≤ 16384`, no silent truncation) & 4 KiB cap.
  4. `hint_token_admitted` (`I-WA7`): per-second workload hint token-bucket admission.
  5. `workflow_declare_admitted` (`I-WA17`): independent per-second declare rate & concurrent workflow caps.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idSizeBucket : String := "rust-path-v1::select_telemetry_size_bucket"
def idAuditEmit : String := "rust-path-v1::batched_audit_should_emit"
def idHintPayload : String := "rust-path-v1::hint_payload_admissible"
def idHintToken : String := "rust-path-v1::hint_token_admitted"
def idDeclareAdm : String := "rust-path-v1::workflow_declare_admitted"

def SatisfiesIWA15SizeBucket (est bucket : Nat) : Prop :=
  (bucket = 128 ∨ bucket = 256 ∨ bucket = 512 ∨ bucket = 1024) ∧
  (est ≤ 1024 → est ≤ bucket) ∧
  (est ≤ 128 → bucket = 128) ∧
  (128 < est ∧ est ≤ 256 → bucket = 256) ∧
  (256 < est ∧ est ≤ 512 → bucket = 512) ∧
  (512 < est → bucket = 1024)

def SatisfiesIWA8BatchEmit (accepted throttled : Nat) (emit : Bool) : Prop :=
  emit = true ↔ (0 < accepted ∨ 0 < throttled)

def SatisfiesIWA16Payload
    (isPrefetch : Bool) (tuples maxPolicy bytes : Nat) (ok : Bool) : Prop :=
  (isPrefetch = true → (ok = true ↔ (maxPolicy ≤ 16384 ∧ tuples ≤ maxPolicy))) ∧
  (isPrefetch = false → (ok = true ↔ bytes ≤ 4096))

def SatisfiesIWA7HintToken (used cap : Nat) (ok : Bool) : Prop :=
  ok = true ↔ used < cap

def SatisfiesIWA17Declare (declares maxDeclares active maxActive : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (declares < maxDeclares ∧ active < maxActive)

/-- Covert-channel size bound (`I-WA15`): only 4 distinct wire sizes exist globally. -/
theorem size_bucket_finite_domain {est b : Nat} (h : SatisfiesIWA15SizeBucket est b) :
    b = 128 ∨ b = 256 ∨ b = 512 ∨ b = 1024 := h.1

/-- Non-vacuity witnesses across all 8 telemetry & budget invariants. -/
theorem telemetry_budget_kernel_nonvacuous :
    SatisfiesIWA15SizeBucket 96 128 ∧
    SatisfiesIWA15SizeBucket 300 512 ∧
    SatisfiesIWA8BatchEmit 0 1 true ∧
    SatisfiesIWA8BatchEmit 0 0 false ∧
    SatisfiesIWA16Payload true 4096 4096 99999 true ∧
    SatisfiesIWA16Payload true 4097 4096 0 false ∧
    SatisfiesIWA16Payload false 0 0 4096 true ∧
    SatisfiesIWA7HintToken 2 3 true ∧
    SatisfiesIWA17Declare 9 10 1 2 true ∧
    SatisfiesIWA17Declare 10 10 1 2 false := by
  dsimp only [SatisfiesIWA15SizeBucket,
    SatisfiesIWA8BatchEmit, SatisfiesIWA16Payload,
    SatisfiesIWA7HintToken, SatisfiesIWA17Declare, Nat.max]
  refine ⟨by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide⟩

noncomputable def SizeBucketContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSizeBucket ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sEst] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIWA15SizeBucket sEst.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def BatchEmitContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAuditEmit ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sAcc, .scalar sThr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ emit : Bool,
          SatisfiesIWA8BatchEmit sAcc.bits.toNat sThr.bits.toNat emit ∧
          Behavior ep q (.returned ⟨.bool emit, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool emit, ⟨[]⟩⟩)
      | _ => False

noncomputable def HintPayloadContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHintPayload ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool isP, .scalar sTup, .scalar sMaxT, .scalar sBytes] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA16Payload isP sTup.bits.toNat sMaxT.bits.toNat sBytes.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def HintTokenContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHintToken ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sUsed, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA7HintToken sUsed.bits.toNat sCap.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def DeclareAdmContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDeclareAdm ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sD, .scalar sMaxD, .scalar sA, .scalar sMaxA] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIWA17Declare
            sD.bits.toNat sMaxD.bits.toNat sA.bits.toNat sMaxA.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  SizeBucketContract p ∧
  BatchEmitContract p ∧
  HintPayloadContract p ∧
  HintTokenContract p ∧
  DeclareAdmContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
