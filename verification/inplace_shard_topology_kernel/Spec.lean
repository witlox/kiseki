/-
  Declarative whole-crate Profile v1 specification (`lean-miri`-bridged `CrateTheorem`)
  for `crates/kiseki-control/src/shard_topology_kernel.rs` (6/6 bodies, `ADR-030`, `ADR-033`,
  `I-L10`, `I-L11`, `I-L12`, `I-L15`, `I-SF4`):
  1. `compute_initial_shards_u32`: exact `max(min(multiplier * active_nodes, cap), floor)`.
  2. `resolve_tenant_requested_shards`: rejects (`0`) above `max_shards`, else `max(req, min_shards)`.
  3. `ratio_floor_satisfied_milli`: exact integer ratio `nodes = 0 ∨ nodes * ratioMilli ≤ shards * 1000`.
  4. `prefer_leader_candidate`: strict lexicographic preference on `(leader_count, node_id)`.
  5. `key_in_shard_range_u64`: half-open `[start, end)` on interior shards, closed `[start, end]` on tail.
  6. `next_placement_backoff_secs`: exponential doubling clamped to `[floor, cap]`, never below `floor`.
-/
module
prelude
public import Init.Data.Nat.Lemmas
public import Trusted.MirSemantics

@[expose] public section

namespace Spec

open Trusted.MirAst Trusted.MirSemantics

def idInitialShards : String := "rust-path-v1::compute_initial_shards_u32"
def idTenantShards : String := "rust-path-v1::resolve_tenant_requested_shards"
def idRatioFloor : String := "rust-path-v1::ratio_floor_satisfied_milli"
def idPreferLeader : String := "rust-path-v1::prefer_leader_candidate"
def idKeyInRange : String := "rust-path-v1::key_in_shard_range_u64"
def idNextBackoff : String := "rust-path-v1::next_placement_backoff_secs"

def natMin (a b : Nat) : Nat := if a ≤ b then a else b
def natMax (a b : Nat) : Nat := if a ≤ b then b else a

def SatisfiesIL10InitialShards (mult nodes cap floor out : Nat) : Prop :=
  out = natMax (natMin (mult * nodes) cap) floor ∧
  (floor ≤ cap → floor ≤ out ∧ out ≤ cap)

def SatisfiesIL10TenantBounds (req minS maxS out : Nat) : Prop :=
  (maxS < req → out = 0) ∧
  (req ≤ maxS → out = natMax req minS)

def SatisfiesIL11RatioFloor (shards nodes ratioMilli : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (nodes = 0 ∨ nodes * ratioMilli ≤ shards * 1000)

def SatisfiesIL12PreferLeader (currId currCnt candId candCnt : Nat) (prefer : Bool) : Prop :=
  (prefer = true ↔ (candCnt < currCnt ∨ (candCnt = currCnt ∧ candId < currId))) ∧
  (currId = candId → currCnt = candCnt → prefer = false)

def SatisfiesKeyInRange (key start stop : Nat) (isLast ok : Bool) : Prop :=
  (isLast = false → (ok = true ↔ (start ≤ key ∧ key < stop))) ∧
  (isLast = true → (ok = true ↔ (start ≤ key ∧ key ≤ stop)))

def SatisfiesISF4Backoff (curr floor cap out : Nat) : Prop :=
  floor ≤ out ∧
  (floor ≤ cap → out ≤ cap ∧ out = natMax floor (natMin (2 * curr) cap)) ∧
  (cap < floor → out = floor)

theorem shard_topology_kernel_nonvacuous :
    SatisfiesIL10InitialShards 3 3 64 3 9 ∧
    SatisfiesIL10InitialShards 3 100 64 3 64 ∧
    SatisfiesIL10TenantBounds 80 4 64 0 ∧
    SatisfiesIL11RatioFloor 9 7 1500 false ∧
    SatisfiesIL11RatioFloor 6 4 1500 true ∧
    SatisfiesIL12PreferLeader 5 2 3 2 true ∧
    SatisfiesKeyInRange 10 10 20 false true ∧
    SatisfiesKeyInRange 20 10 20 false false ∧
    SatisfiesKeyInRange 20 10 20 true true ∧
    SatisfiesISF4Backoff 0 72 864 72 ∧
    SatisfiesISF4Backoff 500 72 864 864 := by
  dsimp only [SatisfiesIL10InitialShards, SatisfiesIL10TenantBounds, SatisfiesIL11RatioFloor,
    SatisfiesIL12PreferLeader, SatisfiesKeyInRange, SatisfiesISF4Backoff, natMin, natMax]
  refine ⟨by decide, by decide, by decide, by decide, by decide, by decide,
          by decide, by decide, by decide, by decide, by decide⟩

noncomputable def InitialShardsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idInitialShards ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sMult, .scalar sNodes, .scalar sCap, .scalar sFloor] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i32 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIL10InitialShards
            sMult.bits.toNat sNodes.bits.toNat sCap.bits.toNat sFloor.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def TenantBoundsContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idTenantShards ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sReq, .scalar sMin, .scalar sMax] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i32 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesIL10TenantBounds
            sReq.bits.toNat sMin.bits.toNat sMax.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def RatioFloorContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idRatioFloor ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sShards, .scalar sNodes, .scalar sMilli] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesIL11RatioFloor
            sShards.bits.toNat sNodes.bits.toNat sMilli.bits.toNat ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def PreferLeaderContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idPreferLeader ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurrId, .scalar sCurrCnt, .scalar sCandId, .scalar sCandCnt] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ prefer : Bool,
          SatisfiesIL12PreferLeader
            sCurrId.bits.toNat sCurrCnt.bits.toNat sCandId.bits.toNat sCandCnt.bits.toNat prefer ∧
          Behavior ep q (.returned ⟨.bool prefer, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool prefer, ⟨[]⟩⟩)
      | _ => False

noncomputable def KeyInRangeContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idKeyInRange ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sKey, .scalar sStart, .scalar sEnd, .bool isLast] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ ok : Bool,
          SatisfiesKeyInRange sKey.bits.toNat sStart.bits.toNat sEnd.bits.toNat isLast ok ∧
          Behavior ep q (.returned ⟨.bool ok, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.bool ok, ⟨[]⟩⟩)
      | _ => False

noncomputable def NextBackoffContract (p : Program) : Prop :=
  ∃ (defId : DefId) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies defId = some body ∧
    body.identity = idNextBackoff ∧
    ∀ (args : List Val),
      ValidEntryArgs body args →
      match args with
      | [.scalar sCurr, .scalar sFloor, .scalar sCap] =>
        let q : Query := { args := args }
        let ep := entryProgForBody p defId
        WellFormed ep q ∧ (¬ Diverges ep q) ∧
        ∃ sOut : ScalarVal,
          sOut.width = .i64 ∧ sOut.signed = false ∧ sOut.wf = true ∧
          SatisfiesISF4Backoff
            sCurr.bits.toNat sFloor.bits.toNat sCap.bits.toNat sOut.bits.toNat ∧
          Behavior ep q (.returned ⟨.scalar sOut, ⟨[]⟩⟩) ∧
          SatisfiesPost ep q (fun out => out = .returned ⟨.scalar sOut, ⟨[]⟩⟩)
      | _ => False

noncomputable def property (p : Program) : Prop :=
  InitialShardsContract p ∧
  TenantBoundsContract p ∧
  RatioFloorContract p ∧
  PreferLeaderContract p ∧
  KeyInRangeContract p ∧
  NextBackoffContract p

noncomputable def specs : Specs := ⟨fun _ _ => True, property⟩

end Spec

end
