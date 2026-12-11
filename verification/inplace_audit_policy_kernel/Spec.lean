/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-audit/src/audit_policy_kernel.rs` (6/6 bodies, `I-A1..I-A5`,
  `ADR-009`, `ADR-015`):
  1. `next_audit_sequence` (`I-A1`): strictly monotonic per-shard sequence `tip + 1`.
  2. `include_in_tenant_export` (`I-A2`): tenant-scoped export filter with zero cross-tenant leak.
  3. `visible_in_cluster_admin_view` (`I-A3`): cluster admin sees system-only events (`¬hasTenant`).
  4. `audit_consumer_allows_delta_gc` (`I-A4`): delta GC blocked until audit captured `≥ delta_seq`
     or `I-A5` safety valve triggers.
  5. `safety_valve_proceeds_with_gap` (`I-A5`): `threshold_hours < stall_hours`.
  6. `backpressure_should_throttle` (`I-A5`): tenant-scoped write throttling
     (`backpressure_enabled ∧ export_falling_behind`).
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def u64Max : Nat := 18446744073709551615

def idNextSeq : String := "rust-path-v1::next_audit_sequence"
def idTenantExport : String := "rust-path-v1::include_in_tenant_export"
def idAdminView : String := "rust-path-v1::visible_in_cluster_admin_view"
def idAuditGc : String := "rust-path-v1::audit_consumer_allows_delta_gc"
def idSafetyValve : String := "rust-path-v1::safety_valve_proceeds_with_gap"
def idBackpressure : String := "rust-path-v1::backpressure_should_throttle"

def SatisfiesIA1NextSeq (tip next : Nat) : Prop :=
  (tip < u64Max → next = tip + 1 ∧ tip < next) ∧
  (tip = u64Max → next = u64Max)

def SatisfiesIA2Export
    (hasTenant : Bool) (evHi evLo reqHi reqLo : Nat) (inc : Bool) : Prop :=
  (hasTenant = false → inc = false) ∧
  (inc = true ↔ (hasTenant = true ∧ evHi = reqHi ∧ evLo = reqLo))

def SatisfiesIA3AdminView (hasTenant vis : Bool) : Prop :=
  vis = true ↔ hasTenant = false

def SatisfiesIA4AuditGc (deltaSeq auditSeq : Nat) (valve ok : Bool) : Prop :=
  (valve = false → (ok = true ↔ deltaSeq ≤ auditSeq)) ∧
  (ok = true ↔ (deltaSeq ≤ auditSeq ∨ valve = true))

def SatisfiesIA5SafetyValve (stall thresh : Nat) (proceed : Bool) : Prop :=
  proceed = true ↔ thresh < stall

def SatisfiesIA5Backpressure (enabled behind throttle : Bool) : Prop :=
  (enabled = false → throttle = false) ∧
  (throttle = true ↔ (enabled = true ∧ behind = true))

/-- Zero-trust partition theorem (`I-A2` + `I-A3`): no event is simultaneously
    visible in the raw unapproved cluster-admin view and included in a tenant export. -/
theorem admin_and_tenant_export_disjoint
    {hasT : Bool} {eHi eLo rHi rLo : Nat}
    (hExp : SatisfiesIA2Export hasT eHi eLo rHi rLo true) :
    SatisfiesIA3AdminView hasT false := by
  have hT : hasT = true := (hExp.2.mp rfl).1
  exact ⟨fun h => (by cases h), fun h => by rw [hT] at h; cases h⟩

theorem audit_policy_kernel_nonvacuous :
    SatisfiesIA1NextSeq 41 42 ∧
    SatisfiesIA2Export true 0 7 0 7 true ∧
    SatisfiesIA2Export true 0 7 0 8 false ∧
    SatisfiesIA3AdminView false true ∧
    SatisfiesIA3AdminView true false ∧
    SatisfiesIA4AuditGc 10 9 false false ∧
    SatisfiesIA4AuditGc 10 10 false true ∧
    SatisfiesIA5SafetyValve 25 24 true ∧
    SatisfiesIA5SafetyValve 24 24 false ∧
    SatisfiesIA5Backpressure true true true ∧
    SatisfiesIA5Backpressure false true false := by
  dsimp only [SatisfiesIA1NextSeq, SatisfiesIA2Export, SatisfiesIA3AdminView,
    SatisfiesIA4AuditGc, SatisfiesIA5SafetyValve, SatisfiesIA5Backpressure, u64Max]
  refine ⟨by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide, by decide⟩

noncomputable def NextSeqContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextSeq ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sTip] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIA1NextSeq sTip.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def TenantExportContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idTenantExport ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasT, .scalar eHi, .scalar eLo, .scalar rHi, .scalar rLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ inc : Bool,
          SatisfiesIA2Export hasT eHi.bits.toNat eLo.bits.toNat rHi.bits.toNat rLo.bits.toNat inc ∧
          Behavior ep q (.returned ⟨.bool inc, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool inc, ⟨[]⟩⟩)
      | _ => False

noncomputable def AdminViewContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAdminView ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool hasT] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ vis : Bool,
          SatisfiesIA3AdminView hasT vis ∧
          Behavior ep q (.returned ⟨.bool vis, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool vis, ⟨[]⟩⟩)
      | _ => False

noncomputable def AuditGcContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAuditGc ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sDelta, .scalar sAudit, .bool valve] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIA4AuditGc sDelta.bits.toNat sAudit.bits.toNat valve ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def SafetyValveContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSafetyValve ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sStall, .scalar sThresh] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ proceed : Bool,
          SatisfiesIA5SafetyValve sStall.bits.toNat sThresh.bits.toNat proceed ∧
          Behavior ep q (.returned ⟨.bool proceed, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool proceed, ⟨[]⟩⟩)
      | _ => False

noncomputable def BackpressureContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idBackpressure ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool enabled, .bool behind] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ throttle : Bool,
          SatisfiesIA5Backpressure enabled behind throttle ∧
          Behavior ep q (.returned ⟨.bool throttle, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool throttle, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  NextSeqContract p ∧
  TenantExportContract p ∧
  AdminViewContract p ∧
  AuditGcContract p ∧
  SafetyValveContract p ∧
  BackpressureContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
