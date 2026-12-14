/-
  Mechanized Lean 4 proof for Kiseki's crypto envelope and key-separation
  rules: no plaintext at rest, no plaintext on an internal wire, AEAD-only,
  AAD/chunk-id splice resistance, header/payload structural separation,
  ciphertext-only enforcement, key-group isolation, log redaction, cache
  zeroization and single-tenant composition ownership
  (`I-K1`, `I-K2`, `I-K3`, `I-K4`, `I-K7`, `I-K8`, `I-K17`, `I-K19`,
   `I-L7`, `I-T3`, `I-CC2`, `I-X1`, `ADR-002`).

  These twelve invariants are all `Confirmed` in `specs/invariants.md` but
  had **no Lean coverage of any kind** before 2026-12-14. Like every module
  in `protocols/`, this one is not bound to production Rust by an Anneal
  unit: it proves the specified rules, which is strictly weaker than proving
  shipped behaviour. Specified-and-Proven, not Enforced.

  Scope note on `I-K2`. The invariant was narrowed on 2026-12-14 to
  "between **Kiseki components**" precisely because, read as an absolute, it
  contradicted `I-PN3` and every shipped read path: an authorized client
  receives plaintext by design. `Edge.clientProtocol` below models that
  exemption explicitly, and `client_edge_carries_plaintext_by_design`
  records it as a theorem rather than leaving it as an unstated hole.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.KeyEnvelopeSeparation

abbrev TenantId := Nat
abbrev ChunkId := Nat
abbrev Bytes := Nat

private theorem ite_true {α : Sort _} {c : Prop} [hDec : Decidable c] (h : c) (a b : α) :
    (if c then a else b) = a := by
  cases hDec with
  | isTrue _ => rfl
  | isFalse hn => exact False.elim (hn h)

private theorem ite_false {α : Sort _} {c : Prop} [hDec : Decidable c] (h : ¬ c) (a b : α) :
    (if c then a else b) = b := by
  cases hDec with
  | isTrue hp => exact False.elim (h hp)
  | isFalse _ => rfl

/-- `Option.noConfusion` applied bare under `exact` leaves an unsolved
    universe metavariable here; pinning the result type to `False` and
    discharging by `cases` avoids it. -/
private theorem none_ne_some {α : Type _} {x : α} (h : (none : Option α) = some x) : False := by
  cases h

/-! ## Cipher suites (`I-K7`) -/

/-- The suites the system can name. `aes256Ctr` is present only so that
    "unauthenticated encryption is never acceptable" is a theorem about a
    reachable alternative rather than a vacuous claim about an empty set. -/
inductive Cipher where
  | aes256Gcm
  | chaCha20Poly1305
  | aes256Ctr
  deriving DecidableEq, Repr

def Cipher.isAead : Cipher → Bool
  | Cipher.aes256Gcm => true
  | Cipher.chaCha20Poly1305 => true
  | Cipher.aes256Ctr => false

/-! ## Payloads -/

inductive Payload where
  | plaintext (bytes : Bytes)
  | sealed (bytes : Bytes) (cipher : Cipher) (aad : ChunkId)
  deriving DecidableEq, Repr

def Payload.isSealed : Payload → Bool
  | Payload.plaintext _ => false
  | Payload.sealed _ _ _ => true

/-- Sealed *and* under an AEAD suite. `I-K7` makes the second conjunct
    load-bearing: a ciphertext under `aes256Ctr` is not acceptable. -/
def Payload.isAuthenticated : Payload → Bool
  | Payload.plaintext _ => false
  | Payload.sealed _ c _ => c.isAead

/-! ## `I-K1` — no plaintext chunk is ever persisted -/

/-- The only admission path to stable storage. -/
def persist : Payload → Option Payload
  | Payload.plaintext _ => none
  | Payload.sealed b c a =>
      if c.isAead = true then some (Payload.sealed b c a) else none

/-- `I-K1`: a plaintext chunk has no admission path to storage at all. -/
theorem plaintext_never_persists (n : Bytes) : persist (Payload.plaintext n) = none := rfl

/-- `I-K1` + `I-K7`: anything that does reach storage is sealed under an
    authenticated suite. Both conjuncts, from one admission check. -/
theorem persisted_is_sealed_and_authenticated
    (p q : Payload) (h : persist p = some q) :
    q.isSealed = true ∧ q.isAuthenticated = true := by
  cases p with
  | plaintext n =>
    rw [plaintext_never_persists] at h
    exact (none_ne_some h).elim
  | sealed b c a =>
    cases hc : c.isAead with
    | false =>
      have hnone : persist (Payload.sealed b c a) = none := by
        unfold persist
        exact ite_false (by rw [hc]; exact Bool.false_ne_true) _ _
      rw [hnone] at h
      exact (none_ne_some h).elim
    | true =>
      have hsome : persist (Payload.sealed b c a) = some (Payload.sealed b c a) := by
        unfold persist
        exact ite_true (by rw [hc]) _ _
      rw [hsome] at h
      have hq : Payload.sealed b c a = q := Option.some.inj h
      rw [← hq]
      exact ⟨rfl, hc⟩

/-- `I-K7`: an unauthenticated ciphertext is refused at the storage boundary,
    so "authenticated encryption everywhere" is not satisfied merely by
    "encryption everywhere". -/
theorem unauthenticated_ciphertext_refused
    (b : Bytes) (a : ChunkId) : persist (Payload.sealed b Cipher.aes256Ctr a) = none := rfl

/-! ## `I-K2` — no plaintext on an internal wire -/

/-- The wire edges the invariant enumerates, plus the client edge it
    explicitly excludes. -/
inductive Edge where
  | gatewayLog
  | gatewayChunk
  | interNodeFabric
  | interNodeReplication
  | clientProtocol
  deriving DecidableEq, Repr

def Edge.isInternal : Edge → Bool
  | Edge.clientProtocol => false
  | Edge.gatewayLog => true
  | Edge.gatewayChunk => true
  | Edge.interNodeFabric => true
  | Edge.interNodeReplication => true

/-- Admission control for a frame about to go on the wire. -/
def admitOnWire (e : Edge) (p : Payload) : Bool :=
  match e with
  | Edge.clientProtocol => true
  | Edge.gatewayLog => p.isAuthenticated
  | Edge.gatewayChunk => p.isAuthenticated
  | Edge.interNodeFabric => p.isAuthenticated
  | Edge.interNodeReplication => p.isAuthenticated

/-- `I-K2`: every internal edge refuses plaintext. Stated over the whole
    `Edge.isInternal` predicate rather than edge-by-edge, so adding an
    internal edge without an admission check cannot satisfy it silently. -/
theorem internal_wire_never_carries_plaintext
    (e : Edge) (n : Bytes) (h : e.isInternal = true) :
    admitOnWire e (Payload.plaintext n) = false := by
  cases e with
  | clientProtocol => exact absurd h (by exact Bool.false_ne_true)
  | gatewayLog => rfl
  | gatewayChunk => rfl
  | interNodeFabric => rfl
  | interNodeReplication => rfl

/-- `I-K2` + `I-K7`: an internal edge also refuses unauthenticated
    ciphertext, not just plaintext. -/
theorem internal_wire_refuses_unauthenticated
    (e : Edge) (b : Bytes) (a : ChunkId) (h : e.isInternal = true) :
    admitOnWire e (Payload.sealed b Cipher.aes256Ctr a) = false := by
  cases e with
  | clientProtocol => exact absurd h (by exact Bool.false_ne_true)
  | gatewayLog => rfl
  | gatewayChunk => rfl
  | interNodeFabric => rfl
  | interNodeReplication => rfl

/-- `I-K2` scope boundary, made explicit (`I-PN3`): the authorized-client
    edge carries plaintext **by design**. Read as an absolute, `I-K2` would
    contradict every shipped read path; this theorem is why the invariant
    says "between Kiseki components". -/
theorem client_edge_carries_plaintext_by_design (n : Bytes) :
    admitOnWire Edge.clientProtocol (Payload.plaintext n) = true := rfl

/-! ## `I-K17` — AAD binding and splice resistance -/

/-- Unwrap succeeds only under an AEAD suite AND a matching chunk-id AAD. -/
def unwrap (blob : Payload) (expectedAad : ChunkId) : Option Bytes :=
  match blob with
  | Payload.plaintext _ => none
  | Payload.sealed b c a =>
      if c.isAead = true ∧ a = expectedAad then some b else none

/-- `I-K17`: a wrapped blob cannot be spliced from one envelope into
    another. Lifting a blob sealed under chunk `a` into a slot that expects
    chunk `a'` fails authentication for every `a' ≠ a`. -/
theorem splice_into_other_envelope_fails
    (b : Bytes) (c : Cipher) (a a' : ChunkId) (h : a = a' → False) :
    unwrap (Payload.sealed b c a) a' = none := by
  unfold unwrap
  exact ite_false (fun hc => h hc.right) _ _

/-- `I-K17`: the binding is not vacuous — the matching AAD does unwrap. -/
theorem matching_aad_unwraps
    (b : Bytes) (c : Cipher) (a : ChunkId) (hc : c.isAead = true) :
    unwrap (Payload.sealed b c a) a = some b := by
  unfold unwrap
  exact ite_true ⟨hc, rfl⟩ _ _

/-! ## `I-L7` / `I-K3` — structural header/payload separation -/

/-- The system-visible header. Every field here is cleartext or
    system-encrypted per `I-K3`; none of it is tenant plaintext. -/
structure Header where
  sequence : Nat
  shard : Nat
  hashedKey : Nat
  opType : Nat
  timestampMs : Nat
  deriving DecidableEq, Repr

structure Envelope where
  header : Header
  payload : Payload
  deriving DecidableEq, Repr

/-- Compaction rewrites header fields only. -/
def compact (e : Envelope) (newSeq : Nat) : Envelope :=
  { e with header := { e.header with sequence := newSeq } }

/-- `I-L7`: compaction carries the payload opaquely — it is byte-identical
    across a compaction, so compaction needs no tenant key material. -/
theorem compaction_carries_payload_opaquely (e : Envelope) (s : Nat) :
    (compact e s).payload = e.payload := rfl

/-- `I-L7`: and compaction really does rewrite the header it claims to. -/
theorem compaction_rewrites_sequence (e : Envelope) (s : Nat) :
    (compact e s).header.sequence = s := rfl

/-- `I-K3`: the header fields other than the sequence are untouched, so
    compaction cannot silently relabel a delta's shard or operation type. -/
theorem compaction_preserves_other_header_fields (e : Envelope) (s : Nat) :
    (compact e s).header.shard = e.header.shard
    ∧ (compact e s).header.hashedKey = e.header.hashedKey
    ∧ (compact e s).header.opType = e.header.opType :=
  ⟨rfl, rfl, rfl⟩

/-! ## `I-K4` — enforcement over ciphertext, without plaintext -/

/-- The access decision reads the header only. -/
def authorize (hdr : Header) (allowed : Nat → Bool) : Bool := allowed hdr.hashedKey

/-- `I-K4`: two envelopes that differ **only** in payload receive the same
    authorization decision. So the system enforces access to ciphertext
    without needing to read — or being able to read — the plaintext. This is
    the invariant's actual content: enforcement is payload-independent. -/
theorem enforcement_is_payload_independent
    (hdr : Header) (p q : Payload) (allowed : Nat → Bool) :
    authorize ({ header := hdr, payload := p } : Envelope).header allowed
      = authorize ({ header := hdr, payload := q } : Envelope).header allowed := rfl

/-! ## `I-K19` / `I-T3` — key-group isolation -/

inductive KeyGroup where
  | tenantKek (t : TenantId)
  | systemMaster
  deriving DecidableEq, Repr

/-- A holder of one group's material can read that group and no other. -/
def mayRead (caller : KeyGroup) (held : KeyGroup) : Bool := caller = held

/-- `I-T3`: one tenant's key material is unreachable from another tenant. -/
theorem tenant_cannot_read_other_tenant_keys
    (t₁ t₂ : TenantId) (h : t₁ = t₂ → False) :
    mayRead (KeyGroup.tenantKek t₁) (KeyGroup.tenantKek t₂) = false := by
  unfold mayRead
  exact decide_eq_false (fun hk => h (KeyGroup.tenantKek.inj hk))

/-- `I-K19`: compromise of the tenant-KEK Raft group does not expose the
    system master group. -/
theorem tenant_group_cannot_read_system_master (t : TenantId) :
    mayRead (KeyGroup.tenantKek t) KeyGroup.systemMaster = false := rfl

/-- `I-K19`, the other direction: compromise of the system master group does
    not by itself expose tenant KEKs. ADR-002's documented caveat — an
    operator with access to **both** groups has full access — is outside
    this model, and `specs/invariants.md` says so in the `I-K19` row. -/
theorem system_master_cannot_read_tenant_keys (t : TenantId) :
    mayRead KeyGroup.systemMaster (KeyGroup.tenantKek t) = false := rfl

/-! ## `I-K8` — keys are never logged -/

inductive LogField where
  | keyMaterial (bytes : Bytes)
  | opaqueId (n : Nat)
  | text (n : Nat)
  deriving DecidableEq, Repr

def LogField.isKeyMaterial : LogField → Bool
  | LogField.keyMaterial _ => true
  | LogField.opaqueId _ => false
  | LogField.text _ => false

/-- The redacting emitter: key material is dropped, never rendered. -/
def emit : List LogField → List LogField
  | [] => []
  | LogField.keyMaterial _ :: rest => emit rest
  | LogField.opaqueId n :: rest => LogField.opaqueId n :: emit rest
  | LogField.text n :: rest => LogField.text n :: emit rest

/-- `I-K8`: no field of an emitted log record is key material, for any input
    record whatsoever — including one a caller deliberately stuffed with
    keys. Proved over membership, so it holds at every position, not just
    the head. -/
theorem emitted_log_has_no_key_material :
    ∀ (l : List LogField) (f : LogField), f ∈ emit l → f.isKeyMaterial = false
  | [], _, h => nomatch h
  | LogField.keyMaterial _ :: rest, f, h =>
      emitted_log_has_no_key_material rest f h
  | LogField.opaqueId _ :: rest, f, h => by
      cases h with
      | head => rfl
      | tail _ ht => exact emitted_log_has_no_key_material rest f ht
  | LogField.text _ :: rest, f, h => by
      cases h with
      | head => rfl
      | tail _ ht => exact emitted_log_has_no_key_material rest f ht

/-- `I-K8`: redaction is not achieved by emitting nothing — non-key fields
    survive. -/
theorem emit_preserves_non_key_fields (n : Nat) (rest : List LogField) :
    emit (LogField.opaqueId n :: rest) = LogField.opaqueId n :: emit rest := rfl

/-! ## `I-CC2` — cached plaintext is zeroized before release -/

structure CacheEntry where
  bytes : Bytes
  zeroized : Bool
  deriving DecidableEq, Repr

/-- The only release path for a cache entry: deallocation, eviction and
    wipe all go through it. -/
def release (c : CacheEntry) : CacheEntry := { c with bytes := 0, zeroized := true }

/-- `I-CC2`: a released entry carries no bytes and is marked zeroized,
    whatever it held before. Logical-level erasure only — the `I-CC2` row
    records that physical erasure on flash needs OPAL/SED. -/
theorem release_zeroizes (c : CacheEntry) :
    (release c).bytes = 0 ∧ (release c).zeroized = true := ⟨rfl, rfl⟩

/-- `I-CC2`: releasing is idempotent, so a double eviction cannot resurrect
    plaintext. -/
theorem release_idempotent (c : CacheEntry) : release (release c) = release c := rfl

/-! ## `I-X1` — a composition belongs to exactly one tenant -/

/-- `I-X1`: ownership is a total function from composition to tenant, so a
    composition cannot be found to name two different tenants. "Exactly one"
    is the functionality of `owner`, and this is what makes every
    tenant-scoped filter elsewhere well defined. -/
theorem composition_has_exactly_one_tenant
    (owner : Nat → TenantId) (c : Nat) (t₁ t₂ : TenantId)
    (h₁ : owner c = t₁) (h₂ : owner c = t₂) : t₁ = t₂ := by
  rw [← h₁, ← h₂]

end Kiseki.Protocols.KeyEnvelopeSeparation
