/-
  Phase 23b, rule 6: bridge for `HydratorCompactionGap.lean`.

  `specs/theorem.md` §5 gives the module's claims these roles: `I-X3`,
  `I-V1` (T); `I-V2` (R); `I-CP1`, `I-CP6` (ρ→`I-X3`); `I-CP4`, `I-CP5`,
  `I-CP5b` (ρ→`I-V2`).

  **The refinement map.** A module trace is a cluster of per-shard
  hydrators (`ClusterHydratorMap`) stepped by the module's own
  `stepClusterShard`, one `read_deltas` reply per step. The module's
  `fullLog` is mapped onto the abstract **ghost** log `L_s` (D2), which keeps
  every committed delta including those pruned below `b`. That is why the
  module's immutable `fullLog` (`theorem.md` §8) does not block this bridge:
  physical pruning shows up only in what storage *returns* — a reply that
  starts past `last_applied + 1`, or `logPrunedError` — and the ghost log is
  unaffected by it. The bridge also lets the log grow between steps
  (append-only), so the module's fixed `fullLog` is one instant of it.

  Payloads are opaque in the module. `decode : Nat → Delta` reads a payload
  as an abstract delta; every theorem here holds for every `decode`.

  Two maps, because the module's hydrator output is read two ways:

  * `viewExec` — the hydrator is a **derived store** at watermark
    `last_applied_seq` (a view, D9). Target: the view conjunct of `I_V2`.
  * `baseExec` — the hydrator output is the **composition store** of its
    shard. `theorem.md` D4/D15 make the composition store `κ_s,b`, so its
    watermark *is* `b`: `b := last_applied_seq`. The reference system's
    `Shard.pruneTo` (fold `L[b..b']` into `cstore`, set `b := b'`) is
    exactly the module's batch commit. Target: `I_X3`.

  Two facts about storage are hypotheses (`Trace.Valid`), not consequences
  of the module: entries are numbered `seq = position + 1`, and a
  `deltas` reply is a contiguous run of the log. Without the second, a
  contiguous-looking reply of foreign deltas would be applied, and no
  hydrator logic can detect that.

  Not bridged here, with reasons in the Phase 23b bridge report:
  `I-V1` (the module has no boundary `b`; every map sets it by fiat, so
  `b ≤ w` would hold by construction); `I-CP4` (the module's theorem with
  that label is per-shard halt non-interference, which is `I-CP5b`'s rule —
  `I-CP4` is the read-path LRU cache); `I-CP6` (its module theorem concludes
  only retry counters, and the row's "promote to permanent skip **and
  advance**" is not modelled — `advance_without_apply_breaks_refinement`
  shows that advance cannot satisfy `I_X3` under this map).

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import HydratorCompactionGap

namespace Kiseki.Theorem.BridgeHydratorCompactionGap

open Kiseki.Theorem
open Kiseki.Protocols.HydratorCompactionGap (DeltaRecord foldDelta replayPrefix
  ShardHydratorState ReadDeltasResult stepShardHydrator isContiguousFrom
  ClusterHydratorMap stepClusterShard)

/-! ## Storage hypotheses -/

/-- Storage numbers its log: the entry at position `i` has sequence `i + 1`. -/
def SeqNumbered (log : List DeltaRecord) : Prop :=
  ∀ i d r, log.drop i = d :: r → d.seq = i + 1

/-- A `read_deltas` reply is a contiguous run of the log. A pulled shard
    base is the replay of a prefix of the log (ADR-040 §D6.2: the voter that
    serves it is caught up to `p`). `logPrunedError` and `transientError`
    carry no deltas, so nothing is required of them. -/
def Honest (log : List DeltaRecord) : ReadDeltasResult → Prop
  | .deltas _ batch => ∃ j k, batch = (log.drop j).take k
  | .baseInstalled p base => base = replayPrefix log p ∧ p ≤ log.length
  | _ => True

/-- The module invariant the bridge carries: the derived state is the replay
    of the log prefix up to `last_applied_seq`, which lies inside the log. -/
def Consistent (log : List DeltaRecord) (st : ShardHydratorState) : Prop :=
  st.derivedState = replayPrefix log st.lastAppliedSeq ∧ st.lastAppliedSeq ≤ log.length

/-! ## List facts -/

theorem head_of_drop_take {α : Type} (l : List α) (j k : Nat) (a : α) (r : List α)
    (h : (l.drop j).take k = a :: r) : ∃ r', l.drop j = a :: r' := by
  cases hd : l.drop j with
  | nil => rw [hd] at h; cases k <;> exact nomatch h
  | cons b r' =>
    rw [hd] at h
    cases k with
    | zero => exact nomatch h
    | succ k =>
      injection h with h1 _
      exact ⟨r', by rw [h1]⟩

theorem foldl_foldDelta (L : List DeltaRecord) :
    ∀ acc, L.foldl foldDelta acc = acc ++ L.map DeltaRecord.payload := by
  induction L with
  | nil => intro acc; exact (List.append_nil acc).symm
  | cons d L ih =>
    intro acc
    show L.foldl foldDelta (acc ++ [d.payload]) = acc ++ (d.payload :: L.map DeltaRecord.payload)
    rw [ih, List.append_assoc]
    rfl

/-- A prefix of the log fixes the replay of every position inside it. -/
theorem replayPrefix_of_prefix (log log' : List DeltaRecord) (n : Nat)
    (hp : log <+: log') (hn : n ≤ log.length) :
    replayPrefix log' n = replayPrefix log n := by
  obtain ⟨m, rfl⟩ := hp
  unfold replayPrefix
  rw [List.take_append_of_le_length hn]

/-! ## The abstraction of payloads -/

def toDelta (decode : Nat → Delta) (d : DeltaRecord) : Delta := decode d.payload

/-- `α` for a hydrator's derived state: fold the decoded payloads. -/
def absState (decode : Nat → Delta) (ps : List Nat) : State :=
  fold State.empty (ps.map decode)

theorem absState_replayPrefix (decode : Nat → Delta) (log : List DeltaRecord) (n : Nat) :
    absState decode (replayPrefix log n) =
      fold State.empty ((log.map (toDelta decode)).take n) := by
  unfold absState replayPrefix
  rw [foldl_foldDelta, List.nil_append, List.map_map, ← List.map_take]
  rfl

/-! ## One step preserves `Consistent` — from the module's theorems -/

theorem contiguous_head (n : Nat) (first : DeltaRecord) (rest : List DeltaRecord)
    (h : isContiguousFrom n (first :: rest) = true) : first.seq = n := by
  have h' : (decide (first.seq = n) && isContiguousFrom (n + 1) rest) = true := h
  rw [Bool.and_eq_true] at h'
  exact of_decide_eq_true h'.1

/-- **One hydrator step keeps the derived state the replay of a log prefix.**
    Each branch is carried by a module theorem: an empty reply by
    `empty_read_deltas_never_false_halts` (`I-CP5`'s no-false-halt), a reply
    that starts past `last_applied + 1` by `positive_gap_evidence_halts`
    (`I-CP5`), a contiguous reply by `batch_commit_preserves_replay_prefix`
    (`I-CP1`). -/
theorem step_preserves_consistent (maxRetries : Nat) (log : List DeltaRecord)
    (st : ShardHydratorState) (res : ReadDeltasResult)
    (hNum : SeqNumbered log) (hRes : Honest log res) (hC : Consistent log st) :
    Consistent log (stepShardHydrator maxRetries st res) := by
  cases hH : st.haltedCompactionGap with
  | true =>
    cases res with
    | baseInstalled p base =>
      -- ADR-040 §D6.2: the install is the replay up to `p`, inside the log.
      unfold stepShardHydrator
      rw [hH, ite_eq_left rfl]
      dsimp only
      cases Nat.decLe st.lastAppliedSeq p with
      | isTrue h => rw [ite_eq_left h]; exact ⟨hRes.1, hRes.2⟩
      | isFalse h => rw [ite_eq_right h]; exact hC
    | logPrunedError g =>
      have : stepShardHydrator maxRetries st (.logPrunedError g) = st := by
        unfold stepShardHydrator; rw [hH, ite_eq_left rfl]
      rw [this]; exact hC
    | deltas tip batch =>
      have : stepShardHydrator maxRetries st (.deltas tip batch) = st := by
        unfold stepShardHydrator; rw [hH, ite_eq_left rfl]
      rw [this]; exact hC
    | transientError =>
      have : stepShardHydrator maxRetries st .transientError = st := by
        unfold stepShardHydrator; rw [hH, ite_eq_left rfl]
      rw [this]; exact hC
  | false =>
    cases res with
    | logPrunedError g =>
      unfold stepShardHydrator
      rw [hH, ite_eq_right Bool.false_ne_true]
      dsimp only
      cases Nat.decLt (st.lastAppliedSeq + 1) g with
      | isTrue h => rw [ite_eq_left h]; exact hC
      | isFalse h => rw [ite_eq_right h]; exact hC
    | transientError =>
      -- `I-CP6`: a transient error never moves the state or `last_applied`.
      have h := Kiseki.Protocols.HydratorCompactionGap.transient_error_alarms_and_never_advances
        maxRetries st hH
      exact ⟨by rw [h.2.1, h.1]; exact hC.1, by rw [h.1]; exact hC.2⟩
    | baseInstalled p base =>
      have : stepShardHydrator maxRetries st (.baseInstalled p base) = st := by
        unfold stepShardHydrator; rw [hH, ite_eq_right Bool.false_ne_true]
      rw [this]; exact hC
    | deltas tip batch =>
      cases batch with
      | nil =>
        have h := Kiseki.Protocols.HydratorCompactionGap.empty_read_deltas_never_false_halts
          maxRetries st tip hH
        exact ⟨by rw [h.2.2, h.2.1]; exact hC.1, by rw [h.2.1]; exact hC.2⟩
      | cons first rest =>
        cases Nat.decLt (st.lastAppliedSeq + 1) first.seq with
        | isTrue hGap =>
          have h := Kiseki.Protocols.HydratorCompactionGap.positive_gap_evidence_halts
            maxRetries st tip first rest hH hGap
          exact ⟨by rw [h.2.1, h.2.2]; exact hC.1, by rw [h.2.2]; exact hC.2⟩
        | isFalse hNoGap =>
          cases hCont : isContiguousFrom (st.lastAppliedSeq + 1) (first :: rest) with
          | false =>
            have : stepShardHydrator maxRetries st (.deltas tip (first :: rest)) = st := by
              unfold stepShardHydrator
              rw [hH, ite_eq_right Bool.false_ne_true]
              dsimp only
              rw [ite_eq_right hNoGap, hCont, ite_eq_right Bool.false_ne_true]
            rw [this]; exact hC
          | true =>
            -- The reply is the log run that starts exactly at `last_applied`.
            obtain ⟨j, k, hb⟩ := hRes
            obtain ⟨r', hd⟩ := head_of_drop_take log j k first rest hb.symm
            have hj : j = st.lastAppliedSeq := by
              have e1 : @Eq Nat first.seq (j + 1) := hNum j first r' hd
              have e2 : @Eq Nat first.seq (st.lastAppliedSeq + 1) := contiguous_head _ first rest hCont
              omega
            subst hj
            have hStep : stepShardHydrator maxRetries st (.deltas tip (first :: rest)) =
                { st with
                  derivedState := (first :: rest).foldl foldDelta st.derivedState,
                  lastAppliedSeq := st.lastAppliedSeq + (first :: rest).length,
                  transientRetries := 0,
                  stalled := false } := by
              unfold stepShardHydrator
              rw [hH, ite_eq_right Bool.false_ne_true]
              dsimp only
              rw [ite_eq_right hNoGap, hCont, ite_eq_left rfl]
            rw [hStep]
            have hCommit :=
              Kiseki.Protocols.HydratorCompactionGap.batch_commit_preserves_replay_prefix
                log st.lastAppliedSeq k st hC.1
            rw [← hb] at hCommit
            refine ⟨hCommit, ?_⟩
            show st.lastAppliedSeq + (first :: rest).length ≤ log.length
            rw [hb, List.length_take, List.length_drop]
            have hm : min k (log.length - st.lastAppliedSeq) ≤ log.length - st.lastAppliedSeq :=
              Nat.min_le_right _ _
            exact Nat.le_trans (Nat.add_le_add_left hm _)
              (Nat.le_of_eq (Nat.add_sub_of_le hC.2))

theorem consistent_of_prefix (log log' : List DeltaRecord) (st : ShardHydratorState)
    (hC : Consistent log st) (hp : log <+: log') : Consistent log' st :=
  ⟨by rw [replayPrefix_of_prefix log log' _ hp hC.2]; exact hC.1,
   Nat.le_trans hC.2 hp.length_le⟩

/-! ## Traces -/

/-- A module trace: per-shard logs over time, and which shard's hydrator
    polls at each step with what reply. The hydrators are not free: they are
    whatever the module's `stepClusterShard` makes of the replies. -/
structure Trace where
  maxRetries : Nat
  logs : Nat → Nat → List DeltaRecord
  target : Nat → Nat
  res : Nat → ReadDeltasResult

/-- The cluster hydrator map at each step, computed by the module. -/
def Trace.hyd (T : Trace) : Nat → ClusterHydratorMap
  | 0 => fun _ => {}
  | t + 1 => stepClusterShard T.maxRetries (T.hyd t) (T.target t) (T.res t)

structure Trace.Valid (T : Trace) : Prop where
  grow : ∀ t sid, T.logs t sid <+: T.logs (t + 1) sid
  numbered : ∀ t sid, SeqNumbered (T.logs t sid)
  honest : ∀ t, Honest (T.logs t (T.target t)) (T.res t)

/-- **Every hydrator in a valid trace is consistent with its shard's log at
    every step.** The polled shard is carried by `step_preserves_consistent`;
    every other shard by the module's `halt_noninterference_across_shards`
    (per-shard halt, `I-CP5b`). -/
theorem trace_consistent (T : Trace) (hV : T.Valid) :
    ∀ t sid, Consistent (T.logs t sid) (T.hyd t sid) := by
  intro t
  induction t with
  | zero => intro sid; exact ⟨rfl, Nat.zero_le _⟩
  | succ t ih =>
    intro sid
    apply consistent_of_prefix (T.logs t sid) _ _ _ (hV.grow t sid)
    show Consistent (T.logs t sid)
      (stepClusterShard T.maxRetries (T.hyd t) (T.target t) (T.res t) sid)
    cases Nat.decEq sid (T.target t) with
    | isTrue h =>
      have hs : stepClusterShard T.maxRetries (T.hyd t) (T.target t) (T.res t) sid =
          stepShardHydrator T.maxRetries (T.hyd t sid) (T.res t) := by
        unfold stepClusterShard; rw [ite_eq_left h]
      rw [hs]
      have hR := hV.honest t
      rw [← h] at hR
      exact step_preserves_consistent _ _ _ _ (hV.numbered t sid) hR (ih sid)
    | isFalse h =>
      rw [Kiseki.Protocols.HydratorCompactionGap.halt_noninterference_across_shards
        T.maxRetries (T.hyd t) (T.target t) sid (T.res t) h]
      exact ih sid

/-! ## The mapped executions -/

/-- Fields the module does not model, at their defaults. -/
def blank (t : Nat) : Sys where
  now := t
  shards := fun _ => {}
  map := fun k => (k.1, 0)
  durable := fun _ => false
  holds := []
  pins := []
  derived := []
  sysKeys := []
  tenantKey := fun _ => .live
  copies := fun _ => 0
  cpLog := []
  audit := []

/-- The abstract shard for module shard `sid` at step `t`. Module shard ids
    carry no tenant; abstract shard `(ten, sid)` is read as module shard
    `sid` and only tenant `0` is marked used. -/
def shardAt (T : Trace) (decode : Nat → Delta) (t : Nat) (s : ShardId) : Shard where
  used := decide (s.1 = 0)
  log := (T.logs t s.2).map (toDelta decode)

/-- **Map 1.** Each hydrated shard's hydrator is a derived store at watermark
    `last_applied_seq` with content `α(derivedState)`. -/
def viewExec (T : Trace) (decode : Nat → Delta) (hydrated : List Nat) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t =>
    { blank t with
      shards := shardAt T decode t
      derived := hydrated.map fun sid =>
        ⟨(0, sid), (T.hyd t sid).lastAppliedSeq, absState decode (T.hyd t sid).derivedState⟩ }
  label := fun _ => .noop

/-- **Map 2.** Each shard's hydrator output is its composition store, whose
    watermark is the boundary `b` (D4, D15). -/
def baseExec (T : Trace) (decode : Nat → Delta) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t =>
    { blank t with
      shards := fun s =>
        { shardAt T decode t s with
          b := (T.hyd t s.2).lastAppliedSeq
          cstore := absState decode (T.hyd t s.2).derivedState } }
  label := fun _ => .noop

/-! ## The bridge theorems -/

/-- The view conjunct of `I_V2`. -/
def I_V2_views (E : Exec) : Prop :=
  ∀ t, ∀ X ∈ (E.sys t).derived,
    X.w ≤ ((E.sys t).shards X.shard).log.length ∧
    X.content = ((E.sys t).shards X.shard).viewAt X.w

/-- The read conjunct of `I_V2`. -/
def I_V2_reads (E : Exec) : Prop :=
  ∀ t r w v, E.label t = .read r → r.answer = .ok w v →
    w ≤ ((E.sys t).shards ((E.sys t).map r.key)).log.length ∧
    v = ((E.sys t).shards ((E.sys t).map r.key)).viewAt w r.key

/-- The two named conjuncts are `I_V2`, definitionally. -/
theorem I_V2_iff (E : Exec) : I_V2 E ↔ I_V2_views E ∧ I_V2_reads E := Iff.rfl

/-- **Bridge: `I-CP5`, `I-CP5b`, `I-CP1` → `I-V2` (view conjunct).** Every
    hydrator of a valid module trace, read as a view of its shard's ghost
    log, holds exactly the fold of the log prefix at its watermark, and its
    watermark is inside the log. Rests on `trace_consistent`, i.e. on the
    module's `batch_commit_preserves_replay_prefix`,
    `positive_gap_evidence_halts`, `empty_read_deltas_never_false_halts` and
    `halt_noninterference_across_shards`. -/
theorem hydrator_views_I_V2 (T : Trace) (hV : T.Valid) (decode : Nat → Delta)
    (hydrated : List Nat) (cfg : Cfg) :
    I_V2_views (viewExec T decode hydrated cfg) := by
  intro t X hX
  obtain ⟨sid, _, rfl⟩ := List.mem_map.mp hX
  have hC := trace_consistent T hV t sid
  refine ⟨?_, ?_⟩
  · show (T.hyd t sid).lastAppliedSeq ≤ ((T.logs t sid).map (toDelta decode)).length
    rw [List.length_map]; exact hC.2
  · show absState decode (T.hyd t sid).derivedState =
      fold State.empty (((T.logs t sid).map (toDelta decode)).take (T.hyd t sid).lastAppliedSeq)
    rw [hC.1, absState_replayPrefix]

/-- **Bridge: `I-CP1` → `I-X3`.** Read as the composition store, every
    hydrator's output is the shard base `κ_s,b` at its watermark. Rests on
    `trace_consistent`, as above. -/
theorem hydrator_store_I_X3 (T : Trace) (hV : T.Valid) (decode : Nat → Delta) (cfg : Cfg) :
    I_X3 (baseExec T decode cfg) := by
  intro t s _
  have hC := trace_consistent T hV t s.2
  show absState decode (T.hyd t s.2).derivedState =
    fold State.empty (((T.logs t s.2).map (toDelta decode)).take (T.hyd t s.2).lastAppliedSeq)
  rw [hC.1, absState_replayPrefix]

/-! ## The hypotheses are satisfiable, and a batch does commit -/

/-- A one-entry log, polled once with the whole log and then with empty
    replies. -/
def witness (p : Nat) : Trace where
  maxRetries := 1
  logs := fun _ _ => [⟨1, p⟩]
  target := fun _ => 0
  res := fun t => if t = 0 then .deltas 1 [⟨1, p⟩] else .deltas 1 []

theorem witness_valid (p : Nat) : (witness p).Valid where
  grow := fun _ _ => List.prefix_refl _
  numbered := by
    intro _ _ i d r h
    cases i with
    | zero => injection h with h1 _; rw [← h1]
    | succ i => cases i <;> exact nomatch h
  honest := by
    intro t
    cases t with
    | zero => exact ⟨0, 1, rfl⟩
    | succ t => exact ⟨0, 0, rfl⟩

/-- The witness hydrator has applied the entry after one step: the bridge is
    not about hydrators that never advance. -/
theorem witness_commits (p : Nat) :
    ((witness p).hyd 1 0).lastAppliedSeq = 1 ∧ ((witness p).hyd 1 0).derivedState = [p] := by
  constructor <;> rfl

/-! ## `I-CP6`'s advance-on-skip is not refinable -/

/-- **A hydrator that advances past a delta without applying it is not
    consistent with its log**, for any delta whose abstract reading is a live
    write. `I-CP6` (b) and its `exhausted_retries` promotion require exactly
    that advance; the module's `stepShardHydrator` does not perform it (its
    promotion touches only counters), and under this map it could not:
    `apply` is total (D1), so a skipped write is missing from `α(cs)` but
    present in `κ`. -/
theorem advance_without_apply_breaks_refinement (decode : Nat → Delta) (d : DeltaRecord)
    (hLive : (toDelta decode d).tomb = false) :
    absState decode [] ≠ fold State.empty (([d].map (toDelta decode)).take 1) := by
  intro h
  have hk := congrFun h (toDelta decode d).key
  have e : fold State.empty (([d].map (toDelta decode)).take 1) (toDelta decode d).key =
      some (toDelta decode d) := by
    show apply State.empty (toDelta decode d) (toDelta decode d).key = some (toDelta decode d)
    unfold apply
    rw [ite_eq_left rfl, hLive]
    rfl
  rw [e] at hk
  exact nomatch hk

end Kiseki.Theorem.BridgeHydratorCompactionGap
