/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-log/src/split_merge_kernel.rs` (7/7 bodies, `ADR-033`, `ADR-034`,
  `I-L6`, `I-L8`, `I-L11`, `I-L13`, `I-L14`, `I-O2`, `I-O5`, `I-SF6`):
  1. `should_split_3d` (`I-L6`): mandatory split when any dimension (count, bytes, throughput)
     reaches or exceeds its ceiling.
  2. `can_replay_unpruned_delta_log` (`I-SF6`): full-history replay permitted iff `gc_boundary ≤ 1`.
  3. `is_cross_shard_exdev` (`I-L8`): `EXDEV` iff 128-bit `ShardId` differs (`src ≠ dst`).
  4. `combined_under_quarter_ceiling` (`I-L13`): exact overflow-immune `4 * (a + b) < ceiling`.
  5. `can_merge_post_ratio_milli` (`I-L11`, `I-L13`): `0 < nodes ∧ nodes * ratioMilli ≤ (shards - 1) * 1000`.
  6. `can_merge_adjacent_shards` (`I-L13`): conjunction of adjacency, non-busy, 3D `< 25%`, and post-merge ratio.
  7. `merge_tiebreak_order_code` (`I-L14`, `I-O5`, `ADV-034-6`): strict total lexicographic order
     over `(hlc.physical_ms, hlc.logical, hlc.node_id, shard_hi, shard_lo)`.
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
def idTiebreakOrder : String := "rust-path-v1::merge_tiebreak_order_code"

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

def Tuple5Lt (a0 a1 a2 a3 a4 b0 b1 b2 b3 b4 : Nat) : Prop :=
  a0 < b0 ∨
  (a0 = b0 ∧ (a1 < b1 ∨
    (a1 = b1 ∧ (a2 < b2 ∨
      (a2 = b2 ∧ (a3 < b3 ∨
        (a3 = b3 ∧ a4 < b4)))))))

def Tuple5Eq (a0 a1 a2 a3 a4 b0 b1 b2 b3 b4 : Nat) : Prop :=
  a0 = b0 ∧ a1 = b1 ∧ a2 = b2 ∧ a3 = b3 ∧ a4 = b4

def SatisfiesIL14Tiebreak
    (pA lA nA hiA loA pB lB nB hiB loB code : Nat) : Prop :=
  (code = 0 ↔ Tuple5Lt pA lA nA hiA loA pB lB nB hiB loB) ∧
  (code = 1 ↔ Tuple5Eq pA lA nA hiA loA pB lB nB hiB loB) ∧
  (code = 2 ↔ Tuple5Lt pB lB nB hiB loB pA lA nA hiA loA)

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
    SatisfiesIL13CanMerge true true true true true true true ∧
    SatisfiesIL14Tiebreak 5000 42 1 0 1 5000 42 1 0 2 0 := by
  dsimp only [SatisfiesIL6Split3D, SatisfiesISF6Unpruned, SatisfiesIL8Exdev,
    SatisfiesIL13Quarter, SatisfiesIL11PostMergeRatio, SatisfiesIL13CanMerge,
    SatisfiesIL14Tiebreak, Tuple5Lt, Tuple5Eq]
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

noncomputable def TiebreakOrderContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idTiebreakOrder ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sPA, .scalar sLA, .scalar sNA, .scalar sHiA, .scalar sLoA,
         .scalar sPB, .scalar sLB, .scalar sNB, .scalar sHiB, .scalar sLoB] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sCode : ScalarVal,
          sCode.width = .i8 ∧ sCode.signed = false ∧ sCode.wf = true ∧
          SatisfiesIL14Tiebreak
            sPA.bits.toNat sLA.bits.toNat sNA.bits.toNat sHiA.bits.toNat sLoA.bits.toNat
            sPB.bits.toNat sLB.bits.toNat sNB.bits.toNat sHiB.bits.toNat sLoB.bits.toNat
            sCode.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sCode, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sCode, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  ShouldSplitContract p ∧
  CanReplayContract p ∧
  CrossShardExdevContract p ∧
  UnderQuarterContract p ∧
  MergePostRatioContract p ∧
  CanMergeAdjacentContract p ∧
  TiebreakOrderContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
