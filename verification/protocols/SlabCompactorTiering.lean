/-
  Mechanized Lean 4 proof for Kiseki's slab-EC compactor hot/cold tiering:
  durability-ordered `Hot -> Cold` location flips, migration gated on hot-tier
  quorum, whole-slab-only fragment deletion, eviction gated on confirmed cold
  durability, deterministic slab placement, and backlog-age backpressure
  (`I-SE1`, `I-SE2`, `I-SE3`, `I-SE4`, `I-SE5`, `I-SE6`, `ADR-048`).

  Scope note. ADR-048 was **Proposed** when this module was written and is
  Accepted since 2026-12-15, at a rev 2 that moves chunk location out of
  compositions into one per-chunk record; this model already keeps location
  as a field of a single per-chunk state, so it matches rev 2. The `I-SE`
  family was promoted into
  `specs/invariants.md` only on 2026-12-14. This module proves properties of
  the *specified* compactor rules. It is not evidence that any production
  function implements them, and no Anneal unit binds it to Rust.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.SlabCompactorTiering

abbrev NodeId := Nat
abbrev ChunkId := Nat

/-- Where a composition's `chunk_refs[i]` currently points (`ADR-048`). -/
inductive Location where
  | hot
  | cold
  deriving DecidableEq, Repr

/-- Per-chunk compactor state.

    `hotDurable` is the `min_acks`-durable confirmation on the hot tier that
    `I-SE2` requires *before* a migration may begin. `slabDurable` is the
    cold-tier slab's `min_acks` confirmation across its placement nodes, which
    `I-SE1` requires *before* the location flip becomes visible. -/
structure ChunkState where
  location : Location := Location.hot
  hotDurable : Bool := false
  slabDurable : Bool := false
  deriving DecidableEq, Repr

/-- The compactor's atomic migration step, as specified: the `Hot -> Cold`
    flip is applied only when BOTH durability preconditions hold. Otherwise
    the state is left exactly as it was — there is no partial flip. -/
def migrate (s : ChunkState) : ChunkState :=
  match s.hotDurable, s.slabDurable with
  | true, true => { s with location := Location.cold }
  | _, _ => s

/-- `I-SE1`: a chunk that reads `Cold` after a migration step, having started
    `Hot`, can only have got there with the cold-tier slab already durable on
    `min_acks` placement nodes. The flip never precedes slab durability, which
    is what preserves `I-L5` across tiers. -/
theorem cold_flip_implies_slab_durable
    (s : ChunkState) (hHot : s.location = Location.hot)
    (h : (migrate s).location = Location.cold) :
    s.slabDurable = true := by
  unfold migrate at h
  cases hd : s.hotDurable <;> cases sd : s.slabDurable <;>
    rw [hd, sd] at h <;> first
      | rfl
      | (rw [hHot] at h; exact Location.noConfusion h)

/-- `I-SE2`: likewise, a migration that lands `Cold` required the chunk's
    hot-tier `min_acks` confirmation first. The compactor MUST NOT migrate a
    chunk that is not yet durable where it currently lives — otherwise a
    crash mid-migration loses the only copy (`I-CS1`). -/
theorem cold_flip_implies_hot_durable
    (s : ChunkState) (hHot : s.location = Location.hot)
    (h : (migrate s).location = Location.cold) :
    s.hotDurable = true := by
  unfold migrate at h
  cases hd : s.hotDurable <;> cases sd : s.slabDurable <;>
    rw [hd, sd] at h <;> first
      | rfl
      | (rw [hHot] at h; exact Location.noConfusion h)

/-- A chunk still resident on the hot tier stays there unless both durability
    conditions are met: migration is a no-op on an unprepared chunk. -/
theorem migrate_noop_without_both_confirmations
    (s : ChunkState) (h : s.hotDurable = false) :
    migrate s = s := by
  unfold migrate
  rw [h]

/-- Whether hot-tier eviction of a chunk is permitted (`I-SE4`). -/
def evictAllowed (s : ChunkState) : Bool :=
  match s.location, s.slabDurable with
  | Location.cold, true => true
  | _, _ => false

/-- `I-SE4`: eviction is permitted ONLY when the chunk's ref already reads
    `Cold` AND the slab quorum has confirmed durability. Both conjuncts are
    recovered from the gate, so a chunk can never be dropped from the hot tier
    while it is the only durable copy. -/
theorem evict_implies_cold_and_durable
    (s : ChunkState) (h : evictAllowed s = true) :
    s.location = Location.cold ∧ s.slabDurable = true := by
  unfold evictAllowed at h
  cases hl : s.location <;> cases hd : s.slabDurable <;>
    rw [hl, hd] at h <;> first
      | exact absurd h (by decide)
      | exact ⟨rfl, rfl⟩

/-- Per-chunk refcounts for the chunks packed into one slab. -/
def allUnreferenced : List Nat → Bool
  | [] => true
  | r :: rest => (r == 0) && allUnreferenced rest

/-- `I-SE3` (whole-slab-only deletion, step): if a slab is deletable then the
    first chunk in it is unreferenced and the remainder is deletable too.
    Iterating this is the invariant's "every chunk in the slab is
    unreferenced" — a slab with any live chunk is not deletable, and must be
    rewritten instead. -/
theorem slab_deletable_head_unreferenced
    (r : Nat) (rest : List Nat) (h : allUnreferenced (r :: rest) = true) :
    r = 0 ∧ allUnreferenced rest = true := by
  unfold allUnreferenced at h
  have hsplit := Bool.and_eq_true _ _ |>.mp h
  exact ⟨Nat.eq_of_beq_eq_true hsplit.left, hsplit.right⟩

/-- `I-SE3` (partial deletion is refused): a slab containing a referenced
    chunk is not deletable. Partial deletions rewrite the slab; they never
    delete fragments. -/
theorem referenced_chunk_blocks_slab_deletion
    (r : Nat) (rest : List Nat) (h : r = 0 → False) :
    allUnreferenced (r :: rest) = false := by
  unfold allUnreferenced
  cases hr : r with
  | zero => exact (h hr).elim
  | succ k => rfl

/-- Deterministic rendezvous placement for a slab fragment (`I-SE5`): a pure
    function of the slab key and the candidate node set. Modelled abstractly —
    the invariant's content is that slab placement reuses per-PUT EC's
    `pick_placement` and introduces NO separate slab placement state. -/
def pickPlacement (score : Nat → Nat → Nat) (slabKey : Nat) : List NodeId → List NodeId
  | [] => []
  | n :: rest =>
    let tail := pickPlacement score slabKey rest
    if score slabKey n == 0 then tail else n :: tail

/-- `I-SE5`: placement is a deterministic function of the slab key and the
    candidate list alone. Two nodes agreeing on those agree on the fragment
    placement — there is no separate, corruptible slab placement state for
    them to diverge on. -/
theorem placement_deterministic
    (score : Nat → Nat → Nat) (k₁ k₂ : Nat) (cands₁ cands₂ : List NodeId)
    (hk : k₁ = k₂) (hc : cands₁ = cands₂) :
    pickPlacement score k₁ cands₁ = pickPlacement score k₂ cands₂ := by
  cases hk; cases hc; rfl

/-- Compactor backlog backpressure gate (`I-SE6`): sustained backlog age
    beyond the threshold, while the pool is at its hard limit, withdraws
    async-ack eligibility for that pool. -/
def backpressureEngaged (oldestPendingAgeSecs : Nat) (atHardLimit : Bool) : Bool :=
  match atHardLimit with
  | false => false
  | true => decide (60 < oldestPendingAgeSecs)

/-- `I-SE6`: backpressure engages only at the hard limit, and only once the
    oldest pending migration is older than 60 s. A pool below its hard limit
    never loses async-ack eligibility to the compactor, however deep its
    backlog. -/
theorem backpressure_requires_hard_limit
    (age : Nat) (h : backpressureEngaged age false = true) : False :=
  Bool.noConfusion h

/-- `I-SE6` (threshold is strict): a pool at its hard limit whose oldest
    pending migration is within 60 s does not engage backpressure. -/
theorem backpressure_not_engaged_within_threshold
    (age : Nat) (h : age ≤ 60) :
    backpressureEngaged age true = false := by
  show decide (60 < age) = false
  exact decide_eq_false (Nat.not_lt.mpr h)

end Kiseki.Protocols.SlabCompactorTiering
