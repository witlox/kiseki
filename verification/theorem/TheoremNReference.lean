/-
  Phase 23c, rule 5 for (N): a security layer over the witness execution
  `execW` that meets every (N) lemma, and a witness that the clause is not
  vacuous there.

  Every principal observes every artifact, which is the strongest observer
  the model has. Tenant 0 opted in to cross-tenant dedup; tenant 1 is on
  the default keyed IDs (`I-K10`, §7 G37). On the device are:
  - tenant 0's payload and a chunk, each sealed under a data key;
  - the object secret, wrapped under `K_0`. The data key is never stored:
    it is derived from the system master key `sys 0` and the object secret
    (ADR-003 Rev 2);
  - the chunk's global ID;
  - tenant 1's chunk and two keyed IDs.

  The cluster admin (principal 2) holds the system master key.
  `rev1_breaks_N` shows that under Rev 1's derivation, a DEK from the
  master key alone, the same execution falsifies (N).

  Tenant 0's payload also crosses a link and the client edge, sealed under
  session keys, and so does the data key of its chunk: the answer to a
  sealed read (ADR-042 §10.1, §7 G70). The client drops that key with the
  others. The client cache on tenant 0's compute node holds the
  payload in plaintext until `I-CC12` wipes it.

  Tenant 0's key is destroyed at step 7 (`execW`). The workload loses its
  keys `β` steps later.
-/
import TheoremNDerivation
import TheoremWitness

namespace Kiseki.Theorem

open Witness

def pay0 : PRef := ⟨0, .payload, 0⟩
def chunk0 : PRef := ⟨0, .chunk, 0⟩
def c1a : PRef := ⟨1, .chunk, 1⟩
def c1b : PRef := ⟨1, .chunk, 2⟩

/-- Two bindings of a name in tenant 0's namespace 5 (§7 G45). -/
def n0a : PRef := ⟨0, .name 5, 1⟩
def n0b : PRef := ⟨0, .name 5, 2⟩

def betaW : Nat := 2

def commonArts : List (Loc × Term) :=
  [ (.device, .pair (.hdr 7) (.seal (.dek 0 0) 1 (.pt pay0))),
    (.device, .seal (.kek 0) 2 (.keyMat (.osec 0 0))),
    (.device, .seal (.dek 0 0) 3 (.pt chunk0)),
    (.device, .hashId chunk0),
    (.device, .seal (.dek 1 0) 4 (.pt c1a)),
    (.device, .seal (.kek 1) 5 (.keyMat (.osec 1 0))),
    (.device, .macId c1a),
    (.device, .macId c1b),
    (.device, .pair (.macId n0a) (.seal (.dek 0 1) 8 (.pt n0a))),
    (.device, .pair (.macId n0b) (.seal (.dek 0 1) 9 (.pt n0b))),
    (.wire, .seal (.sess 0 0 0) 6 (.pt pay0)),
    (.edge, .seal (.sess 0 0 1) 7 (.pt pay0)),
    (.edge, .seal (.sess 0 0 1) 10 (.keyMat (.dek 0 0))),
    (.telemetry, .hdr 3),
    (.audit, .hdr 9) ]

def cacheArts (τ : Nat) : List (Loc × Term) :=
  if τ < 8 + betaW then [(.cache 0, .pt pay0)] else []

def refArts (τ : Nat) (_ : Principal) : List (Loc × Term) := commonArts ++ cacheArts τ

/-- Tenant 0's workload holds its domain's keys until `β` after the shred;
    tenant 1's workload holds its own; the cluster admin holds the system
    master key. -/
def refBase (τ : Nat) : Principal → KeyName → Bool
  | 0, k => decide (τ < 8 + betaW) && decide (k.dom = some 0)
  | 1, k => decide (k.dom = some 1)
  | 2, k => decide (k = .sys 0)
  | _, _ => false

/-- ADR-003 Rev 2: a DEK is derived from the system master key and the
    object's tenant-wrapped secret. -/
def revTwo : KeyName → List KeyName
  | .dek t i => [.sys 0, .osec t i]
  | _ => []

def refS : SecExec where
  E := execW
  arts := refArts
  base := refBase
  len := fun v => v / 2
  H := id
  Hm := fun _ _ v => v
  keyed := fun t => decide (t = 1)
  derive := revTwo
  beta := betaW
  admin := 2

theorem refS_ax : AxCsym refS := ⟨fun _ _ h => h, fun _ _ _ _ h => h⟩

/-! ## Checkers, and their soundness -/

/-- Every plaintext lies under a seal by its owner's domain, or by one
    `cov` already marks. -/
def sealedB (cov : TenantId → Bool) : Term → Bool
  | .pt r => cov r.owner
  | .seal k _ m => sealedB (fun x => cov x || decide (k.dom = some x)) m
  | .pair a b => sealedB cov a && sealedB cov b
  | _ => true

theorem sealedB_sound {t : TenantId} {A : PRef → Prop} (hA : ∀ r, A r → r.owner = t) :
    ∀ (cov : TenantId → Bool) (m : Term), sealedB cov m = true → cov t = false →
      ConfinedP t A m
  | cov, .pt r, h, hc => fun ha => by
      have h' : cov r.owner = true := h
      rw [hA r ha, hc] at h'
      cases h'
  | cov, .seal k _ m, h, hc => by
      cases hd : decide (k.dom = some t) with
      | true => exact Or.inl (of_decide_eq_true hd)
      | false =>
        refine Or.inr (sealedB_sound hA _ m h ?_)
        show (cov t || decide (k.dom = some t)) = false
        rw [hc, hd]
        rfl
  | cov, .pair a b, h, hc => by
      simp only [sealedB, Bool.and_eq_true] at h
      exact ⟨sealedB_sound hA cov a h.1 hc, sealedB_sound hA cov b h.2 hc⟩
  | _, .hdr _, _, _ => trivial
  | _, .keyMat _, _, _ => trivial
  | _, .hashId _, _, _ => trivial
  | _, .macId _, _, _ => trivial

/-- No `K_t` material, and every other key under a seal by its domain. -/
def keysB (cov : TenantId → Bool) : Term → Bool
  | .keyMat (.kek _) => false
  | .keyMat (.dek u _) => cov u
  | .keyMat (.osec u _) => cov u
  | .keyMat (.sess u _ _) => cov u
  | .keyMat (.sys _) => true
  | .seal k _ m => keysB (fun x => cov x || decide (k.dom = some x)) m
  | .pair a b => keysB cov a && keysB cov b
  | _ => true

theorem keysB_wrapped {t : TenantId} :
    ∀ (cov : TenantId → Bool) (m : Term), keysB cov m = true → cov t = false →
      KeysWrapped t m
  | _, .keyMat (.kek _), h, _ => by simp [keysB] at h
  | cov, .keyMat (.dek u _), h, hc => fun hd => by
      have hu : u = t := Option.some.inj hd
      subst hu
      have h' : cov u = true := h
      rw [hc] at h'
      cases h'
  | cov, .keyMat (.osec u _), h, hc => fun hd => by
      have hu : u = t := Option.some.inj hd
      subst hu
      have h' : cov u = true := h
      rw [hc] at h'
      cases h'
  | cov, .keyMat (.sess u _ _), h, hc => fun hd => by
      have hu : u = t := Option.some.inj hd
      subst hu
      have h' : cov u = true := h
      rw [hc] at h'
      cases h'
  | _, .keyMat (.sys _), _, _ => fun hd => nomatch hd
  | cov, .seal k _ m, h, hc => by
      cases hd : decide (k.dom = some t) with
      | true => exact Or.inl (of_decide_eq_true hd)
      | false =>
        refine Or.inr (keysB_wrapped _ m h ?_)
        show (cov t || decide (k.dom = some t)) = false
        rw [hc, hd]
        rfl
  | cov, .pair a b, h, hc => by
      simp only [keysB, Bool.and_eq_true] at h
      exact ⟨keysB_wrapped cov a h.1 hc, keysB_wrapped cov b h.2 hc⟩
  | _, .hdr _, _, _ => trivial
  | _, .pt _, _, _ => trivial
  | _, .hashId _, _, _ => trivial
  | _, .macId _, _, _ => trivial

theorem keysB_noKek {t : TenantId} :
    ∀ (cov : TenantId → Bool) (m : Term), keysB cov m = true → NoKek t m
  | _, .keyMat (.kek _), h => by simp [keysB] at h
  | _, .keyMat (.dek _ _), _ => fun h => nomatch h
  | _, .keyMat (.osec _ _), _ => fun h => nomatch h
  | _, .keyMat (.sess _ _ _), _ => fun h => nomatch h
  | _, .keyMat (.sys _), _ => fun h => nomatch h
  | _, .seal _ _ m, h => keysB_noKek _ m h
  | cov, .pair a b, h => by
      simp only [keysB, Bool.and_eq_true] at h
      exact ⟨keysB_noKek cov a h.1, keysB_noKek cov b h.2⟩
  | _, .hdr _, _ => trivial
  | _, .pt _, _ => trivial
  | _, .hashId _, _ => trivial
  | _, .macId _, _ => trivial

def idsB (S : SecExec) : Term → Bool
  | .hashId r => decide (r.kind = .chunk ∧ S.keyed r.owner = false)
  | .macId r => decide (r.kind = .chunk ∧ S.keyed r.owner = true) || r.kind.isName
  | .seal _ _ m => idsB S m
  | .pair a b => idsB S a && idsB S b
  | _ => true

theorem idsB_sound (S : SecExec) : ∀ m, idsB S m = true → IdsOk S m
  | .hashId _, h => by simp only [idsB, decide_eq_true_eq] at h; exact h
  | .macId _, h => by simp only [idsB, Bool.or_eq_true, decide_eq_true_eq] at h; exact h
  | .seal _ _ m, h => idsB_sound S m h
  | .pair a b, h => by
      simp only [idsB, Bool.and_eq_true] at h
      exact ⟨idsB_sound S a h.1, idsB_sound S b h.2⟩
  | .hdr _, _ => trivial
  | .pt _, _ => trivial
  | .keyMat _, _ => trivial

theorem common_sealed : ∀ a ∈ commonArts, sealedB (fun _ => false) a.2 = true :=
  List.all_eq_true.mp (by decide)

theorem common_keys : ∀ a ∈ commonArts, keysB (fun _ => false) a.2 = true :=
  List.all_eq_true.mp (by decide)

theorem common_ids : ∀ a ∈ commonArts, idsB refS a.2 = true :=
  List.all_eq_true.mp (by decide)

theorem mem_refArts {τ : Nat} {P : Principal} {a : Loc × Term} (h : a ∈ refS.arts τ P) :
    a ∈ commonArts ∨ (a = (.cache 0, .pt pay0) ∧ τ < 8 + betaW) := by
  rcases List.mem_append.mp h with h | h
  · exact Or.inl h
  · unfold cacheArts at h
    cases hτ : decide (τ < 8 + betaW) with
    | true =>
      have hτ' := of_decide_eq_true hτ
      simp only [hτ', ↓reduceIte] at h
      exact Or.inr ⟨List.mem_singleton.mp h, hτ'⟩
    | false =>
      have hτ' := of_decide_eq_false hτ
      simp only [hτ', ↓reduceIte] at h
      exact nomatch h

theorem common_confined {t : TenantId} {A : PRef → Prop} (hA : ∀ r, A r → r.owner = t)
    {a : Loc × Term} (ha : a ∈ commonArts) : ConfinedP t A a.2 :=
  sealedB_sound hA _ a.2 (common_sealed a ha) rfl

theorem labelW_destroy : ∀ {τd : Nat} {t : TenantId} {i : Nat},
    labelW τd = .destroyKey t i → τd = 7 ∧ t = 0
  | 7, _, _, h => by
      injection h with h1 _
      exact ⟨rfl, h1.symm⟩
  | 0, _, _, h => nomatch h
  | 1, _, _, h => nomatch h
  | 2, _, _, h => nomatch h
  | 3, _, _, h => nomatch h
  | 4, _, _, h => nomatch h
  | 5, _, _, h => nomatch h
  | 6, _, _, h => nomatch h
  | 8, _, _, h => nomatch h
  | 9, _, _, h => nomatch h
  | 10, _, _, h => nomatch h
  | 11, _, _, h => nomatch h
  | 12, _, _, h => nomatch h
  | 13, _, _, h => nomatch h
  | 14, _, _, h => nomatch h
  | 15, _, _, h => nomatch h
  | 16, _, _, h => nomatch h
  | 17, _, _, h => nomatch h
  | 18, _, _, h => nomatch h
  | 19, _, _, h => nomatch h
  | 20, _, _, h => nomatch h
  | 21, _, _, h => nomatch h
  | 22, _, _, h => nomatch h
  | 23, _, _, h => nomatch h
  | 24, _, _, h => nomatch h
  | 25, _, _, h => nomatch h
  | 26, _, _, h => nomatch h
  | 27, _, _, h => nomatch h
  | 28, _, _, h => nomatch h
  | 29, _, _, h => nomatch h
  | 30, _, _, h => nomatch h
  | _ + 31, _, _, h => nomatch h

/-! ## The (N) lemmas hold for `refS` -/

theorem ref_loc {τ : Nat} {P : Principal} {a : Loc × Term} (ha : a ∈ refS.arts τ P) {l : Loc}
    (hl : a.1 = l) (hne : l ≠ .cache 0) {t : TenantId} {A : PRef → Prop}
    (hA : ∀ r, A r → r.owner = t) : ConfinedP t A a.2 := by
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · exact common_confined hA h
  · exact absurd hl.symm hne

theorem ref_K1 : I_K1 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1.1)
theorem ref_L7 : I_L7 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1.1)
theorem ref_K2 : I_K2 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1)
theorem ref_Auth1 : I_Auth1 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1)
theorem ref_WA5 : I_WA5 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1)
theorem ref_A3 : I_A3 refS := fun _ _ _ ha hl _ =>
  ref_loc ha hl (fun h => nomatch h) (fun _ h => h.1)

theorem ref_T1 : I_T1 refS := by
  intro τ P a ha u hl t htu
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · exact common_confined (fun _ h => h.1) h
  · have hu : u = 0 := by injection hl with h; exact h.symm
    subst hu
    intro hc
    exact htu hc.1.symm

theorem ref_CC12 : I_CC12 refS := by
  intro t i τd hd τ hτ P a ha _
  have ⟨h7, ht⟩ := labelW_destroy hd
  subst h7
  subst ht
  rcases mem_refArts ha with h | ⟨_, hlt⟩
  · exact common_confined (fun _ h => h.1) h
  · exact absurd hτ (Nat.not_le.mpr (by simpa [refS] using hlt))

theorem ref_K10 : I_K10 refS := by
  intro τ P a ha
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · exact idsB_sound refS a.2 (common_ids a h)
  · trivial

theorem ref_T3 : I_T3 refS := by
  intro τ P k t h hd
  match P, h with
  | 0, h =>
    simp only [refS, refBase, Bool.and_eq_true, decide_eq_true_eq] at h ⊢
    rw [hd] at h
    exact ⟨h.1, h.2⟩
  | 1, h =>
    simp only [refS, refBase, decide_eq_true_eq] at h ⊢
    rw [hd] at h
    exact h
  | 2, h =>
    simp only [refS, refBase, decide_eq_true_eq] at h
    subst h
    exact nomatch hd
  | _ + 3, h => exact nomatch h

/-- Rev 2's derivation keeps every tenant key in its domain. -/
theorem revTwo_inDomain (t : TenantId) : DerivesInDomain revTwo t := by
  intro k hd hne
  match k, hd, hne with
  | .dek u i, hd, _ =>
    have hu : u = t := Option.some.inj hd
    subst hu
    refine ⟨fun h => (nomatch h), KeyName.osec u i, ?_, rfl⟩
    exact List.mem_cons_of_mem _ (List.mem_singleton.mpr rfl)
  | .kek _, _, hne => exact absurd rfl hne
  | .osec _ _, _, hne => exact absurd rfl hne
  | .sess _ _ _, _, hne => exact absurd rfl hne
  | .sys _, hd, _ => exact nomatch hd

theorem ref_K4 : I_K4 refS := by
  refine ⟨revTwo_inDomain, ?_⟩
  intro τ P a ha t
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · exact keysB_wrapped _ a.2 (common_keys a h) rfl
  · trivial

theorem ref_noKek {τ : Nat} {P : Principal} {t : TenantId} :
    ∀ a ∈ refS.arts τ P, NoKek t a.2 := by
  intro a ha
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · exact keysB_noKek _ a.2 (common_keys a h)
  · trivial

theorem ref_K15 : I_K15 refS := by
  intro t i τd hd τ hτ P
  have ⟨h7, ht⟩ := labelW_destroy hd
  subst h7
  subst ht
  refine ⟨?_, ref_noKek⟩
  have hge : ¬ τ < 8 + betaW := Nat.not_lt.mpr (by simpa [refS] using hτ)
  match P with
  | 0 => simp [refS, refBase, hge]
  | 1 => simp [refS, refBase, KeyName.dom]
  | 2 => simp [refS, refBase]
  | _ + 3 => rfl

theorem ref_NLemmas : NLemmas refS :=
  ⟨ref_K1, ref_L7, ref_K2, ref_Auth1, ref_WA5, ref_A3, ref_T1, ref_CC12, ref_K10, ref_T3,
    ref_K4, ref_K15⟩

/-! ## Not vacuous -/

def Cw : Content := fun _ => 0
def Cw' : Content := fun r => if r = pay0 then 1 else 0

theorem Cw_equiv : EquivT refS 0 Cw Cw' where
  off := fun r hr => by
    show 0 = (if r = pay0 then 1 else 0)
    split
    · next h => subst h; exact absurd rfl hr
    · rfl
  len := fun r _ => by
    show 0 / 2 = (if r = pay0 then 1 else 0) / 2
    split <;> rfl
  hash := fun r _ hk _ => by
    show 0 = (if r = pay0 then 1 else 0)
    split
    · next h => subst h; exact nomatch hk
    · rfl
  eqp := fun h => absurd h (by decide)
  eqn := fun ns r₁ r₂ _ _ h₁ h₂ => by
    have hne : ∀ r : PRef, r.kind = .name ns → Cw' r = 0 := fun r hr => by
      show (if r = pay0 then 1 else 0) = 0
      split
      · next h => subst h; exact nomatch hr
      · rfl
    rw [hne r₁ h₁, hne r₂ h₂]
    exact Iff.rfl

/-- **Rule 5 for (N).** In `refS`:
    - the cluster admin, which holds the system master key but not `K_0`,
      observes tenant 0's sealed payload;
    - two contents that differ on that payload are `≈_0`;
    - tenant 0's own workload, which holds `K_0`, tells them apart, so the
      equality (N) gives the outsider is not trivial;
    - tenant 0's key is destroyed. -/
theorem n_witness :
    refS.base 0 2 (.sys 0) = true ∧ refS.lacks 0 2 0 ∧ EquivT refS 0 Cw Cw' ∧ Cw pay0 ≠ Cw' pay0 ∧
    (Loc.device, Term.pair (.hdr 7) (.seal (.dek 0 0) 1 (.pt pay0))) ∈ refS.arts 0 2 ∧
    ¬ SymEq (refS.obs (fun _ => true) 0 0 0 Cw) (refS.obs (fun _ => true) 0 0 0 Cw') ∧
    refS.E.label 7 = .destroyKey 0 300 :=
  ⟨rfl, knowN_noKek rfl ref_noKek rfl, Cw_equiv, by decide, by decide,
    fun h => absurd h.1 (by decide), rfl⟩

/-! ## Why D12 has item (d)

A name is looked up by a keyed token, so whoever reads the device sees when
a name is used again. `Cw` binds one name twice, `CwN` binds two names. The
two agree on every other item of D12 and have the same structure, and the
cluster admin tells them apart. So equality of names is declassified, not
structure, and (N) without item (d) would be false. -/

def CwN : Content := fun r => if r = n0b then 1 else 0

theorem CwN_off_pay (r : PRef) (h : r ≠ n0b) : Cw r = CwN r := by
  show 0 = (if r = n0b then 1 else 0)
  rw [ite_eq_right h]

theorem names_item_is_needed :
    (∀ r : PRef, r.owner ≠ 0 → Cw r = CwN r) ∧
    (∀ r : PRef, refS.len (Cw r) = refS.len (CwN r)) ∧
    (∀ r : PRef, r.kind = .chunk → Cw r = CwN r) ∧
    refS.lacks 0 2 0 ∧
    ¬ SymEq (refS.obs (outside 0) 0 2 0 Cw) (refS.obs (outside 0) 0 2 0 CwN) := by
  refine ⟨fun r hr => CwN_off_pay r (fun h => hr (by rw [h]; rfl)), fun r => ?_,
    fun r hr => CwN_off_pay r (fun h => ?_), knowN_noKek rfl ref_noKek rfl, fun h => ?_⟩
  · show 0 / 2 = (if r = n0b then 1 else 0) / 2
    split <;> rfl
  · subst h; exact nomatch hr
  · have hp := h.2.2 2 3
    revert hp
    decide

/-! ## Rev 1 of ADR-003 falsifies (N)

`refS1` is `refS` with Rev 1's derivation: a DEK from the system master
key alone. It differs from `refS` in nothing else, so it meets every other
(N) lemma. It fails only the derivation half of `I_K4`, and (N) fails with
it: the cluster admin derives tenant 0's data key and reads the payload.
So that half of the hypothesis is not idle. -/

/-- ADR-003 Rev 1: `system_dek = HKDF(master_key, chunk_id)`. -/
def revOne : KeyName → List KeyName
  | .dek _ _ => [.sys 0]
  | _ => []

def refS1 : SecExec := { refS with derive := revOne }

theorem common_ids1 : ∀ a ∈ commonArts, idsB refS1 a.2 = true :=
  List.all_eq_true.mp (by decide)

theorem rev1_K10 : I_K10 refS1 := by
  intro τ P a ha
  rcases mem_refArts (τ := τ) (P := P) ha with h | ⟨rfl, _⟩
  · exact idsB_sound refS1 a.2 (common_ids1 a h)
  · trivial

theorem rev1_other_lemmas :
    I_K1 refS1 ∧ I_L7 refS1 ∧ I_K2 refS1 ∧ I_Auth1 refS1 ∧ I_WA5 refS1 ∧ I_A3 refS1 ∧
    I_T1 refS1 ∧ I_CC12 refS1 ∧ I_K10 refS1 ∧ I_T3 refS1 ∧ I_K15 refS1 ∧
    (∀ τ P, ∀ a ∈ refS1.arts τ P, ∀ t, KeysWrapped t a.2) :=
  ⟨ref_K1, ref_L7, ref_K2, ref_Auth1, ref_WA5, ref_A3, ref_T1, ref_CC12, rev1_K10, ref_T3,
    ref_K15, ref_K4.2⟩

theorem rev1_not_inDomain : ¬ DerivesInDomain revOne 0 := by
  intro h
  obtain ⟨_, k', hm, hd⟩ := h (.dek 0 0) rfl (fun h => nomatch h)
  have hk : k' = .sys 0 := List.mem_singleton.mp hm
  subst hk
  exact nomatch hd

theorem Cw_equiv1 : EquivT refS1 0 Cw Cw' where
  off := fun r hr => by
    show 0 = (if r = pay0 then 1 else 0)
    split
    · next h => subst h; exact absurd rfl hr
    · rfl
  len := fun r _ => by
    show 0 / 2 = (if r = pay0 then 1 else 0) / 2
    split <;> rfl
  hash := fun r _ hk _ => by
    show 0 = (if r = pay0 then 1 else 0)
    split
    · next h => subst h; exact nomatch hk
    · rfl
  eqp := fun h => absurd h (by decide)
  eqn := fun ns r₁ r₂ _ _ h₁ h₂ => by
    have hne : ∀ r : PRef, r.kind = .name ns → Cw' r = 0 := fun r hr => by
      show (if r = pay0 then 1 else 0) = 0
      split
      · next h => subst h; exact nomatch hr
      · rfl
    rw [hne r₁ h₁, hne r₂ h₂]
    exact Iff.rfl

theorem rev1_breaks_N : refS1.lacks 0 2 0 ∧ ¬ N_iso refS1 := by
  have hl : refS1.lacks 0 2 0 := knowN_noKek rfl (ref_noKek (τ := 0) (P := 2)) rfl
  refine ⟨hl, fun h => ?_⟩
  have hs := h 0 0 2 hl Cw Cw' Cw_equiv1 1
  exact absurd hs.1 (by decide)

end Kiseki.Theorem
