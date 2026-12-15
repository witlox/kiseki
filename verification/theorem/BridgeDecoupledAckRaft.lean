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
  * a successful `commitDelta d true` (a POSIX write, applied synchronously)
    is `ackSync s0 d`; a successful `commitDelta d false` is `incorporate s0`;
    `markChunkDurable c` is `writeChunk c`; everything else is `noop`.

  Not mapped, because the module does not model them: intents, replicas'
  own logs, pins, holds, copies, the audit log, reads. Those fields take
  their defaults. In particular the module's acknowledgement of an
  *asynchronous* write — `IsWriteAcked`, a property of the static function
  `writeDurableOn` — is not a step of the module, so no `ackIntent` label
  is produced and nothing here speaks about async acks or the intent set.

  What is bridged, each from a named module theorem:

  * `I_L3` from `committed_log_entry_immutable`;
  * `I_L5` from `step_preserves_invariant` (every committed delta's chunks
    are durable — the module's all-or-nothing visibility);
  * the ack conjunct of `I_CS1`, for synchronous (POSIX) acks, from
    `posix_sync_commit_immediately_visible`;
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
  posix_sync_commit_immediately_visible acked_write_survives_in_every_recovery_quorum)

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

def toShard (s0 : ShardId) (st : ShardProtocolState) : Shard :=
  { used := true, log := st.committedLog.map (toDelta s0) }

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
    ((toSys s0 t st).shards s).init = State.empty ∧
    ((toSys s0 t st).shards s).intents = [] := by
  show (if s = s0 then toShard s0 st else ({} : Shard)).init = State.empty ∧
    (if s = s0 then toShard s0 st else ({} : Shard)).intents = []
  split <;> exact ⟨rfl, rfl⟩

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
  rw [(shard_init s0 t st s).1] at hk
  cases fold_mem _ State.empty k d hk with
  | inl he => cases he
  | inr hm =>
    obtain ⟨a, ha, had⟩ := shard_log_mem s0 t st s d (List.mem_of_mem_take hm)
    rw [← had] at hc
    exact hInv.1 a ha c hc

theorem not_refsIntent (s0 : ShardId) (t : Nat) (st : ShardProtocolState) (c : ChunkId) :
    ¬ (toSys s0 t st).refsIntent c := by
  intro ⟨s, d, hd, _⟩
  rw [(shard_init s0 t st s).2] at hd
  cases hd

theorem live_or_intent_durable (s0 : ShardId) (t : Nat) (st : ShardProtocolState)
    (hInv : Invariant st) (c : ChunkId)
    (h : (toSys s0 t st).refsLive c ∨ (toSys s0 t st).refsIntent c) :
    (toSys s0 t st).durable c = true := by
  cases h with
  | inl hl =>
    obtain ⟨s, w, _, hr⟩ := hl
    exact refs_durable s0 t st hInv s w c hr
  | inr hi => exact absurd hi (not_refsIntent s0 t st c)

/-- The module's invariant holds at every instant of a run that starts in it. -/
theorem inv_all (R : Run) (h0 : Invariant R.st0) : ∀ t, Invariant (R.st t)
  | 0 => h0
  | t + 1 => step_preserves_invariant (R.st t) (R.ops t) (inv_all R h0 t)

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
theorem bridge_I_L5 (cfg : Cfg) (s0 : ShardId) (R : Run) (h0 : Invariant R.st0) :
    I_L5 (toExec cfg s0 R) :=
  ⟨fun c h => live_or_intent_durable s0 0 (R.st 0) (inv_all R h0 0) c h,
   fun t c h => Or.inr (live_or_intent_durable s0 (t + 1) (R.st (t + 1))
     (inv_all R h0 (t + 1)) c h)⟩

/-- **`I-CS1`, ack conjunct, from `posix_sync_commit_immediately_visible`.**
    Every acknowledged write of a mapped run is in its shard's truth at the
    next instant. The module acknowledges synchronously only (POSIX); its
    asynchronous acknowledgement is not a step, so produces no `ack` here. -/
theorem bridge_I_CS1_ack (cfg : Cfg) (s0 : ShardId) (R : Run) :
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

/-! ## Not a bridge: the quorum theorem against the model's majority

`acked_write_survives_in_every_recovery_quorum` has no abstract lemma to
target. The abstract model counts durable copies (`Sys.copies`) and `F2`
assumes a crash leaves a majority; the module's theorem is the reason that
abstraction loses no acknowledged write. The two facts below show only that
the model's `Cfg.maj` meets the module's quorum hypothesis. -/

/-- The model's majority satisfies the module's `hMajority`. -/
theorem maj_meets_quorum_hypothesis (cfg : Cfg) (g : Group) :
    cfg.rf g < cfg.maj g + cfg.maj g := by
  unfold Cfg.maj
  omega

/-- A write durable on `cfg.maj g` of a group's `cfg.rf g` replicas
    intersects every recovery quorum of `cfg.maj g` replicas. -/
theorem maj_acked_meets_every_maj_quorum (cfg : Cfg) (g : Group)
    (st : ShardProtocolState) (w : Nat) (qR : List Nat)
    (hNdU : NoDup st.universeReplicas) (hU : st.universeReplicas.length = cfg.rf g)
    (hM : st.minAcks = cfg.maj g) (hAck : IsWriteAcked st w)
    (hNdR : NoDup qR) (hSubR : ∀ r, r ∈ qR → r ∈ st.universeReplicas)
    (hCardR : cfg.maj g ≤ qR.length) :
    ∃ r, r ∈ st.writeDurableOn w ∧ r ∈ qR := by
  have hMaj : st.universeReplicas.length < st.minAcks + st.minAcks := by
    rw [hU, hM]; exact maj_meets_quorum_hypothesis cfg g
  exact acked_write_survives_in_every_recovery_quorum st w qR hNdU hMaj hAck hNdR hSubR
    (by rw [hM]; exact hCardR)

end Kiseki.Theorem.BridgeDecoupledAckRaft
