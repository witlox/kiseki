/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-control/src/tenant_policy_kernel.rs` (9/9 bodies, `I-T1`, `I-T2`,
  `I-T4`, `I-Auth4`, `I-K5`, `I-K9`, `I-K14`, `I-K15`, `I-C2`, `I-C2b`, `I-CS2`):
  1. `is_same_tenant_u128` (`I-T1`): exact 128-bit `OrgId` equality gate.
  2. `access_request_transition_valid` (`I-T4`, `I-Auth4`): 4-state IAM request
     automaton with terminal `Denied (2)` and `Expired (3)`.
  3. `access_grant_is_active` (`I-T4`): default-deny unless `Approved (1)`,
     same tenant, and `elapsed_secs < duration_hours * 3600`.
  4. `quota_child_within_parent` (`I-T2`): monotonic 3D quota hierarchy narrowing.
  5. `quota_op_admitted` (`I-T2`): exact unbounded `used + delta ≤ ceiling`.
  6. `effective_staleness_ms` (`I-K9`, `I-CS2`): `min(view_pref, compliance_floor)`.
  7. `compression_allowed` (`I-K14`): HIPAA compression prohibition.
  8. `cache_ttl_valid_secs` (`I-K15`): `[5, 300]` second crypto-shred TTL window.
  9. `can_gc_chunk_with_hold` (`I-C2`, `I-C2b`, `I-K5`): `refcount = 0 ∧ ¬isHeld`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idSameTenant : String := "rust-path-v1::is_same_tenant_u128"
def idAccessTrans : String := "rust-path-v1::access_request_transition_valid"
def idAccessActive : String := "rust-path-v1::access_grant_is_active"
def idQuotaChild : String := "rust-path-v1::quota_child_within_parent"
def idQuotaOp : String := "rust-path-v1::quota_op_admitted"
def idEffStaleness : String := "rust-path-v1::effective_staleness_ms"
def idCompression : String := "rust-path-v1::compression_allowed"
def idCacheTtl : String := "rust-path-v1::cache_ttl_valid_secs"
def idCanGcHold : String := "rust-path-v1::can_gc_chunk_with_hold"

def SatisfiesIT1SameTenant (aHi aLo tHi tLo : Nat) (same : Bool) : Prop :=
  same = true ↔ (aHi = tHi ∧ aLo = tLo)

def SatisfiesIT4Transition (fromC toC : Nat) (ok : Bool) : Prop :=
  ((fromC = 2 ∨ fromC = 3) → ok = false) ∧
  (ok = true ↔ ((fromC = 0 ∧ (toC = 1 ∨ toC = 2)) ∨ (fromC = 1 ∧ toC = 3)))

def SatisfiesIT4GrantActive
    (status : Nat) (sameTenant : Bool) (hours elapsed : Nat) (active : Bool) : Prop :=
  (status ≠ 1 → active = false) ∧
  (sameTenant = false → active = false) ∧
  (active = true ↔ (status = 1 ∧ sameTenant = true ∧ elapsed < hours * 3600))

def SatisfiesIT2QuotaHierarchy
    (pCap pIops pMeta cCap cIops cMeta : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (cCap ≤ pCap ∧ cIops ≤ pIops ∧ cMeta ≤ pMeta)

def SatisfiesIT2QuotaOp (used delta ceiling : Nat) (ok : Bool) : Prop :=
  ok = true ↔ used + delta ≤ ceiling

def SatisfiesIK9Staleness (viewPref : Nat) (hasHipaa : Bool) (eff : Nat) : Prop :=
  eff ≤ viewPref ∧
  (hasHipaa = true → eff ≤ 2000 ∧ eff = Nat.min viewPref 2000) ∧
  (hasHipaa = false → eff = viewPref)

def SatisfiesIK14Compression (hasHipaa ok : Bool) : Prop :=
  ok = true ↔ hasHipaa = false

def SatisfiesIK15CacheTtl (secs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (5 ≤ secs ∧ secs ≤ 300)

def SatisfiesIC2bChunkGc (refcount : Nat) (isHeld ok : Bool) : Prop :=
  (isHeld = true → ok = false) ∧
  (ok = true ↔ (refcount = 0 ∧ isHeld = false))

/-- Transitivity of `I-T2` quota hierarchy narrowing (`Org >= Project >= Workload`). -/
theorem quota_hierarchy_transitive
    {oC oI oM pC pI pM wC wI wM : Nat}
    (hOP : SatisfiesIT2QuotaHierarchy oC oI oM pC pI pM true)
    (hPW : SatisfiesIT2QuotaHierarchy pC pI pM wC wI wM true) :
    SatisfiesIT2QuotaHierarchy oC oI oM wC wI wM true := by
  have ⟨h1, h2, h3⟩ := hOP.mp rfl
  have ⟨h4, h5, h6⟩ := hPW.mp rfl
  exact ⟨fun _ => ⟨Nat.le_trans h4 h1, Nat.le_trans h5 h2, Nat.le_trans h6 h3⟩, fun _ => rfl⟩

/-- Non-vacuity witnesses across all 9 tenant/IAM/quota/compliance invariants. -/
theorem tenant_policy_kernel_nonvacuous :
    SatisfiesIT1SameTenant 0 42 0 42 true ∧
    SatisfiesIT1SameTenant 0 42 0 43 false ∧
    SatisfiesIT4Transition 0 1 true ∧
    SatisfiesIT4Transition 2 1 false ∧
    SatisfiesIT4GrantActive 1 true 1 100 true ∧
    SatisfiesIT4GrantActive 0 true 1 100 false ∧
    SatisfiesIT2QuotaHierarchy 1000 500 200 800 400 100 true ∧
    SatisfiesIT2QuotaOp 700 300 1000 true ∧
    SatisfiesIT2QuotaOp 701 300 1000 false ∧
    SatisfiesIK9Staleness 500 true 500 ∧
    SatisfiesIK9Staleness 5000 true 2000 ∧
    SatisfiesIK14Compression true false ∧
    SatisfiesIK15CacheTtl 60 true ∧
    SatisfiesIK15CacheTtl 4 false ∧
    SatisfiesIC2bChunkGc 0 true false ∧
    SatisfiesIC2bChunkGc 0 false true := by
  dsimp only [SatisfiesIT1SameTenant, SatisfiesIT4Transition, SatisfiesIT4GrantActive,
    SatisfiesIT2QuotaHierarchy, SatisfiesIT2QuotaOp, SatisfiesIK9Staleness,
    SatisfiesIK14Compression, SatisfiesIK15CacheTtl, SatisfiesIC2bChunkGc, Nat.min]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def SameTenantContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSameTenant ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sAHi, .scalar sALo, .scalar sTHi, .scalar sTLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ same : Bool,
          SatisfiesIT1SameTenant
            sAHi.bits.toNat sALo.bits.toNat sTHi.bits.toNat sTLo.bits.toNat same ∧
          Behavior ep q (.returned ⟨.bool same, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool same, ⟨[]⟩⟩)
      | _ => False

noncomputable def AccessTransitionContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAccessTrans ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sFrom, .scalar sTo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIT4Transition sFrom.bits.toNat sTo.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def AccessActiveContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAccessActive ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sStatus, .bool sameT, .scalar sHours, .scalar sElapsed] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ active : Bool,
          SatisfiesIT4GrantActive
            sStatus.bits.toNat sameT sHours.bits.toNat sElapsed.bits.toNat active ∧
          Behavior ep q (.returned ⟨.bool active, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool active, ⟨[]⟩⟩)
      | _ => False

noncomputable def QuotaChildContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idQuotaChild ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar pCap, .scalar pIops, .scalar pMeta, .scalar cCap, .scalar cIops, .scalar cMeta] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIT2QuotaHierarchy
            pCap.bits.toNat pIops.bits.toNat pMeta.bits.toNat
            cCap.bits.toNat cIops.bits.toNat cMeta.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def QuotaOpContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idQuotaOp ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sUsed, .scalar sDelta, .scalar sCeil] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIT2QuotaOp sUsed.bits.toNat sDelta.bits.toNat sCeil.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def EffectiveStalenessContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idEffStaleness ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPref, .bool hasHipaa] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIK9Staleness sPref.bits.toNat hasHipaa sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def CompressionAllowedContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCompression ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasHipaa] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK14Compression hasHipaa ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CacheTtlContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCacheTtl ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSecs] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIK15CacheTtl sSecs.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanGcHoldContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanGcHold ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sRef, .bool isHeld] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIC2bChunkGc sRef.bits.toNat isHeld ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  SameTenantContract p ∧
  AccessTransitionContract p ∧
  AccessActiveContract p ∧
  QuotaChildContract p ∧
  QuotaOpContract p ∧
  EffectiveStalenessContract p ∧
  CompressionAllowedContract p ∧
  CacheTtlContract p ∧
  CanGcHoldContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
