/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-log/src/split_merge_kernel.rs` (6/6 bodies, `ADR-033`, `ADR-034`,
  `I-L6`, `I-L8`, `I-L11`, `I-L13`, `I-SF6`):
  1. `should_split_3d` (`I-L6`): mandatory split when any dimension (count, bytes, throughput)
     reaches or exceeds its ceiling.
  2. `can_replay_unpruned_delta_log` (`I-SF6`): full-history replay permitted iff `gc_boundary ≤ 1`.
  3. `is_cross_shard_exdev` (`I-L8`): `EXDEV` iff 128-bit `ShardId` differs (`src ≠ dst`).
  4. `combined_under_quarter_ceiling` (`I-L13`): exact overflow-immune `4 * (a + b) < ceiling`.
  5. `can_merge_post_ratio_milli` (`I-L11`, `I-L13`): `0 < nodes ∧ nodes * ratioMilli ≤ (shards - 1) * 1000`.
  6. `can_merge_adjacent_shards` (`I-L13`): conjunction of adjacency, non-busy, 3D `< 25%`, and post-merge ratio.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idShouldSplit : String := "rust-path-v1::should_split_3d"
def idCanReplay : String := "rust-path-v1::can_replay_unpruned_delta_log"
def idCrossShardExdev : String := "rust-path-v1::is_cross_shard_exdev"
def idUnderQuarter : String := "rust-path-v1::combined_under_quarter_ceiling"
def idMergePostRatio : String := "rust-path-v1::can_merge_post_ratio_milli"
def idCanMergeAdj : String := "rust-path-v1::can_merge_adjacent_shards"

def SatisfiesIL6Split3D (cnt maxCnt bytes maxBytes bps maxBps : Nat) (split : Bool) : Prop :=
  split = true ↔ (maxCnt ≤ cnt ∨ maxBytes ≤ bytes ∨ (0 < maxBps ∧ maxBps ≤ bps))

def SatisfiesISF6Unpruned (gcBoundary : Nat) (ok : Bool) : Prop :=
  ok = true ↔ gcBoundary ≤ 1

def SatisfiesIL8Exdev (sHi sLo dHi dLo : Nat) (exdev : Bool) : Prop :=
  (exdev = false ↔ (sHi = dHi ∧ sLo = dLo)) ∧
  (exdev = true ↔ (sHi ≠ dHi ∨ sLo ≠ dLo))

def SatisfiesIL13Quarter (a b ceiling : Nat) (ok : Bool) : Prop :=
  ok = true ↔ 4 * (a + b) < ceiling

def SatisfiesIL11PostMergeRatio (shards nodes ratioMilli : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (0 < nodes ∧ nodes * ratioMilli ≤ (shards - 1) * 1000)

def SatisfiesIL13CanMerge (adj notBusy cOk bOk bpsOk rOk ok : Bool) : Prop :=
  ok = true ↔
    (adj = true ∧ notBusy = true ∧ cOk = true ∧ bOk = true ∧ bpsOk = true ∧ rOk = true)

theorem split_merge_kernel_nonvacuous :
    SatisfiesIL6Split3D 50 100 500 1024 200 200 true ∧
    SatisfiesIL6Split3D 50 100 500 1024 200 0 false ∧
    SatisfiesISF6Unpruned 1 true ∧
    SatisfiesISF6Unpruned 3 false ∧
    SatisfiesIL8Exdev 0 1 0 2 true ∧
    SatisfiesIL13Quarter 12 12 100 true ∧
    SatisfiesIL13Quarter 12 13 100 false ∧
    SatisfiesIL11PostMergeRatio 5 3 1500 false ∧
    SatisfiesIL11PostMergeRatio 7 4 1500 true ∧
    SatisfiesIL13CanMerge true true true true true true true := by
  dsimp only [SatisfiesIL6Split3D, SatisfiesISF6Unpruned, SatisfiesIL8Exdev,
    SatisfiesIL13Quarter, SatisfiesIL11PostMergeRatio, SatisfiesIL13CanMerge]
  decide

noncomputable def ShouldSplitContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idShouldSplit ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCnt, .scalar sMCnt, .scalar sBytes, .scalar sMBytes, .scalar sBps, .scalar sMBps] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ split : Bool,
          SatisfiesIL6Split3D
            sCnt.bits.toNat sMCnt.bits.toNat sBytes.bits.toNat sMBytes.bits.toNat
            sBps.bits.toNat sMBps.bits.toNat split ∧
          Behavior ep q (.returned ⟨.bool split, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool split, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanReplayContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanReplay ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sGc] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesISF6Unpruned sGc.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CrossShardExdevContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCrossShardExdev ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sSHi, .scalar sSLo, .scalar sDHi, .scalar sDLo] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ exdev : Bool,
          SatisfiesIL8Exdev
            sSHi.bits.toNat sSLo.bits.toNat sDHi.bits.toNat sDLo.bits.toNat exdev ∧
          Behavior ep q (.returned ⟨.bool exdev, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool exdev, ⟨[]⟩⟩)
      | _ => False

noncomputable def UnderQuarterContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idUnderQuarter ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sA, .scalar sB, .scalar sCeil] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL13Quarter sA.bits.toNat sB.bits.toNat sCeil.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def MergePostRatioContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idMergePostRatio ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sShards, .scalar sNodes, .scalar sMilli] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL11PostMergeRatio
            sShards.bits.toNat sNodes.bits.toNat sMilli.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def CanMergeAdjacentContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idCanMergeAdj ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.bool adj, .bool notBusy, .bool cOk, .bool bOk, .bool bpsOk, .bool rOk] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL13CanMerge adj notBusy cOk bOk bpsOk rOk ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  ShouldSplitContract p ∧
  CanReplayContract p ∧
  CrossShardExdevContract p ∧
  UnderQuarterContract p ∧
  MergePostRatioContract p ∧
  CanMergeAdjacentContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
