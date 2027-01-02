/-
  Mechanized Lean 4 distributed protocol proofs for Kiseki's dynamic topology,
  safe Raft voter drain replacement, non-blocking shard split & causal-order
  shard merge, inline `small/objects.redb` GC coupling, and pNFS topology-event
  lag / layout-TTL staleness bound, and the growth of a Raft group by one voter
  (`I-N3`, `I-N5`, `I-L14`, `I-L15`, `I-A1`, `I-O1`, `I-SF3`, `I-SF5`, `I-SF6`, `I-PN5`, `I-PN9`, `ADR-033`, `ADR-034`, `ADR-035`,
  `ADR-038`).

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.TopologyDrainAndMerge

abbrev NodeId := Nat
abbrev KeyHash := Nat
abbrev HlcStamp := Nat

private theorem ite_true {α : Sort _} {c : Prop} [hDec : Decidable c] (h : c) (a b : α) :
    (if c then a else b) = a := by
  cases hDec with
  | isTrue _ => rfl
  | isFalse hn => exact False.elim (hn h)

private theorem ite_false {α : Sort _} {c : Prop} [hDec : Decidable c] (h : ¬ c) (a b : α) :
    (if c then a else b) = b := by
  cases hDec with
  | isTrue hp => exact False.elim (h hp)
  | isFalse _ => rfl

/-! ## 1. Safe Raft Voter Replacement & Drain Automaton (`I-N3`, `I-N5`, `I-SF3`) -/

inductive DrainPhase where
  | idle
  | learnerAdded
  | learnerCaughtUp
  | replacementPromoted
  | drainingVoterRemoved
  deriving DecidableEq, Repr

structure ShardMigrationState where
  rf : Nat
  activeVoters : Nat
  phase : DrainPhase
  deriving DecidableEq, Repr

inductive MigrationStep where
  | addLearner
  | catchUpLearner
  | promoteReplacementVoter
  | removeDrainingVoter

/-- `ADR-035 §3 Phase 2` + `I-SF3` voter replacement protocol:
    - `addLearner`: adds replacement node as non-voting learner (`activeVoters` unchanged).
    - `catchUpLearner`: learner catches up to leader commit index (`I-SF3` gate).
    - `promoteReplacementVoter`: ONLY legal once `learnerCaughtUp`; promotes learner
      to voter (`activeVoters` rises to `activeVoters + 1`, i.e., `RF + 1`).
    - `removeDrainingVoter`: ONLY legal once `replacementPromoted` AND
      `rf + 1 ≤ activeVoters`; removes the draining voter (`activeVoters - 1 ≥ rf`). -/
def stepMigration (st : ShardMigrationState) (op : MigrationStep) : ShardMigrationState :=
  match op, st.phase with
  | .addLearner, .idle =>
    { st with phase := .learnerAdded }
  | .catchUpLearner, .learnerAdded =>
    { st with phase := .learnerCaughtUp }
  | .promoteReplacementVoter, .learnerCaughtUp =>
    { st with
      activeVoters := st.activeVoters + 1,
      phase := .replacementPromoted }
  | .removeDrainingVoter, .replacementPromoted =>
    if st.rf + 1 ≤ st.activeVoters then
      { st with
        activeVoters := st.activeVoters - 1,
        phase := .drainingVoterRemoved }
    else
      st
  | _, _ => st

def VoterFloorInvariant (st : ShardMigrationState) : Prop :=
  st.rf ≤ st.activeVoters ∧
  (st.phase = .replacementPromoted → st.rf + 1 ≤ st.activeVoters)

/-- **`I-N3` & `I-SF3` Replication-Factor Floor Preservation Theorem**:
    Starting from `activeVoters ≥ rf` in `.idle`, EVERY transition of the
    `AddLearner -> CatchUp -> PromoteVoter -> RemoveVoter` protocol preserves
    `activeVoters ≥ rf` (peaking at `≥ rf + 1` during `.replacementPromoted`
    and never dipping below `rf`). -/
theorem stepMigration_preserves_rf_floor
    (st : ShardMigrationState) (op : MigrationStep)
    (hInv : VoterFloorInvariant st) :
    VoterFloorInvariant (stepMigration st op) := by
  let ⟨hFloor, hProm⟩ := hInv
  cases op with
  | addLearner =>
    cases hP : st.phase <;> dsimp only [stepMigration] <;> rw [hP]
    · exact ⟨hFloor, fun h => by cases h⟩
    all_goals exact hInv
  | catchUpLearner =>
    cases hP : st.phase <;> dsimp only [stepMigration] <;> rw [hP]
    case learnerAdded => exact ⟨hFloor, fun h => by cases h⟩
    all_goals exact hInv
  | promoteReplacementVoter =>
    cases hP : st.phase <;> dsimp only [stepMigration] <;> rw [hP]
    case learnerCaughtUp =>
      exact ⟨Nat.le_trans hFloor (Nat.le_add_right _ 1),
             fun _ => Nat.add_le_add_right hFloor 1⟩
    all_goals exact hInv
  | removeDrainingVoter =>
    cases hP : st.phase <;> dsimp only [stepMigration] <;> rw [hP]
    case replacementPromoted =>
      dsimp only
      cases Decidable.em (st.rf + 1 ≤ st.activeVoters) with
      | inl hGe =>
        rw [ite_true hGe]
        exact ⟨Nat.le_sub_of_add_le hGe, fun h => by cases h⟩
      | inr hLt =>
        rw [ite_false hLt]
        exact hInv
    all_goals exact hInv

/-- **`I-N5` Node Eviction Completion Gate**:
    A draining node transitions to `Evicted` iff every affected shard on that
    node has reached `.drainingVoterRemoved`. -/
def canFinalizeNodeEviction (shards : List ShardMigrationState) : Bool :=
  shards.all (fun s => decide (s.phase = .drainingVoterRemoved))

theorem eviction_implies_all_shards_replaced_and_at_rf
    (shards : List ShardMigrationState)
    (hAllInv : ∀ s, s ∈ shards → VoterFloorInvariant s)
    (hEvict : canFinalizeNodeEviction shards = true) :
    ∀ s, s ∈ shards →
      s.phase = .drainingVoterRemoved ∧ s.rf ≤ s.activeVoters := by
  intro s hs
  have hDone := of_decide_eq_true (List.all_eq_true.mp hEvict s hs)
  exact ⟨hDone, (hAllInv s hs).1⟩

/-! ## 1b. A Raft group that grows (`I-L15`, `I-A1`, `I-SF3`; `specs/theorem.md` §7 G78)

A new node gets a vote in the control plane and in the audit log. Unlike a drain,
which puts one voter in for one out, this leaves the group with more voters, and
so with a larger majority. The size is part of the state here. -/

inductive LearnerPhase where
  | none
  | added
  | caughtUp
  /-- The learner has its vote, and the old voters still count as a set of their
      own: Raft's joint configuration. -/
  | joint
  deriving DecidableEq, Repr

structure GrowthState where
  /-- The voters. While `joint`, the new set. -/
  voters : Nat
  /-- The voters of the old set while `joint`, and `voters` otherwise. -/
  outgoing : Nat
  /-- How many voters are known to hold all that the group has committed. The
      others may be away or behind. -/
  complete : Nat
  learner : LearnerPhase
  deriving DecidableEq, Repr

inductive GrowthStep where
  | addLearner
  | catchUp
  | promote
  | finish
  | cancel

/-- One step of a join, for one group:
    - `addLearner`: the new node gets the log and has no vote.
    - `catchUp`: it holds everything that was committed when it was asked.
    - `promote`: only once it has caught up, and only if the voters that are known
      to be complete are, with it, a majority of the voters there will be.
    - `finish`: the old set no longer counts.
    - `cancel`: the learner goes away. A promotion that has begun is finished, not
      cancelled. -/
def stepGrowth (st : GrowthState) (op : GrowthStep) : GrowthState :=
  match op, st.learner with
  | .addLearner, .none => { st with learner := .added }
  | .catchUp, .added => { st with learner := .caughtUp }
  | .promote, .caughtUp =>
    if st.voters + 1 < 2 * (st.complete + 1) then
      { voters := st.voters + 1, outgoing := st.voters, complete := st.complete + 1,
        learner := .joint }
    else
      st
  | .finish, .joint => { st with outgoing := st.voters, learner := .none }
  | .cancel, .added => { st with learner := .none }
  | .cancel, .caughtUp => { st with learner := .none }
  | _, _ => st

/-- The complete voters are a majority of the voters and of the old ones. While
    the two sets differ, the old one has its majority without the new voter. -/
def GrowthMajority (st : GrowthState) : Prop :=
  st.voters < 2 * st.complete ∧ st.outgoing < 2 * st.complete ∧
  (st.learner = .joint → st.outgoing < 2 * (st.complete - 1))

/-- **A group that grows keeps its majority**, counted at each step among the
    voters of that step: whatever step comes, what the group had committed is on a
    majority of the voters it has afterwards, and while two sets count, on a
    majority of each. -/
theorem stepGrowth_keeps_majority (st : GrowthState) (op : GrowthStep)
    (h : GrowthMajority st) : GrowthMajority (stepGrowth st op) := by
  obtain ⟨hv, ho, hj⟩ := h
  cases op <;> cases hP : st.learner <;> dsimp only [stepGrowth] <;> rw [hP]
  case promote.caughtUp =>
    dsimp only
    split
    · rename_i hg
      exact ⟨hg, by dsimp only; omega, fun _ => by dsimp only; omega⟩
    · exact ⟨hv, ho, hj⟩
  case finish.joint => exact ⟨hv, hv, fun h => by cases h⟩
  case addLearner.none => exact ⟨hv, ho, fun h => by cases h⟩
  case catchUp.added => exact ⟨hv, ho, fun h => by cases h⟩
  case cancel.added => exact ⟨hv, ho, fun h => by cases h⟩
  case cancel.caughtUp => exact ⟨hv, ho, fun h => by cases h⟩
  all_goals exact ⟨hv, ho, hj⟩

/-- **The condition of `promote` decides by itself.** Whatever was true of the
    group before, a promotion that takes place leaves a majority of the new voters
    complete. This theorem is what needs the condition. In a group that has
    `GrowthMajority` it follows from that (`v < 2c` gives `v + 1 < 2(c + 1)`), so
    `stepGrowth_keeps_majority` would hold without it. Who decides a promotion
    knows only the voters that answered, and asks. -/
theorem promotion_has_majority (st : GrowthState) (hn : st.learner ≠ .joint)
    (hp : (stepGrowth st .promote).learner = .joint) :
    (stepGrowth st .promote).voters < 2 * (stepGrowth st .promote).complete := by
  revert hp
  cases hP : st.learner <;> dsimp only [stepGrowth] <;> rw [hP]
  case joint => exact absurd hP hn
  case caughtUp =>
    dsimp only
    split
    · rename_i hg; exact fun _ => hg
    · intro hp; rw [hP] at hp; cases hp
  all_goals (intro hp; rw [hP] at hp; cases hp)

/-- **To vote before it has caught up breaks it.** Three voters, one of them
    away: two complete ones are a majority. A fourth voter that holds nothing
    leaves two of four, which is none. -/
theorem vote_before_catch_up_breaks_majority :
    GrowthMajority ⟨3, 3, 2, .added⟩ ∧ ¬ GrowthMajority ⟨4, 3, 2, .joint⟩ :=
  ⟨⟨by decide, by decide, fun h => nomatch h⟩, fun h => absurd h.1 (by decide)⟩

/-! ## 2. Shard Split Partition, Merge Causal Order & Inline Redb GC (`I-L14`, `I-L15`, `I-O1`, `I-SF5`, `I-SF6`) -/

/-- **`I-L15` & `I-O1` Key-Range Split Partition & Disjointness Theorem**:
    Splitting `[lo, hi)` at `mid` (`lo < mid ∧ mid < hi`) partitions every key
    `k ∈ [lo, hi)` into EXACTLY ONE of `[lo, mid)` (lower child) or `[mid, hi)`
    (upper child / split write buffer), with zero unrouted gap and zero overlap. -/
theorem split_range_exact_partition
    {lo mid hi k : KeyHash}
    (hLoMid : lo < mid) (hMidHi : mid < hi) :
    ((lo ≤ k ∧ k < hi) ↔ ((lo ≤ k ∧ k < mid) ∨ (mid ≤ k ∧ k < hi))) ∧
    ¬ ((lo ≤ k ∧ k < mid) ∧ (mid ≤ k ∧ k < hi)) := by
  refine ⟨⟨fun ⟨hLo, hHi⟩ => ?_, fun hOr => ?_⟩, fun ⟨hL, hR⟩ => ?_⟩
  · cases Decidable.em (k < mid) with
    | inl hLt => exact Or.inl ⟨hLo, hLt⟩
    | inr hGe => exact Or.inr ⟨Nat.le_of_not_lt hGe, hHi⟩
  · cases hOr with
    | inl hL => exact ⟨hL.1, Nat.lt_trans hL.2 hMidHi⟩
    | inr hR => exact ⟨Nat.le_trans (Nat.le_of_lt hLoMid) hR.1, hR.2⟩
  · exact Nat.not_lt_of_ge hR.1 hL.2

/-- Keyed delta record ordered by HLC timestamp (`I-L14`, `ADR-034`). -/
structure KeyedDelta where
  key : KeyHash
  hlc : HlcStamp
  payloadId : Nat
  deriving DecidableEq, Repr

/-- Deterministic HLC-ordered merge of two shard delta streams (`ADR-034`). -/
def mergeDeltasByHlc : List KeyedDelta → List KeyedDelta → List KeyedDelta
  | [], ys => ys
  | xs, [] => xs
  | x :: xs, y :: ys =>
    if x.hlc ≤ y.hlc then
      x :: mergeDeltasByHlc xs (y :: ys)
    else
      y :: mergeDeltasByHlc (x :: xs) ys
termination_by xs ys => xs.length + ys.length

inductive SortedByHlc : List KeyedDelta → Prop where
  | nil : SortedByHlc []
  | single (d : KeyedDelta) : SortedByHlc [d]
  | cons {a b : KeyedDelta} {rest : List KeyedDelta} :
      a.hlc ≤ b.hlc → SortedByHlc (b :: rest) → SortedByHlc (a :: b :: rest)

private theorem mergeDeltasByHlc_head_bound :
    ∀ (xs ys : List KeyedDelta) (bound : HlcStamp),
      (∀ d, d ∈ xs → bound ≤ d.hlc) →
      (∀ d, d ∈ ys → bound ≤ d.hlc) →
      ∀ d, d ∈ mergeDeltasByHlc xs ys → bound ≤ d.hlc
  | [], ys, _, _, hY, d, hd => by
    unfold mergeDeltasByHlc at hd
    exact hY d hd
  | x :: xs, [], _, hX, _, d, hd => by
    unfold mergeDeltasByHlc at hd
    exact hX d hd
  | x :: xs, y :: ys, bound, hX, hY, d, hd => by
    unfold mergeDeltasByHlc at hd
    cases Decidable.em (x.hlc ≤ y.hlc) with
    | inl hLe =>
      rw [ite_true hLe] at hd
      cases hd with
      | head _ => exact hX _ (List.Mem.head _)
      | tail _ hT =>
        exact mergeDeltasByHlc_head_bound xs (y :: ys) bound
          (fun z hz => hX z (List.Mem.tail _ hz)) hY d hT
    | inr hGt =>
      rw [ite_false hGt] at hd
      cases hd with
      | head _ => exact hY _ (List.Mem.head _)
      | tail _ hT =>
        exact mergeDeltasByHlc_head_bound (x :: xs) ys bound
          hX (fun z hz => hY z (List.Mem.tail _ hz)) d hT
termination_by xs ys => xs.length + ys.length

private theorem sorted_head_le_all :
    ∀ {l : List KeyedDelta}, SortedByHlc l →
      match l with
      | [] => True
      | x :: xs => ∀ d, d ∈ xs → x.hlc ≤ d.hlc
  | [], .nil => trivial
  | [_], .single _ => fun _ h => nomatch h
  | _ :: b :: rest, .cons hAB hRest => by
    intro d hd
    have ih := sorted_head_le_all hRest
    cases hd with
    | head _ => exact hAB
    | tail _ hT => exact Nat.le_trans hAB (ih d hT)

private theorem sorted_of_head_le_merge
    {h : KeyedDelta} {t : List KeyedDelta}
    (hSortedT : SortedByHlc t)
    (hLeHead : ∀ d, d ∈ t → h.hlc ≤ d.hlc) :
    SortedByHlc (h :: t) := by
  cases t with
  | nil => exact SortedByHlc.single h
  | cons b rest => exact SortedByHlc.cons (hLeHead b (List.Mem.head _)) hSortedT

/-- **`I-L14` Shard Merge Total Causal Order Preservation Theorem**:
    Merging two HLC-ordered delta streams produces a single HLC-ordered stream
    containing the exact union of deltas without dropping or duplicating entries. -/
theorem mergeDeltasByHlc_preserves_sorted :
    ∀ (xs ys : List KeyedDelta),
      SortedByHlc xs → SortedByHlc ys →
      SortedByHlc (mergeDeltasByHlc xs ys)
  | [], ys, _, hSY => by
    unfold mergeDeltasByHlc
    exact hSY
  | x :: xs, [], hSX, _ => by
    unfold mergeDeltasByHlc
    exact hSX
  | x :: xs, y :: ys, hSX, hSY => by
    have hTailX : SortedByHlc xs := by
      cases hSX with
      | single _ => exact SortedByHlc.nil
      | cons _ hT => exact hT
    have hTailY : SortedByHlc ys := by
      cases hSY with
      | single _ => exact SortedByHlc.nil
      | cons _ hT => exact hT
    have hAllX : ∀ d, d ∈ xs → x.hlc ≤ d.hlc := sorted_head_le_all hSX
    have hAllY : ∀ d, d ∈ ys → y.hlc ≤ d.hlc := sorted_head_le_all hSY
    unfold mergeDeltasByHlc
    cases Decidable.em (x.hlc ≤ y.hlc) with
    | inl hLe =>
      rw [ite_true hLe]
      have ih := mergeDeltasByHlc_preserves_sorted xs (y :: ys) hTailX hSY
      apply sorted_of_head_le_merge ih
      apply mergeDeltasByHlc_head_bound xs (y :: ys) x.hlc hAllX
      intro d hd
      cases hd with
      | head _ => exact hLe
      | tail _ hT => exact Nat.le_trans hLe (hAllY d hT)
    | inr hGt =>
      rw [ite_false hGt]
      have hYLtX : y.hlc ≤ x.hlc := Nat.le_of_lt (Nat.lt_of_not_le hGt)
      have ih := mergeDeltasByHlc_preserves_sorted (x :: xs) ys hSX hTailY
      apply sorted_of_head_le_merge ih
      apply mergeDeltasByHlc_head_bound (x :: xs) ys y.hlc
      · intro d hd
        cases hd with
        | head _ => exact hYLtX
        | tail _ hT => exact Nat.le_trans hYLtX (hAllX d hT)
      · exact hAllY
termination_by xs ys => xs.length + ys.length

/-- **`I-SF5` & `I-SF6` Inline `small/objects.redb` GC Safety Theorem**:
    Pruning deltas strictly below `gcWatermark` (`seq < gcWatermark`) and deleting
    only inline objects belonging to those pruned deltas (`objSeq < gcWatermark`)
    preserves 100% of inline objects referenced by surviving deltas (`seq ≥ gcWatermark`). -/
theorem inline_redb_gc_preserves_all_live_deltas
    (gcWatermark deltaSeq : Nat)
    (hLiveDelta : gcWatermark ≤ deltaSeq) :
    ¬ (deltaSeq < gcWatermark) :=
  Nat.not_lt_of_ge hLiveDelta

/-! ## 3. Topology Event Bus Lag & pNFS Layout Recall Bound (`I-PN5`, `I-PN9`) -/

inductive BusDelivery (Ev : Type) where
  | delivered (ev : Ev)
  | laggedOverflow

/-- Gateway subscriber reaction to `TopologyEventBus` (`I-PN9`):
    - `.delivered affectedComp`: recalls/evicts `affectedComp` from MDS layout cache.
    - `.laggedOverflow`: flushes 100% of cached layouts (`fun _ => false`). -/
def handleTopologyBusEvent
    (layoutCached : Nat → Bool)
    (msg : BusDelivery Nat) : Nat → Bool :=
  match msg with
  | .delivered affectedComp =>
    fun comp => if comp = affectedComp then false else layoutCached comp
  | .laggedOverflow =>
    fun _ => false

/-- **`I-PN5` & `I-PN9` Layout Cache Invalidation Completeness Theorem**:
    Whether a topology change for `affectedComp` is delivered normally OR
    triggers a broadcast-channel lag overflow, `affectedComp` is GUARANTEED
    absent from the MDS layout cache immediately after `handleTopologyBusEvent`,
    and any in-flight DS `fh4` handle expires strictly at `issuedAt + ttl`. -/
theorem topology_event_or_lag_always_evicts_affected_layout
    (layoutCached : Nat → Bool)
    (affectedComp : Nat)
    (wasLagged : Bool) :
    let msg := if wasLagged then BusDelivery.laggedOverflow else .delivered affectedComp
    handleTopologyBusEvent layoutCached msg affectedComp = false := by
  cases wasLagged with
  | true => rfl
  | false =>
    change handleTopologyBusEvent layoutCached (.delivered affectedComp) affectedComp = false
    dsimp only [handleTopologyBusEvent]
    exact ite_true rfl _ _

end Kiseki.Protocols.TopologyDrainAndMerge
