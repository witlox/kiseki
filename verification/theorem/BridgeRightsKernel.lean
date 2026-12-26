/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_rights_kernel`
  (`crates/kiseki-common/src/rights_kernel.rs`), ADR-059 D1.

  **`I-Acc4`: bridged, conditional** (`bridge_I_Acc4`). If the system decides
  as `rights.rs` does, by folding the kernel's answers over the lists and
  asking the policy, its decision is `may` of D18: for each right the first
  entry that counts decides, everything above has to let the requester pass,
  the policy only narrows, and the admin may change rights by office.
  Replace any of the predicates by `True` and the proof fails.

  `policy_least` is about the policy, which the model has as a function: one
  that is made of statements by the kernel's rules never allows a request
  without an identity what it refuses an identity. That is the hypothesis of
  `unidentified_least`, so leaving the token out gains nothing under a policy
  either (`rights_kernel_least`).

  `policy_says_what_it_says` tells what such a policy means: one of the
  statements that speak of the request allows, and none denies.

  Hypotheses, not kernel facts. The unit covers the four functions and
  nothing else of `rights.rs`; that the rest is as said here, its tests show,
  among them a comparison with D18 written a second time:
  - the folds over lists, statements, names and what is above;
  - `namesRequester` is what `Who::names` answers: same issuer and subject,
    or a group of the same issuer;
  - `hasRight` is `Entry.has`: the entry is for the thing itself and has the
    right in its set. For a statement: the right, and a name that fits;
  - `byOffice` holds for the tenant's admin and the right to change rights;
  - `I-Acc4` says that every surface asks this one decision and no other.
    What calls it, no proof says.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers.
-/
import TheoremZLemmas

namespace Kiseki.Theorem.BridgeRightsKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_rights_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_rights_kernel SatisfiesIAcc4EntryApplies
def SatisfiesIAcc4EntryApplies (hasIdentity forAnyone namesRequester allows hasRight ok : Bool) : Prop :=
  ok = true ↔ (hasRight = true ∧ (forAnyone = true ∨ (hasIdentity = true ∧ namesRequester = true) ∨
      (hasIdentity = false ∧ allows = false)))

-- kernel-bridge-sync: inplace_rights_kernel SatisfiesIAcc4ListStep
def SatisfiesIAcc4ListStep (applies allows rest ok : Bool) : Prop :=
  ok = true ↔ ((applies = true ∧ allows = true) ∨ (applies = false ∧ rest = true))

-- kernel-bridge-sync: inplace_rights_kernel SatisfiesIAcc4PolicySays
def SatisfiesIAcc4PolicySays (someAllows someDenies ok : Bool) : Prop :=
  ok = true ↔ (someAllows = true ∧ someDenies = false)

-- kernel-bridge-sync: inplace_rights_kernel SatisfiesIAcc4RightGranted
def SatisfiesIAcc4RightGranted (byOffice listAllows letsThrough hasPolicy policyAllows ok : Bool) : Prop :=
  ok = true ↔ (byOffice = true ∨ (listAllows = true ∧ letsThrough = true ∧
      (hasPolicy = false ∨ policyAllows = true)))

/-! ## The folds of `rights.rs` -/

/-- `Who::names`: whom an entry names, for a requester with an identity. -/
def names (w : Who) : Option Ident → Bool
  | none => false
  | some i =>
      match w with
      | .ident iss sub => decide (iss = i.iss ∧ sub = i.sub)
      | .group iss g => decide (iss = i.iss ∧ g ∈ i.groups)
      | .every => true
      | .anyone => true

/-- `list_allows` answered `r`. -/
def ListAllows (i : Option Ident) (x : Right) : List Entry → Bool → Prop
  | [], r => r = false
  | e :: l, r => ∃ ap rest,
      SatisfiesIAcc4EntryApplies i.isSome (decide (e.who = .anyone)) (names e.who i) e.allow
        (e.has x) ap ∧
      ListAllows i x l rest ∧ SatisfiesIAcc4ListStep ap e.allow rest r

/-- `granted` answered `r` for the right `gx.2` on `gx.1`, in a request about
    `k`. -/
def Granted (X : AccExec) (i : Option Ident) (k : Key) (σ : State) (N : NsRights)
    (gx : Target × Right) (r : Bool) : Prop :=
  ∃ (la : Bool) (through : Target → Bool),
    ListAllows i gx.2 (X.list σ N gx.1) la ∧
    (∀ a, ListAllows i .pass (X.list σ N a) (through a)) ∧
    SatisfiesIAcc4RightGranted (byOffice i gx.2) la ((X.through σ gx).all through)
      N.policy.isSome (N.allows i k gx.2) r

/-! ## The bridge -/

theorem bool_of_iff {a b : Bool} (h : a = true ↔ b = true) : a = b := by
  cases a with
  | true => exact (h.mp rfl).symm
  | false =>
      cases b with
      | false => rfl
      | true => exact h.mpr rfl

/-- The kernel counts an entry exactly when D18 does. -/
theorem applies_is_isFor {i : Option Ident} {e : Entry} {x : Right} {ap : Bool}
    (h : SatisfiesIAcc4EntryApplies i.isSome (decide (e.who = .anyone)) (names e.who i) e.allow
      (e.has x) ap) :
    ap = (e.isFor i && e.has x) := by
  refine bool_of_iff (h.trans ?_)
  cases e.has x with
  | false =>
      rw [Bool.and_false]
      exact ⟨(fun h => nomatch h.1), (fun h => nomatch h)⟩
  | true =>
      rw [Bool.and_true]
      cases i with
      | none =>
          show _ ↔ (decide (e.who = .anyone) || !e.allow) = true
          show (true = true ∧ (decide (e.who = .anyone) = true ∨ (false = true ∧ false = true) ∨
            (false = false ∧ e.allow = false))) ↔ _
          cases decide (e.who = .anyone) <;> cases e.allow <;> decide
      | some i =>
          have hs : e.isFor (some i) = names e.who (some i) := by
            unfold Entry.isFor names; rfl
          rw [hs]
          show (true = true ∧ (decide (e.who = .anyone) = true ∨
            (true = true ∧ names e.who (some i) = true) ∨
              (true = false ∧ e.allow = false))) ↔ _
          have ha : decide (e.who = .anyone) = true → names e.who (some i) = true := by
            intro h; rw [of_decide_eq_true h]; rfl
          exact ⟨(fun h => h.2.elim ha fun h => h.elim (·.2) (fun h => nomatch h.1)),
            fun h => ⟨rfl, Or.inr (Or.inl ⟨rfl, h⟩)⟩⟩

theorem listAllows_is_firstFor {i : Option Ident} {x : Right} (l : List Entry) :
    ∀ {r : Bool}, ListAllows i x l r → r = firstFor l i x := by
  induction l with
  | nil => exact fun h => h
  | cons e l ih =>
      intro r ⟨ap, rest, ha, hl, hs⟩
      rw [firstFor_cons, ← applies_is_isFor ha, ← ih hl]
      refine bool_of_iff (hs.trans ?_)
      cases ap <;> cases e.allow <;> cases rest <;> decide

theorem all_and (l : List α) (p q : α → Bool) :
    l.all (fun a => p a && q a) = (l.all p && l.all q) := by
  induction l with
  | nil => rfl
  | cons a l ih =>
      show (p a && q a && l.all fun a => p a && q a) = (p a && l.all p && (q a && l.all q))
      rw [ih]
      cases p a <;> cases q a <;> cases l.all p <;> cases l.all q <;> rfl

theorem all_congr' {l : List α} {p q : α → Bool} (h : ∀ a, p a = q a) : l.all p = l.all q :=
  congrArg l.all (funext h)

theorem granted_is_may {X : AccExec} {i : Option Ident} {k : Key} {σ : State} {N : NsRights}
    {gx : Target × Right} {r : Bool} (h : Granted X i k σ N gx r) :
    r = ((byOffice i gx.2 || (firstFor (X.list σ N gx.1) i gx.2 &&
      (X.through σ gx).all fun a => firstFor (X.list σ N a) i .pass)) &&
        (byOffice i gx.2 || N.allows i k gx.2)) := by
  obtain ⟨la, through, hl, ht, hg⟩ := h
  rw [← listAllows_is_firstFor _ hl, ← all_congr' fun a => listAllows_is_firstFor _ (ht a)]
  refine bool_of_iff (hg.trans ?_)
  have hp : N.policy.isSome = false → N.allows i k gx.2 = true := by
    unfold NsRights.allows
    cases N.policy with
    | none => exact fun _ => rfl
    | some _ => exact fun h => nomatch h
  revert hp
  cases byOffice i gx.2 <;> cases la <;> cases (X.through σ gx).all through <;>
    cases N.policy.isSome <;> cases N.allows i k gx.2 <;> decide

/-- **`I-Acc4`** from the kernel: a system that decides by folding the
    kernel's answers decides `may`. -/
theorem bridge_I_Acc4 (X : AccExec)
    (hd : ∀ i k R σ N, ∃ g : Target × Right → Bool,
      (∀ gx, Granted X i k σ N gx (g gx)) ∧ X.decide i k R σ N = R.all g) :
    I_Acc4 X := by
  intro i k R σ N
  obtain ⟨g, hg, he⟩ := hd i k R σ N
  rw [he, all_congr' fun gx => granted_is_may (hg gx), all_and]
  rfl

/-! ## Policies -/

/-- One statement of a policy: whom it is for, whether it allows, and of what
    it speaks. -/
structure Statement where
  who : List Who
  allow : Bool
  here : Key → Right → Bool

/-- `Policy::allows` answered `r`: `ap` is what `entry_applies` said of each
    `Who` of each statement. -/
def PolicyAllows (P : List Statement) (i : Option Ident) (k : Key) (x : Right) (r : Bool) : Prop :=
  ∃ (ap : Statement → Who → Bool) (sa sd : Bool),
    (∀ s w, SatisfiesIAcc4EntryApplies i.isSome (decide (w = .anyone)) (names w i) s.allow
      (s.here k x) (ap s w)) ∧
    (sa = true ↔ ∃ s ∈ P, s.allow = true ∧ ∃ w ∈ s.who, ap s w = true) ∧
    (sd = true ↔ ∃ s ∈ P, s.allow = false ∧ ∃ w ∈ s.who, ap s w = true) ∧
    SatisfiesIAcc4PolicySays sa sd r

/-- Whether a statement speaks of `x` on `k` to `i`, by the rule that D18 has for
    the entries of a list. -/
def Statement.speaks (s : Statement) (i : Option Ident) (k : Key) (x : Right) : Prop :=
  s.here k x = true ∧ ∃ w ∈ s.who, Entry.isFor ⟨w, s.allow, [x], true⟩ i = true

/-- What a policy that is judged by the kernel says: yes, if a statement that
    speaks of it allows it and none that does denies it. -/
theorem policy_says_what_it_says {P : List Statement} {i : Option Ident} {k : Key} {x : Right}
    {r : Bool} (h : PolicyAllows P i k x r) :
    r = true ↔ (∃ s ∈ P, s.allow = true ∧ s.speaks i k x) ∧
      ¬ ∃ s ∈ P, s.allow = false ∧ s.speaks i k x := by
  obtain ⟨ap, sa, sd, ha, hsa, hsd, hp⟩ := h
  have key : ∀ s : Statement, (∃ w ∈ s.who, ap s w = true) ↔ s.speaks i k x := by
    intro s
    have hw : ∀ w, ap s w = (Entry.isFor ⟨w, s.allow, [x], true⟩ i && s.here k x) := by
      intro w
      cases hh : s.here k x with
      | false =>
          rw [Bool.and_false]
          refine bool_of_iff ((ha s w).trans ?_)
          rw [hh]
          exact ⟨(fun h => nomatch h.1), (fun h => nomatch h)⟩
      | true =>
          have hx : (⟨w, s.allow, [x], true⟩ : Entry).has x = true :=
            decide_eq_true (List.mem_singleton_self x)
          have h1 := ha s w
          rw [hh, ← hx] at h1
          exact (applies_is_isFor (e := ⟨w, s.allow, [x], true⟩) h1).trans (by rw [hx])
    constructor
    · intro ⟨w, hm, hap⟩
      have ⟨h1, h2⟩ := (Bool.and_eq_true _ _ ▸ (hw w ▸ hap) :
        Entry.isFor ⟨w, s.allow, [x], true⟩ i = true ∧ s.here k x = true)
      exact ⟨h2, w, hm, h1⟩
    · intro ⟨h2, w, hm, h1⟩
      refine ⟨w, hm, ?_⟩
      rw [hw w, h1, h2]; rfl
  refine hp.trans (and_congr ?_ ?_)
  · exact hsa.trans ⟨fun ⟨s, hs, hal, hw⟩ => ⟨s, hs, hal, (key s).mp hw⟩,
      fun ⟨s, hs, hal, hw⟩ => ⟨s, hs, hal, (key s).mpr hw⟩⟩
  · constructor
    · intro h ⟨s, hs, hal, hw⟩
      exact nomatch h.symm.trans (hsd.mpr ⟨s, hs, hal, (key s).mpr hw⟩)
    · intro h
      cases hc : sd with
      | false => rfl
      | true =>
          have ⟨s, hs, hal, hw⟩ := hsd.mp hc
          exact (h ⟨s, hs, hal, (key s).mp hw⟩).elim

/-- What a policy allows a request without an identity, it allows every
    identity. -/
theorem policy_least {P : List Statement} {i : Ident} {k : Key} {x : Right} {r r' : Bool}
    (h : PolicyAllows P none k x r) (h' : PolicyAllows P (some i) k x r') (hr : r = true) :
    r' = true := by
  obtain ⟨ap, sa, sd, ha, hsa, hsd, hp⟩ := h
  obtain ⟨ap', sa', sd', ha', hsa', hsd', hp'⟩ := h'
  have ⟨h1, h2⟩ := hp.mp hr
  refine hp'.mpr ⟨hsa'.mpr ?_, ?_⟩
  · obtain ⟨s, hs, hal, w, hw, happ⟩ := hsa.mp h1
    have ⟨h3, h4⟩ := (ha s w).mp happ
    refine ⟨s, hs, hal, w, hw, (ha' s w).mpr ⟨h3, ?_⟩⟩
    cases h4 with
    | inl h => exact Or.inl h
    | inr h =>
        cases h with
        | inl h => exact nomatch h.1
        | inr h => exact nomatch hal.symm.trans h.2
  · cases hc : sd' with
    | false => rfl
    | true =>
        obtain ⟨s, hs, hal, w, hw, happ⟩ := hsd'.mp hc
        have h3 := ((ha' s w).mp happ).1
        have : sd = true :=
          hsd.mpr ⟨s, hs, hal, w, hw, (ha s w).mpr ⟨h3, Or.inr (Or.inr ⟨rfl, hal⟩)⟩⟩
        exact nomatch this.symm.trans h2

/-- Leaving the token out gains nothing: with lists and a policy that are
    judged by the kernel, what a request without an identity may do, every
    identity may do. -/
theorem rights_kernel_least (X : AccExec) (P : List Statement) (i : Ident) (k : Key)
    (R : List (Target × Right)) (σ : State) (l : List Entry) (p : Policy)
    (hp : ∀ i k x, PolicyAllows P i k x (p i k x))
    (h : X.may none k R σ ⟨l, some p⟩ = true) : X.may (some i) k R σ ⟨l, some p⟩ = true :=
  unidentified_least X i k R σ ⟨l, some p⟩ (fun x hx => by
    refine (Bool.or_eq_true _ _).mpr ?_
    exact ((Bool.or_eq_true _ _).mp hx).imp id (policy_least (hp none k x) (hp (some i) k x))) h

end Kiseki.Theorem.BridgeRightsKernel
