/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-gateway/src/pnfs_security_kernel.rs` (8/8 bodies, `I-PN1`,
  `I-PN4`, `I-PN6`, `I-PN7`, `I-PN8`, `ADR-038`, `ADR-039`):
  1. `evaluate_nfs_security_outcome` (`I-PN7`): dual-flag single-tenant plaintext downgrade gate.
  2. `effective_nfs_layout_ttl_secs` (`I-PN4`, `I-PN7`): mandatory 60s TTL clamp in plaintext mode.
  3. `is_allowed_ds_opcode` (`I-PN7`): strict 10-opcode DS allowlist (ADR-038 rev 4: no WRITE, no COMMIT).
  4. `pnfs_fh_valid_on_ds` (`I-PN1`, `ADR-039`): unrevoked + MAC-verified + `expiry > now` + `stripe_index = 0`.
  5. `node_eligible_for_new_layout` (`I-PN6`): active namespace membership & non-draining node state.
  6. `layout_segment_covers_request` (`I-PN8`): full `(offset, length)` segment coverage predicate.
  7. `layout_cache_hit_valid` (`I-PN4`, `I-PN8`): TTL freshness AND full segment coverage.
  8. `pnfs_fh_valid_on_ds_legacy_stripe` (`I-PN1`, `ADR-039`): unrevoked + MAC-verified +
     `expiry > now`, for a legacy per-stripe handle (no `stripe_index` conjunct).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def u64Max : Nat := 18446744073709551615

def idNfsOutcome : String := "rust-path-v1::evaluate_nfs_security_outcome"
def idEffTtl : String := "rust-path-v1::effective_nfs_layout_ttl_secs"
def idDsOpcode : String := "rust-path-v1::is_allowed_ds_opcode"
def idFhValid : String := "rust-path-v1::pnfs_fh_valid_on_ds"
def idNodeElig : String := "rust-path-v1::node_eligible_for_new_layout"
def idSegCovers : String := "rust-path-v1::layout_segment_covers_request"
def idCacheHit : String := "rust-path-v1::layout_cache_hit_valid"
def idFhValidLegacy : String := "rust-path-v1::pnfs_fh_valid_on_ds_legacy_stripe"

def SatisfiesIPN7Outcome
    (cfgFlag envFlag tlsPresent : Bool) (tenants out : Nat) : Prop :=
  out ≤ 4 ∧
  (out = 1 ↔ (cfgFlag = true ∧ envFlag = true ∧ tenants ≤ 1)) ∧
  (cfgFlag = true ∧ envFlag = true ∧ 1 < tenants → out = 3) ∧
  ((cfgFlag ≠ envFlag) → out = 2) ∧
  (cfgFlag = false ∧ envFlag = false ∧ tlsPresent = true → out = 0) ∧
  (cfgFlag = false ∧ envFlag = false ∧ tlsPresent = false → out = 4)

def SatisfiesIPN7Ttl (isPlain : Bool) (cfgTtl effTtl : Nat) : Prop :=
  (isPlain = true → effTtl = 60) ∧
  (isPlain = false → effTtl = cfgTtl)

def SatisfiesIPN7DsOpcode (op : Nat) (ok : Bool) : Prop :=
  ok = true ↔
    (op = 9 ∨ op = 22 ∨ op = 25 ∨ op = 41 ∨ op = 42 ∨ op = 43 ∨ op = 44 ∨
     op = 53 ∨ op = 57 ∨ op = 58)

def SatisfiesIPN1FhValid
    (revoked macOk : Bool) (expiry now stripe : Nat) (ok : Bool) : Prop :=
  (revoked = true → ok = false) ∧
  (ok = true ↔ (revoked = false ∧ macOk = true ∧ now < expiry ∧ stripe = 0))

def SatisfiesIPN1FhValidLegacy
    (revoked macOk : Bool) (expiry now : Nat) (ok : Bool) : Prop :=
  (revoked = true → ok = false) ∧
  (ok = true ↔ (revoked = false ∧ macOk = true ∧ now < expiry))

def SatisfiesIPN6NodeEligible (inActive : Bool) (stateC : Nat) (ok : Bool) : Prop :=
  (2 ≤ stateC → ok = false) ∧
  (ok = true ↔ (inActive = true ∧ (stateC = 0 ∨ stateC = 1)))

def satAdd64 (a b : Nat) : Nat :=
  Nat.min (a + b) u64Max

def SatisfiesIPN8SegCovers
    (firstOff lastOff lastLen reqOff reqLen : Nat) (ok : Bool) : Prop :=
  let effLen := Nat.max reqLen 1
  ok = true ↔
    (firstOff ≤ reqOff ∧ satAdd64 reqOff effLen ≤ satAdd64 lastOff lastLen)

def SatisfiesIPN8CacheHit
    (now issued ttl : Nat) (covers ok : Bool) : Prop :=
  (covers = false → ok = false) ∧
  (ok = true ↔ (now < satAdd64 issued ttl ∧ covers = true))

/-- Non-vacuity witnesses across all 8 pNFS security & layout-cache predicates. -/
theorem pnfs_security_kernel_nonvacuous :
    SatisfiesIPN7Outcome false false true 4 0 ∧
    SatisfiesIPN7Outcome true true false 1 1 ∧
    SatisfiesIPN7Outcome true false true 1 2 ∧
    SatisfiesIPN7Outcome true true true 2 3 ∧
    SatisfiesIPN7Outcome false false false 1 4 ∧
    SatisfiesIPN7Ttl true 300 60 ∧
    SatisfiesIPN7Ttl false 300 300 ∧
    SatisfiesIPN7DsOpcode 25 true ∧
    SatisfiesIPN7DsOpcode 38 false ∧
    SatisfiesIPN7DsOpcode 18 false ∧
    SatisfiesIPN1FhValid false true 2000 1000 0 true ∧
    SatisfiesIPN1FhValid true true 2000 1000 0 false ∧
    SatisfiesIPN6NodeEligible true 0 true ∧
    SatisfiesIPN6NodeEligible true 2 false ∧
    SatisfiesIPN8SegCovers 0 0 4096 1024 1024 true ∧
    SatisfiesIPN8SegCovers 0 0 2048 1024 2048 false ∧
    SatisfiesIPN8CacheHit 2500 2000 300000 true true ∧
    SatisfiesIPN8CacheHit 2500 2000 300000 false false ∧
    SatisfiesIPN1FhValidLegacy false true 2000 1000 true ∧
    SatisfiesIPN1FhValidLegacy false true 1000 1000 false ∧
    SatisfiesIPN1FhValidLegacy true true 2000 1000 false := by
  dsimp only [SatisfiesIPN7Outcome, SatisfiesIPN7Ttl, SatisfiesIPN7DsOpcode,
    SatisfiesIPN1FhValid, SatisfiesIPN6NodeEligible, SatisfiesIPN8SegCovers,
    SatisfiesIPN8CacheHit, SatisfiesIPN1FhValidLegacy, satAdd64, u64Max, Nat.min, Nat.max]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide⟩

noncomputable def NfsOutcomeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNfsOutcome ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool cfg, .bool envF, .bool tls, .scalar sTen] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIPN7Outcome cfg envF tls sTen.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def EffTtlContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEffTtl ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool isP, .scalar sTtl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIPN7Ttl isP sTtl.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def DsOpcodeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDsOpcode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sOp] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN7DsOpcode sOp.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def FhValidContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFhValid ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool rev, .bool mac, .scalar sExp, .scalar sNow, .scalar sStr] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN1FhValid rev mac sExp.bits.toNat sNow.bits.toNat sStr.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def NodeEligibleContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNodeElig ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool inAct, .scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN6NodeEligible inAct sSt.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SegCoversContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSegCovers ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar fO, .scalar lO, .scalar lL, .scalar rO, .scalar rL] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN8SegCovers
            fO.bits.toNat lO.bits.toNat lL.bits.toNat rO.bits.toNat rL.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CacheHitContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCacheHit ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sNow, .scalar sIss, .scalar sTtl, .bool cov] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN8CacheHit sNow.bits.toNat sIss.bits.toNat sTtl.bits.toNat cov ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def FhValidLegacyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idFhValidLegacy ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool rev, .bool mac, .scalar sExp, .scalar sNow] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIPN1FhValidLegacy rev mac sExp.bits.toNat sNow.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  NfsOutcomeContract p ∧
  EffTtlContract p ∧
  DsOpcodeContract p ∧
  FhValidContract p ∧
  NodeEligibleContract p ∧
  SegCoversContract p ∧
  CacheHitContract p ∧
  FhValidLegacyContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
