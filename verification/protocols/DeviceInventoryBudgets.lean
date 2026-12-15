/-
  Mechanized Lean 4 proof for Kiseki's cluster-side device inventory and
  per-tier metadata placement: deterministic path resolution, per-node budget
  admissibility, the Strict-mode policy apply gate, canonical summation,
  per-store WAL age bounds that do not weaken with store count, and
  demand-driven flush barriers (`I-DI2`, `I-DI4`, `I-DI6`, `I-DI7`, `I-DI8`,
  `I-DI9`, `I-DI10`, `I-DI11`, `I-DI12`, `ADR-049`).

  Scope note. ADR-049 was **Proposed** when this module was written and is
  Accepted since 2026-12-15 (rev 7); the `I-DI` family was promoted into
  `specs/invariants.md` only on 2026-12-14 (thirteen invariants, not the ten
  `enforcement-parity.md` listed). This module proves properties of the
  *specified* rules; no Anneal unit binds it to Rust.

  **Modelling limitation, stated rather than hidden.** `I-DI10` exists
  precisely because Float64 addition is non-associative, so two nodes summing
  the same capacities in different orders can disagree in the last bits. This
  model uses `Nat`, where addition IS associative and commutative — so the
  theorems below capture *that a canonical order yields a unique total*, but
  they do NOT and cannot capture the float hazard the invariant was written
  to defend against. Read `canonical_sum_is_order_insensitive` as modelling
  the exact-arithmetic skeleton only. Closing that gap needs a Float model,
  which is out of scope here.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.DeviceInventoryBudgets

abbrev NodeId := Nat
abbrev Bytes := Nat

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

/-- Policy enforcement mode (`ADR-049` §D9). -/
inductive PolicyMode where
  | strict
  | bestEffort
  deriving DecidableEq, Repr

/-- The three shares a node's fast capacity is divided into. -/
structure NodeBudget where
  nodeId : NodeId
  metadataShare : Bytes
  smallFileShare : Bytes
  headroomShare : Bytes
  fastCapacity : Bytes
  deriving DecidableEq, Repr

def NodeBudget.sumShares (b : NodeBudget) : Bytes :=
  b.metadataShare + b.smallFileShare + b.headroomShare

/-- `I-DI8`'s admissibility test for a single node. -/
def NodeBudget.admissible (b : NodeBudget) : Bool :=
  decide (b.sumShares ≤ b.fastCapacity)

/-- `I-DI8`: an admissible node budget really does fit inside the node's fast
    capacity. This is the guard against an operator's `Absolute` budgets
    overcommitting an individual node even when the cluster aggregate fits. -/
theorem admissible_implies_fits (b : NodeBudget) (h : b.admissible = true) :
    b.sumShares ≤ b.fastCapacity :=
  of_decide_eq_true h

/-- `I-DI8` (contrapositive): a node whose shares exceed its fast capacity is
    rejected by the test — it cannot be admitted by any mode that consults it. -/
theorem overcommit_is_inadmissible
    (b : NodeBudget) (h : b.fastCapacity < b.sumShares) :
    b.admissible = false :=
  decide_eq_false (Nat.not_le.mpr h)

/-- Every node in the cluster passes `I-DI8`. -/
def allAdmissible : List NodeBudget → Bool
  | [] => true
  | b :: rest => b.admissible && allAdmissible rest

/-- `I-DI9` (Strict-mode apply gate, step): if the gate admits a policy then
    the first node satisfies `I-DI8` and the remaining nodes are themselves
    admitted. Iterating gives "no node violates `I-DI8` under the new
    policy", which is what `SetPlacementPolicy` must re-check at apply time
    rather than at the next node restart. -/
theorem gate_admits_implies_head_fits
    (b : NodeBudget) (rest : List NodeBudget) (h : allAdmissible (b :: rest) = true) :
    b.sumShares ≤ b.fastCapacity ∧ allAdmissible rest = true := by
  unfold allAdmissible at h
  have hsplit := Bool.and_eq_true _ _ |>.mp h
  exact ⟨admissible_implies_fits b hsplit.left, hsplit.right⟩

/-- The apply decision for a candidate policy under a given mode. `Strict`
    REJECTS an overcommitting policy outright (the `LogCommand` returns
    `Err(PolicyOvercommit)` and catalog state is unchanged); `BestEffort`
    applies and emits rebudget events. -/
def applyAccepted (mode : PolicyMode) (nodes : List NodeBudget) : Bool :=
  match mode with
  | PolicyMode.strict => allAdmissible nodes
  | PolicyMode.bestEffort => true

/-- `I-DI9`: under Strict mode an accepted apply guarantees cluster-wide
    `I-DI8` compliance. The rejection is observable at apply time. -/
theorem strict_accept_implies_all_admissible
    (nodes : List NodeBudget) (h : applyAccepted PolicyMode.strict nodes = true) :
    allAdmissible nodes = true := h

/-- `I-DI9`: BestEffort never rejects — it applies and reports. Recorded so
    the asymmetry between the modes is explicit rather than assumed. -/
theorem besteffort_always_accepts (nodes : List NodeBudget) :
    applyAccepted PolicyMode.bestEffort nodes = true := rfl

/-- Canonical cluster aggregate: fold capacities in ascending `NodeId` order. -/
def sumCapacities : List Bytes → Bytes
  | [] => 0
  | c :: rest => c + sumCapacities rest

/-- `I-DI7`/`I-DI10` (determinism): the aggregate is a function of the
    capacity list alone — no time, no random, no node identity. Two nodes
    folding the same canonically-ordered inventory derive the same total. -/
theorem capacity_sum_deterministic
    (l₁ l₂ : List Bytes) (h : l₁ = l₂) :
    sumCapacities l₁ = sumCapacities l₂ := by
  cases h; rfl

/-- `I-DI10` (exact-arithmetic skeleton): the canonical sum distributes over
    concatenation, so splitting the inventory and summing the parts agrees
    with summing the whole. See the modelling limitation in the module header:
    under `Nat` this holds unconditionally, whereas the invariant exists
    because under Float64 it does not. -/
theorem canonical_sum_is_order_insensitive (l₁ l₂ : List Bytes) :
    sumCapacities (l₁ ++ l₂) = sumCapacities l₁ + sumCapacities l₂ := by
  induction l₁ with
  | nil => rw [List.nil_append]; show sumCapacities l₂ = 0 + sumCapacities l₂
           rw [Nat.zero_add]
  | cons c rest ih =>
    show c + sumCapacities (rest ++ l₂) = c + sumCapacities rest + sumCapacities l₂
    rw [ih, Nat.add_assoc]

/-- A resolved fjall store path, as `I-DI4` fixes its shape. -/
def resolvePath (mountPath : List String) (tierName : String) : List String :=
  mountPath ++ ["kiseki", tierName]

/-- `I-DI2` (resolver determinism): `resolve_path` is pure — equal
    `(inventory, policy)` snapshots yield equal paths. No time, no random. -/
theorem resolve_path_deterministic
    (m₁ m₂ : List String) (t₁ t₂ : String) (hm : m₁ = m₂) (ht : t₁ = t₂) :
    resolvePath m₁ t₁ = resolvePath m₂ t₂ := by
  cases hm; cases ht; rfl

/-- `I-DI4` (path subdirectory): every resolved path is the device mount
    followed by exactly `kiseki/<tier_name>`. Operators' `du`, backup and
    migration scripts depend on this shape. -/
theorem resolved_path_has_canonical_shape (m : List String) (t : String) :
    resolvePath m t = m ++ ["kiseki", t] := rfl

/-- A node's published inventory, reduced to what the catalog compares. -/
structure Inventory where
  nodeId : NodeId
  deviceCount : Nat
  freeBytes : Bytes
  deriving DecidableEq, Repr

/-- `I-DI6` (refresh idempotency): republishing identical inventory must be a
    no-op on the catalog — no `policy_revision` bump, no `last_change_ms`
    update. Modelled as: the revision advances only on a genuine change. -/
def refresh (current : Inventory) (revision : Nat) (published : Inventory) : Nat :=
  if published = current then revision else revision + 1

/-- `I-DI6`: an identical republish leaves the revision untouched. -/
theorem identical_refresh_is_noop (inv : Inventory) (rev : Nat) :
    refresh inv rev inv = rev := by
  show (if inv = inv then rev else rev + 1) = rev
  exact ite_true rfl rev (rev + 1)

/-- `I-DI6` (converse): a genuine change does bump the revision exactly once,
    so idempotency does not mask real inventory movement. -/
theorem changed_refresh_bumps_once
    (cur pub : Inventory) (rev : Nat) (h : pub = cur → False) :
    refresh cur rev pub = rev + 1 := by
  show (if pub = cur then rev else rev + 1) = rev + 1
  exact ite_false h rev (rev + 1)

/-- `I-DI11`: the derived flush interval for a tier budgeted at
    `loss_window_ms = W`. The bound is **per store**, so it is a function of
    `W` alone and not of how many stores the node happens to host. -/
def derivedInterval (lossWindowMs : Nat) (_storeCount : Nat) : Nat :=
  lossWindowMs

/-- `I-DI11` (the bound does not weaken as store count rises): a node hosting
    nine stores of a tier bounds each one exactly as tightly as a node hosting
    one. This is the invariant's central claim and the reason it is stated
    per store rather than per node. -/
theorem interval_independent_of_store_count (W n m : Nat) :
    derivedInterval W n = derivedInterval W m := rfl

/-- `I-DI11`: the derived interval never exceeds the budgeted loss window.
    A device that cannot sustain `W` is resolved by `PolicyMode`, which is
    explicitly NOT a violation of this invariant. -/
theorem interval_within_budget (W n : Nat) : derivedInterval W n ≤ W :=
  Nat.le_refl W

/-- A store participating in a node-level flush barrier. -/
structure Store where
  dirtySinceLastFlush : Bool
  deriving DecidableEq, Repr

/-- `I-DI12`: the barrier issues an fsync only for stores written since their
    last flush. -/
def fsyncCount : List Store → Nat
  | [] => 0
  | s :: rest => (if s.dirtySinceLastFlush then 1 else 0) + fsyncCount rest

/-- `I-DI12` (demand-driven): a barrier over stores with no writes since
    their last flush costs zero fsyncs. Idle stores are skipped, so a node
    hosting many quiet stores pays nothing for them. -/
theorem idle_stores_cost_no_fsyncs :
    ∀ (stores : List Store),
      (∀ s, s ∈ stores → s.dirtySinceLastFlush = false) → fsyncCount stores = 0
  | [], _ => rfl
  | s :: rest, h => by
    have hrest : fsyncCount rest = 0 :=
      idle_stores_cost_no_fsyncs rest
        (fun x hx => h x (List.mem_cons_of_mem s hx))
    have hs : s.dirtySinceLastFlush = false := h s List.mem_cons_self
    show (if s.dirtySinceLastFlush = true then 1 else 0) + fsyncCount rest = 0
    rw [hs, hrest]
    decide

end Kiseki.Protocols.DeviceInventoryBudgets
