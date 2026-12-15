/-
  Phase 23b, rule 6: bridge for `CompositionOverlayAndCache.lean`.

  `specs/theorem.md` §5 gives the module's claims these roles:
  `I-CP2` (ρ→`I-X3`), `I-CP9` (ρ→`I-V2`), `I-L9` (ρ→`I-L3`),
  `I-O8` (ρ→`I-CS1`), `I-CC8` and `I-PN2` (C).

  Bridged here:

  * **`I-CP9` → `I-V2` (view conjunct).** The write-behind
    `CompositionStore` is a derived store. Its abstraction is what `get`
    returns; its truth is the sequence of `put`s it has taken, read as a
    log over the store it started from. The module's
    `read_after_write_sees_the_write` is what makes each `put` refine one
    abstract `apply` *without the drainer having run*;
    `redb_first_read_breaks_refinement` shows the opposite read order does
    not.
  * **`I-L9` → `I-L3`.** A threshold change maps every existing delta
    through the module's `applyThresholdChange`; the module's
    `threshold_change_leaves_existing_delta_untouched` makes the mapped log
    a prefix of the next one. The module defines `applyThresholdChange` as
    the identity, so this transports a definition, not a mechanism.

  Not bridged, with reasons in the Phase 23b bridge report: `I-CP2` (the
  abstract model has one composition store per shard *by type* —
  `Sys.shards : ShardId → Shard` — so "one hydrator per shard" is not the
  content of any abstract lemma), `I-O8` (the abstract model has no mmap
  and no write path through one; a map would have to invent the ack it then
  shows never happens). `I-CC8`, `I-PN2` are C and deferred.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import CompositionOverlayAndCache

namespace Kiseki.Theorem.BridgeCompositionOverlayAndCache

open Kiseki.Theorem
open Kiseki.Protocols.CompositionOverlayAndCache (Store lookupIn put get applyThresholdChange)

/-- The module's inline-payload delta, named apart from the abstract `Delta`. -/
abbrev MDelta := Kiseki.Protocols.CompositionOverlayAndCache.Delta

/-! ## `I-CP9` → `I-V2` -/

/-- How a stored value reads as an abstract delta: a live write of key
    `(0, k)`. The module's store keys carry no tenant. -/
structure Enc where
  enc : Nat → Nat → Delta
  key_eq : ∀ k v, (enc k v).key = (0, k)
  live : ∀ k v, (enc k v).tomb = false

/-- `α` for the store: what `get` returns, read as deltas. -/
def absStore (E : Enc) (s : Store) : State :=
  fun key => if key.1 = 0 then (get s key.2).map (E.enc key.2) else none

/-- A `put` leaves every other key's read unchanged. -/
theorem get_put_other (s : Store) (k v q : Nat) (hne : k ≠ q) :
    get (put s k v) q = get s q := by
  show (match (if k = q then some v else lookupIn s.overlay q) with
        | some x => some x
        | none => lookupIn s.redb q) = get s q
  rw [ite_eq_right hne]
  rfl

/-- **One `put` refines one `apply`.** At the written key this is the
    module's `read_after_write_sees_the_write` (`I-CP9`): the read sees the
    write before the drainer moves it to redb. -/
theorem put_refines_apply (E : Enc) (s : Store) (k v : Nat) :
    absStore E (put s k v) = apply (absStore E s) (E.enc k v) := by
  funext key
  unfold apply
  rw [E.key_eq, E.live]
  cases decEq key (0, k) with
  | isTrue h =>
    rw [ite_eq_left h, h]
    show (if (0 : Nat) = 0 then (get (put s k v) k).map (E.enc k) else none) = _
    rw [ite_eq_left rfl,
      Kiseki.Protocols.CompositionOverlayAndCache.read_after_write_sees_the_write]
    rfl
  | isFalse h =>
    rw [ite_eq_right h]
    unfold absStore
    cases Nat.decEq key.1 0 with
    | isTrue h0 =>
      rw [ite_eq_left h0, ite_eq_left h0]
      have hq : k ≠ key.2 := by
        intro hk
        apply h
        cases key with
        | mk a b => simp only at h0 hk; rw [h0, hk]
      rw [get_put_other s k v key.2 hq]
    | isFalse h0 =>
      rw [ite_eq_right h0, ite_eq_right h0]

/-- A store trace: a start state and the `put` taken at each step. -/
structure Trace where
  s0 : Store
  op : Nat → Nat × Nat

def Trace.store (T : Trace) : Nat → Store
  | 0 => T.s0
  | t + 1 => put (T.store t) (T.op t).1 (T.op t).2

/-- The truth the store is a view of: the `put`s so far, as deltas. -/
def Trace.log (T : Trace) (E : Enc) : Nat → List Delta
  | 0 => []
  | t + 1 => T.log E t ++ [E.enc (T.op t).1 (T.op t).2]

theorem Trace.log_length (T : Trace) (E : Enc) : ∀ t, (T.log E t).length = t
  | 0 => rfl
  | t + 1 => by
    show (T.log E t ++ _).length = t + 1
    rw [List.length_append, Trace.log_length T E t]
    rfl

/-- **The store at every step is the fold of its puts over where it
    started.** By `put_refines_apply`, i.e. by the module's
    `read_after_write_sees_the_write`. -/
theorem store_refines_log (T : Trace) (E : Enc) :
    ∀ t, absStore E (T.store t) = fold (absStore E T.s0) (T.log E t)
  | 0 => rfl
  | t + 1 => by
    show absStore E (put (T.store t) (T.op t).1 (T.op t).2) =
      fold (absStore E T.s0) (T.log E t ++ [E.enc (T.op t).1 (T.op t).2])
    rw [put_refines_apply, store_refines_log T E t]
    unfold fold
    rw [List.foldl_append]
    rfl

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

/-- **The map.** One shard, `(0, 0)`, created with the store's starting
    state; its log is the `put`s so far; the store is a derived store at the
    log's tip. -/
def storeExec (T : Trace) (E : Enc) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t =>
    { blank t with
      shards := fun _ => { used := true, init := absStore E T.s0, log := T.log E t }
      derived := [⟨(0, 0), t, absStore E (T.store t)⟩] }
  label := fun _ => .noop

/-- The view conjunct of `I_V2` (as in `BridgeHydratorCompactionGap`). -/
def I_V2_views (Ex : Exec) : Prop :=
  ∀ t, ∀ X ∈ (Ex.sys t).derived,
    X.w ≤ ((Ex.sys t).shards X.shard).log.length ∧
    X.content = ((Ex.sys t).shards X.shard).viewAt X.w

theorem I_V2_views_of (Ex : Exec) (h : I_V2 Ex) : I_V2_views Ex := h.1

/-- **Bridge: `I-CP9` → `I-V2` (view conjunct).** The write-behind store,
    read through `get`, is the projection of its log at the log's tip at
    every step. -/
theorem overlay_store_I_V2 (T : Trace) (E : Enc) (cfg : Cfg) :
    I_V2_views (storeExec T E cfg) := by
  intro t X hX
  cases hX with
  | head =>
    refine ⟨Nat.le_of_eq (T.log_length E t).symm, ?_⟩
    show absStore E (T.store t) = fold (absStore E T.s0) ((T.log E t).take t)
    rw [List.take_of_length_le (Nat.le_of_eq (T.log_length E t)), store_refines_log]
  | tail _ h => exact nomatch h

/-- A store that read redb **before** the overlay — the order `I-CP9`
    forbids. -/
def getRedbFirst (s : Store) (k : Nat) : Option Nat :=
  match lookupIn s.redb k with
  | some v => some v
  | none => lookupIn s.overlay k

/-- **The ordering is what the map needs.** With redb read first, a `put`
    over a key redb already holds is invisible until the drainer runs, so the
    store's read is not the abstract `apply`: the read-after-write race. -/
theorem redb_first_read_breaks_refinement (k v v' : Nat) (q : List (Nat × Nat))
    (hv : v ≠ v') :
    getRedbFirst (put ⟨[], [(k, v')], q⟩ k v) k ≠ some v ∧
      get (put ⟨[], [(k, v')], q⟩ k v) k = some v := by
  refine ⟨?_, Kiseki.Protocols.CompositionOverlayAndCache.read_after_write_sees_the_write _ k v⟩
  show (match (if k = k then some v' else lookupIn [] k) with
        | some x => some x
        | none => lookupIn [(k, v)] k) ≠ some v
  rw [ite_eq_left rfl]
  intro h
  injection h with h
  exact hv h.symm

/-! ## `I-L9` → `I-L3` -/

/-- What happens to a shard's log at one step: a delta is appended, or the
    inline threshold changes. -/
inductive LogOp where
  | append (d : MDelta)
  | threshold (bytes : Nat)

def logAt (op : Nat → LogOp) : Nat → List MDelta
  | 0 => []
  | t + 1 =>
    match op t with
    | .append d => logAt op t ++ [d]
    | .threshold b => (logAt op t).map (fun d => applyThresholdChange d b)

/-- A threshold change leaves a whole log as it was: the module's
    `threshold_change_leaves_existing_delta_untouched`, per entry. -/
theorem threshold_change_leaves_log (L : List MDelta) (b : Nat) :
    L.map (fun d => applyThresholdChange d b) = L := by
  induction L with
  | nil => rfl
  | cons d L ih =>
    show applyThresholdChange d b :: L.map (fun d => applyThresholdChange d b) = d :: L
    rw [Kiseki.Protocols.CompositionOverlayAndCache.threshold_change_leaves_existing_delta_untouched,
      ih]

/-- **The map.** Every shard's log is the module log read through `dec`. -/
def logExec (op : Nat → LogOp) (dec : MDelta → Delta) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t => { blank t with shards := fun _ => { log := (logAt op t).map dec } }
  label := fun _ => .noop

/-- **Bridge: `I-L9` → `I-L3`.** Under appends and threshold changes the
    log only grows: no threshold change rewrites a committed delta. -/
theorem inline_threshold_I_L3 (op : Nat → LogOp) (dec : MDelta → Delta) (cfg : Cfg) :
    I_L3 (logExec op dec cfg) := by
  intro t _
  show (logAt op t).map dec <+: (logAt op (t + 1)).map dec
  rw [logAt.eq_2]
  cases op t with
  | append d => exact ⟨[dec d], by rw [List.map_append]; rfl⟩
  | threshold b =>
    dsimp only
    rw [threshold_change_leaves_log]
    exact List.prefix_refl _

end Kiseki.Theorem.BridgeCompositionOverlayAndCache
