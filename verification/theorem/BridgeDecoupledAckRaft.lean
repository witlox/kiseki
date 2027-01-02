/-
  Phase 23b, rule 6: bridge for `verification/protocols/DecoupledAckRaft.lean`.

  The map. A run of the module — an initial `ShardProtocolState` and the
  `ProtocolStep` taken at each instant — becomes an abstract execution with
  one used shard `s0`:

  * `committedLog` is the shard's log `L_s`, each `CompositionDelta` a
    `Delta` whose identity is its `compId` and whose `refs` are its chunks;
  * `chunkDurable` is `durable(C)` (D7);
  * the two view watermarks `posixAppliedSeq` and `asyncViewSeq` are two
    derived stores on `s0`;
  * `replicaLog r`, for each `r` in the replica universe, is `L_s^r`;
  * the intents a live replica holds are the shard's intent set (D2b): an
    intent no live replica holds is not in the abstract state, so `I_L2`
    needs the module's quorum theorem, not only its bookkeeping;
  * a successful `commitDelta d true` (a POSIX write, applied synchronously)
    is `ackSync s0 d`; a successful `commitDelta d false` is `incorporate s0`;
    a successful `ackIntent d q` is `ackIntent s0 d`; `incorporateIntent` is
    `incorporate s0`; `markChunkDurable c` is `writeChunk c`; everything
    else is `noop`.

  Not mapped, because the module does not model them: pins, holds, copies,
  the audit log, reads. Those fields take their defaults.

  What is bridged, each from a named module theorem:

  * `I_L1` from `replica_logs_prefix_comparable`;
  * `I_L2` from `intent_kept_or_logged` and `acked_intent_held_by_live_replica`;
  * `I_L3` from `committed_log_entry_immutable`;
  * `I_L5` from `step_preserves_invariant` (every committed delta's chunks
    are durable — the module's all-or-nothing visibility) and, for intents,
    `step_preserves_quorum_invariant`;
  * the ack conjunct of `I_CS1`, for synchronous (POSIX) acks from
    `posix_sync_commit_immediately_visible`, and for intent acks from
    `acked_intent_held_by_live_replica`;
  * the watermark half of `I_V2`'s first conjunct from
    `step_preserves_invariant`. The content half is NOT claimed: the module
    has no view content, and the map sets it to the prefix fold, which would
    make that half true by construction.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import DecoupledAckRaft

namespace Kiseki.Theorem.BridgeDecoupledAckRaft

open Kiseki.Protocols.DecoupledAckRaft (ShardProtocolState ProtocolStep CompositionDelta
  Invariant step IsWriteAcked NoDup committed_log_entry_immutable step_preserves_invariant
  posix_sync_commit_immediately_visible acked_write_survives_in_every_recovery_quorum
  QuorumInv step_preserves_quorum_invariant replica_logs_prefix_comparable
  acked_intent_held_by_live_replica intent_kept_or_logged ackOk)

/-! ## The map -/

/-- A run of the module: an initial state and the step taken at each instant. -/
structure Run where
  st0 : ShardProtocolState
  ops : Nat → ProtocolStep

/-- The module state after `n` steps. -/
def Run.st (R : Run) : Nat → ShardProtocolState
  | 0 => R.st0
  | n + 1 => step (R.st n) (R.ops n)

/-- A committed composition delta as an abstract delta on shard `s0`. -/
def toDelta (s0 : ShardId) (d : CompositionDelta) : Delta :=
  { idem := d.compId, key := (s0.1, d.compId), client := 0, persp := 0, epoch := 0,
    refs := d.chunks, tomb := false }

/-- An intent some live replica holds. -/
def heldB (st : ShardProtocolState) (p : CompositionDelta × List Nat) : Bool :=
  p.2.any (fun r => decide (r ∈ st.live))

def toShard (s0 : ShardId) (st : ShardProtocolState) : Shard :=
  { used := true, log := st.committedLog.map (toDelta s0)
    intents := (st.intents.filter (heldB st)).map (fun p => toDelta s0 p.1)
    replicas := st.universeReplicas.map (fun r => (st.replicaLog r).map (toDelta s0)) }

/-- The POSIX and the asynchronous view, at the module's watermarks. -/
def toViews (s0 : ShardId) (st : ShardProtocolState) : List Derived :=
  [⟨s0, st.posixAppliedSeq, (toShard s0 st).viewAt st.posixAppliedSeq⟩,
   ⟨s0, st.asyncViewSeq, (toShard s0 st).viewAt st.asyncViewSeq⟩]

def toSys (s0 : ShardId) (t : Nat) (st : ShardProtocolState) : Sys :=
  { now := t
    shards := fun s => if s = s0 then toShard s0 st else {}
    map := fun _ => s0
    durable := st.chunkDurable
    holds := []
    pins := []
    derived := toViews s0 st
    sysKeys := []
    tenantKey := fun _ => .live
    copies := fun _ => 0
    cpLog := []
    audit := [] }

def toLabel (s0 : ShardId) (st : ShardProtocolState) : ProtocolStep → Label
  | .markChunkDurable c => .writeChunk c
  | .commitDelta d sync =>
    match d.chunks.all st.chunkDurable, sync with
    | true, true => .ackSync s0 (toDelta s0 d)
    | true, false => .incorporate s0
    | false, _ => .noop
  | .advanceAsyncView => .noop
  | .replicate _ => .noop
  | .ackIntent d q =>
    match ackOk st d q with
    | true => .ackIntent s0 (toDelta s0 d)
    | false => .noop
  | .incorporateIntent => .incorporate s0
  | .crash _ => .noop

/-- The abstract execution of a module run. -/
def toExec (cfg : Cfg) (s0 : ShardId) (R : Run) : Exec :=
  { cfg := cfg
    sys := fun t => toSys s0 t (R.st t)
    label := fun t => toLabel s0 (R.st t) (R.ops t) }

/-! ## List facts -/

/-- A list whose every entry survives at its index in `l'` is a prefix of `l'`. -/
theorem prefix_of_getElem? {α : Type} :
    ∀ (l l' : List α), (∀ (i : Nat) (a : α), l[i]? = some a → l'[i]? = some a) → l <+: l'
  | [], l', _ => ⟨l', rfl⟩
  | x :: xs, l', h => by
    cases l' with
    | nil =>
      have h0 := h 0 x (List.getElem?_cons_zero)
      rw [List.getElem?_nil] at h0
      cases h0
    | cons y ys =>
      have h0 := h 0 x (List.getElem?_cons_zero)
      rw [List.getElem?_cons_zero] at h0
      have hyx : y = x := Option.some.inj h0
      have htail : ∀ (i : Nat) (a : α), xs[i]? = some a → ys[i]? = some a := by
        intro i a ha
        have hs := h (i + 1) a (by rw [List.getElem?_cons_succ]; exact ha)
        rw [List.getElem?_cons_succ] at hs
        exact hs
      obtain ⟨r, hr⟩ := prefix_of_getElem? xs ys htail
      exact ⟨r, by rw [hyx, List.cons_append, hr]⟩

/-- A key the fold of `L` from `σ` holds is either `σ`'s or an entry of `L`. -/
theorem fold_mem : ∀ (L : List Delta) (σ : State) (k : Key) (d : Delta),
    fold σ L k = some d → σ k = some d ∨ d ∈ L
  | [], _, _, _, h => Or.inl h
  | x :: xs, σ, k, d, h => by
    cases fold_mem xs (apply σ x) k d h with
    | inr hm => exact Or.inr (List.Mem.tail x hm)
    | inl ha =>
      unfold apply at ha
      split at ha
      · split at ha
        · cases ha
        · cases ha
          exact Or.inr (List.Mem.head xs)
      · exact Or.inl ha

/-! ## What every mapped shard holds -/

theorem shard_init (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (s : ShardId) :
    ((toSys s0 t st).shards s).init = State.empty := by
  show (if s = s0 then toShard s0 st else ({} : Shard)).init = State.empty
  split <;> rfl

theorem shard_intents_mem (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (s : ShardId)
    (d : Delta) (hd : d ∈ ((toSys s0 t st).shards s).intents) :
    s = s0 ∧ ∃ p ∈ st.intents, heldB st p = true ∧ toDelta s0 p.1 = d := by
  have hd' : d ∈ (if s = s0 then toShard s0 st else ({} : Shard)).intents := hd
  cases Decidable.em (s = s0) with
  | inl hs =>
    rw [ite_eq_left hs] at hd'
    obtain ⟨p, hp, hpd⟩ := List.mem_map.mp hd'
    obtain ⟨hp1, hp2⟩ := List.mem_filter.mp hp
    exact ⟨hs, p, hp1, hp2, hpd⟩
  | inr hs =>
    rw [ite_eq_right hs] at hd'
    cases hd'

theorem shard_log_mem (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (s : ShardId)
    (d : Delta) (hd : d ∈ ((toSys s0 t st).shards s).log) :
    ∃ a ∈ st.committedLog, toDelta s0 a = d := by
  have hd' : d ∈ (if s = s0 then toShard s0 st else ({} : Shard)).log := hd
  split at hd'
  · exact List.mem_map.mp hd'
  · cases hd'

/-- Under the module's invariant, every chunk any prefix of any mapped shard
    references is durable. -/
theorem refs_durable (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (hInv : Invariant st)
    (s : ShardId) (w : Nat) (c : ChunkId)
    (hr : refsOf (((toSys s0 t st).shards s).viewAt w) c) : st.chunkDurable c = true := by
  obtain ⟨k, d, hk, hc⟩ := hr
  unfold Shard.viewAt at hk
  rw [shard_init s0 t st s] at hk
  cases fold_mem _ State.empty k d hk with
  | inl he => cases he
  | inr hm =>
    obtain ⟨a, ha, had⟩ := shard_log_mem s0 t st s d (List.mem_of_mem_take hm)
    rw [← had] at hc
    exact hInv.1 a ha c hc

/-- Under `QuorumInv`, every chunk an intent references is durable. -/
theorem intent_refs_durable (s0 : ShardId) (t : Nat) (st : ShardProtocolState)
    (hQ : QuorumInv st) (c : ChunkId) (h : (toSys s0 t st).refsIntent c) :
    (toSys s0 t st).durable c = true := by
  obtain ⟨s, d, hd, hc⟩ := h
  obtain ⟨_, p, hp, _, hpd⟩ := shard_intents_mem s0 t st s d hd
  rw [← hpd] at hc
  exact List.all_eq_true.mp (hQ.2.2.2.2.2.1 p hp).2.2.2 c hc

theorem live_or_intent_durable (s0 : ShardId) (t : Nat) (st : ShardProtocolState)
    (hInv : Invariant st) (hQ : QuorumInv st) (c : ChunkId)
    (h : (toSys s0 t st).refsLive c ∨ (toSys s0 t st).refsIntent c) :
    (toSys s0 t st).durable c = true := by
  cases h with
  | inl hl =>
    obtain ⟨s, w, _, hr⟩ := hl
    exact refs_durable s0 t st hInv s w c hr
  | inr hi => exact intent_refs_durable s0 t st hQ c hi

/-- The module's invariant holds at every instant of a run that starts in it. -/
theorem inv_all (R : Run) (h0 : Invariant R.st0) : ∀ t, Invariant (R.st t)
  | 0 => h0
  | t + 1 => step_preserves_invariant (R.st t) (R.ops t) (inv_all R h0 t)

/-- `QuorumInv` holds at every instant of a run that starts in it. -/
theorem qinv_all (R : Run) (h0 : QuorumInv R.st0) : ∀ t, QuorumInv (R.st t)
  | 0 => h0
  | t + 1 => step_preserves_quorum_invariant (R.st t) (R.ops t) (qinv_all R h0 t)

/-- A held intent of the next state is in the mapped shard's intents. -/
theorem held_in_next (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (hQ : QuorumInv st)
    (p : CompositionDelta × List Nat) (hp : p ∈ st.intents) :
    toDelta s0 p.1 ∈ ((toSys s0 t st).shards s0).intents := by
  obtain ⟨r, hr, hl⟩ := acked_intent_held_by_live_replica st hQ p hp
  have hh : heldB st p = true := List.any_eq_true.mpr ⟨r, hr, decide_eq_true hl⟩
  show toDelta s0 p.1 ∈ (if s0 = s0 then toShard s0 st else ({} : Shard)).intents
  rw [ite_eq_left rfl]
  exact List.mem_map.mpr ⟨p, List.mem_filter.mpr ⟨hp, hh⟩, rfl⟩

theorem logged_in_next (s0 : ShardId) (t : Nat) (st : ShardProtocolState)
    (d : CompositionDelta) (hd : d ∈ st.committedLog) :
    toDelta s0 d ∈ ((toSys s0 t st).shards s0).log := by
  show toDelta s0 d ∈ (if s0 = s0 then toShard s0 st else ({} : Shard)).log
  rw [ite_eq_left rfl]
  exact List.mem_map.mpr ⟨d, hd, rfl⟩

/-! ## The bridges -/

/-- **`I-L3` from `committed_log_entry_immutable`.** Every mapped execution
    has append-only shard logs. -/
theorem bridge_I_L3 (cfg : Cfg) (s0 : ShardId) (R : Run) : I_L3 (toExec cfg s0 R) := by
  intro t s
  show (if s = s0 then toShard s0 (R.st t) else ({} : Shard)).log <+:
    (if s = s0 then toShard s0 (step (R.st t) (R.ops t)) else ({} : Shard)).log
  split
  · obtain ⟨r, hr⟩ := prefix_of_getElem? (R.st t).committedLog
      (step (R.st t) (R.ops t)).committedLog
      (fun i a ha => committed_log_entry_immutable (R.st t) (R.ops t) i a ha)
    exact ⟨r.map (toDelta s0), by
      show (R.st t).committedLog.map (toDelta s0) ++ r.map (toDelta s0) =
        (step (R.st t) (R.ops t)).committedLog.map (toDelta s0)
      rw [← List.map_append, hr]⟩
  · exact ⟨[], rfl⟩

/-- **`I-L5` from `step_preserves_invariant`.** In every mapped run that
    starts in the module's invariant, a chunk is durable whenever a live
    prefix or an intent references it. -/
theorem bridge_I_L5 (cfg : Cfg) (s0 : ShardId) (R : Run) (h0 : Invariant R.st0)
    (hq0 : QuorumInv R.st0) : I_L5 (toExec cfg s0 R) :=
  ⟨fun c h => live_or_intent_durable s0 0 (R.st 0) (inv_all R h0 0) (qinv_all R hq0 0) c h,
   fun t c h => Or.inr (live_or_intent_durable s0 (t + 1) (R.st (t + 1))
     (inv_all R h0 (t + 1)) (qinv_all R hq0 (t + 1)) c h)⟩

/-- **`I-CS1`, ack conjunct, from `posix_sync_commit_immediately_visible`.**
    Every acknowledged write of a mapped run is in its shard's truth at the
    next instant: a synchronous (POSIX) ack in the log, an intent ack among
    the intents a live replica holds. -/
theorem bridge_I_CS1_ack (cfg : Cfg) (s0 : ShardId) (R : Run) (hq0 : QuorumInv R.st0) :
    ∀ t s d, (toExec cfg s0 R).ack t s d → ∃ s',
      d.idem ∈ ((((toExec cfg s0 R).sys (t + 1)).shards s').log ++
        (((toExec cfg s0 R).sys (t + 1)).shards s').intents).map Delta.idem := by
  intro t s d hack
  have hl : toLabel s0 (R.st t) (R.ops t) = .ackIntent s d ∨
      toLabel s0 (R.st t) (R.ops t) = .ackSync s d := hack
  have hst : R.st (t + 1) = step (R.st t) (R.ops t) := rfl
  cases hop : R.ops t with
  | markChunkDurable c =>
    rw [hop] at hl
    cases hl with
    | inl h => cases h
    | inr h => cases h
  | advanceAsyncView =>
    rw [hop] at hl
    cases hl with
    | inl h => cases h
    | inr h => cases h
  | commitDelta cd sync =>
    rw [hop] at hl hst
    cases hall : cd.chunks.all (R.st t).chunkDurable with
    | false =>
      simp only [toLabel, hall] at hl
      cases hl with
      | inl h => cases h
      | inr h => cases h
    | true =>
      cases sync with
      | false =>
        simp only [toLabel, hall] at hl
        cases hl with
        | inl h => cases h
        | inr h => cases h
      | true =>
        simp only [toLabel, hall] at hl
        cases hl with
        | inl h => cases h
        | inr h =>
          injection h with _ hd
          subst hd
          refine ⟨s0, ?_⟩
          have hmem : cd ∈ (R.st (t + 1)).committedLog := by
            rw [hst]
            exact (posix_sync_commit_immediately_visible (R.st t) cd hall).2
          show (toDelta s0 cd).idem ∈
            ((if s0 = s0 then toShard s0 (R.st (t + 1)) else ({} : Shard)).log ++
              (if s0 = s0 then toShard s0 (R.st (t + 1)) else ({} : Shard)).intents).map
                Delta.idem
          rw [ite_eq_left rfl]
          exact List.mem_map.mpr ⟨toDelta s0 cd,
            List.mem_append.mpr (Or.inl (List.mem_map.mpr ⟨cd, hmem, rfl⟩)), rfl⟩
  | replicate _ =>
    rw [hop] at hl
    cases hl with
    | inl h => cases h
    | inr h => cases h
  | incorporateIntent =>
    rw [hop] at hl
    cases hl with
    | inl h => cases h
    | inr h => cases h
  | crash _ =>
    rw [hop] at hl
    cases hl with
    | inl h => cases h
    | inr h => cases h
  | ackIntent cd q =>
    rw [hop] at hl hst
    cases hOk : ackOk (R.st t) cd q with
    | false =>
      simp only [toLabel, hOk] at hl
      cases hl with
      | inl h => cases h
      | inr h => cases h
    | true =>
      simp only [toLabel, hOk] at hl
      cases hl with
      | inr h => cases h
      | inl h =>
        injection h with _ hd
        subst hd
        refine ⟨s0, ?_⟩
        have hmem : (cd, q) ∈ (R.st (t + 1)).intents := by
          rw [hst]
          show (cd, q) ∈ (if ackOk (R.st t) cd q then
            { R.st t with intents := (R.st t).intents ++ [(cd, q)] } else R.st t).intents
          rw [hOk, ite_eq_left rfl]
          exact List.mem_append.mpr (Or.inr (List.Mem.head _))
        exact List.mem_map.mpr ⟨toDelta s0 cd, List.mem_append.mpr (Or.inr
          (held_in_next s0 (t + 1) (R.st (t + 1)) (qinv_all R hq0 (t + 1)) (cd, q) hmem)), rfl⟩

/-- **`I-V2`, watermark half of the first conjunct, from
    `step_preserves_invariant`.** Both mapped views stay within their
    shard's log. The other half — `X.content = viewAt X.w` — is true by the
    map's construction, not by the module, and is not claimed. -/
theorem bridge_I_V2_watermark (cfg : Cfg) (s0 : ShardId) (R : Run) (h0 : Invariant R.st0) :
    ∀ t, ∀ X ∈ ((toExec cfg s0 R).sys t).derived,
      X.w ≤ (((toExec cfg s0 R).sys t).shards X.shard).log.length := by
  intro t X hX
  have hInv := inv_all R h0 t
  have hlen : (((toExec cfg s0 R).sys t).shards s0).log.length =
      (R.st t).committedLog.length := by
    show (if s0 = s0 then toShard s0 (R.st t) else ({} : Shard)).log.length = _
    rw [ite_eq_left rfl]
    exact List.length_map _
  have hX' : X ∈ toViews s0 (R.st t) := hX
  cases hX' with
  | head _ => rw [hlen]; exact hInv.2.1
  | tail _ hX'' =>
    cases hX'' with
    | head _ => rw [hlen]; exact hInv.2.2
    | tail _ hNil => cases hNil

/-- **`I-L1` from `replica_logs_prefix_comparable`.** In every mapped run
    that starts in `QuorumInv`, any two replicas' logs are prefixes of one
    another. -/
theorem bridge_I_L1 (cfg : Cfg) (s0 : ShardId) (R : Run) (hq0 : QuorumInv R.st0) :
    I_L1 (toExec cfg s0 R) := by
  intro t s r hr r' hr'
  have hr1 : r ∈ (if s = s0 then toShard s0 (R.st t) else ({} : Shard)).replicas := hr
  have hr2 : r' ∈ (if s = s0 then toShard s0 (R.st t) else ({} : Shard)).replicas := hr'
  cases Decidable.em (s = s0) with
  | inr hs => rw [ite_eq_right hs] at hr1; cases hr1
  | inl hs =>
    rw [ite_eq_left hs] at hr1 hr2
    obtain ⟨x, _, hx⟩ := List.mem_map.mp hr1
    obtain ⟨y, _, hy⟩ := List.mem_map.mp hr2
    subst hx
    subst hy
    cases replica_logs_prefix_comparable (R.st t) (qinv_all R hq0 t) x y with
    | inl h =>
      obtain ⟨w, hw⟩ := h
      exact Or.inl ⟨w.map (toDelta s0), by rw [← List.map_append, hw]⟩
    | inr h =>
      obtain ⟨w, hw⟩ := h
      exact Or.inr ⟨w.map (toDelta s0), by rw [← List.map_append, hw]⟩

/-- **`I-L2` from `intent_kept_or_logged` and
    `acked_intent_held_by_live_replica`.** In every mapped run that starts in
    `QuorumInv`, an intent is at the next instant still an intent or in the
    log. The quorum theorem is what keeps a surviving intent in the abstract
    state across a crash. -/
theorem bridge_I_L2 (cfg : Cfg) (s0 : ShardId) (R : Run) (hq0 : QuorumInv R.st0) :
    I_L2 (toExec cfg s0 R) := by
  intro t s i hi
  obtain ⟨d, hd, hdi⟩ := List.mem_map.mp hi
  obtain ⟨hs, p, hp, _, hpd⟩ := shard_intents_mem s0 t (R.st t) s d hd
  subst hs
  rw [← hdi, ← hpd]
  have hst : R.st (t + 1) = step (R.st t) (R.ops t) := rfl
  cases intent_kept_or_logged (R.st t) (R.ops t) p hp with
  | inl hk =>
    rw [← hst] at hk
    exact List.mem_map.mpr ⟨toDelta s p.1, List.mem_append.mpr (Or.inr
      (held_in_next s (t + 1) (R.st (t + 1)) (qinv_all R hq0 (t + 1)) p hk)), rfl⟩
  | inr hk =>
    rw [← hst] at hk
    exact List.mem_map.mpr ⟨toDelta s p.1, List.mem_append.mpr (Or.inl
      (logged_in_next s (t + 1) (R.st (t + 1)) p.1 hk)), rfl⟩

/-- Not vacuous: the module's three-replica witness state meets both
    hypotheses the bridges take. -/
theorem witness_meets_bridge_hypotheses :
    Invariant Kiseki.Protocols.DecoupledAckRaft.st3 ∧
    QuorumInv Kiseki.Protocols.DecoupledAckRaft.st3 :=
  ⟨⟨fun _ h => (by cases h), Nat.le_refl 0, Nat.le_refl 0⟩,
   Kiseki.Protocols.DecoupledAckRaft.st3_quorum_invariant⟩

/-! ## Not a bridge: the module's quorum theorem against the model's count

`acked_write_survives_in_every_recovery_quorum` is about the static
`writeDurableOn`, and has no abstract lemma to target; its step-level form,
`acked_intent_held_by_live_replica`, is what `bridge_I_L2` uses. The theorem
below says what the two numbers of `Cfg.quorum` mean for voters with names. -/

theorem noDup_filter (p : Nat → Bool) {l : List Nat} (h : NoDup l) : NoDup (l.filter p) := by
  induction h with
  | nil => exact .nil
  | cons hn _ ih =>
    rw [List.filter_cons]
    split
    · exact .cons (fun hm => hn (List.mem_filter.1 hm).1) ih
    · exact ih

/-- **A quorum meets every majority of either set** (G78). `held` are the replicas
    that hold what the group has committed, whichever set they are in, `voters` and
    `old` its two sets at step `t`, and the counts of the state are how many of
    `held` are in each. Then nobody is elected without one of them: not by a
    majority of the voters, and while they change not by one of the old voters
    either. This holds for any two sets, also for one voter in for another and for
    several at once. -/
theorem quorum_meets_each_set {cfg : Cfg} {t : Nat} {g : Group} {S : Sys}
    (hq : cfg.quorum t g S) (voters old held : List Nat)
    (hN : NoDup voters) (hO : NoDup old) (hH : NoDup held)
    (hv : voters.length = cfg.rf t g) (ho : old.length = cfg.rfOut t g)
    (hc : (held.filter (voters.contains ·)).length = S.copies g)
    (hc' : (held.filter (old.contains ·)).length = S.copiesOut g) :
    (∀ q : List Nat, NoDup q → (∀ r, r ∈ q → r ∈ voters) → voters.length < 2 * q.length →
      ∃ r, r ∈ held ∧ r ∈ q) ∧
    (cfg.joint t g = true →
      ∀ q : List Nat, NoDup q → (∀ r, r ∈ q → r ∈ old) → old.length < 2 * q.length →
        ∃ r, r ∈ held ∧ r ∈ q) := by
  have meets (u q : List Nat) (hU : NoDup u) (hd : NoDup q) (hsub : ∀ r, r ∈ q → r ∈ u)
      (hm : u.length < (held.filter (u.contains ·)).length + q.length) :
      ∃ r, r ∈ held ∧ r ∈ q := by
    obtain ⟨r, h1, h2⟩ := Kiseki.Protocols.DecoupledAckRaft.quorum_intersection_nonempty hU
      (noDup_filter _ hH) hd (fun r h => by simpa using (List.mem_filter.1 h).2) hsub hm
    exact ⟨r, (List.mem_filter.1 h1).1, h2⟩
  refine ⟨fun q hd hsub hm => meets voters q hN hd hsub ?_,
    fun hj q hd hsub hm => meets old q hO hd hsub ?_⟩
  · have h1 := hq.1; omega
  · have h2 := hq.2 hj; omega

/-- **One voter in for another is seen**, though both sets have three. Voters 1, 2
    and 3, and 3's seat goes to 4. Copies on 2 and 4 alone are two of the new three
    and one of the old: no quorum, for the old voters 1 and 3 could elect one of
    them without a copy. One count for the group would call it a majority. -/
theorem swap_is_seen (base : Cfg) (S : Sys) :
    let cfg : Cfg := { base with
      rf := fun _ _ => 3
      rf_pos := fun _ _ => by decide
      joint := fun _ _ => true
      rfOut := fun _ _ => 3
      rfOut_pos := fun _ _ _ => by decide }
    let held := [2, 4]
    let S' : Sys := { S with
      copies := fun _ => (held.filter ([1, 2, 4].contains ·)).length
      copiesOut := fun _ => (held.filter ([1, 2, 3].contains ·)).length }
    (∀ r, r ∈ held → r ∉ [1, 3]) ∧ cfg.rf 0 .cp / 2 + 1 ≤ S'.copies .cp ∧
    ¬ cfg.quorum 0 .cp S' :=
  ⟨by decide, show 3 / 2 + 1 ≤ 2 by decide,
    fun h => absurd (h.2 rfl) (show ¬ 3 / 2 + 1 ≤ 1 by decide)⟩

end Kiseki.Theorem.BridgeDecoupledAckRaft
