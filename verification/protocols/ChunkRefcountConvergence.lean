/-
  Mechanized Lean 4 distributed protocol proof for Kiseki's replicated chunk
  immutability, out-of-order refcount convergence (`pending_chunk_decrements`
  parking across the `ADR-047` async-ack window), and GC eligibility (`I-C1`,
  `I-C2`, `I-C2b`, GH `#241`).

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.ChunkRefcountConvergence

abbrev Digest := Nat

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

/-- Replicated `cluster_chunk_state[(tenant_id, chunk_id)]` entry in the shard
    Raft state machine, including the GH `#241` `pending_decrements` parking
    counter for `DecrementChunkRefcount` messages arriving ahead of their
    corresponding `ChunkAndDelta` creation entry. -/
structure ReplicatedChunkRow where
  created : Bool := false
  payloadDigest : Option Digest := none
  liveRefcount : Nat := 0
  pendingDecrements : Nat := 0
  retentionHolds : Nat := 0
  tombstoned : Bool := false
  deriving DecidableEq, Repr

inductive ChunkEvent where
  /-- `ChunkAndDelta` creation / dedup incorporation (+1 reference, fixes digest). -/
  | createOrDedup (digest : Digest)
  /-- `IncrementChunkRefcount` (+1 reference on existing or not-yet-created row). -/
  | incRef
  /-- `DecrementChunkRefcount` (-1 reference; parks if `liveRefcount = 0` prior to create). -/
  | decRef
  /-- Place a legal/compliance retention hold (`I-C2b`). -/
  | addHold
  /-- Release a retention hold (`I-C2b`). -/
  | releaseHold
  deriving DecidableEq, Repr

/-- Apply a single replicated chunk state-machine event (`I-C1`, `I-C2`, GH `#241`).
    Notice how `+1` incorporation drains a parked decrement if `pendingDecrements > 0`,
    materializing as `liveRefcount = 0, tombstoned = true` at birth when a delete
    raced ahead of create! -/
def applyEvent (row : ReplicatedChunkRow) (ev : ChunkEvent) : ReplicatedChunkRow :=
  match ev with
  | .createOrDedup d =>
    let fixedDigest := match row.payloadDigest with
      | some existing => some existing
      | none => some d
    if 0 < row.pendingDecrements then
      { row with
        created := true,
        payloadDigest := fixedDigest,
        pendingDecrements := row.pendingDecrements - 1,
        tombstoned := decide (row.liveRefcount = 0 ∧ row.pendingDecrements = 1) }
    else
      { row with
        created := true,
        payloadDigest := fixedDigest,
        liveRefcount := row.liveRefcount + 1,
        tombstoned := false }
  | .incRef =>
    if 0 < row.pendingDecrements then
      { row with
        pendingDecrements := row.pendingDecrements - 1,
        tombstoned := decide (row.liveRefcount = 0 ∧ row.pendingDecrements = 1) }
    else
      { row with
        liveRefcount := row.liveRefcount + 1,
        tombstoned := false }
  | .decRef =>
    if 0 < row.liveRefcount then
      let nextRef := row.liveRefcount - 1
      { row with
        liveRefcount := nextRef,
        tombstoned := decide (row.created = true ∧ nextRef = 0 ∧ row.pendingDecrements = 0) }
    else
      { row with
        pendingDecrements := row.pendingDecrements + 1,
        tombstoned := decide (row.created = true) }
  | .addHold =>
    { row with retentionHolds := row.retentionHolds + 1 }
  | .releaseHold =>
    { row with retentionHolds := row.retentionHolds - 1 }

def applyTrace (init : ReplicatedChunkRow) (evs : List ChunkEvent) : ReplicatedChunkRow :=
  evs.foldl applyEvent init

/-- **`I-C1` Chunk Content Immutability**:
    Once `row.payloadDigest = some d`, NO sequence of `ChunkEvent` transitions
    can ever alter or clear `payloadDigest`. -/
theorem applyEvent_preserves_digest
    (row : ReplicatedChunkRow) (ev : ChunkEvent) (d : Digest)
    (hDig : row.payloadDigest = some d) :
    (applyEvent row ev).payloadDigest = some d := by
  cases ev with
  | createOrDedup dNew =>
    dsimp only [applyEvent]
    rw [hDig]
    dsimp only
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl h => rw [ite_true h]
    | inr h => rw [ite_false h]
  | incRef =>
    dsimp only [applyEvent]
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl h => rw [ite_true h]; exact hDig
    | inr h => rw [ite_false h]; exact hDig
  | decRef =>
    dsimp only [applyEvent]
    cases Decidable.em (0 < row.liveRefcount) with
    | inl h => rw [ite_true h]; exact hDig
    | inr h => rw [ite_false h]; exact hDig
  | addHold => exact hDig
  | releaseHold => exact hDig

theorem applyTrace_preserves_digest
    (evs : List ChunkEvent) :
    ∀ (row : ReplicatedChunkRow) (d : Digest),
      row.payloadDigest = some d →
      (applyTrace row evs).payloadDigest = some d := by
  induction evs with
  | nil => intro _ _ h; exact h
  | cons e es ih =>
    intro row d h
    exact ih (applyEvent row e) d (applyEvent_preserves_digest row e d h)

/-! ## Exact Algebraic Refcount Conservation & Out-of-Order Convergence (`I-C2`, GH `#241`) -/

def countAdds : List ChunkEvent → Nat
  | [] => 0
  | .createOrDedup _ :: rest => countAdds rest + 1
  | .incRef :: rest => countAdds rest + 1
  | _ :: rest => countAdds rest

def countDecs : List ChunkEvent → Nat
  | [] => 0
  | .decRef :: rest => countDecs rest + 1
  | _ :: rest => countDecs rest

/-- Mutual exclusion invariant between `liveRefcount` and `pendingDecrements`:
    at least one of them is ALWAYS zero! (`liveRefcount = 0 ∨ pendingDecrements = 0`). -/
def OrthogonalCounters (row : ReplicatedChunkRow) : Prop :=
  row.liveRefcount = 0 ∨ row.pendingDecrements = 0

theorem applyEvent_preserves_orthogonal
    (row : ReplicatedChunkRow) (ev : ChunkEvent)
    (hOrth : OrthogonalCounters row) :
    OrthogonalCounters (applyEvent row ev) := by
  cases ev with
  | createOrDedup _ =>
    dsimp only [applyEvent, OrthogonalCounters]
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl hPos =>
      rw [ite_true hPos]
      cases hOrth with
      | inl hL0 => exact Or.inl hL0
      | inr hP0 => rw [hP0] at hPos; cases hPos
    | inr hZero =>
      rw [ite_false hZero]
      exact Or.inr (Nat.eq_zero_of_not_pos hZero)
  | incRef =>
    dsimp only [applyEvent, OrthogonalCounters]
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl hPos =>
      rw [ite_true hPos]
      cases hOrth with
      | inl hL0 => exact Or.inl hL0
      | inr hP0 => rw [hP0] at hPos; cases hPos
    | inr hZero =>
      rw [ite_false hZero]
      exact Or.inr (Nat.eq_zero_of_not_pos hZero)
  | decRef =>
    dsimp only [applyEvent, OrthogonalCounters]
    cases Decidable.em (0 < row.liveRefcount) with
    | inl hPos =>
      rw [ite_true hPos]
      cases hOrth with
      | inl hL0 => rw [hL0] at hPos; cases hPos
      | inr hP0 => exact Or.inr hP0
    | inr hZero =>
      rw [ite_false hZero]
      exact Or.inl (Nat.eq_zero_of_not_pos hZero)
  | addHold => exact hOrth
  | releaseHold => exact hOrth

/-- Signed-balance conservation law written purely over `Nat`:
    `row.liveRefcount + totalDecs = row.pendingDecrements + totalAdds`. -/
theorem applyEvent_balance_conservation
    (row : ReplicatedChunkRow) (ev : ChunkEvent) (adds decs : Nat)
    (hBal : row.liveRefcount + decs = row.pendingDecrements + adds) :
    let row' := applyEvent row ev
    let adds' := match ev with | .createOrDedup _ | .incRef => adds + 1 | _ => adds
    let decs' := match ev with | .decRef => decs + 1 | _ => decs
    row'.liveRefcount + decs' = row'.pendingDecrements + adds' := by
  cases ev with
  | createOrDedup _ =>
    dsimp only [applyEvent]
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl hPos =>
      rw [ite_true hPos]
      dsimp only
      have hSubAdd : (row.pendingDecrements - 1) + (adds + 1) =
          row.pendingDecrements + adds := by
        have h1 : 1 ≤ row.pendingDecrements := Nat.succ_le_of_lt hPos
        calc
          (row.pendingDecrements - 1) + (adds + 1)
              = ((row.pendingDecrements - 1) + 1) + adds := by
                rw [Nat.add_assoc, Nat.add_comm adds 1, ← Nat.add_assoc]
          _ = row.pendingDecrements + adds := by rw [Nat.sub_add_cancel h1]
      rw [hSubAdd]
      exact hBal
    | inr hZero =>
      rw [ite_false hZero]
      dsimp only
      calc
        (row.liveRefcount + 1) + decs = (row.liveRefcount + decs) + 1 := by
          rw [Nat.add_assoc, Nat.add_comm 1 decs, ← Nat.add_assoc]
        _ = (row.pendingDecrements + adds) + 1 := by rw [hBal]
        _ = row.pendingDecrements + (adds + 1) := by rw [Nat.add_assoc]
  | incRef =>
    dsimp only [applyEvent]
    cases Decidable.em (0 < row.pendingDecrements) with
    | inl hPos =>
      rw [ite_true hPos]
      dsimp only
      have hSubAdd : (row.pendingDecrements - 1) + (adds + 1) =
          row.pendingDecrements + adds := by
        have h1 : 1 ≤ row.pendingDecrements := Nat.succ_le_of_lt hPos
        calc
          (row.pendingDecrements - 1) + (adds + 1)
              = ((row.pendingDecrements - 1) + 1) + adds := by
                rw [Nat.add_assoc, Nat.add_comm adds 1, ← Nat.add_assoc]
          _ = row.pendingDecrements + adds := by rw [Nat.sub_add_cancel h1]
      rw [hSubAdd]
      exact hBal
    | inr hZero =>
      rw [ite_false hZero]
      dsimp only
      calc
        (row.liveRefcount + 1) + decs = (row.liveRefcount + decs) + 1 := by
          rw [Nat.add_assoc, Nat.add_comm 1 decs, ← Nat.add_assoc]
        _ = (row.pendingDecrements + adds) + 1 := by rw [hBal]
        _ = row.pendingDecrements + (adds + 1) := by rw [Nat.add_assoc]
  | decRef =>
    dsimp only [applyEvent]
    cases Decidable.em (0 < row.liveRefcount) with
    | inl hPos =>
      rw [ite_true hPos]
      dsimp only
      have h1 : 1 ≤ row.liveRefcount := Nat.succ_le_of_lt hPos
      calc
        (row.liveRefcount - 1) + (decs + 1)
            = ((row.liveRefcount - 1) + 1) + decs := by
              rw [Nat.add_assoc, Nat.add_comm decs 1, ← Nat.add_assoc]
        _ = row.liveRefcount + decs := by rw [Nat.sub_add_cancel h1]
        _ = row.pendingDecrements + adds := hBal
    | inr hZero =>
      rw [ite_false hZero]
      dsimp only
      calc
        row.liveRefcount + (decs + 1) = (row.liveRefcount + decs) + 1 := by
          rw [Nat.add_assoc]
        _ = (row.pendingDecrements + adds) + 1 := by rw [hBal]
        _ = (row.pendingDecrements + 1) + adds := by
          rw [Nat.add_assoc, Nat.add_comm adds 1, ← Nat.add_assoc]
  | addHold => exact hBal
  | releaseHold => exact hBal

private theorem trace_invariant_from
    (evs : List ChunkEvent) :
    ∀ (row : ReplicatedChunkRow) (adds decs : Nat),
      OrthogonalCounters row →
      row.liveRefcount + decs = row.pendingDecrements + adds →
      let out := applyTrace row evs
      OrthogonalCounters out ∧
      out.liveRefcount + (decs + countDecs evs) =
        out.pendingDecrements + (adds + countAdds evs) := by
  induction evs with
  | nil =>
    intro row adds decs hO hB
    dsimp only [applyTrace, List.foldl, countDecs, countAdds]
    rw [Nat.add_zero, Nat.add_zero]
    exact ⟨hO, hB⟩
  | cons e es ih =>
    intro row adds decs hO hB
    let row' := applyEvent row e
    have hO' := applyEvent_preserves_orthogonal row e hO
    have hB' := applyEvent_balance_conservation row e adds decs hB
    cases e with
    | createOrDedup d =>
      have step := ih row' (adds + 1) decs hO' hB'
      dsimp only [applyTrace, List.foldl, countDecs, countAdds] at step ⊢
      have hAssoc : (adds + 1) + countAdds es = adds + (countAdds es + 1) := by
        rw [Nat.add_assoc, Nat.add_comm 1 (countAdds es)]
      rw [hAssoc] at step
      exact step
    | incRef =>
      have step := ih row' (adds + 1) decs hO' hB'
      dsimp only [applyTrace, List.foldl, countDecs, countAdds] at step ⊢
      have hAssoc : (adds + 1) + countAdds es = adds + (countAdds es + 1) := by
        rw [Nat.add_assoc, Nat.add_comm 1 (countAdds es)]
      rw [hAssoc] at step
      exact step
    | decRef =>
      have step := ih row' adds (decs + 1) hO' hB'
      dsimp only [applyTrace, List.foldl, countDecs, countAdds] at step ⊢
      have hAssoc : (decs + 1) + countDecs es = decs + (countDecs es + 1) := by
        rw [Nat.add_assoc, Nat.add_comm 1 (countDecs es)]
      rw [hAssoc] at step
      exact step
    | addHold =>
      exact ih row' adds decs hO' hB'
    | releaseHold =>
      exact ih row' adds decs hO' hB'

/-- **Order-Independent Refcount Convergence Theorem (`I-C2`, GH `#241`)**:
    Starting from an empty row `{}` and replaying ANY interleaving `evs` of
    creates, increments, and early/late decrements where `countDecs evs ≤ countAdds evs`:
    1. `pendingDecrements` drains completely to `0`, and
    2. `liveRefcount = countAdds evs - countDecs evs` (depending ONLY on the
       multiset counts, never on arrival order!). -/
theorem refcount_converges_order_independently
    (evs : List ChunkEvent)
    (hValid : countDecs evs ≤ countAdds evs) :
    let out := applyTrace {} evs
    out.pendingDecrements = 0 ∧
    out.liveRefcount = countAdds evs - countDecs evs := by
  have hInv := trace_invariant_from evs {} 0 0 (Or.inl rfl) rfl
  let ⟨hOrth, hBal⟩ := hInv
  rw [Nat.zero_add, Nat.zero_add] at hBal
  cases hOrth with
  | inr hP0 =>
    refine ⟨hP0, ?_⟩
    rw [hP0, Nat.zero_add] at hBal
    -- `out.liveRefcount + countDecs evs = countAdds evs`
    exact (Nat.sub_eq_of_eq_add hBal.symm).symm
  | inl hL0 =>
    rw [hL0, Nat.zero_add] at hBal
    -- `countDecs evs = out.pendingDecrements + countAdds evs`
    have hP0 : (applyTrace {} evs).pendingDecrements = 0 := by
      cases hp : (applyTrace {} evs).pendingDecrements with
      | zero => rfl
      | succ k =>
        rw [hp] at hBal
        have hGt : countAdds evs < countDecs evs := by
          rw [hBal, Nat.add_comm]
          exact Nat.lt_add_of_pos_right (Nat.succ_pos k)
        exact False.elim (Nat.not_le_of_gt hGt hValid)
    refine ⟨hP0, ?_⟩
    rw [hL0]
    rw [hP0, Nat.zero_add] at hBal
    rw [hBal, Nat.sub_self]

/-- **GH `#241` Early-Decrement Commutativity Witness & Theorem**:
    `[decRef, createOrDedup d]` (delete arriving BEFORE create!) converges to
    the exact same `(liveRefcount = 0, pendingDecrements = 0, tombstoned = true)`
    GC-ready state as `[createOrDedup d, decRef]`! -/
theorem early_decrement_commutes_with_create (d : Digest) :
    applyTrace {} [.decRef, .createOrDedup d] =
      applyTrace {} [.createOrDedup d, .decRef] ∧
    (applyTrace {} [.decRef, .createOrDedup d]).liveRefcount = 0 ∧
    (applyTrace {} [.decRef, .createOrDedup d]).tombstoned = true := by
  exact ⟨rfl, rfl, rfl⟩

/-- **`I-C2` & `I-C2b` Chunk GC Eligibility Theorem**:
    A chunk row is GC-eligible iff it has been materialized (`created = true`),
    all live references have been released (`liveRefcount = 0`, `pendingDecrements = 0`),
    and zero retention holds remain (`retentionHolds = 0`). -/
def isGcEligible (row : ReplicatedChunkRow) : Bool :=
  row.created && decide (row.liveRefcount = 0) &&
  decide (row.pendingDecrements = 0) && decide (row.retentionHolds = 0)

theorem gc_eligible_iff_zero_net_refs_and_no_holds
    (evs : List ChunkEvent)
    (hValid : countDecs evs ≤ countAdds evs)
    (hCreated : (applyTrace {} evs).created = true) :
    isGcEligible (applyTrace {} evs) = true ↔
      (countAdds evs = countDecs evs ∧ (applyTrace {} evs).retentionHolds = 0) := by
  let out := applyTrace {} evs
  let ⟨hP0, hRefEq⟩ := refcount_converges_order_independently evs hValid
  dsimp only [isGcEligible]
  rw [hCreated, hP0]
  have hDecP : decide ((0 : Nat) = 0) = true := rfl
  rw [hDecP]
  refine ⟨fun h => ?_, fun ⟨hEqCnt, hH0⟩ => ?_⟩
  · cases hL : decide (out.liveRefcount = 0) with
    | false =>
      change (true && decide (out.liveRefcount = 0) && true && decide (out.retentionHolds = 0)) = true at h
      rw [hL] at h; cases h
    | true =>
      cases hH : decide (out.retentionHolds = 0) with
      | false =>
        change (true && decide (out.liveRefcount = 0) && true && decide (out.retentionHolds = 0)) = true at h
        rw [hL, hH] at h; cases h
      | true =>
        have hLZero : out.liveRefcount = 0 := of_decide_eq_true hL
        have hSubZ : countAdds evs - countDecs evs = 0 := hRefEq.symm.trans hLZero
        have hAddLe : countAdds evs ≤ countDecs evs := Nat.le_of_sub_eq_zero hSubZ
        exact ⟨Nat.le_antisymm hAddLe hValid, of_decide_eq_true hH⟩
  · have hLZero : out.liveRefcount = 0 := by
      change (applyTrace {} evs).liveRefcount = 0
      rw [hRefEq, hEqCnt, Nat.sub_self]
    change (true && decide (out.liveRefcount = 0) && true && decide (out.retentionHolds = 0)) = true
    rw [decide_eq_true hLZero, decide_eq_true hH0]
    rfl

end Kiseki.Protocols.ChunkRefcountConvergence
