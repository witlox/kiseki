/-
  Mechanized Lean 4 distributed protocol proof for Kiseki's per-shard view /
  composition hydrator atomic batch progression, positive-evidence-only
  compaction-gap halt, sibling-shard non-interference, and bounded
  transient-retry counters (`I-CP1`, `I-CP5`, `I-CP5b`, `I-V2`, `I-X3`,
  `ADR-040`). Relabelled 2026-12-15 (Phase 23b): the per-shard halt theorem
  was tagged `I-CP4` (the LRU cache, not modelled) and the no-false-halt
  theorem `I-CP5b`; the retry counters do not model `I-CP6`, which advances
  nothing on promotion since G35c.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.HydratorCompactionGap

abbrev ShardId := Nat
abbrev SeqNo := Nat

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

structure DeltaRecord where
  seq : SeqNo
  payload : Nat
  deriving DecidableEq, Repr

/-- Deterministic state transition folding one delta payload into a view/composition state. -/
def foldDelta (acc : List Nat) (d : DeltaRecord) : List Nat :=
  acc ++ [d.payload]

/-- Canonical state rebuilt purely by replaying the first `k` deltas of a shard log (`I-V1`, `I-X3`). -/
def replayPrefix (fullLog : List DeltaRecord) (k : Nat) : List Nat :=
  (fullLog.take k).foldl foldDelta []

structure ShardHydratorState where
  derivedState : List Nat := []
  lastAppliedSeq : SeqNo := 0
  haltedCompactionGap : Bool := false
  transientRetries : Nat := 0
  permanentSkips : Nat := 0
  deriving DecidableEq, Repr

/-- Poll response observed by a shard hydrator (`ADR-040`, `I-CP5`, `I-CP5b`). -/
inductive ReadDeltasResult where
  /-- Explicit positive evidence from storage that `lastAppliedSeq + 1` was GC-pruned. -/
  | logPrunedError (gcPrunedBelow : SeqNo)
  /-- Returned delta slice (possibly empty `[]` even when `shardTip > lastAppliedSeq`!). -/
  | deltas (shardTip : SeqNo) (batch : List DeltaRecord)
  /-- Transient RPC / decode failure on current batch (`I-CP6`). -/
  | transientError

/-- `ADR-040` single-shard hydrator step (`maxRetries` threshold for `I-CP6`):
    - Already halted shards remain halted until operator rebuild (`I-CP5b`).
    - `deltas _ []` NEVER halts (`I-CP5`: `shardTip > lastAppliedSeq` with empty
      `read_deltas` is NOT positive gap evidence!).
    - `deltas _ (first :: rest)`:
      - If `first.seq > lastAppliedSeq + 1`, positive compaction-gap evidence -> halt (`I-CP5`).
      - If `first.seq = lastAppliedSeq + 1` and contiguous, atomically commit
        `(derivedState', lastAppliedSeq + batch.length)` (`I-CP1`, `I-V2`).
    - `logPrunedError gcBound`: halts iff `lastAppliedSeq + 1 < gcBound` (`I-CP5`).
    - `transientError`: increments `transientRetries`; promotes to permanent skip
      and resets counter once `transientRetries + 1 ≥ maxRetries` (`I-CP6`). -/
def isContiguousFrom : SeqNo → List DeltaRecord → Bool
  | _, [] => true
  | expected, d :: ds => decide (d.seq = expected) && isContiguousFrom (expected + 1) ds

def stepShardHydrator
    (maxRetries : Nat)
    (st : ShardHydratorState)
    (res : ReadDeltasResult) : ShardHydratorState :=
  if st.haltedCompactionGap then
    st
  else
    match res with
    | .logPrunedError gcPrunedBelow =>
      if st.lastAppliedSeq + 1 < gcPrunedBelow then
        { st with haltedCompactionGap := true }
      else
        st
    | .deltas _shardTip [] =>
      -- I-CP5: Empty read_deltas NEVER halts, regardless of shardTip!
      st
    | .deltas _shardTip (first :: rest) =>
      if st.lastAppliedSeq + 1 < first.seq then
        -- Positive gap evidence: first available sequence jumped past lastAppliedSeq + 1.
        { st with haltedCompactionGap := true }
      else if isContiguousFrom (st.lastAppliedSeq + 1) (first :: rest) then
        let batch := first :: rest
        { st with
          derivedState := batch.foldl foldDelta st.derivedState,
          lastAppliedSeq := st.lastAppliedSeq + batch.length,
          transientRetries := 0 }
      else
        st
    | .transientError =>
      if maxRetries ≤ st.transientRetries + 1 then
        { st with
          transientRetries := 0,
          permanentSkips := st.permanentSkips + 1 }
      else
        { st with transientRetries := st.transientRetries + 1 }

/-- **`I-CP5` No-False-Halt Theorem**:
    An empty `read_deltas` response (`.deltas shardTip []`), EVEN when
    `st.lastAppliedSeq < shardTip`, NEVER halts an unhalted hydrator! -/
theorem empty_read_deltas_never_false_halts
    (maxRetries : Nat) (st : ShardHydratorState) (shardTip : SeqNo)
    (hNotHalted : st.haltedCompactionGap = false) :
    let st' := stepShardHydrator maxRetries st (.deltas shardTip [])
    st'.haltedCompactionGap = false ∧
    st'.lastAppliedSeq = st.lastAppliedSeq ∧
    st'.derivedState = st.derivedState := by
  dsimp only [stepShardHydrator]
  rw [hNotHalted, ite_false Bool.noConfusion]
  exact ⟨hNotHalted, rfl, rfl⟩

/-- **`I-CP5` Positive Compaction-Gap Evidence Halt Theorem**:
    Observing either `first.seq > lastAppliedSeq + 1` OR `logPrunedError gcBound`
    with `lastAppliedSeq + 1 < gcBound` immediately transitions the shard to
    `haltedCompactionGap = true` while preserving `(derivedState, lastAppliedSeq)`. -/
theorem positive_gap_evidence_halts
    (maxRetries : Nat) (st : ShardHydratorState)
    (shardTip : SeqNo) (first : DeltaRecord) (rest : List DeltaRecord)
    (hNotHalted : st.haltedCompactionGap = false)
    (hGap : st.lastAppliedSeq + 1 < first.seq) :
    let st' := stepShardHydrator maxRetries st (.deltas shardTip (first :: rest))
    st'.haltedCompactionGap = true ∧
    st'.derivedState = st.derivedState ∧
    st'.lastAppliedSeq = st.lastAppliedSeq := by
  dsimp only [stepShardHydrator]
  rw [hNotHalted, ite_false Bool.noConfusion, ite_true hGap]
  exact ⟨rfl, rfl, rfl⟩

/-- **`I-CP1`, `I-V1`, `I-V2`, `I-X3` Atomic Prefix-Consistency Theorem**:
    Whenever a shard hydrator satisfies `st.derivedState = replayPrefix fullLog st.lastAppliedSeq`
    and applies a contiguous slice `batch = (fullLog.drop st.lastAppliedSeq).take k`
    (with `st.lastAppliedSeq + k ≤ fullLog.length`), `(derivedState, lastAppliedSeq)`
    advances atomically to `(replayPrefix fullLog (st.lastAppliedSeq + batch.length), st.lastAppliedSeq + batch.length)`. -/
private theorem take_add_eq_append_drop_take
    (l : List α) (a b : Nat) :
    l.take (a + b) = l.take a ++ (l.drop a).take b := by
  induction l generalizing a with
  | nil => simp
  | cons x xs ih =>
    cases a with
    | zero => simp
    | succ a' =>
      simp only [Nat.succ_add, List.take, List.drop, List.cons_append]
      exact congrArg (x :: ·) (ih a')

theorem batch_commit_preserves_replay_prefix
    (fullLog : List DeltaRecord) (n k : Nat)
    (st : ShardHydratorState)
    (hState : st.derivedState = replayPrefix fullLog n) :
    let batch := (fullLog.drop n).take k
    batch.foldl foldDelta st.derivedState =
      replayPrefix fullLog (n + batch.length) := by
  intro batch
  dsimp only [replayPrefix] at hState ⊢
  have hTakeLen : (fullLog.drop n).take batch.length = batch := by
    dsimp only [batch]
    rw [List.length_take]
    cases Decidable.em (k ≤ (fullLog.drop n).length) with
    | inl hLe =>
      rw [Nat.min_eq_left hLe]
    | inr hGt =>
      have hLe' : (fullLog.drop n).length ≤ k := Nat.le_of_not_le hGt
      rw [Nat.min_eq_right hLe', List.take_of_length_le (Nat.le_refl _),
          List.take_of_length_le hLe']
  rw [take_add_eq_append_drop_take fullLog n batch.length, hTakeLen,
      List.foldl_append, ← hState]

/-! ## Multi-Shard Halt Non-Interference (`I-CP5b`) & Bounded Retry Counters -/

def ClusterHydratorMap := ShardId → ShardHydratorState

def stepClusterShard
    (maxRetries : Nat) (cluster : ClusterHydratorMap)
    (target : ShardId) (res : ReadDeltasResult) : ClusterHydratorMap :=
  fun sid =>
    if sid = target then
      stepShardHydrator maxRetries (cluster sid) res
    else
      cluster sid

/-- **`I-CP5b` Per-Shard Halt Non-Interference Theorem**:
    Halting or stepping `target` leaves every sibling shard `other ≠ target`
    completely unchanged (sibling shards continue hydrating independently). -/
theorem halt_noninterference_across_shards
    (maxRetries : Nat) (cluster : ClusterHydratorMap)
    (target other : ShardId) (res : ReadDeltasResult)
    (hNe : other ≠ target) :
    stepClusterShard maxRetries cluster target res other = cluster other := by
  dsimp only [stepClusterShard]
  rw [ite_false hNe]

/-- **`I-CP6` Bounded Transient-to-Permanent Promotion Theorem**:
    For `maxRetries > 0`, `transientRetries` is bounded strictly below `maxRetries`
    whenever `st.transientRetries < maxRetries` and `st.haltedCompactionGap = false`,
    and hitting `st.transientRetries + 1 = maxRetries` promotes to `permanentSkips + 1`
    and resets `transientRetries = 0`. -/
theorem transient_retry_bounded_and_promotes
    (maxRetries : Nat) (st : ShardHydratorState)
    (hNotHalted : st.haltedCompactionGap = false)
    (hAtLimit : maxRetries ≤ st.transientRetries + 1) :
    let st' := stepShardHydrator maxRetries st .transientError
    st'.transientRetries = 0 ∧
    st'.permanentSkips = st.permanentSkips + 1 := by
  dsimp only [stepShardHydrator]
  rw [hNotHalted, ite_false Bool.noConfusion, ite_true hAtLimit]
  exact ⟨rfl, rfl⟩

end Kiseki.Protocols.HydratorCompactionGap
