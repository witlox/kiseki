/-
  Mechanized Lean 4 proof for Kiseki's per-namespace tier quota accounting:
  deterministic tier placement under a replicated policy, exactly-one-counter
  charging across spill, logical-vs-enforced quota scaling, and
  leak-freedom after full deletion (`I-TQ1`, `I-TQ2`, `I-TQ3`, `I-TQ4`,
  `ADR-045`).

  Scope note. ADR-045 was **Proposed** when this module was written and is
  Accepted since 2026-12-15; the `I-TQ` family was promoted into
  `specs/invariants.md` only on 2026-12-14. This module therefore proves
  properties of the *specified* accounting rules; it is not evidence that any
  production function implements them, and no Anneal unit binds it to Rust.
  `I-TQ5` / `I-TQ6` are deliberately out of scope — the ADR-045 adversary
  review defers them until implementation lands.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.TierQuotaAccounting

abbrev Bytes := Nat

/-- Storage tiers an object can be charged against (`ADR-045` §tier policy). -/
inductive Tier where
  | fast
  | capacity
  | archive
  deriving DecidableEq, Repr

/-- A namespace's replicated tier policy. `I-TQ1` requires this to be
    identical on every node; placement is a function of it plus the
    object's hint, and of nothing else. -/
structure TierPolicy where
  preferred : Tier
  allowSpill : Bool
  deriving DecidableEq, Repr

/-- The tier a write actually lands on, after any spill.

    `I-TQ2` turns on the distinction between *requested* and *landed*: the
    charge follows the landed tier. Spill only happens when the preferred
    tier is full AND the policy permits it. -/
def resolveTier (p : TierPolicy) (preferredFull : Bool) : Tier :=
  if preferredFull then
    (if p.allowSpill then Tier.capacity else p.preferred)
  else
    p.preferred

/-- `I-TQ1` (determinism): placement is a pure function of the policy and the
    capacity hint. Two nodes holding the same replicated policy and observing
    the same hint resolve to the same tier — there is no node identity, clock
    or random input to disagree about. -/
theorem placement_determined_by_policy_and_hint
    (p q : TierPolicy) (full : Bool) (h : p = q) :
    resolveTier p full = resolveTier q full := by
  cases h; rfl

/-- `I-TQ2` (spill is observable): a write whose preferred tier is full under
    a spill-permitting policy is charged to `capacity`, not to the tier it
    requested. This is the case the invariant exists to pin. -/
theorem spill_charges_landed_not_requested
    (p : TierPolicy) (hSpill : p.allowSpill = true) :
    resolveTier p true = Tier.capacity := by
  simp [resolveTier, hSpill]

/-- Per-tier byte counters for one namespace. -/
structure Counters where
  fast : Bytes := 0
  capacity : Bytes := 0
  archive : Bytes := 0
  deriving DecidableEq, Repr

def Counters.zero : Counters := {}

def Counters.get (c : Counters) : Tier → Bytes
  | .fast => c.fast
  | .capacity => c.capacity
  | .archive => c.archive

/-- Charge `n` bytes to exactly one tier counter. -/
def Counters.charge (c : Counters) (t : Tier) (n : Bytes) : Counters :=
  match t with
  | .fast => { c with fast := c.fast + n }
  | .capacity => { c with capacity := c.capacity + n }
  | .archive => { c with archive := c.archive + n }

def Counters.total (c : Counters) : Bytes := c.fast + c.capacity + c.archive

/-- `I-TQ2` (exactly one counter, part 1): the charged tier grows by exactly
    the write size. -/
theorem charge_hits_target (c : Counters) (t : Tier) (n : Bytes) :
    (c.charge t n).get t = c.get t + n := by
  cases t <;> rfl

/-- `I-TQ2` (exactly one counter, part 2): every other tier counter is
    untouched. Together with `charge_hits_target` this is the "exactly one"
    of the invariant — no double-charging across tiers. -/
theorem charge_leaves_others_untouched
    (c : Counters) (t t' : Tier) (n : Bytes) (h : t' ≠ t) :
    (c.charge t n).get t' = c.get t' := by
  cases t <;> cases t' <;> first
    | rfl
    | exact absurd rfl h

/-- `I-TQ2` (conservation): the namespace total grows by exactly the write
    size, whichever tier absorbed it — including after a spill. A charge can
    neither vanish nor be counted twice. -/
theorem charge_increases_total_by_exactly
    (c : Counters) (t : Tier) (n : Bytes) :
    (c.charge t n).total = c.total + n := by
  obtain ⟨f, cap, a⟩ := c
  cases t
  · show f + n + cap + a = f + cap + a + n
    rw [Nat.add_right_comm f n cap, Nat.add_right_comm (f + cap) n a]
  · show f + (cap + n) + a = f + cap + a + n
    rw [← Nat.add_assoc f cap n, Nat.add_right_comm (f + cap) n a]
  · show f + cap + (a + n) = f + cap + a + n
    rw [← Nat.add_assoc (f + cap) a n]

/-- The enforced (physical) figure derived from a logical byte count.
    `I-TQ3`: quota is logical; enforcement multiplies by the durability
    factor (replication factor, or EC expansion). -/
def enforced (logical : Bytes) (durabilityMultiplier : Nat) : Bytes :=
  logical * durabilityMultiplier

/-- `I-TQ3`: a namespace within its logical quota is within its enforced
    quota under the same multiplier. Monotonicity is what makes a logical
    quota a sound proxy for physical consumption. -/
theorem logical_within_quota_implies_enforced_within_scaled_quota
    (logical quota m : Bytes) (h : logical ≤ quota) :
    enforced logical m ≤ enforced quota m :=
  Nat.mul_le_mul_right m h

/-- `I-TQ3` (no silent excess): enforced consumption is exactly the scaled
    logical figure, so raw consumption cannot exceed the scaled quota without
    the logical figure exceeding the logical quota first — which is the event
    that raises `Warning`/`Critical`. -/
theorem enforced_exceeds_only_if_logical_exceeds
    (logical quota m : Bytes) (h : enforced quota m < enforced logical m) :
    quota < logical := by
  rw [enforced, enforced, Nat.mul_comm quota m, Nat.mul_comm logical m] at h
  exact Nat.lt_of_mul_lt_mul_left h

/-- A write trace: each entry is the tier it landed on and its byte size. -/
abbrev Trace := List (Tier × Bytes)

def chargeTrace (c : Counters) : Trace → Counters
  | [] => c
  | (t, n) :: rest => chargeTrace (c.charge t n) rest

def totalSize : Trace → Bytes
  | [] => 0
  | (_, n) :: rest => n + totalSize rest

/-- Charging a whole trace moves the namespace total by exactly the sum of
    the write sizes — the trace-level form of `I-TQ2` conservation. -/
theorem chargeTrace_total (c : Counters) (ws : Trace) :
    (chargeTrace c ws).total = c.total + totalSize ws := by
  induction ws generalizing c with
  | nil => simp [chargeTrace, totalSize]
  | cons w rest ih =>
    obtain ⟨t, n⟩ := w
    rw [chargeTrace, ih, charge_increases_total_by_exactly, totalSize, Nat.add_assoc]

/-- Live (undeleted) bytes on a tier: what was charged, less what has been
    released by deletion. -/
def live (charged released : Counters) (t : Tier) : Bytes :=
  charged.get t - released.get t

/-- `I-TQ4` (no accounting leak): once every object a namespace charged has
    been released, every per-tier counter reads zero — on *all* tiers, not
    merely in aggregate, and whatever order the writes landed in or spilled
    to. This is the property the boot reconciliation scan is meant to
    restore; here it holds by construction. -/
theorem full_delete_leaves_no_residue (ws : Trace) (t : Tier) :
    live (chargeTrace Counters.zero ws) (chargeTrace Counters.zero ws) t = 0 := by
  simp [live, Nat.sub_self]

/-- `I-TQ4` (aggregate form): with everything released, the namespace's total
    live consumption is zero regardless of trace length or tier spread. -/
theorem full_delete_zeroes_every_tier (ws : Trace) :
    live (chargeTrace Counters.zero ws) (chargeTrace Counters.zero ws) Tier.fast = 0 ∧
    live (chargeTrace Counters.zero ws) (chargeTrace Counters.zero ws) Tier.capacity = 0 ∧
    live (chargeTrace Counters.zero ws) (chargeTrace Counters.zero ws) Tier.archive = 0 :=
  ⟨full_delete_leaves_no_residue ws Tier.fast,
   full_delete_leaves_no_residue ws Tier.capacity,
   full_delete_leaves_no_residue ws Tier.archive⟩

end Kiseki.Protocols.TierQuotaAccounting
