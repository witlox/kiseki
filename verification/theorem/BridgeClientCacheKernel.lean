/-
  Phase 24 step 2: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_client_cache_kernel` (`crates/kiseki-client/src/client_cache_kernel.rs`).

  `I_CC12`: once tenant `t`'s KEK is destroyed at `τd`, from `τd + 1 + β`
  on no cache artifact of `t` holds `t`'s plaintext unsealed.

  **Bridged, conditional** (`bridge_I_CC12`). The kernel contributes two
  facts, and the proof uses both:
  - `shred_detection_latency_bound_ms` is `min(health, max_disconnect)`,
    so the detection bound is at most the health-check interval
    (`SatisfiesICC12ShredBound`);
  - `should_wipe_on_key_status` wipes exactly when the observed status is
    destroyed (`SatisfiesICC12KeyWipe`).

  The hypothesis says how the client uses them: from `τd + 1 + bound` on,
  the client observes the destroyed status, and once the kernel's wipe
  decision is taken the cache holds nothing of `t`'s unsealed. `β` must
  cover the health interval, in the same unit.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers.
-/
import TheoremNLemmas

namespace Kiseki.Theorem.BridgeClientCacheKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_client_cache_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_client_cache_kernel SatisfiesICC12KeyWipe
def SatisfiesICC12KeyWipe (statusC : Nat) (wipe : Bool) : Prop :=
  wipe = true ↔ statusC = 1

-- kernel-bridge-sync: inplace_client_cache_kernel SatisfiesICC12ShredBound
def SatisfiesICC12ShredBound (healthMs maxDiscSecs boundMs : Nat) : Prop :=
  boundMs ≤ healthMs ∧
  boundMs ≤ maxDiscSecs * 1000 ∧
  boundMs = Nat.min healthMs (maxDiscSecs * 1000)

/-! ## The bridge -/

/-- **Bridge to `I_CC12`.** For each destroy of `t`'s KEK at `τd` there are
    the client's health interval, disconnect limit and the kernel's
    detection bound, with `health ≤ β`, such that from `τd + 1 + bound` on:
    the client observes status code `1` (destroyed), and a wipe decision of
    `true` leaves no unsealed plaintext of `t` in `t`'s cache. -/
theorem bridge_I_CC12 (S : SecExec)
    (hdetect : ∀ t id τd, S.E.label τd = .destroyKey t id →
      ∃ health maxDisc bound, SatisfiesICC12ShredBound health maxDisc bound ∧
        health ≤ S.beta ∧
        ∀ τ, τd + 1 + bound ≤ τ → ∃ status wipe,
          status = 1 ∧ SatisfiesICC12KeyWipe status wipe ∧
          (wipe = true → ∀ P, ∀ a ∈ S.arts τ P, a.1 = .cache t →
            ConfinedP t (Conf S t) a.2)) :
    I_CC12 S := by
  intro t id τd hd τ hτ P a ha hc
  obtain ⟨health, maxDisc, bound, hb, hβ, hafter⟩ := hdetect t id τd hd
  have hle : τd + 1 + bound ≤ τ :=
    Nat.le_trans (Nat.add_le_add_left (Nat.le_trans hb.1 hβ) _) hτ
  obtain ⟨status, wipe, hs, hk, hconf⟩ := hafter τ hle
  exact hconf (hk.mpr hs) P a ha hc

/-! ## Non-vacuity -/

/-- A 30 s health check and a 60 s disconnect limit give a 30 s bound, and
    a destroyed status triggers the wipe. -/
theorem witness_detect :
    SatisfiesICC12ShredBound 30000 60 30000 ∧ SatisfiesICC12KeyWipe 1 true := by
  refine ⟨⟨by decide, by decide, by decide⟩, ⟨fun _ => rfl, fun _ => rfl⟩⟩

end Kiseki.Theorem.BridgeClientCacheKernel
