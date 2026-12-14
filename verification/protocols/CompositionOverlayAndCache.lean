/-
  Mechanized Lean 4 proof for Kiseki's composition-store overlay ordering,
  hydrator registry cardinality, client cache ephemerality, inline-payload
  immutability, mmap support surface, and pNFS Data Server statelessness
  (`I-CP2`, `I-CP9`, `I-CC8`, `I-L9`, `I-O8`, `I-PN2`,
   `ADR-040`, RFC 8435).

  All six had **no Lean coverage of any kind** before 2026-12-14. `I-CP2`
  and `I-CP9` were corrected/promoted that day: `I-CP2`'s cardinality was
  "per node" and is now "per shard", and `I-CP9` was asserted by ADR-040
  (Accepted) but never added to `specs/invariants.md`. No Anneal unit binds
  this module to production Rust: it proves the specified rules only.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.CompositionOverlayAndCache

abbrev ShardId := Nat
abbrev Key := Nat
abbrev Value := Nat
abbrev PoolId := Nat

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

/-! ## `I-CP9` — write-behind overlay ordering -/

/-- The write-behind `CompositionStore`: an in-memory overlay in front of
    redb, plus the queue the redb drainer consumes. -/
structure Store where
  overlay : List (Key × Value)
  redb : List (Key × Value)
  queued : List (Key × Value)
  deriving DecidableEq, Repr

def lookupIn : List (Key × Value) → Key → Option Value
  | [], _ => none
  | (k, v) :: rest, q => if k = q then some v else lookupIn rest q

/-- `put` / `bind_name`: insert into the overlay **before** enqueuing for
    the drainer. The order of the two record updates below is the invariant. -/
def put (s : Store) (k : Key) (v : Value) : Store :=
  let withOverlay : Store := { s with overlay := (k, v) :: s.overlay }
  { withOverlay with queued := (k, v) :: withOverlay.queued }

/-- `get` / `lookup_name`: consult the overlay **before** falling through
    to redb. -/
def get (s : Store) (k : Key) : Option Value :=
  match lookupIn s.overlay k with
  | some v => some v
  | none => lookupIn s.redb k

/-- `I-CP9`, the property the ordering exists for: a read immediately after
    a write sees that write — **even though the drainer has not run and
    redb does not contain it yet**. Violating either half of the ordering
    re-introduces the read-after-write race. -/
theorem read_after_write_sees_the_write (s : Store) (k : Key) (v : Value) :
    get (put s k v) k = some v := by
  show (match lookupIn ((k, v) :: s.overlay) k with
        | some x => some x
        | none => lookupIn s.redb k) = some v
  show (match (if k = k then some v else lookupIn s.overlay k) with
        | some x => some x
        | none => lookupIn s.redb k) = some v
  rw [ite_true (rfl : k = k)]

/-- `I-CP9`: the write is also enqueued, so the overlay is a front for redb
    and not a replacement — durability still arrives via the drainer. -/
theorem write_is_also_enqueued_for_the_drainer (s : Store) (k : Key) (v : Value) :
    (put s k v).queued = (k, v) :: s.queued := rfl

/-- `I-CP9`: and the write lands in the overlay. Both halves together are
    the ordering requirement; either alone is insufficient. -/
theorem write_lands_in_overlay (s : Store) (k : Key) (v : Value) :
    (put s k v).overlay = (k, v) :: s.overlay := rfl

/-- `I-CP9`: `put` does not touch redb — the drainer is the only writer
    there, which is why the overlay read must come first. -/
theorem put_does_not_touch_redb (s : Store) (k : Key) (v : Value) :
    (put s k v).redb = s.redb := rfl

/-- `I-CP9`: with an empty overlay the read falls through to redb, so the
    overlay is a front and not a filter. -/
theorem empty_overlay_falls_through_to_redb (redb queued : List (Key × Value)) (k : Key) :
    get { overlay := [], redb := redb, queued := queued } k = lookupIn redb k := rfl

/-! ## `I-CP2` — at most one hydrator **per shard** -/

def shardRegistered (s : ShardId) : List ShardId → Bool
  | [] => false
  | x :: rest => decide (x = s) || shardRegistered s rest

/-- The registry's registration gate. It — not the backing store's writer
    discipline — is what `I-CP2` relies on. -/
def registerHydrator (registered : List ShardId) (s : ShardId) : Option (List ShardId) :=
  if shardRegistered s registered = true then none else some (s :: registered)

/-- `I-CP2`: a second registration for a shard that already has a hydrator
    is refused, which is what prevents a double-spawn under concurrent calls
    from the cluster-control apply hook. -/
theorem double_spawn_for_same_shard_refused
    (registered : List ShardId) (s : ShardId) (h : shardRegistered s registered = true) :
    registerHydrator registered s = none := by
  unfold registerHydrator
  exact ite_true h _ _

/-- `I-CP2`: registering a shard makes it registered, so the gate closes
    behind the first spawn. -/
theorem registration_closes_the_gate (registered : List ShardId) (s : ShardId) :
    shardRegistered s (s :: registered) = true := by
  show (decide (s = s) || shardRegistered s registered) = true
  rw [decide_eq_true (rfl : s = s), Bool.true_or]

/-- `I-CP2`, the 2026-12-14 correction: the bound is **per shard**, not per
    node. A second, *different* shard registers successfully — several
    hydrators coexist on one node, which is what `I-CP5b`'s per-shard halt
    map presupposes. The old "at most one per node" reading would forbid
    this and described neither the design nor the build. -/
theorem distinct_shard_registers_successfully
    (registered : List ShardId) (s : ShardId) (h : shardRegistered s registered = false) :
    registerHydrator registered s = some (s :: registered) := by
  unfold registerHydrator
  exact ite_false (by rw [h]; exact Bool.false_ne_true) _ _

/-- `I-CP2`: a fresh registry admits the first hydrator for any shard. -/
theorem empty_registry_admits_first_hydrator (s : ShardId) :
    registerHydrator [] s = some [s] := by
  unfold registerHydrator
  exact ite_false (by exact Bool.false_ne_true) _ _

/-! ## `I-CC8` — the client cache is ephemeral -/

inductive PoolStart where
  | createdNew
  | adopted (poolId : PoolId)
  deriving DecidableEq, Repr

/-- On process start: adopt `KISEKI_CACHE_POOL_ID` if configured, else
    create a new pool. -/
def startCache : Option PoolId → PoolStart
  | none => PoolStart.createdNew
  | some id => PoolStart.adopted id

/-- `kiseki-cache-scrub` on node boot and periodically: orphaned pools from
    crashed processes are removed, not inherited. -/
def scrubOrphans (_orphans : List PoolId) : List PoolId := []

/-- `I-CC8`: with no configured pool id the client creates a new pool rather
    than silently reusing whatever it finds on disk. -/
theorem unconfigured_client_creates_new_pool : startCache none = PoolStart.createdNew := rfl

/-- `I-CC8`: with a configured pool id the client adopts exactly it. -/
theorem configured_client_adopts_that_pool (id : PoolId) :
    startCache (some id) = PoolStart.adopted id := rfl

/-- `I-CC8`: the scrub leaves no orphaned pool behind, for any set of
    orphans — so cached plaintext from a crashed process does not survive a
    node boot. Together with `I-CC2` this is what makes the cache
    ephemeral rather than merely usually-empty. -/
theorem scrub_wipes_every_orphan (orphans : List PoolId) : scrubOrphans orphans = [] := rfl

/-! ## `I-L9` — inlined payloads are immutable, thresholds prospective -/

structure Delta where
  inlinePayload : Nat
  inlined : Bool
  deriving DecidableEq, Repr

/-- A change to `inline_threshold_bytes` does not re-evaluate deltas that
    were already written. -/
def applyThresholdChange (d : Delta) (_newThresholdBytes : Nat) : Delta := d

/-- `I-L9`: an existing delta is untouched by a threshold change. -/
theorem threshold_change_leaves_existing_delta_untouched (d : Delta) (t : Nat) :
    applyThresholdChange d t = d := rfl

/-- `I-L9`: stated as independence — an existing delta agrees across **two
    arbitrary** new thresholds, so no threshold change is retroactive in
    either direction. Re-evaluating would mutate an inlined payload, which
    the first clause forbids outright. -/
theorem threshold_changes_apply_prospectively_only (d : Delta) (t₁ t₂ : Nat) :
    applyThresholdChange d t₁ = applyThresholdChange d t₂ := rfl

/-- `I-L9`: the payload itself is immutable after write. -/
theorem inline_payload_immutable_after_write (d : Delta) (t : Nat) :
    (applyThresholdChange d t).inlinePayload = d.inlinePayload
    ∧ (applyThresholdChange d t).inlined = d.inlined := ⟨rfl, rfl⟩

/-! ## `I-O8` — the mmap support surface -/

inductive MmapMode where
  | readOnly
  | writableShared
  deriving DecidableEq, Repr

inductive MmapResult where
  | supported
  | enotsup
  deriving DecidableEq, Repr

def mmap : MmapMode → MmapResult
  | MmapMode.readOnly => MmapResult.supported
  | MmapMode.writableShared => MmapResult.enotsup

/-- `I-O8`: a writable shared mapping returns `ENOTSUP` rather than being
    accepted and then silently failing to propagate writes. -/
theorem writable_shared_mmap_is_enotsup : mmap MmapMode.writableShared = MmapResult.enotsup := rfl

/-- `I-O8`: read-only mapping is supported, so the refusal is scoped. -/
theorem read_only_mmap_is_supported : mmap MmapMode.readOnly = MmapResult.supported := rfl

/-! ## `I-PN2` — the pNFS Data Server holds no persistent state -/

structure Fh4 where
  compositionId : Nat
  byteStart : Nat
  byteLen : Nat
  deriving DecidableEq, Repr

/-- The DS read takes an `fh4` and the gateway — and **no Data Server
    state**. Statelessness is structural here: there is no DS state
    parameter to carry across a crash. All open-, lock- and layout-state
    lives on the MDS (RFC 8435 `tightly_coupled`). -/
def dsRead (gateway : Nat → Nat) (fh : Fh4) : Nat := gateway fh.compositionId

/-- The DS after `n` crashes. -/
def afterCrashes (_n : Nat) (gateway : Nat → Nat) : Nat → Nat := gateway

/-- `I-PN2`: DS crash recovery is a no-op — a client re-entering with the
    same `fh4` gets the same answer regardless of how many crashes
    intervened. Proved across **two arbitrary** crash counts, which is the
    statelessness claim rather than a statement about one restart. -/
theorem ds_crash_recovery_is_a_noop
    (gateway : Nat → Nat) (fh : Fh4) (n m : Nat) :
    dsRead (afterCrashes n gateway) fh = dsRead (afterCrashes m gateway) fh := rfl

/-- `I-PN2`: the DS delegates — its answer is the gateway's answer for the
    indicated composition, so it holds nothing of its own to lose. -/
theorem ds_delegates_to_gateway (gateway : Nat → Nat) (fh : Fh4) :
    dsRead gateway fh = gateway fh.compositionId := rfl

end Kiseki.Protocols.CompositionOverlayAndCache
