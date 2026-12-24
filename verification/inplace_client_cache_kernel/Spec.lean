/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-client/src/client_cache_kernel.rs` (10/10 bodies, `I-CC1..I-CC13`):
  1. `can_serve_chunk_from_cache` (`I-CC1`, `I-CC7`, `I-CC13`): hash-verified, unshredded, CRC-clean hit gate.
  2. `metadata_entry_is_fresh` (`I-CC3`, `I-CC5`): sole freshness TTL bound (`elapsed ≤ ttl`).
  3. `disconnect_requires_cache_wipe` (`I-CC6`): fabric disconnect L1+L2 wipe trigger (`elapsed > max_disconnect`).
  4. `key_health_requires_cache_wipe` (`I-CC12`): KEK destroyed (`1`) wipe trigger.
  5. `shred_detection_latency_bound_ms` (`I-CC12`): the larger of `health_interval_ms` and `max_disconnect_secs * 1000`, capped at `u64::MAX`.
  6. `l2_entry_fits_capacity` (`I-CC13`): exact unbounded `current + data_len + 4 ≤ max_bytes`.
  7. `l1_needs_eviction`: exact unbounded `current + data_len > max_bytes`.
  8. `is_cache_mode_allowed` (`I-CC9`): mode allow-set membership.
  9. `resolve_effective_cache_mode` (`I-CC9`, `I-CC10`): session-start policy clamping with conservative fallback.
  10. `staging_within_bounds` (`I-CC11`): recursive staging bounds (`depth ≤ max_depth ≤ 10`, `files ≤ max_files ≤ 100000`).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idCanServe : String := "rust-path-v1::can_serve_chunk_from_cache"
def idMetaFresh : String := "rust-path-v1::metadata_entry_is_fresh"
def idDiscWipe : String := "rust-path-v1::disconnect_requires_cache_wipe"
def idKeyWipe : String := "rust-path-v1::key_health_requires_cache_wipe"
def idShredBound : String := "rust-path-v1::shred_detection_latency_bound_ms"
def idL2Fits : String := "rust-path-v1::l2_entry_fits_capacity"
def idL1Evict : String := "rust-path-v1::l1_needs_eviction"
def idModeAllowed : String := "rust-path-v1::is_cache_mode_allowed"
def idEffMode : String := "rust-path-v1::resolve_effective_cache_mode"
def idStaging : String := "rust-path-v1::staging_within_bounds"

def SatisfiesICC1CanServe
    (modeC : Nat) (verified shredded crcOk serve : Bool) : Prop :=
  (modeC = 2 → serve = false) ∧
  (shredded = true → serve = false) ∧
  (crcOk = false → serve = false) ∧
  (serve = true ↔
    ((modeC = 0 ∨ modeC = 1) ∧ verified = true ∧ shredded = false ∧ crcOk = true))

def SatisfiesICC3Fresh (elapsed ttl : Nat) (fresh : Bool) : Prop :=
  fresh = true ↔ elapsed ≤ ttl

def SatisfiesICC6DisconnectWipe (elapsed maxDisc : Nat) (wipe : Bool) : Prop :=
  wipe = true ↔ maxDisc < elapsed

def SatisfiesICC12KeyWipe (statusC : Nat) (wipe : Bool) : Prop :=
  wipe = true ↔ statusC = 1

def SatisfiesICC12ShredBound (healthMs maxDiscSecs boundMs : Nat) : Prop :=
  (maxDiscSecs * 1000 ≤ 18446744073709551615 →
    boundMs = if maxDiscSecs * 1000 ≤ healthMs then healthMs else maxDiscSecs * 1000) ∧
  (18446744073709551615 < maxDiscSecs * 1000 → boundMs = 18446744073709551615)

def SatisfiesICC13L2Fits (curr dataLen maxB : Nat) (fits : Bool) : Prop :=
  fits = true ↔ curr + dataLen + 4 ≤ maxB

def SatisfiesL1Evict (curr dataLen maxB : Nat) (evict : Bool) : Prop :=
  evict = true ↔ maxB < curr + dataLen

def SatisfiesICC9ModeAllowed
    (modeC : Nat) (allowP allowO allowB ok : Bool) : Prop :=
  ok = true ↔
    ((modeC = 0 ∧ allowP = true) ∨
     (modeC = 1 ∧ allowO = true) ∨
     (modeC = 2 ∧ allowB = true))

def SatisfiesICC9EffectiveMode
    (enabled : Bool) (reqM : Nat) (reqOk : Bool)
    (defM : Nat) (defOk allowO : Bool) (eff : Nat) : Prop :=
  eff ≤ 2 ∧
  (enabled = false → eff = 2) ∧
  (enabled = true ∧ reqOk = true ∧ reqM ≤ 2 → eff = reqM) ∧
  (enabled = true ∧ ¬(reqOk = true ∧ reqM ≤ 2) ∧ defOk = true ∧ defM ≤ 2 → eff = defM) ∧
  (enabled = true ∧ ¬(reqOk = true ∧ reqM ≤ 2) ∧ ¬(defOk = true ∧ defM ≤ 2) →
    eff = (if allowO then 1 else 2))

def SatisfiesICC11Staging
    (enabled : Bool) (depth maxD files maxF : Nat) (ok : Bool) : Prop :=
  ok = true ↔
    (enabled = true ∧ maxD ≤ 10 ∧ depth ≤ maxD ∧ maxF ≤ 100000 ∧ files ≤ maxF)

/-- Non-vacuity witnesses across all 10 client-cache invariants. -/
theorem client_cache_kernel_nonvacuous :
    SatisfiesICC1CanServe 1 true false true true ∧
    SatisfiesICC1CanServe 1 true true true false ∧
    SatisfiesICC1CanServe 1 true false false false ∧
    SatisfiesICC1CanServe 2 true false true false ∧
    SatisfiesICC3Fresh 5000 5000 true ∧
    SatisfiesICC3Fresh 5001 5000 false ∧
    SatisfiesICC6DisconnectWipe 301 300 true ∧
    SatisfiesICC12KeyWipe 1 true ∧
    SatisfiesICC12ShredBound 30000 300 300000 ∧
    SatisfiesICC13L2Fits 0 10 14 true ∧
    SatisfiesICC13L2Fits 0 11 14 false ∧
    SatisfiesL1Evict 6 5 10 true ∧
    SatisfiesICC9ModeAllowed 0 false true true false ∧
    SatisfiesICC9EffectiveMode true 0 false 1 true true 1 ∧
    SatisfiesICC9EffectiveMode false 1 true 1 true true 2 ∧
    SatisfiesICC11Staging true 8 10 500 100000 true ∧
    SatisfiesICC11Staging true 11 12 500 100000 false := by
  dsimp only [SatisfiesICC1CanServe, SatisfiesICC3Fresh, SatisfiesICC6DisconnectWipe,
    SatisfiesICC12KeyWipe, SatisfiesICC12ShredBound, SatisfiesICC13L2Fits,
    SatisfiesL1Evict, SatisfiesICC9ModeAllowed, SatisfiesICC9EffectiveMode,
    SatisfiesICC11Staging, Nat.min]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide⟩

noncomputable def CanServeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanServe ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sM, .bool ver, .bool shr, .bool crc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesICC1CanServe sM.bits.toNat ver shr crc ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def MetaFreshContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idMetaFresh ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sEl, .scalar sTtl] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesICC3Fresh sEl.bits.toNat sTtl.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def DiscWipeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idDiscWipe ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sEl, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ wipe : Bool,
          SatisfiesICC6DisconnectWipe sEl.bits.toNat sMax.bits.toNat wipe ∧
          Behavior ep q (.returned ⟨.bool wipe, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool wipe, ⟨[]⟩⟩)
      | _ => False

noncomputable def KeyWipeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idKeyWipe ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ wipe : Bool,
          SatisfiesICC12KeyWipe sSt.bits.toNat wipe ∧
          Behavior ep q (.returned ⟨.bool wipe, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool wipe, ⟨[]⟩⟩)
      | _ => False

noncomputable def ShredBoundContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idShredBound ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sH, .scalar sD] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesICC12ShredBound sH.bits.toNat sD.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def L2FitsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idL2Fits ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sC, .scalar sL, .scalar sM] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ fits : Bool,
          SatisfiesICC13L2Fits sC.bits.toNat sL.bits.toNat sM.bits.toNat fits ∧
          Behavior ep q (.returned ⟨.bool fits, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool fits, ⟨[]⟩⟩)
      | _ => False

noncomputable def L1EvictContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idL1Evict ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sC, .scalar sL, .scalar sM] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ev : Bool,
          SatisfiesL1Evict sC.bits.toNat sL.bits.toNat sM.bits.toNat ev ∧
          Behavior ep q (.returned ⟨.bool ev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ev, ⟨[]⟩⟩)
      | _ => False

noncomputable def ModeAllowedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idModeAllowed ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sM, .bool aP, .bool aO, .bool aB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesICC9ModeAllowed sM.bits.toNat aP aO aB ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def EffModeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEffMode ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool en, .scalar reqM, .bool reqOk, .scalar defM, .bool defOk, .bool allowO] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i8 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesICC9EffectiveMode
            en reqM.bits.toNat reqOk defM.bits.toNat defOk allowO sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def StagingContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idStaging ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool en, .scalar sD, .scalar sMaxD, .scalar sF, .scalar sMaxF] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesICC11Staging
            en sD.bits.toNat sMaxD.bits.toNat sF.bits.toNat sMaxF.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  CanServeContract p ∧
  MetaFreshContract p ∧
  DiscWipeContract p ∧
  KeyWipeContract p ∧
  ShredBoundContract p ∧
  L2FitsContract p ∧
  L1EvictContract p ∧
  ModeAllowedContract p ∧
  EffModeContract p ∧
  StagingContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
