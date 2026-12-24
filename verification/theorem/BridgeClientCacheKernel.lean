/-
  Phase 24 step 2: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_client_cache_kernel` (`crates/kiseki-client/src/client_cache_kernel.rs`).

  `I_CC12`: once tenant `t`'s KEK is destroyed at `τd`, from `τd + 1 + β`
  on no cache artifact of `t` holds `t`'s plaintext unsealed.

  **Bridged, conditional** (`bridge_I_CC12`). The kernel contributes two
  facts, and the proof uses both:
  - `shred_detection_latency_bound_ms` is the larger of the health-check
    interval and the disconnect limit, so `β` covers it when `β` covers
    both (`SatisfiesICC12ShredBound`);
  - `disconnect_requires_cache_wipe` wipes exactly when more than that
    bound has passed (`SatisfiesICC6DisconnectWipe`).

  That the client *detects* the shred is derived, not assumed (until
  2026-12-24 it was a hypothesis). The hypotheses are:
  - a healthy answer the client counts was asked for no later than the
    destroy: the keyserver answers from what its group has committed;
  - the client puts the time since that question to the kernel;
  - once the decision is to wipe, the cache holds nothing of `t`'s
    unsealed.

  A client that learns of the destroy sooner wipes sooner; the lemma's
  bound does not rest on it.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers.
-/
import TheoremNLemmas

namespace Kiseki.Theorem.BridgeClientCacheKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_client_cache_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_client_cache_kernel SatisfiesICC6DisconnectWipe
def SatisfiesICC6DisconnectWipe (elapsed maxDisc : Nat) (wipe : Bool) : Prop :=
  wipe = true ↔ maxDisc < elapsed

-- kernel-bridge-sync: inplace_client_cache_kernel SatisfiesICC12ShredBound
def SatisfiesICC12ShredBound (healthMs maxDiscSecs boundMs : Nat) : Prop :=
  (maxDiscSecs * 1000 ≤ 18446744073709551615 →
    boundMs = if maxDiscSecs * 1000 ≤ healthMs then healthMs else maxDiscSecs * 1000) ∧
  (18446744073709551615 < maxDiscSecs * 1000 → boundMs = 18446744073709551615)

/-! ## The bridge -/

/-- The kernel's bound is within `β` when the health interval and the
    disconnect limit both are. -/
theorem bound_le_beta {health maxDisc bound β : Nat}
    (hb : SatisfiesICC12ShredBound health maxDisc bound)
    (hH : health ≤ β) (hD : maxDisc * 1000 ≤ β) : bound ≤ β := by
  cases Decidable.em (maxDisc * 1000 ≤ 18446744073709551615) with
  | inl h =>
    rw [hb.1 h]
    cases Decidable.em (maxDisc * 1000 ≤ health) with
    | inl h' => rw [ite_eq_left h']; exact hH
    | inr h' => rw [ite_eq_right h']; exact hD
  | inr h =>
    have hlt := Nat.lt_of_not_le h
    rw [hb.2 hlt]
    exact Nat.le_trans (Nat.le_of_lt hlt) hD

/-- **Bridge to `I_CC12`.** For each destroy of `t`'s KEK at `τd` there are
    the client's health interval, disconnect limit and the kernel's bound,
    both limits within `β`, such that at every later time: the last healthy
    answer was asked for at some `asked ≤ τd`, the kernel decides on the
    time since, and a decision to wipe leaves no unsealed plaintext of `t`
    in `t`'s cache. -/
theorem bridge_I_CC12 (S : SecExec)
    (hcache : ∀ t id τd, S.E.label τd = .destroyKey t id →
      ∃ health maxDisc bound, SatisfiesICC12ShredBound health maxDisc bound ∧
        health ≤ S.beta ∧ maxDisc * 1000 ≤ S.beta ∧
        ∀ τ, τd < τ → ∃ asked wipe,
          asked ≤ τd ∧ SatisfiesICC6DisconnectWipe (τ - asked) bound wipe ∧
          (wipe = true → ∀ P, ∀ a ∈ S.arts τ P, a.1 = .cache t →
            ConfinedP t (Conf S t) a.2)) :
    I_CC12 S := by
  intro t id τd hd τ hτ P a ha hc
  obtain ⟨health, maxDisc, bound, hb, hH, hD, hafter⟩ := hcache t id τd hd
  have hτd : τd < τ :=
    Nat.lt_of_lt_of_le (Nat.lt_succ_self τd) (Nat.le_trans (Nat.le_add_right _ _) hτ)
  obtain ⟨asked, wipe, hasked, hk, hconf⟩ := hafter τ hτd
  have hsum : bound + asked < τ := by
    have h1 : bound + asked ≤ S.beta + τd :=
      Nat.add_le_add (bound_le_beta hb hH hD) hasked
    have h2 : S.beta + τd < τd + 1 + S.beta := by
      rw [Nat.add_comm S.beta τd, Nat.add_right_comm τd 1 S.beta]
      exact Nat.lt_succ_self _
    exact Nat.lt_of_lt_of_le (Nat.lt_of_le_of_lt h1 h2) hτ
  exact hconf (hk.mpr (Nat.lt_sub_of_add_lt hsum)) P a ha hc

/-! ## Non-vacuity -/

/-- A 30 s health check and a 300 s disconnect limit give a 300 s bound; the
    cache is kept at 300 s and wiped 1 ms later. -/
theorem witness_detect :
    SatisfiesICC12ShredBound 30000 300 300000 ∧
    SatisfiesICC6DisconnectWipe 300000 300000 false ∧
    SatisfiesICC6DisconnectWipe 300001 300000 true := by
  refine ⟨⟨fun _ => by decide, fun h => absurd h (by decide)⟩, ?_, ?_⟩
  · exact ⟨fun h => absurd h (by decide), fun h => absurd h (by decide)⟩
  · exact ⟨fun _ => by decide, fun _ => rfl⟩

end Kiseki.Theorem.BridgeClientCacheKernel
