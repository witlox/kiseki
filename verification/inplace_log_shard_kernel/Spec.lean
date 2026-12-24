/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-log/src/shard_kernel.rs` (12/12 bodies):
  1. `shard_code_accepts_writes` (`I-O6` / `F-O6` / `ADR-033` / `ADR-034`):
     Maintenance (`6`), Election (`1`), QuorumLost (`2`), and Retiring (`5`) reject writes;
     writes accepted iff state code ∈ `{0 (Healthy), 3 (Splitting), 4 (Merging)}`.
  2. `shard_code_is_busy` (`F-O6`):
     Shard rejects concurrent lifecycle operations iff state code ∈ `{3 (Splitting), 4 (Merging)}`.
  3. `is_delta_gc_eligible` (`I-L4` & `I-A4`):
     Delta `seq` is GC-eligible iff strictly below ALL consumer view watermarks AND the audit log.
  4. `is_consumer_stalled` (`I-L4`):
     Consumer at `consumer_pos` is stalled iff `consumer_pos + threshold_behind < max_pos`
     in exact unbounded natural-number arithmetic (no underflow when `consumer_pos >= max_pos`).
  5. `intent_quorum_met` (`I-CS1`, `I-L2`): `durable` copies ack iff they reach
     `min_acks` and a strict majority of the shard's `voters`.
  6. `watermark_admits` (`I-X3`, `I-V1`): a prune boundary `candidate` is admitted against one
     voter iff it moves forward (`current < candidate`) and does not pass that voter's
     applied position (`candidate ≤ voter_pos`).
  7. `chunk_tombstones` (`I-C2`): a chunk's cluster row is tombstoned (released for
     reclaim) iff its refcount is `0`.
  8. `split_admits` (`I-O6`, `ADR-034` §5, serving `I-L17`): a split may start iff the
     shard is `Healthy` (code `0`); Maintenance (`6`) and a busy shard (`3`, `4`) refuse it.
  9. `next_delta_sequence` (`I-L3`, `I-L1`): the next committed delta's sequence is `tip + 1`,
     strictly above the tip, saturating only at `u64::MAX`.
  10. `hydrator_admits` (`I-V2`, `I-CP1`): a composition store that holds every delta through
     `applied` applies `seq` next iff `seq = applied + 1`.
  11. `intent_follows` (`I-L16`): an intent follows another one in a batch iff its perspective
     sequence is higher, by clock, then counter, then node.
  12. `intent_enters` (`I-L16`): an intent enters the log iff it is not in it and the settled
     floor has not ruled it out.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idAcceptsWrites : String := "rust-path-v1::shard_code_accepts_writes"
def idIsBusy : String := "rust-path-v1::shard_code_is_busy"
def idGcEligible : String := "rust-path-v1::is_delta_gc_eligible"
def idStalled : String := "rust-path-v1::is_consumer_stalled"
def idIntentQuorum : String := "rust-path-v1::intent_quorum_met"
def idWatermarkAdmits : String := "rust-path-v1::watermark_admits"
def idChunkTombstones : String := "rust-path-v1::chunk_tombstones"
def idSplitAdmits : String := "rust-path-v1::split_admits"
def idNextDeltaSeq : String := "rust-path-v1::next_delta_sequence"
def idHydratorAdmits : String := "rust-path-v1::hydrator_admits"
def idIntentFollows : String := "rust-path-v1::intent_follows"
def idIntentEnters : String := "rust-path-v1::intent_enters"

def u64Max : Nat := 18446744073709551615

def SatisfiesIL3NextSeq (tip next : Nat) : Prop :=
  (tip < u64Max → next = tip + 1 ∧ tip < next) ∧
  (tip = u64Max → next = u64Max)

/-- Non-vacuity witness for `next_delta_sequence`. -/
theorem next_delta_sequence_nonvacuous :
    SatisfiesIL3NextSeq 41 42 ∧ SatisfiesIL3NextSeq u64Max u64Max := by
  dsimp only [SatisfiesIL3NextSeq]
  exact ⟨⟨fun _ => ⟨rfl, by decide⟩, fun h => absurd h (by decide)⟩,
    ⟨fun h => absurd h (Nat.lt_irrefl _), fun _ => rfl⟩⟩

def SatisfiesIV2Admits (applied seq : Nat) (admits : Bool) : Prop :=
  admits = true ↔ seq = applied + 1

/-- Non-vacuity witness for `hydrator_admits`: it admits, and it refuses. -/
theorem hydrator_admits_nonvacuous :
    SatisfiesIV2Admits 41 42 true ∧ SatisfiesIV2Admits 41 43 false := by
  dsimp only [SatisfiesIV2Admits]
  exact ⟨⟨fun _ => rfl, fun _ => rfl⟩,
    ⟨fun h => Bool.noConfusion h, fun h => absurd h (by decide)⟩⟩

def SatisfiesIL16Follows (pm pl pn m l n : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (pm < m ∨ (pm = m ∧ (pl < l ∨ (pl = l ∧ pn < n))))

/-- Non-vacuity: each of the three parts decides, and equal sequences do not follow. -/
theorem intent_follows_nonvacuous :
    SatisfiesIL16Follows 1 9 9 2 0 0 true ∧ SatisfiesIL16Follows 1 1 9 1 2 0 true ∧
    SatisfiesIL16Follows 1 1 1 1 1 2 true ∧ SatisfiesIL16Follows 1 1 1 1 1 1 false ∧
    SatisfiesIL16Follows 2 0 0 1 9 9 false := by
  dsimp only [SatisfiesIL16Follows]
  exact ⟨by decide, by decide, by decide, by decide, by decide⟩

def SatisfiesIL16Enters (below inLog ok : Bool) : Prop :=
  ok = true ↔ (below = false ∧ inLog = false)

/-- Non-vacuity: a new intent enters, a second copy and a late one do not. -/
theorem intent_enters_nonvacuous :
    SatisfiesIL16Enters false false true ∧ SatisfiesIL16Enters false true false ∧
    SatisfiesIL16Enters true false false := by
  dsimp only [SatisfiesIL16Enters]
  exact ⟨by decide, by decide, by decide⟩

def SatisfiesIO6 (code : Nat) (accepts : Bool) : Prop :=
  (code = 6 → accepts = false) ∧
  ((code = 1 ∨ code = 2 ∨ code = 5) → accepts = false) ∧
  (accepts = true ↔ (code = 0 ∨ code = 3 ∨ code = 4))

def SatisfiesFO6Busy (code : Nat) (busy : Bool) : Prop :=
  busy = true ↔ (code = 3 ∨ code = 4)

def SatisfiesIL4AndIA4 (seq wmNfs wmS3 wmAudit : Nat) (eligible : Bool) : Prop :=
  (eligible = true ↔ (seq < wmNfs ∧ seq < wmS3 ∧ seq < wmAudit)) ∧
  ((wmNfs ≤ seq ∨ wmS3 ≤ seq ∨ wmAudit ≤ seq) → eligible = false)

def SatisfiesIL4Stalled (consumerPos maxPos thresholdBehind : Nat) (stalled : Bool) : Prop :=
  stalled = true ↔ consumerPos + thresholdBehind < maxPos

def SatisfiesICS1IntentQuorum (durable minAcks voters : Nat) (met : Bool) : Prop :=
  met = true ↔ (minAcks ≤ durable ∧ (voters ≤ durable ∨ voters - durable < durable))

/-- Non-vacuity: 2 of 3 voters ack, 1 of 3 does not even with `min_acks = 1`. -/
theorem intent_quorum_nonvacuous :
    SatisfiesICS1IntentQuorum 2 2 3 true ∧ SatisfiesICS1IntentQuorum 1 1 3 false := by
  dsimp only [SatisfiesICS1IntentQuorum]
  exact ⟨by decide, by decide⟩

def SatisfiesIX3Admits (candidate current voterPos : Nat) (admits : Bool) : Prop :=
  admits = true ↔ (current < candidate ∧ candidate ≤ voterPos)

/-- Non-vacuity: 5 over 3 is admitted by a voter at 7, not by one at 4, nor at 3 over 5. -/
theorem watermark_admits_nonvacuous :
    SatisfiesIX3Admits 5 3 7 true ∧ SatisfiesIX3Admits 5 3 4 false ∧
    SatisfiesIX3Admits 3 5 7 false := by
  dsimp only [SatisfiesIX3Admits]
  exact ⟨by decide, by decide, by decide⟩

def SatisfiesIC2Tombstone (refcount : Nat) (tomb : Bool) : Prop :=
  tomb = true ↔ refcount = 0

def SatisfiesSplitAdmits (code : Nat) (admits : Bool) : Prop :=
  (code = 6 → admits = false) ∧
  ((code = 3 ∨ code = 4) → admits = false) ∧
  (admits = true ↔ code = 0)

/-- Non-vacuity: a Healthy shard admits a split; Maintenance and Merging do not. -/
theorem split_admits_nonvacuous :
    SatisfiesSplitAdmits 0 true ∧ SatisfiesSplitAdmits 6 false ∧
    SatisfiesSplitAdmits 4 false := by
  dsimp only [SatisfiesSplitAdmits]
  exact ⟨by decide, by decide, by decide⟩

/-- Non-vacuity: refcount 0 tombstones, 1 does not. -/
theorem chunk_tombstones_nonvacuous :
    SatisfiesIC2Tombstone 0 true ∧ SatisfiesIC2Tombstone 1 false := by
  dsimp only [SatisfiesIC2Tombstone]
  exact ⟨by decide, by decide⟩

/-- Non-vacuity witness across all 4 shard/watermark predicates. -/
theorem shard_kernel_nonvacuous :
    SatisfiesIO6 0 true ∧
    SatisfiesIO6 6 false ∧
    SatisfiesFO6Busy 3 true ∧
    SatisfiesIL4AndIA4 7999 9500 8000 9000 true ∧
    SatisfiesIL4AndIA4 8000 9500 8000 9000 false ∧
    SatisfiesIL4Stalled 1000 50000 10000 true ∧
    SatisfiesIL4Stalled 50000 1000 10000 false := by
  dsimp only [SatisfiesIO6, SatisfiesFO6Busy, SatisfiesIL4AndIA4, SatisfiesIL4Stalled]
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · exact ⟨fun h => (by cases h),
           (fun h => by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h),
           ⟨fun _ => Or.inl rfl, fun _ => rfl⟩⟩
  · exact ⟨fun _ => rfl, fun _ => rfl,
           ⟨fun h => (by cases h),
            fun h => by cases h with | inl h => cases h | inr h => cases h with | inl h => cases h | inr h => cases h⟩⟩
  · exact ⟨fun _ => Or.inl rfl, fun _ => rfl⟩
  · exact ⟨⟨fun _ => ⟨by decide, by decide, by decide⟩, fun _ => rfl⟩,
           fun h => by cases h with
             | inl h1 => exact absurd h1 (by decide)
             | inr h2 => cases h2 with
               | inl h3 => exact absurd h3 (by decide)
               | inr h4 => exact absurd h4 (by decide)⟩
  · exact ⟨⟨fun h => (by cases h), fun h => absurd h.2.1 (Nat.lt_irrefl _)⟩, fun _ => rfl⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩
  · exact ⟨fun h => (by cases h), fun h => absurd h (by decide)⟩

noncomputable def ShardAcceptsWritesContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idAcceptsWrites ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ accepts : Bool,
          SatisfiesIO6 sCode.bits.toNat accepts ∧
          Behavior ep q (.returned ⟨.bool accepts, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool accepts, ⟨[]⟩⟩)
      | _ => False

noncomputable def ShardIsBusyContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIsBusy ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ busy : Bool,
          SatisfiesFO6Busy sCode.bits.toNat busy ∧
          Behavior ep q (.returned ⟨.bool busy, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool busy, ⟨[]⟩⟩)
      | _ => False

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
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ eligible : Bool,
          SatisfiesIL4AndIA4
            sSeq.bits.toNat sNfs.bits.toNat sS3.bits.toNat sAudit.bits.toNat
            eligible ∧
          Behavior ep q (.returned ⟨.bool eligible, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool eligible, ⟨[]⟩⟩)
      | _ => False

noncomputable def ConsumerStalledContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idStalled ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCons, .scalar sMax, .scalar sThresh] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ stalled : Bool,
          SatisfiesIL4Stalled
            sCons.bits.toNat sMax.bits.toNat sThresh.bits.toNat
            stalled ∧
          Behavior ep q (.returned ⟨.bool stalled, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool stalled, ⟨[]⟩⟩)
      | _ => False

noncomputable def IntentQuorumContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIntentQuorum ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sD, .scalar sM, .scalar sV] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ met : Bool,
          SatisfiesICS1IntentQuorum sD.bits.toNat sM.bits.toNat sV.bits.toNat met ∧
          Behavior ep q (.returned ⟨.bool met, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool met, ⟨[]⟩⟩)
      | _ => False

noncomputable def WatermarkAdmitsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idWatermarkAdmits ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sC, .scalar sCur, .scalar sV] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ admits : Bool,
          SatisfiesIX3Admits sC.bits.toNat sCur.bits.toNat sV.bits.toNat admits ∧
          Behavior ep q (.returned ⟨.bool admits, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool admits, ⟨[]⟩⟩)
      | _ => False

noncomputable def ChunkTombstoneContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idChunkTombstones ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sRc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ tomb : Bool,
          SatisfiesIC2Tombstone sRc.bits.toNat tomb ∧
          Behavior ep q (.returned ⟨.bool tomb, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool tomb, ⟨[]⟩⟩)
      | _ => False

noncomputable def SplitAdmitsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idSplitAdmits ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCode] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ admits : Bool,
          SatisfiesSplitAdmits sCode.bits.toNat admits ∧
          Behavior ep q (.returned ⟨.bool admits, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool admits, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextDeltaSeqContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextDeltaSeq ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sTip] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sNext : ScalarVal,
          sNext.width = .i64 ∧ sNext.signed = false ∧ sNext.wf = true ∧
          SatisfiesIL3NextSeq sTip.bits.toNat sNext.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sNext, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sNext, ⟨[]⟩⟩)
      | _ => False

noncomputable def HydratorAdmitsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idHydratorAdmits ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sA, .scalar sS] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ adm : Bool,
          SatisfiesIV2Admits sA.bits.toNat sS.bits.toNat adm ∧
          Behavior ep q (.returned ⟨.bool adm, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool adm, ⟨[]⟩⟩)
      | _ => False

noncomputable def IntentFollowsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIntentFollows ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPm, .scalar sPl, .scalar sPn, .scalar sM, .scalar sL, .scalar sN] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL16Follows sPm.bits.toNat sPl.bits.toNat sPn.bits.toNat
            sM.bits.toNat sL.bits.toNat sN.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def IntentEntersContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idIntentEnters ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool below, .bool inLog] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL16Enters below inLog ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  ShardAcceptsWritesContract p ∧
  ShardIsBusyContract p ∧
  WatermarkGcContract p ∧
  ConsumerStalledContract p ∧
  IntentQuorumContract p ∧
  WatermarkAdmitsContract p ∧
  ChunkTombstoneContract p ∧
  SplitAdmitsContract p ∧
  NextDeltaSeqContract p ∧
  HydratorAdmitsContract p ∧
  IntentFollowsContract p ∧
  IntentEntersContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
