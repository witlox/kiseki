/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_reclaim_fence_kernel`
  (`crates/kiseki-chunk/src/reclaim_fence_kernel.rs`), ADR-051 rev 2
  Alternative C.
  - `I-C2b`: **bridged, conditional** (`bridge_I_C2b`). Every physical reclaim
    on a node passes `ReclaimFence::reclaim_allowed`, which is
    `reclaim_permitted(holds, behind)`. If the `holds` it reads is positive
    whenever the chunk is held in the replicated state (the control state
    machine sets it to the number of holds there on every apply and snapshot
    install, and a node that has not applied up to the leader reads as
    `behind`; for a chunk of the cluster's own it is 0, and no hold can be
    placed on one), then no held chunk is dropped. Replace the predicate by `True`
    and the proof fails: the kernel's `holds = 0` is what contradicts a hold.
  - `I-C2`, `I-C2b`: **bridged, conditional** (`bridge_I_C2`,
    `bridge_I_C2b_sweep`). The sweep of a chunk store admits a drop only at
    refcount 0 with no hold on the chunk, given a refcount that is positive
    while any current state or intent references the chunk.
  The fence is coarser than the per-chunk `can_gc_chunk_with_hold`: any hold
  anywhere refuses every reclaim of a tenant's chunk. Over-enforcing is safe under (I). The
  predicates are restated byte-identical under a `kernel-bridge-sync` marker.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeReclaimFenceKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_reclaim_fence_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_reclaim_fence_kernel SatisfiesIC2bReclaimFence
def SatisfiesIC2bReclaimFence (holds : Nat) (behind ok : Bool) : Prop :=
  (behind = true → ok = false) ∧
  (ok = true ↔ (holds = 0 ∧ behind = false))

-- kernel-bridge-sync: inplace_reclaim_fence_kernel SatisfiesIC2bChunkGc
def SatisfiesIC2bChunkGc (refcount : Nat) (isHeld ok : Bool) : Prop :=
  (isHeld = true → ok = false) ∧
  (ok = true ↔ (refcount = 0 ∧ isHeld = false))

/-- How reclaim calls the kernel: a durable chunk is dropped only after the
    fence admitted it, with a hold count that is positive while the chunk is
    held in the replicated state. -/
def ReclaimByFence (E : Exec) : Prop :=
  ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ∃ holds behind ok, SatisfiesIC2bReclaimFence holds behind ok ∧ ok = true ∧
      (c ∈ (E.sys t).holds → 0 < holds)

/-- **Bridge to `I_C2b`.** -/
theorem bridge_I_C2b (E : Exec) (h : ReclaimByFence E) : I_C2b E := by
  intro t c hd hd' hmem
  obtain ⟨holds, behind, ok, hk, hok, hpos⟩ := h t c hd hd'
  have h0 : holds = 0 := (hk.2.mp hok).1
  have := hpos hmem
  rw [h0] at this
  exact Nat.lt_irrefl 0 this

/-- The kernel refuses under any hold, whatever `behind` is. -/
theorem fence_refuses_under_hold (n : Nat) (behind ok : Bool)
    (hk : SatisfiesIC2bReclaimFence (n + 1) behind ok) : ok = false := by
  cases ok with
  | false => rfl
  | true => exact absurd (hk.2.mp rfl).1 (Nat.succ_ne_zero n)

/-! ## The sweep of a chunk store -/

/-- How GC calls the kernel: a durable chunk is dropped only after the
    kernel admitted it with production's refcount and hold flag, where the
    refcount is positive while any current state or pending intent
    references the chunk, and the flag is set while the chunk is held. -/
def GcByKernel (E : Exec) : Prop :=
  ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ∃ rc held ok, SatisfiesIC2bChunkGc rc held ok ∧ ok = true ∧
      (((E.sys t).refsCurrent c ∨ (E.sys t).refsIntent c) → 0 < rc) ∧
      (c ∈ (E.sys t).holds → held = true)

theorem bridge_I_C2 (E : Exec) (h : GcByKernel E) : I_C2 E := by
  intro t c hd hd'
  obtain ⟨rc, held, ok, hk, hok, hrc, _⟩ := h t c hd hd'
  have h0 : rc = 0 := ((hk.2.mp hok).1)
  refine ⟨fun hr => ?_, fun hi => ?_⟩
  · have := hrc (Or.inl hr); rw [h0] at this; exact Nat.lt_irrefl 0 this
  · have := hrc (Or.inr hi); rw [h0] at this; exact Nat.lt_irrefl 0 this

theorem bridge_I_C2b_sweep (E : Exec) (h : GcByKernel E) : I_C2b E := by
  intro t c hd hd' hmem
  obtain ⟨rc, held, ok, hk, hok, _, hh⟩ := h t c hd hd'
  have := (hk.2.mp hok).2
  rw [hh hmem] at this
  cases this

/-- An unreferenced, unheld chunk is admitted; a held one is not. -/
theorem witness_gc :
    SatisfiesIC2bChunkGc 0 false true ∧ SatisfiesIC2bChunkGc 0 true false := by
  constructor
  · refine ⟨?_, ⟨fun _ => ⟨rfl, rfl⟩, fun _ => rfl⟩⟩
    intro h
    cases h
  · refine ⟨fun _ => rfl, ?_⟩
    constructor
    · intro h
      cases h
    · intro h
      cases h.2

end Kiseki.Theorem.BridgeReclaimFenceKernel
