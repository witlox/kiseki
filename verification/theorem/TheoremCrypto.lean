/-
  Phase 23c: (N) and (A)'s `π_adm` line, symbolically.

  The abstract model's deltas carry no content, so isolation needs a layer
  on top of it.

  A `SecExec` adds four things to an `Exec`:
  - the **artifacts** each principal can observe at each time. These are
    symbolic terms over plaintext *references*, tagged with where they live
    (D11).
  - each principal's **base key material**: D10's `keys(P)` before
    unwrapping.
  - the content parameters: `len`, the global hash `H`, the per-tenant
    keyed hash `Hm`.
  - the dedup policy.
  - the **key derivations**: which keys can be computed from which others
    (ADR-003 Rev 2: a DEK from the system master key and the object's
    tenant-wrapped secret).

  A content assignment `C : PRef → Nat` instantiates the plaintexts.
  `E ≈_t E'` is one `SecExec` under two assignments related by `EquivT`
  (D12).

  The reading of `≈_c` is symbolic: equality up to renaming of keyed-MAC
  values (`SymEq`). Ax-C enters only as the hypothesis `AxCsym`, never as a
  Lean axiom. Computational soundness of this reading is an assumption,
  stated in `theorem.md` §8. So are nonce uniqueness and the absence of a
  timing model.
-/
import TheoremClauses

namespace Kiseki.Theorem

/-! ## Keys, plaintext references, terms -/

abbrev Principal := Nat

/-- Key names. `dom` is the tenant whose trust domain holds the key. -/
inductive KeyName where
  /-- `K_t`, the tenant KEK. -/
  | kek (t : TenantId)
  /-- A data key for `t`'s plaintext. Under ADR-003 Rev 2 it is never
      stored: it is derived from a system key and `osec t i`. -/
  | dek (t : TenantId) (i : Nat)
  /-- The object secret of `t`'s object `i`: the tenant-protected input to
      its DEK's derivation, stored only wrapped with `K_t` (`I-K3`). -/
  | osec (t : TenantId) (i : Nat)
  /-- A session key for a link that carries `t`'s data to principal `p`. -/
  | sess (t : TenantId) (p : Principal) (i : Nat)
  /-- A system key. -/
  | sys (i : Nat)
deriving DecidableEq

def KeyName.dom : KeyName → Option TenantId
  | .kek t => some t
  | .dek t _ => some t
  | .osec t _ => some t
  | .sess t _ _ => some t
  | .sys _ => none

inductive RefKind where
  | payload
  | chunk
  /-- An object name bound in namespace `ns` (§7 G45). It is its own kind
      because a store looks it up by a keyed token. -/
  | name (ns : Nat)
deriving DecidableEq

def RefKind.isName : RefKind → Bool
  | .name _ => true
  | _ => false

/-- A plaintext reference: a delta payload, a chunk or an object name, owned
    by a tenant. -/
structure PRef where
  owner : TenantId
  kind : RefKind
  id : Nat
deriving DecidableEq

/-- Symbolic terms: what lies on a device, crosses a link, or is returned. -/
inductive Term where
  /-- A system-visible header field. -/
  | hdr (n : Nat)
  /-- Plaintext. -/
  | pt (r : PRef)
  /-- AEAD encryption of `m` under `k` with nonce `nonce` (`I-K7`). -/
  | seal (k : KeyName) (nonce : Nat) (m : Term)
  /-- Key material. -/
  | keyMat (k : KeyName)
  /-- A global-hash chunk ID, `H(p)`. -/
  | hashId (r : PRef)
  /-- A per-tenant keyed MAC: a chunk ID, `HMAC(p, K_owner)`, or the token
      an object name is looked up by. -/
  | macId (r : PRef)
  | pair (a b : Term)
deriving DecidableEq

/-- Where an artifact lives (D11). -/
inductive Loc where
  | device
  | wire
  /-- The client protocol edge: responses to and requests from clients. -/
  | edge
  /-- Advisory, telemetry and metrics responses. -/
  | telemetry
  /-- The cluster-admin audit view, `π_adm(𝒜)`. -/
  | audit
  /-- The client library's cache on the compute nodes of `t`'s workloads. -/
  | cache (t : TenantId)
deriving DecidableEq

/-- The security layer over an execution. -/
structure SecExec where
  E : Exec
  arts : Nat → Principal → List (Loc × Term)
  base : Nat → Principal → KeyName → Bool
  len : Nat → Nat
  H : Nat → Nat
  /-- The per-tenant keyed hash, one function per domain: chunk IDs, and the
      names of each namespace, are keyed apart. -/
  Hm : TenantId → RefKind → Nat → Nat
  /-- The dedup policy: `true` for per-tenant keyed chunk IDs, the
      default; `false` for a tenant that opted in to cross-tenant dedup
      (`I-K10`, §7 G37). -/
  keyed : TenantId → Bool
  /-- The inputs from which a key can be derived; `[]` if it cannot be. -/
  derive : KeyName → List KeyName
  /-- The shred bound `β`: the larger of the `I-K15` and `I-CC12` bounds. -/
  beta : Nat
  /-- The cluster admin. -/
  admin : Principal

abbrev Content := PRef → Nat

/-! ## Knowledge: base keys closed under unwrapping what is observed -/

/-- The keys a holder of `kb` learns from `a`: key material it can reach
    by opening seals whose keys it knows. -/
def learned (kb : KeyName → Bool) : Term → List KeyName
  | .keyMat k => [k]
  | .seal k _ m => if kb k then learned kb m else []
  | .pair a b => learned kb a ++ learned kb b
  | _ => []

/-- A key is derivable from `kb` if it has a derivation and every input
    to it is known. -/
def derivable (dv : KeyName → List KeyName) (kb : KeyName → Bool) (k : KeyName) : Bool :=
  !(dv k).isEmpty && (dv k).all kb

/-- Knowledge after `n` rounds of unwrapping and deriving. -/
def knowN (A : List (Loc × Term)) (b : KeyName → Bool) (dv : KeyName → List KeyName) :
    Nat → KeyName → Bool
  | 0 => b
  | n + 1 => fun k =>
      knowN A b dv n k ||
      A.any (fun a => (learned (knowN A b dv n) a.2).any (fun k' => decide (k' = k))) ||
      derivable dv (knowN A b dv n) k

def SecExec.know (S : SecExec) (τ : Nat) (P : Principal) (n : Nat) : KeyName → Bool :=
  knowN (S.arts τ P) (S.base τ P) S.derive n

/-- D10: `K_t ∉ keys(P)` at `τ`. No depth of unwrapping yields it. -/
def SecExec.lacks (S : SecExec) (τ : Nat) (P : Principal) (t : TenantId) : Prop :=
  ∀ n, S.know τ P n (.kek t) = false

/-! ## Observation -/

inductive Obs where
  | hdr (n : Nat)
  | plain (v : Nat)
  | sealed (k : KeyName) (nonce len : Nat)
  | opened (k : KeyName) (nonce : Nat) (o : Obs)
  | key (k : KeyName)
  | hashId (v : Nat)
  /-- A MAC value of `t` in domain `d`. The domain is visible: a chunk ID and
      a name token are stored in different places. -/
  | macId (t : TenantId) (d : RefKind) (v : Nat)
  | pair (a b : Obs)
deriving DecidableEq

/-- The length of a term's encoding. -/
def size (S : SecExec) (C : Content) : Term → Nat
  | .pt r => S.len (C r)
  | .seal _ _ m => size S C m
  | .pair a b => size S C a + size S C b
  | _ => 1

/-- What a holder of `kb` sees of a term. A seal under an unknown key shows
    its key name, nonce and length; Ax-C says nothing more. -/
def view (S : SecExec) (C : Content) (kb : KeyName → Bool) : Term → Obs
  | .hdr n => .hdr n
  | .pt r => .plain (C r)
  | .seal k n m => if kb k then .opened k n (view S C kb m) else .sealed k n (size S C m)
  | .keyMat k => .key k
  | .hashId r => .hashId (S.H (C r))
  | .macId r => .macId r.owner r.kind (S.Hm r.owner r.kind (C r))
  | .pair a b => .pair (view S C kb a) (view S C kb b)

/-- `obs_P` at `τ`, over the locations `sel` admits, at unwrapping depth `n`. -/
def SecExec.obs (S : SecExec) (sel : Loc → Bool) (τ : Nat) (P : Principal) (n : Nat)
    (C : Content) : List Obs :=
  ((S.arts τ P).filter (fun a => sel a.1)).map (fun a => view S C (S.know τ P n) a.2)

/-- MAC values erased. -/
def Obs.erase : Obs → Obs
  | .opened k n o => .opened k n o.erase
  | .macId t d _ => .macId t d 0
  | .pair a b => .pair a.erase b.erase
  | o => o

def Obs.macs : Obs → List (TenantId × RefKind × Nat)
  | .opened _ _ o => o.macs
  | .macId t d v => [(t, d, v)]
  | .pair a b => a.macs ++ b.macs
  | _ => []

/-- Two lists with the same equality pattern. -/
def PatternEq {α : Type} (m m' : List α) : Prop :=
  m.length = m'.length ∧ ∀ i j : Nat, (m[i]? = m[j]? ↔ m'[i]? = m'[j]?)

/-- `≈_c`, read symbolically: equal once keyed-MAC values are erased, with
    the same MAC equality pattern. MAC outputs under an unknown key are
    names, and only their equalities are observable. -/
def SymEq (l l' : List Obs) : Prop :=
  l.map Obs.erase = l'.map Obs.erase ∧ PatternEq (l.flatMap Obs.macs) (l'.flatMap Obs.macs)

/-! ## `≈_t` (D12) and symbolic Ax-C -/

/-- A reference whose content `≈_t` lets vary: `t`'s payloads and names, and
    the chunks of `t` if `t` uses keyed chunk IDs (the default). A chunk opted in
    to cross-tenant dedup is pinned by its ID under (b) and `AxCsym`. -/
def Conf (S : SecExec) (t : TenantId) (r : PRef) : Prop :=
  r.owner = t ∧ (r.kind ≠ .chunk ∨ S.keyed t = true)

/-- D12. `E ≈_t E'`: the same execution, contents differing only in `t`'s
    plaintexts, agreeing on the declared declassification. -/
structure EquivT (S : SecExec) (t : TenantId) (C C' : Content) : Prop where
  off : ∀ r : PRef, r.owner ≠ t → C r = C' r
  /-- (a), with G36a: the length of every plaintext. -/
  len : ∀ r : PRef, r.owner = t → S.len (C r) = S.len (C' r)
  /-- (b): the chunk IDs of a tenant opted in to cross-tenant dedup. -/
  hash : ∀ r : PRef, r.owner = t → r.kind = .chunk → S.keyed t = false →
    S.H (C r) = S.H (C' r)
  /-- (c): the chunk equalities of a tenant on keyed IDs. -/
  eqp : S.keyed t = true → ∀ r₁ r₂ : PRef, r₁.owner = t → r₂.owner = t →
    r₁.kind = .chunk → r₂.kind = .chunk → (C r₁ = C r₂ ↔ C' r₁ = C' r₂)
  /-- (d): which names within one namespace are equal (§7 G45). -/
  eqn : ∀ ns, ∀ r₁ r₂ : PRef, r₁.owner = t → r₂.owner = t →
    r₁.kind = .name ns → r₂.kind = .name ns → (C r₁ = C r₂ ↔ C' r₁ = C' r₂)

/-- Ax-C, symbolically: `H` is collision-resistant and HMAC is a PRF, read
    as injectivity. A hypothesis of the clauses, never an axiom. -/
structure AxCsym (S : SecExec) : Prop where
  hInj : ∀ a b, S.H a = S.H b → a = b
  mInj : ∀ t d a b, S.Hm t d a = S.Hm t d b → a = b

/-- Line 1's locations: everything outside `t`'s client domain (G36b). -/
def outside (t : TenantId) (l : Loc) : Bool := l != .cache t

/-! ## Placement predicates the lemmas are stated with -/

/-- Every plaintext occurrence that `sel` selects lies under a seal by one
    of `t`'s keys. -/
def ConfinedP (t : TenantId) (sel : PRef → Prop) : Term → Prop
  | .pt r => ¬ sel r
  | .seal k _ m => k.dom = some t ∨ ConfinedP t sel m
  | .pair a b => ConfinedP t sel a ∧ ConfinedP t sel b
  | _ => True

/-- `t`'s key material other than `K_t` lies only under a seal by one of
    `t`'s keys. -/
def KeysWrapped (t : TenantId) : Term → Prop
  | .keyMat k => k.dom = some t → k = .kek t
  | .seal k _ m => k.dom = some t ∨ KeysWrapped t m
  | .pair a b => KeysWrapped t a ∧ KeysWrapped t b
  | _ => True

/-- Deriving a key of `t`'s domain needs a key of `t`'s domain, and
    `K_t` itself cannot be derived. Rev 1 of ADR-003 broke this: a DEK was
    derived from the system master key alone. -/
def DerivesInDomain (dv : KeyName → List KeyName) (t : TenantId) : Prop :=
  ∀ k, k.dom = some t → dv k ≠ [] → k ≠ .kek t ∧ ∃ k' ∈ dv k, k'.dom = some t

/-- `K_t`'s key material does not occur. -/
def NoKek (t : TenantId) : Term → Prop
  | .keyMat k => k ≠ .kek t
  | .seal _ _ m => NoKek t m
  | .pair a b => NoKek t a ∧ NoKek t b
  | _ => True

/-- What a keyed MAC may be of: a chunk of a tenant on keyed IDs, or an
    object name (the token it is looked up by). -/
def MacOk (S : SecExec) (r : PRef) : Prop :=
  (r.kind = .chunk ∧ S.keyed r.owner = true) ∨ r.kind.isName = true

/-- Chunk IDs follow the dedup policy: a keyed ID only for a chunk of a
    tenant on keyed IDs, a global hash only for an opted-in tenant's. A name
    is never hashed without a key. -/
def IdsOk (S : SecExec) : Term → Prop
  | .hashId r => r.kind = .chunk ∧ S.keyed r.owner = false
  | .macId r => MacOk S r
  | .seal _ _ m => IdsOk S m
  | .pair a b => IdsOk S a ∧ IdsOk S b
  | _ => True

/-! ## The clause lines -/

-- spec: ∀t. ∀P with K_t ∉ keys(P): E ≈_t E' ⇒ obs_P^{∖t}(E) ≈_c obs_P^{∖t}(E')
def N_iso (S : SecExec) : Prop :=
  ∀ t τ P, S.lacks τ P t → ∀ C C', EquivT S t C C' → ∀ n,
    SymEq (S.obs (outside t) τ P n C) (S.obs (outside t) τ P n C')

-- spec: after destroy(K_t) at τ: ∀P, Kiseki included: E ≈_t E' ⇒ obs_P^{≥τ+β}(E) ≈_c obs_P^{≥τ+β}(E') where β is the larger of the I-K15 bound and I-CC12's wipe bound
def N_shred (S : SecExec) : Prop :=
  ∀ t id τd, S.E.label τd = .destroyKey t id → ∀ τ, τd + 1 + S.beta ≤ τ → ∀ P C C',
    EquivT S t C C' → ∀ n, SymEq (S.obs (fun _ => true) τ P n C) (S.obs (fun _ => true) τ P n C')

def N (S : SecExec) : Prop := N_iso S ∧ N_shred S

-- spec: π_adm(𝒜) reveals nothing (N) forbids
def A_adm (S : SecExec) : Prop :=
  ∀ t τ, S.lacks τ S.admin t → ∀ C C', EquivT S t C C' → ∀ n,
    SymEq (S.obs (fun l => l == .audit) τ S.admin n C) (S.obs (fun l => l == .audit) τ S.admin n C')

end Kiseki.Theorem
