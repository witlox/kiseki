/-
  Clause (Z): inside a tenant, rights decide.

  The abstract model's deltas carry no rights and its reads no identity, so
  (Z) needs a layer on top of it, as (N) does. An `AccExec` adds:
  - for each read, change and refusal the **request** behind it: the identity
    its credential carries, the credential and the step at which it began;
  - what each delta **asks**: new content, a new list of rights, or a removal;
  - the **list** each version of an object has (D17), named by the write that
    made that version, so that a split or merge carries it along;
  - the keys **above** a key, which its name tells, and which of them are
    directories. They can lie in other shards;
  - the namespace's own list and policy, which the control plane holds;
  - what the tenant's identity provider **vouched** for.

  `may` is D18. The system's own decision is `decide`, and that the two agree is
  a lemma (`I-Acc4`), not a definition: a system that lets everybody through is
  an `AccExec` too, and `everybody_breaks_Z` shows that it violates (Z).

  What the model does not say: a read is one step, so nothing can happen
  between its judgement and its answer; an answer that tells of several
  objects is several reads; an answer that tells only that an object is there, or
  its attributes, is none; and a rename is a removal and a creation, so that a
  file's list moves with it is in `I-Acc7`'s text and not here.
-/
import TheoremCrypto

namespace Kiseki.Theorem

/-- D16. What the tenant's own provider states: issuer, subject, groups; and
    whether it is the tenant's admin. `groups = none`: the credential does not say
    in which groups it is, as a Kerberos ticket. -/
structure Ident where
  iss : Nat
  sub : Nat
  groups : Option (List Nat)
  admin : Bool := false
deriving DecidableEq

inductive Right where
  | read
  | write
  | delete
  /-- See the entries of a directory. -/
  | list
  /-- Make a new entry in a directory. -/
  | add
  /-- Reach what is below a directory. -/
  | pass
  /-- Change the list itself. -/
  | rights
deriving DecidableEq

/-- Whom an entry is for. `every` is every identity of the tenant, `anyone` is
    everybody who has a credential of the tenant, with an identity or without. -/
inductive Who where
  | ident (iss sub : Nat)
  | group (iss g : Nat)
  | every
  | anyone
deriving DecidableEq

/-- `itself`: it is for the thing that has the list, and not only for what is made
    below it. -/
structure Entry where
  who : Who
  allow : Bool
  rights : List Right
  itself : Bool
deriving DecidableEq

/-- Whether an entry speaks of the right `x` on the thing itself. -/
def Entry.has (e : Entry) (x : Right) : Bool := e.itself && decide (x ∈ e.rights)

/-- Whether `i` counts as one of the group `g` of `iss` for an entry that allows or
    denies. Whose groups nobody knows is in none that is allowed something and in each
    that is denied something: they cannot show that they are not meant. -/
def Ident.inGroup (i : Ident) (iss g : Nat) (allow : Bool) : Bool :=
  match i.groups with
  | some gs => decide (iss = i.iss ∧ g ∈ gs)
  | none => decide (iss = i.iss) && !allow

/-- An entry that gives something to every identity is not for a request that has
    none. One that denies is, whomever it names: such a request cannot show that it
    is not meant. -/
def Entry.isFor (e : Entry) : Option Ident → Bool
  | none => decide (e.who = .anyone) || !e.allow
  | some i =>
      match e.who with
      | .ident iss sub => decide (iss = i.iss ∧ sub = i.sub)
      | .group iss g => i.inGroup iss g e.allow
      | .every => true
      | .anyone => true

/-- D18. The first entry that is for the thing itself and for `i` and names `x`
    decides. -/
def firstFor (l : List Entry) (i : Option Ident) (x : Right) : Bool :=
  match l.find? (fun e => e.isFor i && e.has x) with
  | some e => e.allow
  | none => false

/-- What a right is asked on: an object or directory, or the namespace. -/
abbrev Target := Option Key

/-- A policy, as the function it is. It is asked of the key that the request is
    about, which need not exist yet, and not of the directory that has to let the
    request make it. -/
abbrev Policy := Option Ident → Key → Right → Bool

/-- What the control plane holds of a namespace: its own list, which stands
    above every directory, and its policy. -/
structure NsRights where
  list : List Entry
  policy : Option Policy

/-- A policy is not asked whether a directory lets somebody pass: that is about
    ways, and the policy knows the name at their end. -/
def NsRights.allows (N : NsRights) (i : Option Ident) (k : Key) (x : Right) : Bool :=
  match N.policy with
  | none => true
  | some p => decide (x = .pass) || p i k x

/-- What a delta's request asked for. -/
inductive Ask where
  /-- New content. `fresh` if it was judged as a new object. `inherit` is the
      list that a new object gets. -/
  | put (fresh : Bool) (inherit : List Entry)
  /-- A name for an object that never had one. `inherit` as above. -/
  | name (inherit : List Entry)
  /-- A new list. -/
  | set (l : List Entry)

/-- The request behind a read, a change or a refusal. -/
structure AccReq where
  who : Option Ident
  cred : Nat
  began : Nat

/-- A request that was refused for want of a right. -/
structure Refusal where
  req : AccReq
  key : Key
  asked : List (Target × Right)
  /-- How old the rights may be that it was judged by. -/
  age : Nat
  /-- Whether they cover new content as well, or only changes of rights. -/
  all : Bool
  /-- What it was told: `none` is "there is no such object", `some g` that `g`
      did not let it. -/
  told : Option Target

structure AccExec where
  S : SecExec
  /-- The request behind the read at a step, and whether it got its answer. -/
  rq : Nat → AccReq
  shown : Nat → Bool
  wq : Delta → AccReq
  ask : Delta → Ask
  /-- The list of the object version that a write made, by the write's
      identity. -/
  listOf : Nat → List Entry
  /-- The keys above a key, the nearest first. They are part of its name, so no
      state is needed to tell them. -/
  above : Key → List Key
  /-- The name of the topmost directory, which is in no other. -/
  root : Key
  /-- Whether the version that a write made is a directory. -/
  isDir : Nat → Bool
  /-- The rights of a key's namespace at a step. -/
  ns : Nat → Key → NsRights
  refusals : Nat → List Refusal
  /-- What the provider of a tenant vouched for to a credential, and until
      when. -/
  vouched : TenantId → Nat → Option (Ident × Nat)
  deltaZ : Nat
  /-- The decision that the system takes. -/
  decide : Option Ident → Key → List (Target × Right) → State → NsRights → Bool

abbrev AccExec.E (X : AccExec) : Exec := X.S.E

/-! ## D17, D18 -/

/-- The list of a target. What does not exist has none, so nobody a right. -/
def AccExec.list (X : AccExec) (σ : State) (N : NsRights) : Target → List Entry
  | none => N.list
  | some k =>
      match σ k with
      | some d => X.listOf d.idem
      | none => []

/-- The directories above a key. An S3 name can have parts that nobody made a
    directory of; those have no list, and do not stand in the way. Nor does a
    file that has such a name. -/
def AccExec.dirs (X : AccExec) (σ : State) (k : Key) : List Key :=
  (X.above k).filter fun a =>
    match σ a with
    | some d => X.isDir d.idem
    | none => false

/-- What stands above a target: the namespace and the directories. -/
def AccExec.over (X : AccExec) (σ : State) : Target → List Target
  | none => []
  | some k => none :: (X.dirs σ k).map some

/-- What has to let a request pass that needs `gx`. Who makes something in a
    directory uses a name below it, so the directory is one of them. -/
def AccExec.through (X : AccExec) (σ : State) (gx : Target × Right) : List Target :=
  if gx.2 = .add then gx.1 :: X.over σ gx.1 else X.over σ gx.1

/-- The nearest directory above a key, or its namespace. -/
def AccExec.dir (X : AccExec) (σ : State) (k : Key) : Target := (X.dirs σ k).head?

/-- The directory that a key is in, by its name alone: nobody need have made it. A
    policy knows names and no state, so this is what it is asked about whoever wants
    to see the entries there. -/
def AccExec.folder (X : AccExec) (k : Key) : Key := (X.above k).head?.getD X.root

/-- The right that the tenant's admin has by office, and the only one
    (`I-Acc10`). Neither lists nor a policy take it away. -/
def byOffice (i : Option Ident) (x : Right) : Bool :=
  match i with
  | some i => i.admin && decide (x = .rights)
  | none => false

/-- D18, by the lists alone. -/
def AccExec.listsAllow (X : AccExec) (i : Option Ident) (R : List (Target × Right))
    (σ : State) (N : NsRights) : Bool :=
  R.all fun gx => byOffice i gx.2 || (firstFor (X.list σ N gx.1) i gx.2 &&
    (X.through σ gx).all fun a => firstFor (X.list σ N a) i .pass)

/-- D18. -/
def AccExec.may (X : AccExec) (i : Option Ident) (k : Key) (R : List (Target × Right))
    (σ : State) (N : NsRights) : Bool :=
  X.listsAllow i R σ N && R.all fun gx => byOffice i gx.2 || N.allows i k gx.2

/-- D17. What a change needs, given what it asks and what is there. Who gives a name to
    an object that had none decides who may reach it, so that needs the right to change
    rights on what is not there yet: nobody has that but by office (`I-Acc10`). -/
def AccExec.need (X : AccExec) (σ : State) (d : Delta) : List (Target × Right) :=
  if d.tomb then [(some d.key, .delete)]
  else
    match X.ask d with
    | .put fresh _ =>
        if fresh && (σ d.key).isNone then [(X.dir σ d.key, .add)] else [(some d.key, .write)]
    | .name _ => if (σ d.key).isNone then [(some d.key, .rights)] else [(some d.key, .write)]
    | .set _ => [(some d.key, .rights)]

/-- A directory is put on a name that has something below it. That decides who
    reaches those things. -/
def AccExec.captures (X : AccExec) (σ : State) (d : Delta) : Prop :=
  d.tomb = false ∧ X.isDir d.idem = true ∧ σ d.key = none ∧
    ∃ k d₀, σ k = some d₀ ∧ d.key ∈ X.above k

/-! ## Which rights a request is judged by -/

/-- `σ|≤W`: every key as of the position that `W` gives its shard. -/
def Sys.viewW (S : Sys) (W : ShardId → Nat) : State :=
  fun k => (S.shards (S.map k)).viewAt (W (S.map k)) k

/-- A delta that changes who may do what: a new list, a removal, or a directory
    that is put on a name. -/
def AccExec.changesRights (X : AccExec) (d : Delta) : Prop :=
  d.tomb = true ∨ X.isDir d.idem = true ∨ ∃ l, X.ask d = .set l

/-- `W` covers every change to `k` and what is above it that was acknowledged
    before `t₀`; or, without `all`, those that change rights. New content of `k` counts for
    a change, since a write that was judged as such makes the object anew if it is
    gone by then. What is above is told by the name and not by the
    view, or a view that lacks a directory would not be missing anything. -/
def AccExec.covers (X : AccExec) (all : Bool) (t₀ τ : Nat) (W : ShardId → Nat) (k : Key) : Prop :=
  ∀ t₁, t₁ < t₀ → ∀ s d, X.E.ack t₁ s d → (all = true ∨ X.changesRights d) →
    d.key ∈ k :: X.above k →
    (X.E.sys τ).covers ((X.E.sys τ).map d.key) (W ((X.E.sys τ).map d.key)) d.idem

/-- `W` covers every change to what is below `k`, too. -/
def AccExec.coversBelow (X : AccExec) (t₀ τ : Nat) (W : ShardId → Nat) (k : Key) : Prop :=
  ∀ t₁, t₁ < t₀ → ∀ s d, X.E.ack t₁ s d → k ∈ X.above d.key →
    (X.E.sys τ).covers ((X.E.sys τ).map d.key) (W ((X.E.sys τ).map d.key)) d.idem

/-- `P` holds of the rights that a request on `k`, begun at `t₀`, may be
    judged by at step `τ`: a view no more than `age` behind the changes, and a state of the namespace no more than `δ_Z` old. -/
def AccExec.judged (X : AccExec) (all : Bool) (t₀ age τ : Nat) (k : Key)
    (P : (ShardId → Nat) → State → NsRights → Prop) : Prop :=
  t₀ ≤ τ ∧ ∃ W, X.covers all (t₀ - age) τ W k ∧ ∃ t', t' ≤ τ ∧ t₀ ≤ t' + X.deltaZ ∧
    P W ((X.E.sys τ).viewW W) (X.ns t' k)

/-- How old the rights may be that a read is judged by. -/
def Read.rightsAge (r : Read) : Nat :=
  match r.surface with
  | .posix => 0
  | .object => r.maxAge

/-- Whether a read is judged by a view that covers new content too. On the object
    surface `I-CS2` speaks of the log, and a write can be acknowledged and not
    yet in it. -/
def Read.coversAll (r : Read) : Bool :=
  match r.surface with
  | .posix => true
  | .object => false

/-! ## (Z), with the decision left open -/

/-- A read of something that is there is shown to a request that `D` lets, by
    the prefix that it is answered from; or it is refused. However old the
    directories may be that it is judged by, they are not older than what it
    shows: a directory that was closed before `d` was written is closed for `d`. And
    what it shows is not older than the directories: a file that was cleaned before
    its directory was opened is clean. -/
def AccExec.readsJudged (X : AccExec)
    (D : Option Ident → Key → List (Target × Right) → State → NsRights → Bool) : Prop :=
  ∀ t r w d, X.E.label t = .read r → r.answer = .ok w (some d) →
    (X.shown t = true ∧
      X.judged r.coversAll (X.rq t).began r.rightsAge t r.key fun W σ N =>
        W ((X.E.sys t).map r.key) = w ∧ X.covers false (X.wq d).began t W r.key ∧
        (∀ a ∈ X.dirs σ r.key, ∀ d₀, σ a = some d₀ → X.covers true (X.wq d₀).began t W r.key) ∧
        D (X.rq t).who r.key [(some r.key, .read)] σ N = true) ∨
    (X.shown t = false ∧ ∃ f ∈ X.refusals t, f.req = X.rq t ∧ f.key = r.key ∧
      f.asked = [(some r.key, .read)] ∧ f.age = r.rightsAge ∧ f.all = r.coversAll)

def AccExec.changesJudged (X : AccExec)
    (D : Option Ident → Key → List (Target × Right) → State → NsRights → Bool) : Prop :=
  ∀ t s d, d ∈ ((X.E.sys t).shards s).log ++ ((X.E.sys t).shards s).intents →
    ∃ τ, τ ≤ t ∧ X.judged true (X.wq d).began 0 τ d.key fun W σ N =>
      (X.isDir d.idem = true → σ d.key = none → X.coversBelow (X.wq d).began τ W d.key) ∧
      D (X.wq d).who d.key (X.need σ d) σ N = true ∧
      (X.captures σ d → D (X.wq d).who d.key [(X.dir σ d.key, .rights)] σ N = true)

/-- Whether a requester may know that `a` is there: they may read it, or see the
    entries that it stands among, or it is a directory that lets them through. -/
def AccExec.mayKnow (X : AccExec)
    (D : Option Ident → Key → List (Target × Right) → State → NsRights → Bool)
    (i : Option Ident) (a : Key) (σ : State) (N : NsRights) : Bool :=
  D i a [(some a, .read)] σ N || D i (X.folder a) [(X.dir σ a, .list)] σ N ||
    ((match σ a with | some d => X.isDir d.idem | none => false) &&
      D i a [(some a, .pass)] σ N)

/-- A refusal is for want of a right. It tells that something is there only to
    somebody who may know it, and says that something is not there only to
    somebody who may not. That a namespace exists is no secret inside the tenant. -/
def AccExec.refusalsJudged (X : AccExec)
    (D : Option Ident → Key → List (Target × Right) → State → NsRights → Bool) : Prop :=
  ∀ t, ∀ f ∈ X.refusals t,
    ((f.age = 0 ∧ f.all = true) ∨
      ∃ r, X.E.label t = .read r ∧ f.age = r.rightsAge ∧ f.all = r.coversAll) ∧
    X.judged f.all f.req.began f.age t f.key fun _ σ N =>
      D f.req.who f.key f.asked σ N = false ∧
      match f.told with
      | none => (σ f.key).isSome = true → X.mayKnow D f.req.who f.key σ N = false
      | some none => True
      | some (some a) => a ∈ f.key :: X.dirs σ f.key ∧ X.mayKnow D f.req.who a σ N = true

/-- The list after a delta, given the one before it. -/
def Ask.after (a : Ask) (before : Option (List Entry)) : List Entry :=
  match a, before with
  | .set l, _ => l
  | .put _ _, some l => l
  | .put _ l, none => l
  | .name _, some l => l
  | .name l, none => l

def AccExec.listsKept (X : AccExec) : Prop :=
  ∀ t s i d, ((X.E.sys t).shards s).log[i]? = some d → d.tomb = false →
    X.listOf d.idem = (X.ask d).after
      ((((X.E.sys t).shards s).viewAt i d.key).map fun d₀ => X.listOf d₀.idem) ∧
    (∀ l, X.ask d = .set l →
      (((X.E.sys t).shards s).viewAt i d.key).map Delta.refs = some d.refs)

/-- The requests that did something or were told something about a key. -/
def AccExec.request (X : AccExec) (q : AccReq) (k : Key) : Prop :=
  (∃ t r, X.E.label t = .read r ∧ q = X.rq t ∧ k = r.key) ∨
  (∃ t s d, d ∈ ((X.E.sys t).shards s).log ++ ((X.E.sys t).shards s).intents ∧
    q = X.wq d ∧ k = d.key) ∨
  (∃ t, ∃ f ∈ X.refusals t, q = f.req ∧ k = f.key)

def AccExec.identitiesVouched (X : AccExec) : Prop :=
  ∀ q k, X.request q k → ∀ i, q.who = some i →
    ∃ e, X.vouched k.1 q.cred = some (i, e) ∧ q.began ≤ e

/-! ## The clause -/

-- spec: q reads k in shard s, is answered from prefix w, and is shown the version of k that δ made ⇒ may(who(q), k, {(k, read)}, σ|≤W, N(t')) for some W with W(s) = w and some t', both recent enough for q, and W for the requests that made δ and the directories above k
def Z_read (X : AccExec) : Prop := X.readsJudged X.may

-- spec: δ ∈ I_s ∪ L_s, made by request q ⇒ may(who(q), key(δ), need(q), σ|≤W, N(t')) for some W and some t', both recent enough for q; and rights on the directory of key(δ) too, if δ makes a directory of a name that has something below it at W
def Z_change (X : AccExec) : Prop := X.changesJudged X.may

-- spec: list of k after δ = the list that δ sets, if it sets one; else the list of k before δ; else, for a new object, the one it inherits; and a δ that sets a list leaves the content of k as it was
def Z_list (X : AccExec) : Prop := X.listsKept

-- spec: q is refused for want of a right ⇒ ¬ may(who(q), k, need(q), σ|≤W, N(t')) for such W and t', and q is told that k, or the directory above k that refused, is there if who(q) may read it, list its directory or pass through it, and only then
def Z_refusal (X : AccExec) : Prop := X.refusalsJudged X.may

-- spec: who(q) = i ≠ ⊥ ⇒ the identity provider of q's tenant vouched for i to q's credential, and that had not expired when q began
def Z_identity (X : AccExec) : Prop := X.identitiesVouched

-- spec: may(i, k, R, σ, (l, Π)) ⇒ may(i, k, R, σ, (l, none)) (a policy narrows, it never widens)
def Z_policy (X : AccExec) : Prop :=
  ∀ i k R σ N, X.may i k R σ N = true → X.may i k R σ { N with policy := none } = true

def Z (X : AccExec) : Prop :=
  Z_read X ∧ Z_change X ∧ Z_list X ∧ Z_refusal X ∧ Z_identity X ∧ Z_policy X

/-- The last line needs no lemma: it is a property of D18. -/
theorem policy_narrows (X : AccExec) : Z_policy X := by
  intro i k R σ N h
  have h1 := (Bool.and_eq_true _ _ ▸ h : X.listsAllow i R σ N = true ∧ _).1
  refine Bool.and_eq_true _ _ ▸ ⟨h1, ?_⟩
  exact List.all_eq_true.mpr fun gx _ => Bool.or_true (byOffice i gx.2)

theorem firstFor_cons (e : Entry) (l : List Entry) (i : Option Ident) (x : Right) :
    firstFor (e :: l) i x =
      if e.isFor i && e.has x then e.allow else firstFor l i x := by
  unfold firstFor
  rw [List.find?_cons]
  cases e.isFor i && e.has x <;> rfl

/-- `a` shows less of itself than `b`: whatever denies something to `b` counts for `a`
    too, and what gives something to `a` counts for `b`. -/
structure ShowsLess (a b : Option Ident) : Prop where
  denied : ∀ e : Entry, e.allow = false → e.isFor b = true → e.isFor a = true
  given : ∀ e : Entry, e.allow = true → e.isFor a = true → e.isFor b = true
  office : ∀ x, byOffice a x = true → byOffice b x = true

theorem ShowsLess.firstFor {a b : Option Ident} (hab : ShowsLess a b) (l : List Entry)
    (x : Right) (h : firstFor l a x = true) : firstFor l b x = true := by
  induction l with
  | nil => exact h
  | cons e l ih =>
      rw [firstFor_cons] at h ⊢
      cases hx : e.has x with
      | false =>
          rw [hx, Bool.and_false] at h
          rw [Bool.and_false]
          exact ih h
      | true =>
          rw [hx, Bool.and_true] at h
          rw [Bool.and_true]
          cases ha : e.isFor a with
          | true =>
              rw [ha] at h
              have h' : e.allow = true := h
              rw [hab.given e h' ha]; exact h'
          | false =>
              rw [ha] at h
              cases hb : e.isFor b with
              | false => exact ih h
              | true =>
                  cases hal : e.allow with
                  | true => rfl
                  | false => exact nomatch ha.symm.trans (hab.denied e hal hb)

/-- Showing less gains nothing, if the policy keeps to that rule too. -/
theorem ShowsLess.may {a b : Option Ident} (hab : ShowsLess a b) (X : AccExec) (k : Key)
    (R : List (Target × Right)) (σ : State) (N : NsRights)
    (hN : ∀ x, N.allows a k x = true → N.allows b k x = true)
    (h : X.may a k R σ N = true) : X.may b k R σ N = true := by
  have ⟨h1, h2⟩ := (Bool.and_eq_true _ _ ▸ h :
    X.listsAllow a R σ N = true ∧ R.all (fun gx => byOffice a gx.2 || N.allows a k gx.2) = true)
  refine Bool.and_eq_true _ _ ▸ ⟨List.all_eq_true.mpr fun gx hg => ?_,
    List.all_eq_true.mpr fun gx hg => ?_⟩
  · refine (Bool.or_eq_true _ _).mpr
      (((Bool.or_eq_true _ _).mp (List.all_eq_true.mp h1 gx hg)).imp (hab.office _) fun h3 => ?_)
    have ⟨h4, h5⟩ := (Bool.and_eq_true _ _ ▸ h3 :
      Theorem.firstFor (X.list σ N gx.1) a gx.2 = true ∧
        (X.through σ gx).all (fun t => Theorem.firstFor (X.list σ N t) a .pass) = true)
    exact Bool.and_eq_true _ _ ▸ ⟨hab.firstFor _ _ h4, List.all_eq_true.mpr fun t ht =>
      hab.firstFor _ _ (List.all_eq_true.mp h5 t ht)⟩
  · exact (Bool.or_eq_true _ _).mpr
      (((Bool.or_eq_true _ _).mp (List.all_eq_true.mp h2 gx hg)).imp (hab.office _) (hN _))

/-- A request without an identity shows less than any with one. -/
theorem none_shows_less (i : Ident) : ShowsLess none (some i) where
  denied e hal _ := by
    show (decide (e.who = .anyone) || !e.allow) = true
    rw [hal]; exact Bool.or_true _
  given e hal h := by
    have h' : (decide (e.who = .anyone) || !e.allow) = true := h
    rw [hal, Bool.not_true, Bool.or_false] at h'
    unfold Entry.isFor; rw [of_decide_eq_true h']
  office _ h := nomatch h

/-- Whoever does not show their groups shows less than with them, whichever they are. -/
theorem unknown_shows_less (i : Ident) (gs : List Nat) :
    ShowsLess (some { i with groups := none }) (some { i with groups := some gs }) where
  denied e hal h := by
    unfold Entry.isFor at h ⊢
    cases hw : e.who with
    | group iss g =>
        rw [hw] at h
        have h' : iss = i.iss ∧ g ∈ gs := of_decide_eq_true h
        show (decide (iss = i.iss) && !e.allow) = true
        rw [hal, decide_eq_true h'.1]; rfl
    | ident iss sub => rw [hw] at h; exact h
    | every => rfl
    | anyone => rfl
  given e hal h := by
    unfold Entry.isFor at h ⊢
    cases hw : e.who with
    | group iss g =>
        rw [hw] at h
        have h' : (decide (iss = i.iss) && !e.allow) = true := h
        rw [hal, Bool.not_true, Bool.and_false] at h'
        exact nomatch h'
    | ident iss sub => rw [hw] at h; exact h
    | every => rfl
    | anyone => rfl
  office _ h := h

/-- Leaving the identity out gains nothing: what an unidentified request may do,
    every identity may do, if the policy keeps to that rule too. -/
theorem unidentified_least (X : AccExec) (i : Ident) (k : Key) (R : List (Target × Right))
    (σ : State) (N : NsRights)
    (hN : ∀ x, N.allows none k x = true → N.allows (some i) k x = true)
    (h : X.may none k R σ N = true) : X.may (some i) k R σ N = true :=
  (none_shows_less i).may X k R σ N hN h

/-- Coming with a credential that does not say one's groups gains nothing: what they may
    do with it, they may do with one that says them. -/
theorem unknown_groups_least (X : AccExec) (i : Ident) (gs : List Nat) (k : Key)
    (R : List (Target × Right)) (σ : State) (N : NsRights)
    (hN : ∀ x, N.allows (some { i with groups := none }) k x = true →
      N.allows (some { i with groups := some gs }) k x = true)
    (h : X.may (some { i with groups := none }) k R σ N = true) :
    X.may (some { i with groups := some gs }) k R σ N = true :=
  (unknown_shows_less i gs).may X k R σ N hN h

/-- A directory that does not let a requester pass hides all that is below it,
    whatever the lists there say. -/
theorem closed_directory (X : AccExec) (i : Option Ident) (k a : Key) (x : Right) (σ : State)
    (N : NsRights) (ha : a ∈ X.dirs σ k) (hx : byOffice i x = false)
    (hc : firstFor (X.list σ N (some a)) i .pass = false) :
    X.may i k [(some k, x)] σ N = false := by
  have h : ((X.through σ (some k, x)).all fun a => firstFor (X.list σ N a) i .pass) = false := by
    refine Bool.eq_false_iff.mpr fun hall => ?_
    have hm : some a ∈ X.over σ (some k) := List.mem_cons_of_mem _ (List.mem_map_of_mem ha)
    have ht : some a ∈ X.through σ (some k, x) := by
      unfold AccExec.through
      split
      · exact List.mem_cons_of_mem _ hm
      · exact hm
    have h1 := List.all_eq_true.mp hall _ ht
    exact Bool.false_ne_true (hc.symm.trans h1)
  show (((byOffice i x || (_ && (X.through σ (some k, x)).all _)) && true) && _) = false
  rw [hx, h, Bool.and_false]
  rfl

/-- `I-Acc10`: an admin who is in no list and in no group may change rights and
    may not read. -/
theorem admin_only_rights (X : AccExec) (k : Key) (g : Target) (σ : State) :
    let i : Ident := ⟨0, 0, some [], true⟩
    let N : NsRights := ⟨[], some fun _ _ _ => false⟩
    X.may (some i) k [(g, .rights)] σ N = true ∧ X.may (some i) k [(g, .read)] σ N = false := by
  refine ⟨rfl, ?_⟩
  show (_ && ((false || false) && true)) = false
  exact Bool.and_false _

end Kiseki.Theorem
