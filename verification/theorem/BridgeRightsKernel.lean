/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_rights_kernel`
  (`crates/kiseki-common/src/rights_kernel.rs`), ADR-059 D1.

  **`I-Acc4`: bridged, conditional** (`bridge_I_Acc4`). If the system decides
  as `rights.rs` does, by folding the kernel's answers over the lists and
  asking the policy, its decision is `may` of D18: for each right the first
  entry that counts decides, everything above has to let the requester pass,
  the policy only narrows, and the admin may change rights by office.
  Replace any of the predicates by `True` and the proof fails.

  **`I-Acc2`, `I-Acc3`, `I-Acc5`: bridged, conditional** (`bridge_I_Acc2`,
  `bridge_I_Acc3`, `bridge_I_Acc5`). If an answer, a change or a refusal comes
  only after the kernel's answer, folded as above, for the rights that the
  lemma names, the lemma holds. That it does come after it, by a view as
  recent as (Z) asks, and that the answer is taken from that view, are
  hypotheses: they are about the callers, `mem_gateway/{asked,changes,judge}.rs`,
  and stand on their tests and mutants.

  The model has one key for a name with and without a slash at its end. The code
  asks a policy about a directory by the name with the slash. So what is said here
  of a policy holds for one that says the same of both, and of others only where a
  name is not first a file and then a directory.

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
    or a group of the same issuer that the credential says, or, where it does
    not say the groups, any of that issuer that is denied something;
  - `hasRight` is `Entry.has`: the entry is for the thing itself and has the
    right in its set. For a statement: the right, and a name that fits;
  - `byOffice` holds for the tenant's admin and the right to change rights;
  - that every surface asks this one decision and no other: what calls it, no
    proof says.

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

/-- `Who::names`: whom an entry names that allows or denies, for a requester with an
    identity. -/
def names (w : Who) (allow : Bool) : Option Ident → Bool
  | none => false
  | some i =>
      match w with
      | .ident iss sub => decide (iss = i.iss ∧ sub = i.sub)
      | .group iss g => i.inGroup iss g allow
      | .every => true
      | .anyone => true

/-- `list_allows` answered `r`. -/
def ListAllows (i : Option Ident) (x : Right) : List Entry → Bool → Prop
  | [], r => r = false
  | e :: l, r => ∃ ap rest,
      SatisfiesIAcc4EntryApplies i.isSome (decide (e.who = .anyone)) (names e.who e.allow i) e.allow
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
    (h : SatisfiesIAcc4EntryApplies i.isSome (decide (e.who = .anyone)) (names e.who e.allow i) e.allow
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
          have hs : e.isFor (some i) = names e.who e.allow (some i) := by
            unfold Entry.isFor names; rfl
          rw [hs]
          show (true = true ∧ (decide (e.who = .anyone) = true ∨
            (true = true ∧ names e.who e.allow (some i) = true) ∨
              (true = false ∧ e.allow = false))) ↔ _
          have ha : decide (e.who = .anyone) = true → names e.who e.allow (some i) = true := by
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

/-! ## What asks the decision -/

/-- `granted` was asked for every right of `R` in a request about `k`, and all its
    answers together are `r`. -/
def Decided (X : AccExec) (i : Option Ident) (k : Key) (R : List (Target × Right)) (σ : State)
    (N : NsRights) (r : Bool) : Prop :=
  ∃ g : Target × Right → Bool, (∀ gx, Granted X i k σ N gx (g gx)) ∧ r = R.all g

theorem decided_is_may {X : AccExec} {i : Option Ident} {k : Key} {R : List (Target × Right)}
    {σ : State} {N : NsRights} {r : Bool} (h : Decided X i k R σ N r) :
    X.may i k R σ N = r := by
  obtain ⟨g, hg, he⟩ := h
  rw [he, all_congr' fun gx => granted_is_may (hg gx), all_and]
  rfl

theorem decided {X : AccExec} (h4 : I_Acc4 X) {i : Option Ident} {k : Key}
    {R : List (Target × Right)} {σ : State} {N : NsRights} {r : Bool}
    (h : Decided X i k R σ N r) : X.decide i k R σ N = r :=
  (h4 i k R σ N).trans (decided_is_may h)

/-- What was judged stays so if it says less. -/
theorem judged_mono {X : AccExec} {all : Bool} {t₀ age τ : Nat} {k : Key}
    {P Q : (ShardId → Nat) → State → NsRights → Prop} (h : ∀ W σ N, P W σ N → Q W σ N)
    (hj : X.judged all t₀ age τ k P) : X.judged all t₀ age τ k Q := by
  obtain ⟨h0, W, hc, t', ht, hz, hp⟩ := hj
  exact ⟨h0, W, hc, t', ht, hz, h _ _ _ hp⟩

/-- **Bridge to `I_Acc2`.** Hypotheses: `h4`, that the system's decision is D18's,
    which `bridge_I_Acc4` has from the kernel; `hread`, that a read is answered only
    after the kernel, folded over the lists of one view and a state of the namespace,
    said yes, and that the view and the state are as recent as (Z) asks. In code that view is the look at the
    name and what is above it (`look.rs`), taken after the read floor. That it is as
    recent as said here is the premise, not a consequence. -/
theorem bridge_I_Acc2 (X : AccExec)
    (h4 : I_Acc4 X)
    (hread : ∀ t r w d, X.E.label t = .read r → r.answer = .ok w (some d) →
      (X.shown t = true ∧
        X.judged r.coversAll (X.rq t).began r.rightsAge t r.key fun W σ N =>
          W ((X.E.sys t).map r.key) = w ∧ X.covers false (X.wq d).began t W r.key ∧
          (∀ a ∈ X.dirs σ r.key, ∀ d₀, σ a = some d₀ →
            X.covers true (X.wq d₀).began t W r.key) ∧
          Decided X (X.rq t).who r.key [(some r.key, .read)] σ N true) ∨
      (X.shown t = false ∧ ∃ f ∈ X.refusals t, f.req = X.rq t ∧ f.key = r.key ∧
        f.asked = [(some r.key, .read)] ∧ f.age = r.rightsAge ∧ f.all = r.coversAll)) :
    I_Acc2 X := by
  intro t r w d hl ha
  refine (hread t r w d hl ha).imp ?_ id
  intro ⟨hs, hj⟩
  exact ⟨hs, judged_mono (fun _ _ _ ⟨h1, h2, h3, hr⟩ => ⟨h1, h2, h3, decided h4 hr⟩) hj⟩

/-- **Bridge to `I_Acc3`.** Hypotheses: `h4` as in `bridge_I_Acc2`; `hchange`, that a
    delta enters a shard only after the kernel said yes to what the change needs, by a
    view as recent as (Z) asks. In code that is `changes.rs`, after `I-V3`'s floor.

    Two things are not asked of the kernel there. That the tenant's admin may name an
    object that never had a name is by office (`Wants::NameUnnamed`), as `byOffice` says
    here, too. And a server of one node keeps no lists of files and directories, so
    a directory there changes nobody's rights, and nobody is asked for `rights` when it is
    put on names that are there (ADR-059 D8): of such a server the hypothesis is not true,
    and this bridge says nothing. -/
theorem bridge_I_Acc3 (X : AccExec)
    (h4 : I_Acc4 X)
    (hchange : ∀ t s d, d ∈ ((X.E.sys t).shards s).log ++ ((X.E.sys t).shards s).intents →
      ∃ τ, τ ≤ t ∧ X.judged true (X.wq d).began 0 τ d.key fun W σ N =>
        (X.isDir d.idem = true → σ d.key = none → X.coversBelow (X.wq d).began τ W d.key) ∧
        Decided X (X.wq d).who d.key (X.need σ d) σ N true ∧
        (X.captures σ d →
          Decided X (X.wq d).who d.key [(X.dir σ d.key, .rights)] σ N true)) :
    I_Acc3 X := by
  intro t s d hm
  obtain ⟨τ, ht, hj⟩ := hchange t s d hm
  exact ⟨τ, ht, judged_mono (fun _ _ _ ⟨h1, h2, h3⟩ =>
    ⟨h1, decided h4 h2, fun hc => decided h4 (h3 hc)⟩) hj⟩

/-- `may_know` of `judge.rs` answered `r`: one of the three questions is asked of the
    kernel and says yes, or all say no. Whether somebody may list is asked of the policy
    about the directory that the thing is in (`directory_of`), and not about the thing. -/
def MayKnow (X : AccExec) (i : Option Ident) (a : Key) (σ : State) (N : NsRights)
    (r : Bool) : Prop :=
  ∃ rd ls ps, Decided X i a [(some a, .read)] σ N rd ∧
    Decided X i (X.folder a) [(X.dir σ a, .list)] σ N ls ∧ Decided X i a [(some a, .pass)] σ N ps ∧
    r = (rd || ls || ((match σ a with | some d => X.isDir d.idem | none => false) && ps))

theorem mayKnow_of {X : AccExec} (h4 : I_Acc4 X)
    {i : Option Ident} {a : Key} {σ : State} {N : NsRights} {r : Bool}
    (h : MayKnow X i a σ N r) : X.mayKnow X.decide i a σ N = r := by
  obtain ⟨rd, ls, ps, h1, h2, h3, he⟩ := h
  unfold AccExec.mayKnow
  rw [decided h4 h1, decided h4 h2, decided h4 h3, he]
  cases σ a <;> rfl

/-- **Bridge to `I_Acc5`.** Hypotheses: `h4` as in `bridge_I_Acc2`; `hrefuse`, that a
    request is refused only after the kernel said no, and is told that something is
    there only after the kernel said that it may know it, and that something is not
    there only after the kernel said that it may not. In code that is `Judge::says`. -/
theorem bridge_I_Acc5 (X : AccExec)
    (h4 : I_Acc4 X)
    (hrefuse : ∀ t, ∀ f ∈ X.refusals t,
      ((f.age = 0 ∧ f.all = true) ∨
        ∃ r, X.E.label t = .read r ∧ f.age = r.rightsAge ∧ f.all = r.coversAll) ∧
      X.judged f.all f.req.began f.age t f.key fun _ σ N =>
        Decided X f.req.who f.key f.asked σ N false ∧
        match f.told with
        | none => (σ f.key).isSome = true → MayKnow X f.req.who f.key σ N false
        | some none => True
        | some (some a) => a ∈ f.key :: X.dirs σ f.key ∧ MayKnow X f.req.who a σ N true) :
    I_Acc5 X := by
  intro t f hf
  obtain ⟨ha, hj⟩ := hrefuse t f hf
  refine ⟨ha, judged_mono (fun _ σ N ⟨h1, h2⟩ => ⟨decided h4 h1, ?_⟩) hj⟩
  revert h2
  cases f.told with
  | none => exact fun h2 hs => mayKnow_of h4 (h2 hs)
  | some g =>
      cases g with
      | none => exact fun _ => trivial
      | some a => exact fun ⟨hm, hk⟩ => ⟨hm, mayKnow_of h4 hk⟩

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
    (∀ s w, SatisfiesIAcc4EntryApplies i.isSome (decide (w = .anyone)) (names w s.allow i) s.allow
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

/-- What a policy allows somebody, it allows whoever shows more of themselves. -/
theorem policy_least {P : List Statement} {a b : Option Ident} (hab : ShowsLess a b) {k : Key}
    {x : Right} {r r' : Bool} (h : PolicyAllows P a k x r) (h' : PolicyAllows P b k x r')
    (hr : r = true) : r' = true := by
  have ⟨⟨s, hs, hal, hx, w, hw, hf⟩, hd⟩ := (policy_says_what_it_says h).mp hr
  refine (policy_says_what_it_says h').mpr
    ⟨⟨s, hs, hal, hx, w, hw, hab.given _ hal hf⟩, fun ⟨s, hs, hal, hx, w, hw, hf⟩ => ?_⟩
  exact hd ⟨s, hs, hal, hx, w, hw, hab.denied _ hal hf⟩

/-- Showing less gains nothing: with lists and a policy that are judged by the
    kernel, what a request may do without an identity, every identity may do, and what
    one may do who does not say their groups, they may do who says them
    (`none_shows_less`, `unknown_shows_less`). -/
theorem rights_kernel_least (X : AccExec) (P : List Statement) {a b : Option Ident}
    (hab : ShowsLess a b) (k : Key) (R : List (Target × Right)) (σ : State) (l : List Entry)
    (p : Policy) (hp : ∀ i k x, PolicyAllows P i k x (p i k x))
    (h : X.may a k R σ ⟨l, some p⟩ = true) : X.may b k R σ ⟨l, some p⟩ = true :=
  hab.may X k R σ ⟨l, some p⟩ (fun x hx => (Bool.or_eq_true _ _).mpr
    (((Bool.or_eq_true _ _).mp hx).imp id (policy_least hab (hp a k x) (hp b k x)))) h

end Kiseki.Theorem.BridgeRightsKernel
