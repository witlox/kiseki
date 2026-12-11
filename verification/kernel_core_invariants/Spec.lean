/-
  Declarative whole-crate specification for `kiseki_kernel_core_invariants`
  (Profile v1, `lean-miri`-bridged `CrateTheorem`), derived strictly from:
  - `specs/invariants.md` & `specs/ubiquitous-language.md`:
    * `I-T5` (HLC strict lexicographic monotonicity, wall-clock dominance, ceiling exhaustion)
    * `I-L4` & `I-A4` (Multi-consumer + audit log watermark GC protection; stalled consumer blocks GC)
    * `I-O6` & `F-O6` / `ADR-033` / `ADR-034` (Shard lifecycle write-admission gating; Maintenance rejects writes)
    * `I-N4` (Node drain blocked whenever remaining eligible nodes cannot maintain `RF` for affected shards)
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idHlcValid : String := "rust-path-v1::hlc_tick_valid"
def idHlcPhys : String := "rust-path-v1::hlc_tick_phys"
def idHlcLogical : String := "rust-path-v1::hlc_tick_logical"
def idGcEligible : String := "rust-path-v1::is_delta_gc_eligible"
def idShardWrites : String := "rust-path-v1::shard_accepts_writes"
def idCanDrain : String := "rust-path-v1::can_drain_node"

def u64Max : Nat := 18446744073709551615
def u32Max : Nat := 4294967295

/-- Declarative relational specification of `I-T5` (Hybrid Logical Clock `tick`)
    jointly relating `(hlc_tick_valid, hlc_tick_phys, hlc_tick_logical)`. -/
def SatisfiesIT5 (phys log now : Nat) (valid : Bool) (phys' log' : Nat) : Prop :=
  -- (1) Exhaustion iff both physical and logical components are at ceiling and `now <= phys`.
  (valid = true ↔ ¬ (phys = u64Max ∧ log = u32Max ∧ now ≤ phys)) ∧
  -- (2) Strict lexicographic monotonicity (I-T5): every valid tick strictly advances `(phys, log)`.
  (valid = true → (phys < phys' ∨ (phys = phys' ∧ log < log'))) ∧
  -- (3) Wall-clock & physical non-regression (`ubiquitous-language.md#HLC`).
  (valid = true → now ≤ phys' ∧ phys ≤ phys') ∧
  -- (4) Exhausted clock leaves components uncorrupted.
  (valid = false → phys' = phys ∧ log' = log)

/-- Non-vacuity witness for `SatisfiesIT5` across wall-clock advance, clock-drift
    logical increment, logical-counter rollover (`u32::MAX -> phys + 1, 0`), and ceiling exhaustion. -/
theorem it5_nonvacuity_witnesses :
    SatisfiesIT5 1000 5 1050 true 1050 0 ∧
    SatisfiesIT5 1050 5 1000 true 1050 6 ∧
    SatisfiesIT5 1050 u32Max 1000 true 1051 0 ∧
    SatisfiesIT5 u64Max u32Max u64Max false u64Max u32Max := by
  dsimp only [SatisfiesIT5, u64Max, u32Max]
  refine ⟨?_, ?_, ?_, ?_⟩
  · refine ⟨⟨fun _ h => absurd h.1 (by decide), fun _ => rfl⟩,
            fun _ => Or.inl (by decide),
            fun _ => ⟨by decide, by decide⟩,
            fun h => (by cases h)⟩
  · refine ⟨⟨fun _ h => absurd h.1 (by decide), fun _ => rfl⟩,
            fun _ => Or.inr ⟨rfl, by decide⟩,
            fun _ => ⟨by decide, by decide⟩,
            fun h => (by cases h)⟩
  · refine ⟨⟨fun _ h => absurd h.1 (by decide), fun _ => rfl⟩,
            fun _ => Or.inl (by decide),
            fun _ => ⟨by decide, by decide⟩,
            fun h => (by cases h)⟩
  · refine ⟨⟨fun h => (by cases h), fun h => False.elim (h ⟨rfl, rfl, Nat.le_refl _⟩)⟩,
            fun h => (by cases h),
            fun h => (by cases h),
            fun _ => ⟨rfl, rfl⟩⟩

/-- Declarative relational specification of `I-L4` & `I-A4` (multi-consumer + audit GC safety). -/
def SatisfiesIL4AndIA4 (seq wmNfs wmS3 wmAudit : Nat) (eligible : Bool) : Prop :=
  -- (1) Universal watermark protection: eligible iff strictly below ALL views and the audit log.
  (eligible = true ↔ (seq < wmNfs ∧ seq < wmS3 ∧ seq < wmAudit)) ∧
  -- (2) Stalled-consumer / unconsumed-audit blocking: any watermark `<= seq` blocks GC.
  ((wmNfs ≤ seq ∨ wmS3 ≤ seq ∨ wmAudit ≤ seq) → eligible = false)

/-- Declarative relational specification of `I-O6` / `F-O6` / `ADR-033` / `ADR-034`
    over `ShardLifecycleState` (`0=Healthy`, `1=Election`, `2=QuorumLost`,
    `3=Splitting`, `4=Merging`, `5=Retiring`, `6=Maintenance`). -/
def SatisfiesIO6 (variantIdx : Nat) (accepts : Bool) : Prop :=
  -- (1) Maintenance mode unconditionally rejects writes (`I-O6`).
  (variantIdx = 6 → accepts = false) ∧
  -- (2) Leaderless, quorumless, and retiring post-cutover shards reject writes.
  ((variantIdx = 1 ∨ variantIdx = 2 ∨ variantIdx = 5) → accepts = false) ∧
  -- (3) Writes are accepted iff the shard is in `Healthy`, `Splitting`, or `Merging`.
  (accepts = true ↔ (variantIdx = 0 ∨ variantIdx = 3 ∨ variantIdx = 4))

/-- Declarative relational specification of `I-N4` (node drain `REPLICATION_FACTOR` floor). -/
def SatisfiesIN4 (candidates targetVoterShards rf : Nat) (canDrain : Bool) : Prop :=
  -- (1) Necessary and sufficient drain condition.
  (canDrain = true ↔ (targetVoterShards = 0 ∨ rf ≤ candidates)) ∧
  -- (2) Explicit `RF = 3` safety floor (`I-N4`): draining a voter-bearing node with `< 3`
  --     surviving drain-eligible replacement candidates is strictly blocked.
  (0 < targetVoterShards → rf = 3 → candidates < 3 → canDrain = false)

/-- Joint `I-T5` contract over `(hlc_tick_valid, hlc_tick_phys, hlc_tick_logical)` in `p`. -/
noncomputable def HlcClusterContract (p : Program) : Prop :=
  ∃ (dValid dPhys dLog : DefId) (bValid bPhys bLog : Body),
    Trusted.MirSemantics.getElem? p.bodies dValid = some bValid ∧
    Trusted.MirSemantics.getElem? p.bodies dPhys = some bPhys ∧
    Trusted.MirSemantics.getElem? p.bodies dLog = some bLog ∧
    bValid.identity = idHlcValid ∧
    bPhys.identity = idHlcPhys ∧
    bLog.identity = idHlcLogical ∧
    ∀ (args : List Val),
      ValidEntryArgs bValid args →
      ValidEntryArgs bPhys args →
      ValidEntryArgs bLog args →
      match args with
      | [.scalar sPhys, .scalar sLog, .scalar sNow] =>
        let q : Query := { args := args }
        let epV := entryProgForBody p dValid
        let epP := entryProgForBody p dPhys
        let epL := entryProgForBody p dLog
        WellFormed epV q ∧ (¬ Diverges epV q) ∧
        WellFormed epP q ∧ (¬ Diverges epP q) ∧
        WellFormed epL q ∧ (¬ Diverges epL q) ∧
        ∃ (valid : Bool) (sPhys' sLog' : ScalarVal),
          sPhys'.width = .i64 ∧ sPhys'.signed = false ∧ sPhys'.wf = true ∧
          sLog'.width = .i32 ∧ sLog'.signed = false ∧ sLog'.wf = true ∧
          SatisfiesIT5 sPhys.bits.toNat sLog.bits.toNat sNow.bits.toNat
            valid sPhys'.bits.toNat sLog'.bits.toNat ∧
          Behavior epV q (.returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          SatisfiesPost epV q (fun out => out = .returned ⟨.bool valid, ⟨[]⟩⟩) ∧
          Behavior epP q (.returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          SatisfiesPost epP q (fun out => out = .returned ⟨.scalar sPhys', ⟨[]⟩⟩) ∧
          Behavior epL q (.returned ⟨.scalar sLog', ⟨[]⟩⟩) ∧
          SatisfiesPost epL q (fun out => out = .returned ⟨.scalar sLog', ⟨[]⟩⟩)
      | _ => False

/-- `I-L4` & `I-A4` contract for `is_delta_gc_eligible` in `p`. -/
noncomputable def WatermarkGcContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idGcEligible ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSeq, .scalar sNfs, .scalar sS3, .scalar sAudit] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧
        (¬ Diverges ep q) ∧
        ∃ eligible : Bool,
          SatisfiesIL4AndIA4
            sSeq.bits.toNat sNfs.bits.toNat sS3.bits.toNat sAudit.bits.toNat
            eligible ∧
          Behavior ep q (.returned ⟨.bool eligible, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool eligible, ⟨[]⟩⟩)
      | _ => False

/-- `I-O6` / `F-O6` contract for `shard_accepts_writes` in `p`. -/
noncomputable def ShardWriteAdmissionContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idShardWrites ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.enumVal _ variantIdx] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧
        (¬ Diverges ep q) ∧
        ∃ accepts : Bool,
          SatisfiesIO6 variantIdx accepts ∧
          Behavior ep q (.returned ⟨.bool accepts, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool accepts, ⟨[]⟩⟩)
      | _ => False

/-- `I-N4` contract for `can_drain_node` in `p`. -/
noncomputable def NodeDrainContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanDrain ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCand, .scalar sShards, .scalar sRf] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧
        (¬ Diverges ep q) ∧
        ∃ canDrain : Bool,
          SatisfiesIN4
            sCand.bits.toNat sShards.bits.toNat sRf.bits.toNat
            canDrain ∧
          Behavior ep q (.returned ⟨.bool canDrain, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool canDrain, ⟨[]⟩⟩)
      | _ => False

/-- Combined whole-crate specification (`I-T5` ∧ `I-L4`/`I-A4` ∧ `I-O6` ∧ `I-N4`). -/
noncomputable def property (p : Program) : Prop :=
  HlcClusterContract p ∧
  WatermarkGcContract p ∧
  ShardWriteAdmissionContract p ∧
  NodeDrainContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec
