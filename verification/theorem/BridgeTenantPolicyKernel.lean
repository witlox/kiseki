/-
  Phase 24 step 2: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_tenant_policy_kernel` (`crates/kiseki-control/src/tenant_policy_kernel.rs`).

  The unit claims six safety lemmas. Outcomes:
  - `I-K9`: **bridged, conditional** (`bridge_I_K9`). The kernel's
    effective staleness is `max(view_pref, 2000)` under HIPAA and
    `view_pref` otherwise, so it is at most `max(pref, compFloor)` whenever
    a HIPAA read's compliance floor is at least 2000 ms.
  - `I-C2`, `I-C2b`: **bridged, conditional** (`bridge_I_C2`,
    `bridge_I_C2b`). The chunk-GC predicate admits a drop only at refcount
    0 with no hold, given a refcount that is positive while any current
    state or intent references the chunk.
  - `I-T1`: **bridged, conditional** (`bridge_I_T1`). If every plaintext
    in tenant `u`'s cache was admitted by the same-tenant check against
    `u`, under an injective encoding of tenant ids, no other tenant's
    plaintext is in it unsealed.
  - `I-K15`: **bridged, conditional** (`bridge_I_K15`). The TTL check
    bounds a cached KEK's lifetime at 300 s, so `β ≥ 300` (in the same
    unit) is enough, given that a cached KEK is gone once its TTL has
    passed since the destroy.
  - `I-CS2`: the staleness kernel's share is in `BridgeViewPinKernel`.
    This unit's effective-staleness function feeds the bound there, and is
    not bridged again here.

  Each bridge uses the kernel's equivalence. Replace the predicate by
  `True` and the proof fails. The hypotheses state how production calls
  the kernel. That they hold is step 3's question, not this file's.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers.
-/
import TheoremLemmas
import TheoremNLemmas

namespace Kiseki.Theorem.BridgeTenantPolicyKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_tenant_policy_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_tenant_policy_kernel SatisfiesIT1SameTenant
def SatisfiesIT1SameTenant (aHi aLo tHi tLo : Nat) (same : Bool) : Prop :=
  same = true ↔ (aHi = tHi ∧ aLo = tLo)

-- kernel-bridge-sync: inplace_tenant_policy_kernel SatisfiesIK9Staleness
def SatisfiesIK9Staleness (viewPref : Nat) (hasHipaa : Bool) (eff : Nat) : Prop :=
  viewPref ≤ eff ∧
  (hasHipaa = true → 2000 ≤ eff ∧ eff = Nat.max viewPref 2000) ∧
  (hasHipaa = false → eff = viewPref)

-- kernel-bridge-sync: inplace_tenant_policy_kernel SatisfiesIK15CacheTtl
def SatisfiesIK15CacheTtl (secs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (5 ≤ secs ∧ secs ≤ 300)

-- kernel-bridge-sync: inplace_tenant_policy_kernel SatisfiesIC2bChunkGc
def SatisfiesIC2bChunkGc (refcount : Nat) (isHeld ok : Bool) : Prop :=
  (isHeld = true → ok = false) ∧
  (ok = true ↔ (refcount = 0 ∧ isHeld = false))

/-! ## `I-K9` -/

/-- **Bridge to `I_K9`.** Hypothesis: every read's applied bound is the
    kernel's effective staleness for the read's preference and the
    namespace's HIPAA tag, and a HIPAA read carries a compliance floor of at
    least 2000 ms. -/
theorem bridge_I_K9 (E : Exec)
    (hread : ∀ t r, E.label t = .read r → ∃ hipaa,
      SatisfiesIK9Staleness r.pref hipaa r.bound ∧ (hipaa = true → 2000 ≤ r.compFloor)) :
    I_K9 E := by
  intro t r hl
  obtain ⟨hipaa, hk, hf⟩ := hread t r hl
  cases hipaa
  · rw [hk.2.2 rfl]
    exact Nat.le_max_left _ _
  · rw [(hk.2.1 rfl).2]
    exact Nat.max_le.mpr ⟨Nat.le_max_left _ _, Nat.le_trans (hf rfl) (Nat.le_max_right _ _)⟩

/-! ## `I-C2`, `I-C2b` -/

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

theorem bridge_I_C2b (E : Exec) (h : GcByKernel E) : I_C2b E := by
  intro t c hd hd' hmem
  obtain ⟨rc, held, ok, hk, hok, _, hh⟩ := h t c hd hd'
  have := (hk.2.mp hok).2
  rw [hh hmem] at this
  cases this

/-! ## `I-T1` -/

/-- Every plaintext in a term satisfies `q`. Seals are entered: a sealed
    plaintext still has to pass. -/
def AllPt (q : PRef → Prop) : Term → Prop
  | .pt r => q r
  | .seal _ _ m => AllPt q m
  | .pair a b => AllPt q a ∧ AllPt q b
  | _ => True

/-- `AllPt` is monotone in its predicate. -/
theorem allPt_mono {q q' : PRef → Prop} (hq : ∀ r, q r → q' r) :
    ∀ m : Term, AllPt q m → AllPt q' m
  | .pt r, h => hq r h
  | .seal _ _ m, h => allPt_mono hq m h
  | .pair a b, h => ⟨allPt_mono hq a h.1, allPt_mono hq b h.2⟩
  | .hdr _, _ => trivial
  | .keyMat _, _ => trivial
  | .hashId _, _ => trivial
  | .macId _, _ => trivial

/-- A term whose plaintexts all belong to `u` is confined for every other
    tenant. -/
theorem allPt_owner_confined (S : SecExec) (u t : TenantId) (htu : t ≠ u) :
    ∀ m : Term, AllPt (fun r => r.owner = u) m → ConfinedP t (Conf S t) m
  | .pt _, h => fun hc => htu (hc.1.symm.trans h)
  | .seal _ _ m, h => Or.inr (allPt_owner_confined S u t htu m h)
  | .pair a b, h => ⟨allPt_owner_confined S u t htu a h.1, allPt_owner_confined S u t htu b h.2⟩
  | .hdr _, _ => trivial
  | .keyMat _, _ => trivial
  | .hashId _, _ => trivial
  | .macId _, _ => trivial

/-- **Bridge to `I_T1`.** `enc` maps a tenant id to the kernel's 128-bit
    `(hi, lo)`, injectively. Hypothesis: every plaintext in tenant `u`'s
    cache was admitted by the kernel's same-tenant check of its owner
    against `u`. -/
theorem bridge_I_T1 (S : SecExec) (enc : TenantId → Nat × Nat)
    (henc : ∀ a b, enc a = enc b → a = b)
    (hfill : ∀ τ P, ∀ a ∈ S.arts τ P, ∀ u, a.1 = .cache u →
      AllPt (fun r => ∃ same, SatisfiesIT1SameTenant (enc r.owner).1 (enc r.owner).2
        (enc u).1 (enc u).2 same ∧ same = true) a.2) :
    I_T1 S := by
  intro τ P a ha u hu t htu
  have hall := hfill τ P a ha u hu
  apply allPt_owner_confined S u t htu
  -- Weaken the kernel's admission to ownership, plaintext by plaintext.
  refine allPt_mono (fun r hr => ?_) _ hall
  obtain ⟨same, hk, hs⟩ := hr
  obtain ⟨hhi, hlo⟩ := hk.mp hs
  exact henc _ _ (Prod.ext hhi hlo)

/-! ## `I-K15` -/

/-- **Bridge to `I_K15`.** Hypotheses:
    - `hexp`: when tenant `t`'s KEK is destroyed at `τd`, the cached KEK
      expires after a TTL the kernel accepted: from `τd + 1 + ttl` on, no
      principal holds it, in its base or in an artifact;
    - `hβ`: `300 ≤ β`, in the same unit as the TTL. -/
theorem bridge_I_K15 (S : SecExec)
    (hexp : ∀ t id τd, S.E.label τd = .destroyKey t id →
      ∃ ttl ok, SatisfiesIK15CacheTtl ttl ok ∧ ok = true ∧
        ∀ τ, τd + 1 + ttl ≤ τ → ∀ P,
          S.base τ P (.kek t) = false ∧ ∀ a ∈ S.arts τ P, NoKek t a.2)
    (hβ : 300 ≤ S.beta) :
    I_K15 S := by
  intro t id τd hd τ hτ P
  obtain ⟨ttl, ok, hk, hok, hgone⟩ := hexp t id τd hd
  have h300 : ttl ≤ 300 := (hk.mp hok).2
  exact hgone τ (Nat.le_trans (Nat.add_le_add_left (Nat.le_trans h300 hβ) _) hτ) P

/-! ## Non-vacuity -/

/-- A HIPAA read preferring 500 ms gets 2000 ms, which is at most
    `max 500 2000`; a non-HIPAA read keeps its preference. -/
theorem witness_staleness :
    SatisfiesIK9Staleness 500 true 2000 ∧ SatisfiesIK9Staleness 500 false 500 := by
  constructor
  · refine ⟨by decide, ?_, ?_⟩
    · intro _
      exact ⟨by decide, by decide⟩
    · intro h
      cases h
  · refine ⟨by decide, ?_, ?_⟩
    · intro h
      cases h
    · intro _
      rfl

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

end Kiseki.Theorem.BridgeTenantPolicyKernel
