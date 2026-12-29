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
  The rule is coarser than the per-chunk `can_gc_chunk_with_hold`: any hold
  anywhere refuses every reclaim of a tenant's chunk. Over-enforcing is safe under (I). The
  predicate is restated byte-identical under a `kernel-bridge-sync` marker.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeReclaimFenceKernel

open Kiseki.Theorem

/-! ## The kernel's predicate (copied from `inplace_reclaim_fence_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_reclaim_fence_kernel SatisfiesIC2bReclaimFence
def SatisfiesIC2bReclaimFence (holds : Nat) (behind ok : Bool) : Prop :=
  (behind = true → ok = false) ∧
  (ok = true ↔ (holds = 0 ∧ behind = false))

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

end Kiseki.Theorem.BridgeReclaimFenceKernel
