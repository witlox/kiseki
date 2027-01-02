/-
  Phase 23b, rule 6: bridge for `SlabCompactorTiering` (`I-SE1`, `I-SE3`,
  `I-SE4`; ADR-048 rev 2).

  **The map.** ADR-048 rev 2 and `theorem.md` C9: where a chunk lives is a
  per-chunk record, never part of the folded state, so tiering emits no
  delta. The abstract chunk id is therefore the *logical* chunk, and the
  abstract `durable c` is "durable at the location its record names":

      durAt s = s.hotDurable   if s.location = hot
                s.slabDurable  if s.location = cold

  The compactor state is `Nat → ChunkState`. One composition, a single
  delta on shard `(0, 0)` referencing the chunk list `refs`, is the whole
  truth and never changes (C9). The module's three steps act on the chunk
  records:

  * `migrate c` — the module's `migrate`;
  * `evict c`   — drops the hot copy (`hotDurable := false`), only when the
                  module's `evictAllowed` holds;
  * `deleteSlab sl` — drops the cold copies of the chunks in `sl`, only when
                  the module's `allUnreferenced` holds of the slab's refcount
                  table. The table is read through the abstraction function
                  `refcount refs c = if c is referenced then 1 else 0`: the
                  map assumes the table is accurate (that is `I-C1`'s job,
                  not this module's).

  Every other `Sys` field is a default. Labels are `noop`: a compactor step
  is invisible to the truth (C9).

  **What this proves.** The mapped execution satisfies `I_C2` and `I_V4`
  (a durable chunk stops being durable only if unreferenced), from the
  module's `cold_flip_implies_slab_durable` (`I-SE1`),
  `evict_implies_cold_and_durable` (`I-SE4`) and
  `slab_deletable_head_unreferenced` (`I-SE3`). With an initial-state
  hypothesis it also satisfies `I_L5`, and then `refs_durable` of
  `TheoremDerivation.lean` gives: every referenced chunk is durable at every
  step of every compactor trace.

  **What it does not prove.** `I_L5`'s per-step conjunct holds here for a
  reason that owes nothing to the module: a compactor step never makes a
  chunk newly referenced (C9). The module's results support `I_C2`/`I_V4`,
  not `I_L5` — see the bridge report. `I-SE2` (`cold_flip_implies_hot_durable`)
  is not used: the module's `migrate` is atomic, so the window `I-SE2`
  guards (a crash mid-migration) exists in neither model. `I-SE5` and
  `I-SE6` are not bridged.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import SlabCompactorTiering

namespace Kiseki.Theorem.BridgeSlabCompactorTiering

open Kiseki.Theorem
open Kiseki.Protocols.SlabCompactorTiering (ChunkState Location migrate evictAllowed
  allUnreferenced cold_flip_implies_slab_durable evict_implies_cold_and_durable
  slab_deletable_head_unreferenced)

/-! ## The map -/

/-- Boolean list membership, kept local so no library lemma about `elem`
    is needed. -/
def memB : List Nat → Nat → Bool
  | [], _ => false
  | x :: xs, c => Nat.beq x c || memB xs c

theorem memB_of_mem : ∀ {l : List Nat} {c : Nat}, c ∈ l → memB l c = true
  | _ :: _, _, .head _ => by
      show (Nat.beq _ _ || _) = true
      rw [Nat.beq_refl, Bool.true_or]
  | x :: _, _, .tail _ h => by
      show (Nat.beq x _ || _) = true
      rw [memB_of_mem h, Bool.or_true]

theorem mem_of_memB : ∀ {l : List Nat} {c : Nat}, memB l c = true → c ∈ l
  | [], _, h => Bool.noConfusion h
  | x :: xs, c, h => by
      have h' : (Nat.beq x c || memB xs c) = true := h
      cases hx : Nat.beq x c with
      | true => rw [Nat.eq_of_beq_eq_true hx]; exact List.Mem.head _
      | false =>
        rw [hx, Bool.false_or] at h'
        exact List.Mem.tail _ (mem_of_memB h')

/-- The abstraction function of the slab's per-chunk refcount table. -/
def refcount (refs : List Nat) (c : Nat) : Nat := if memB refs c = true then 1 else 0

/-- Abstract `durable`: durable where the chunk's location record points. -/
def durAt (s : ChunkState) : Bool :=
  match s.location with
  | .hot => s.hotDurable
  | .cold => s.slabDurable

inductive TStep where
  | migrate (c : Nat)
  | evict (c : Nat)
  | deleteSlab (sl : List Nat)
  | idle

/-- One compactor step on the chunk records. -/
def tstep (refs : List Nat) (st : Nat → ChunkState) : TStep → Nat → ChunkState
  | .migrate c, x => if Nat.beq x c = true then migrate (st x) else st x
  | .evict c, x =>
      if (Nat.beq x c && evictAllowed (st x)) = true then { st x with hotDurable := false }
      else st x
  | .deleteSlab sl, x =>
      if (allUnreferenced (sl.map (refcount refs)) && memB sl x) = true then
        { st x with slabDurable := false }
      else st x
  | .idle, x => st x

def trace (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep) :
    Nat → Nat → ChunkState
  | 0 => st0
  | t + 1 => tstep refs (trace refs st0 ops t) (ops t)

def s0 : ShardId := (0, 0)

/-- The one composition: a live delta referencing `refs`. -/
def comp (refs : List Nat) : Delta :=
  { idem := 0, key := (0, 0), client := 0, persp := 0, epoch := 0, refs := refs,
    tomb := false }

def shard0 (refs : List Nat) : Shard := { used := true, log := [comp refs] }

def shardsOf (refs : List Nat) (s : ShardId) : Shard := if s = s0 then shard0 refs else {}

def sysOf (refs : List Nat) (st : Nat → ChunkState) : Sys :=
  { now := 0, shards := shardsOf refs, map := fun _ => s0,
    durable := fun c => durAt (st c), holds := [], pins := [], derived := [],
    sysKeys := [], tenantKey := fun _ => .live, copies := fun _ => 0, cpLog := [],
    audit := [] }

def cfg0 : Cfg :=
  { rf := fun _ _ => 1, rf_pos := fun _ _ => Nat.le_refl 1, backpressure := fun _ => false,
    tenantExport := exportFor }

/-- The mapped execution of a compactor trace. -/
def execOf (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep) : Exec :=
  { cfg := cfg0, sys := fun t => sysOf refs (trace refs st0 ops t), label := fun _ => .noop }

/-! ## What the mapped state references -/

theorem refsOf_shard0 {refs : List Nat} {c : Nat} {σ : State}
    (hσ : σ = apply State.empty (comp refs)) (h : refsOf σ c) : c ∈ refs := by
  rcases h with ⟨k, d, hk, hc⟩
  rw [hσ] at hk
  unfold apply at hk
  split at hk
  · have hd : comp refs = d := Option.some.inj hk
    rw [← hd] at hc
    exact hc
  · have hn : (none : Option Delta) = some d := hk
    exact nomatch hn

theorem shardsOf_used {refs : List Nat} {s : ShardId} (h : (shardsOf refs s).used = true) :
    shardsOf refs s = shard0 refs := by
  unfold shardsOf at h ⊢
  split
  · rfl
  · split at h
    · contradiction
    · exact Bool.noConfusion h

theorem refsCurrent_mem {refs : List Nat} {st : Nat → ChunkState} {c : Nat}
    (h : (sysOf refs st).refsCurrent c) : c ∈ refs := by
  rcases h with ⟨s, hu, _, hr⟩
  have hs : shardsOf refs s = shard0 refs := shardsOf_used hu
  have hσ : ((sysOf refs st).shards s).visible = apply State.empty (comp refs) := by
    show (shardsOf refs s).visible = _
    rw [hs]; rfl
  exact refsOf_shard0 hσ hr

theorem refsLive_mem {refs : List Nat} {st : Nat → ChunkState} {c : Nat}
    (h : (sysOf refs st).refsLive c) : c ∈ refs := by
  rcases h with ⟨s, w, hl, hr⟩
  rcases hl with ⟨hu, _, hw⟩ | ⟨p, hp, _⟩
  · have hs : shardsOf refs s = shard0 refs := shardsOf_used hu
    have hσ : ((sysOf refs st).shards s).viewAt w = apply State.empty (comp refs) := by
      show (shardsOf refs s).viewAt w = _
      have hw' : w = 1 := by rw [hw]; show (shardsOf refs s).log.length = 1; rw [hs]; rfl
      rw [hs, hw']; rfl
    exact refsOf_shard0 hσ hr
  · exact nomatch hp

theorem not_refsIntent {refs : List Nat} {st : Nat → ChunkState} {c : Nat}
    (h : (sysOf refs st).refsIntent c) : False := by
  rcases h with ⟨s, d, hd, _⟩
  have hnil : ((sysOf refs st).shards s).intents = [] := by
    show (shardsOf refs s).intents = []
    unfold shardsOf; split <;> rfl
  rw [hnil] at hd
  exact nomatch hd

/-! ## The module's results, read through `durAt` -/

theorem migrate_cases (s : ChunkState) :
    migrate s = s ∨ migrate s = { s with location := Location.cold } := by
  unfold migrate
  cases hd : s.hotDurable <;> cases sd : s.slabDurable <;>
    first | exact Or.inl rfl | exact Or.inr rfl

theorem migrate_hotDurable (s : ChunkState) : (migrate s).hotDurable = s.hotDurable := by
  rcases migrate_cases s with h | h <;> rw [h]

theorem migrate_slabDurable (s : ChunkState) : (migrate s).slabDurable = s.slabDurable := by
  rcases migrate_cases s with h | h <;> rw [h]

/-- **`I-SE1` in the abstract model**: a migration step never makes a chunk
    that was durable (where its record pointed) non-durable (where its record
    now points). The one case that could — a `Hot → Cold` flip — is closed by
    the module's `cold_flip_implies_slab_durable`. -/
theorem migrate_preserves_durAt (s : ChunkState) (h : durAt s = true) :
    durAt (migrate s) = true := by
  cases hl : s.location with
  | hot =>
    have hh : s.hotDurable = true := by unfold durAt at h; rw [hl] at h; exact h
    cases hm : (migrate s).location with
    | hot => unfold durAt; rw [hm, migrate_hotDurable]; exact hh
    | cold =>
      unfold durAt; rw [hm, migrate_slabDurable]
      exact cold_flip_implies_slab_durable s hl hm
  | cold =>
    have hc : s.slabDurable = true := by unfold durAt at h; rw [hl] at h; exact h
    have hm : (migrate s).location = Location.cold := by
      rcases migrate_cases s with e | e <;> rw [e]
      · exact hl
    unfold durAt; rw [hm, migrate_slabDurable]; exact hc

/-- **`I-SE4` in the abstract model**: an allowed eviction leaves the chunk
    durable, because the module's `evict_implies_cold_and_durable` puts its
    record at `Cold` with the slab confirmed. -/
theorem evict_preserves_durAt (s : ChunkState) (h : evictAllowed s = true) :
    durAt { s with hotDurable := false } = true := by
  have ⟨hl, hd⟩ := evict_implies_cold_and_durable s h
  show (match s.location with | .hot => false | .cold => s.slabDurable) = true
  rw [hl]; exact hd

/-- `I-SE3`, iterated: the module's head-step lemma, applied down the slab. -/
theorem allUnreferenced_mem : ∀ (l : List Nat), allUnreferenced l = true → ∀ r ∈ l, r = 0
  | [], _, _, hr => nomatch hr
  | x :: xs, h, r, hr => by
    have ⟨h0, hrest⟩ := slab_deletable_head_unreferenced x xs h
    cases hr with
    | head => exact h0
    | tail _ h' => exact allUnreferenced_mem xs hrest r h'

/-- **`I-SE3` in the abstract model**: a deletable slab holds no referenced
    chunk. -/
theorem deletable_slab_unreferenced {refs sl : List Nat} {c : Nat}
    (h : allUnreferenced (sl.map (refcount refs)) = true) (hc : c ∈ sl) :
    memB refs c = false := by
  have h0 : refcount refs c = 0 :=
    allUnreferenced_mem _ h _ (List.mem_map_of_mem hc)
  cases hm : memB refs c with
  | false => rfl
  | true =>
    unfold refcount at h0
    rw [hm] at h0
    exact Nat.noConfusion h0

/-- No compactor step makes a durable *referenced* chunk non-durable. -/
theorem tstep_preserves_referenced (refs : List Nat) (st : Nat → ChunkState) (op : TStep)
    (c : Nat) (hr : c ∈ refs) (h : durAt (st c) = true) :
    durAt (tstep refs st op c) = true := by
  cases op with
  | migrate x =>
    show durAt (if Nat.beq c x = true then migrate (st c) else st c) = true
    split
    · exact migrate_preserves_durAt _ h
    · exact h
  | evict x =>
    show durAt (if (Nat.beq c x && evictAllowed (st c)) = true then
      { st c with hotDurable := false } else st c) = true
    split
    · next hc => exact evict_preserves_durAt _ (Bool.and_eq_true _ _ |>.mp hc).2
    · exact h
  | deleteSlab sl =>
    show durAt (if (allUnreferenced (sl.map (refcount refs)) && memB sl c) = true then
      { st c with slabDurable := false } else st c) = true
    split
    · next hc =>
      have ⟨hu, hm⟩ := Bool.and_eq_true _ _ |>.mp hc
      have hf := deletable_slab_unreferenced hu (mem_of_memB hm)
      rw [memB_of_mem hr] at hf
      exact Bool.noConfusion hf
    · exact h
  | idle => exact h

/-! ## The abstract lemmas for the mapped execution -/

/-- **Bridge: `I-C2`** (and `I-SE3`'s ρ entry) for every compactor trace. -/
theorem bridge_I_C2 (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep) :
    I_C2 (execOf refs st0 ops) := by
  intro t c hd hd'
  refine ⟨fun hcur => ?_, fun hi => not_refsIntent hi⟩
  have hp := tstep_preserves_referenced refs (trace refs st0 ops t) (ops t) c
    (refsCurrent_mem hcur) hd
  have : (execOf refs st0 ops |>.sys (t + 1)).durable c = true := hp
  rw [hd'] at this
  exact Bool.noConfusion this

/-- **Bridge: `I-V4`** for every compactor trace: a chunk a live prefix
    references never stops being durable. -/
theorem bridge_I_V4 (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep) :
    I_V4 (execOf refs st0 ops) := by
  intro t c hd hd' hl
  have hp := tstep_preserves_referenced refs (trace refs st0 ops t) (ops t) c
    (refsLive_mem hl) hd
  have : (execOf refs st0 ops |>.sys (t + 1)).durable c = true := hp
  rw [hd'] at this
  exact Bool.noConfusion this

/-- **`I-L5`** for the mapped execution, given that the referenced chunks
    start durable. Its per-step conjunct holds because a compactor step
    never creates a reference (C9) — no module theorem is needed for it, and
    none is used. -/
theorem mapped_I_L5 (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep)
    (h0 : ∀ c ∈ refs, durAt (st0 c) = true) :
    I_L5 (execOf refs st0 ops) := by
  refine ⟨fun c hc => ?_, fun _ _ hc => Or.inl hc⟩
  rcases hc with hl | hi
  · exact h0 c (refsLive_mem hl)
  · exact (not_refsIntent hi).elim

/-- **Corollary** (`refs_durable`, `TheoremDerivation.lean`): every chunk the
    composition references is durable at every step of every compactor
    trace that starts with its references durable. -/
theorem bridge_refs_durable (refs : List Nat) (st0 : Nat → ChunkState) (ops : Nat → TStep)
    (h0 : ∀ c ∈ refs, durAt (st0 c) = true) :
    ∀ t c, ((execOf refs st0 ops).sys t).refsLive c ∨ ((execOf refs st0 ops).sys t).refsIntent c →
      ((execOf refs st0 ops).sys t).durable c = true :=
  refs_durable (mapped_I_L5 refs st0 ops h0) (bridge_I_C2 refs st0 ops) (bridge_I_V4 refs st0 ops)

end Kiseki.Theorem.BridgeSlabCompactorTiering
