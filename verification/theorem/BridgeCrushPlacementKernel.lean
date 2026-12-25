/-
  Phase 25: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_crush_placement_kernel` (`crates/kiseki-chunk/src/crush_placement_kernel.rs`).
  - `I-L5`: **bridged, conditional** (`bridge_I_L5`). Every chunk ack gate in
    `crates/kiseki-chunk-cluster/src/lib.rs` (replicated and EC, early exit and
    final) is `chunk_write_durable(acks, min_acks, min_fragments)`. If
    `durable(C)` holds once `min_acks` copies do (the invariant's own reading
    of "durable on at least `min_acks` peers"), and a chunk becomes referenced
    only after its gate returned durable (the gateway writes chunks before the
    intent and propagates the error), then every referenced chunk is durable.
    Replace the predicate by `True` and the proof fails: the kernel's
    `min_acks ≤ acks` is what reaches `durable`.
  Not covered, recorded in the obligation row: the page-cache durability window
  and multipart-finalize gating. The predicate is restated byte-identical
  under a `kernel-bridge-sync` marker.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeCrushPlacementKernel

open Kiseki.Theorem

/-! ## The kernel's predicate (copied from `inplace_crush_placement_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_crush_placement_kernel SatisfiesIL5ChunkDurable
def SatisfiesIL5ChunkDurable (acks minAcks minFragments : Nat) (met : Bool) : Prop :=
  met = true ↔ (minAcks ≤ acks ∧ minFragments ≤ acks)

/-- A write the kernel calls durable reached `min_acks`. -/
theorem kernel_durable_min_acks (a m f : Nat) (h : SatisfiesIL5ChunkDurable a m f true) :
    m ≤ a :=
  (h.mp rfl).1

/-- **`I-L5`** from the kernel. `gate t c` is the kernel's result for chunk
    `c`'s write as of step `t` over `acks t c` acks. The minimum is that of the
    chunk as it is stored at that step (ADR-005): in a cluster that has grown,
    older chunks are whole copies and newer ones fragments, and content that is
    deleted and stored again is stored as new content is. `acks t c` counts the
    fragments of one ciphertext; those of another do not add to it. -/
theorem bridge_I_L5 (E : Exec) (m : Nat → ChunkId → Nat) (acks : Nat → ChunkId → Nat)
    (frag : Nat → ChunkId → Nat) (gate : Nat → ChunkId → Bool)
    (hk : ∀ t c, SatisfiesIL5ChunkDurable (acks t c) (m t c) (frag t c) (gate t c))
    (hdur : ∀ t c, m t c ≤ acks t c → (E.sys t).durable c = true)
    (h0 : ∀ c, ((E.sys 0).refsLive c ∨ (E.sys 0).refsIntent c) → gate 0 c = true)
    (hord : ∀ t c, ((E.sys (t + 1)).refsLive c ∨ (E.sys (t + 1)).refsIntent c) →
      ((E.sys t).refsLive c ∨ (E.sys t).refsIntent c) ∨ gate (t + 1) c = true) :
    I_L5 E := by
  have hg : ∀ t c, gate t c = true → (E.sys t).durable c = true := by
    intro t c hgt
    have h := hk t c
    rw [hgt] at h
    exact hdur t c (kernel_durable_min_acks _ _ _ h)
  refine ⟨fun c hr => hg 0 c (h0 c hr), fun t c hr => ?_⟩
  cases hord t c hr with
  | inl h => exact Or.inl h
  | inr h => exact Or.inr (hg (t + 1) c h)

end Kiseki.Theorem.BridgeCrushPlacementKernel
