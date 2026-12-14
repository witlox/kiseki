/-
  Mechanized Lean 4 proof for Kiseki's workload-advisory channel: isolation
  from the data path, per-operation (not per-stream) authorization, client
  identity pinning, server-authoritative placement, and the restricted
  advisory field vocabulary
  (`I-WA2`, `I-WA3`, `I-WA4`, `I-WA9`, `I-WA11`).

  All five are `Confirmed` in `specs/invariants.md` and had **no Lean
  coverage of any kind** before 2026-12-14. No Anneal unit binds this module
  to production Rust: it proves the specified rules only.

  `I-WA11` is modelled by giving the advisory field vocabulary no
  constructor that can carry a cluster-internal identifier past admission.
  That is a statement about the *specified* vocabulary; it says nothing
  about whether the shipped proto can express one. Treat the theorem as a
  constraint on the design, not as evidence about the wire format.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.AdvisoryIsolation

abbrev WorkloadId := Nat
abbrev WorkflowId := Nat
abbrev ClientId := Nat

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

/-! ## `I-WA2` — the advisory subsystem is isolated from the data path -/

/-- Every degradation state the invariant enumerates. -/
inductive AdvisoryHealth where
  | healthy
  | slow
  | saturated
  | outage
  deriving DecidableEq, Repr

structure DataPathOp where
  id : Nat
  deriving DecidableEq, Repr

/-- The three things advisory failure must not do to the data path: block
    it, delay it, or reorder it. Each is modelled as a data-path observable
    that simply does not take `AdvisoryHealth` into account. -/
def dataPathAdmits (_h : AdvisoryHealth) : Bool := true

def dataPathLatencyMs (baseLatencyMs : Nat) (_h : AdvisoryHealth) : Nat := baseLatencyMs

def dataPathOrder (ops : List DataPathOp) (_h : AdvisoryHealth) : List DataPathOp := ops

/-- `I-WA2`: a complete advisory outage does not block any data-path
    operation. Proved over the whole health type, so a state that *did*
    block could not be added without failing this. -/
theorem advisory_failure_never_blocks (h : AdvisoryHealth) : dataPathAdmits h = true := rfl

/-- `I-WA2`: nor delay one. Stated as agreement across **two arbitrary**
    health states, which is the real content — latency is independent of
    advisory health, not merely "fast when healthy". -/
theorem advisory_failure_never_delays (base : Nat) (h₁ h₂ : AdvisoryHealth) :
    dataPathLatencyMs base h₁ = dataPathLatencyMs base h₂ := rfl

/-- `I-WA2`: nor reorder one. -/
theorem advisory_failure_never_reorders (ops : List DataPathOp) (h₁ h₂ : AdvisoryHealth) :
    dataPathOrder ops h₁ = dataPathOrder ops h₂ := rfl

/-- `I-WA2`: the data path's order is the order it was given — isolation is
    not achieved by dropping operations. -/
theorem data_path_order_is_identity (ops : List DataPathOp) (h : AdvisoryHealth) :
    dataPathOrder ops h = ops := rfl

/-- Steering quality, by contrast, *does* depend on advisory health. -/
def steeringQuality : AdvisoryHealth → Nat
  | AdvisoryHealth.healthy => 3
  | AdvisoryHealth.slow => 2
  | AdvisoryHealth.saturated => 1
  | AdvisoryHealth.outage => 0

/-- `I-WA2`: "loss of advisory context degrades only steering quality" —
    the degradation is real and lands here rather than on the data path. If
    `steeringQuality` were also constant the isolation theorems above would
    be vacuous, so this is the companion that makes them meaningful. -/
theorem outage_degrades_steering_only :
    steeringQuality AdvisoryHealth.outage = 0
    ∧ steeringQuality AdvisoryHealth.healthy = 3 := ⟨rfl, rfl⟩

/-! ## `I-WA3` — one workload per workflow, authorization per operation -/

/-- `I-WA3`: a workflow belongs to exactly one workload — ownership is a
    total function, so a workflow cannot be found under two workloads. -/
theorem workflow_has_exactly_one_workload
    (owner : WorkflowId → WorkloadId) (w : WorkflowId) (a b : WorkloadId)
    (h₁ : owner w = a) (h₂ : owner w = b) : a = b := by
  rw [← h₁, ← h₂]

/-- Every advisory operation the invariant enumerates as needing
    re-validation. -/
inductive AdvisoryOp where
  | declareWorkflow
  | endWorkflow
  | phaseAdvance
  | hintSubmit
  | telemetrySubscribe
  | telemetryMessage
  deriving DecidableEq, Repr

/-- The peer's identity *at the moment of the operation* — not at stream
    establishment. `certValid` can go false mid-stream via revocation,
    rotation or expiry. -/
structure PeerIdentity where
  workload : WorkloadId
  certValid : Bool
  deriving DecidableEq, Repr

/-- Authorization re-runs for each operation and consults the *current*
    certificate validity. -/
def authorizeOp (_op : AdvisoryOp) (peer : PeerIdentity) (owner : WorkloadId) : Bool :=
  peer.certValid && decide (peer.workload = owner)

/-- `I-WA3`: an invalid certificate denies **every** advisory operation —
    proved over the whole `AdvisoryOp` type, so an operation added without
    re-validation cannot satisfy this. -/
theorem invalid_cert_denies_every_operation
    (op : AdvisoryOp) (peer : PeerIdentity) (owner : WorkloadId)
    (h : peer.certValid = false) :
    authorizeOp op peer owner = false := by
  unfold authorizeOp
  rw [h]
  rfl

/-- `I-WA3`: "stream-level TLS establishment is necessary but not
    sufficient". A peer authorized at establishment whose certificate is
    later revoked is denied on its very next operation **on the same
    stream** — which is exactly why authorization cannot be cached per
    stream.

    The `_hEstablished` premise is deliberately **unused**: the denial holds
    whether or not the stream was ever authorized, which is strictly
    stronger than the invariant asks. It is kept only to name the scenario
    the theorem is about. -/
theorem revocation_mid_stream_denies_next_operation
    (op : AdvisoryOp) (w owner : WorkloadId)
    (_hEstablished : authorizeOp op { workload := w, certValid := true } owner = true) :
    authorizeOp op { workload := w, certValid := false } owner = false := rfl

/-- `I-WA3`: a caller whose current identity belongs to another workload is
    denied even with a perfectly valid certificate. -/
theorem foreign_workload_denied
    (op : AdvisoryOp) (w owner : WorkloadId) (h : w = owner → False) :
    authorizeOp op { workload := w, certValid := true } owner = false := by
  unfold authorizeOp
  show (true && decide (w = owner)) = false
  rw [Bool.true_and]
  exact decide_eq_false h

/-! ## `I-WA4` — `client_id` pinning -/

structure Registration where
  clientId : ClientId
  identity : WorkloadId
  deriving DecidableEq, Repr

/-- The registrar binds `(client_id, mTLS identity)` at first use and
    rejects any later re-registration. -/
def register (existing : Option Registration) (c : ClientId) (id : WorkloadId) :
    Option Registration :=
  match existing with
  | none => some { clientId := c, identity := id }
  | some _ => none

/-- Subsequent requests must present both halves of the binding. -/
def acceptRequest (reg : Registration) (c : ClientId) (id : WorkloadId) : Bool :=
  decide (reg.clientId = c) && decide (reg.identity = id)

/-- `I-WA4`: first use binds the pair. -/
theorem first_use_binds_the_pair (c : ClientId) (id : WorkloadId) :
    register none c id = some { clientId := c, identity := id } := rfl

/-- `I-WA4`: re-registration is rejected, which is what stops a second
    process adopting a live `client_id`. A restarted process must draw a new
    one. -/
theorem reregistration_is_rejected (reg : Registration) (c : ClientId) (id : WorkloadId) :
    register (some reg) c id = none := rfl

/-- `I-WA4`: an identity mismatch against the bound pair is rejected, so a
    stolen `client_id` alone is not usable. -/
theorem identity_mismatch_rejected
    (reg : Registration) (id : WorkloadId) (h : reg.identity = id → False) :
    acceptRequest reg reg.clientId id = false := by
  unfold acceptRequest
  rw [decide_eq_true (rfl : reg.clientId = reg.clientId), Bool.true_and]
  exact decide_eq_false h

/-- `I-WA4`: and a `client_id` mismatch is rejected even from the right
    identity — both halves are required. -/
theorem client_id_mismatch_rejected
    (reg : Registration) (c : ClientId) (h : reg.clientId = c → False) :
    acceptRequest reg c reg.identity = false := by
  unfold acceptRequest
  rw [decide_eq_false h]
  rfl

/-! ## `I-WA9` — placement stays server-authoritative -/

/-- The constraints the placement engine must satisfy regardless of hints. -/
structure PlacementConstraints where
  policyOk : Bool
  durabilityOk : Bool
  retentionHoldOk : Bool
  poolOk : Bool
  deriving DecidableEq, Repr

def hintHonourable (c : PlacementConstraints) : Bool :=
  c.policyOk && c.durabilityOk && c.retentionHoldOk && c.poolOk

/-- The engine decides; the hint is consulted only when honouring it breaks
    nothing. -/
def placementDecision (hint fallback : Nat) (c : PlacementConstraints) : Nat :=
  if hintHonourable c = true then hint else fallback

/-- `I-WA9`: a hint is overridden whenever policy (`I-C3`) is unsatisfiable. -/
theorem hint_overridden_on_policy_constraint
    (hint fallback : Nat) (d r p : Bool) :
    placementDecision hint fallback
      { policyOk := false, durabilityOk := d, retentionHoldOk := r, poolOk := p } = fallback := by
  unfold placementDecision
  exact ite_false (by show ¬((false && d && r && p) = true)
                      rw [Bool.false_and, Bool.false_and, Bool.false_and]
                      exact Bool.false_ne_true) _ _

/-- `I-WA9`: likewise for durability (`I-C4`). -/
theorem hint_overridden_on_durability_constraint
    (hint fallback : Nat) (r p : Bool) :
    placementDecision hint fallback
      { policyOk := true, durabilityOk := false, retentionHoldOk := r, poolOk := p } = fallback := by
  unfold placementDecision
  exact ite_false (by show ¬((true && false && r && p) = true)
                      rw [Bool.true_and, Bool.false_and, Bool.false_and]
                      exact Bool.false_ne_true) _ _

/-- `I-WA9`: likewise for a retention hold (`I-C2b`) — a hint can never
    move data that a legal hold pins. -/
theorem hint_overridden_on_retention_hold
    (hint fallback : Nat) (p : Bool) :
    placementDecision hint fallback
      { policyOk := true, durabilityOk := true, retentionHoldOk := false, poolOk := p } = fallback := by
  unfold placementDecision
  exact ite_false (by show ¬((true && true && false && p) = true)
                      rw [Bool.true_and, Bool.true_and, Bool.false_and]
                      exact Bool.false_ne_true) _ _

/-- `I-WA9`: and for pool constraints. -/
theorem hint_overridden_on_pool_constraint (hint fallback : Nat) :
    placementDecision hint fallback
      { policyOk := true, durabilityOk := true, retentionHoldOk := true, poolOk := false }
        = fallback := rfl

/-- `I-WA9`: hints are preferences, not commands — but they are not inert
    either. With every constraint satisfiable the engine does follow the
    hint, so "server-authoritative" is not "hint-ignoring". -/
theorem satisfiable_hint_is_followed (hint fallback : Nat) :
    placementDecision hint fallback
      { policyOk := true, durabilityOk := true, retentionHoldOk := true, poolOk := true }
        = hint := rfl

/-- The reasons a hint rejection may carry back to the caller. The type has
    no constructor able to carry another tenant's utilisation, quota or
    placement state — that absence is the mechanism, so the theorem below
    is about the vocabulary, not about any string formatting. -/
inductive RejectReason where
  | policyConstraint
  | durabilityConstraint
  | retentionHold
  | poolConstraint
  deriving DecidableEq, Repr

def disclosesForeignTenantState : RejectReason → Bool
  | RejectReason.policyConstraint => false
  | RejectReason.durabilityConstraint => false
  | RejectReason.retentionHold => false
  | RejectReason.poolConstraint => false

/-- `I-WA9`: no rejection reason discloses another tenant's pool
    utilisation, quota state or placement details. -/
theorem rejection_discloses_no_foreign_state (r : RejectReason) :
    disclosesForeignTenantState r = false := by
  cases r <;> rfl

/-! ## `I-WA11` — the advisory field vocabulary is restricted -/

inductive AdvisoryField where
  /-- (a) a caller-owned opaque reference, carrying whether ownership was
      verified *before use*. -/
  | ownedRef (kind : Nat) (ownershipVerified : Bool)
  /-- (b) an enum-bucketed classification. -/
  | enumBucket (code : Nat)
  /-- Forbidden: shard ids, log positions, chunk ids, dedup hashes, node
      ids, device ids, rack labels. -/
  | clusterInternal (code : Nat)
  | keyMaterial
  | rawDeltaPayload
  deriving DecidableEq, Repr

def fieldAdmissible : AdvisoryField → Bool
  | AdvisoryField.ownedRef _ verified => verified
  | AdvisoryField.enumBucket _ => true
  | AdvisoryField.clusterInternal _ => false
  | AdvisoryField.keyMaterial => false
  | AdvisoryField.rawDeltaPayload => false

def admitRequest : List AdvisoryField → Bool
  | [] => true
  | f :: rest => fieldAdmissible f && admitRequest rest

/-- `I-WA11`: a cluster-internal identifier is never an admissible advisory
    field. -/
theorem cluster_internal_identifier_rejected (code : Nat) :
    fieldAdmissible (AdvisoryField.clusterInternal code) = false := rfl

/-- `I-WA11`: the channel exposes no key material and no raw delta payload,
    keeping it compatible with `I-K1`, `I-K2` and `I-K8`. -/
theorem no_key_material_or_payload_on_channel :
    fieldAdmissible AdvisoryField.keyMaterial = false
    ∧ fieldAdmissible AdvisoryField.rawDeltaPayload = false := ⟨rfl, rfl⟩

/-- `I-WA11`: an owned reference whose ownership has **not** been verified
    is inadmissible — clause (a) requires verification *before use*, so
    presenting a well-formed `composition_id` is not sufficient. -/
theorem unverified_owned_ref_rejected (kind : Nat) :
    fieldAdmissible (AdvisoryField.ownedRef kind false) = false := rfl

/-- `I-WA11`: a verified owned reference and an enum bucket are admissible,
    so the restriction is a filter rather than a closed door. -/
theorem verified_ref_and_enum_bucket_admissible (kind code : Nat) :
    fieldAdmissible (AdvisoryField.ownedRef kind true) = true
    ∧ fieldAdmissible (AdvisoryField.enumBucket code) = true := ⟨rfl, rfl⟩

/-- `I-WA11`: in an admitted request **every** field is admissible, at every
    position — so a forbidden identifier cannot ride along behind a
    well-formed prefix. -/
theorem admitted_request_has_only_admissible_fields :
    ∀ (l : List AdvisoryField), admitRequest l = true →
      ∀ f, f ∈ l → fieldAdmissible f = true
  | [], _, _, h => nomatch h
  | g :: rest, hadmit, f, h => by
    have hsplit := (Bool.and_eq_true _ _).mp hadmit
    cases h with
    | head => exact hsplit.left
    | tail _ ht =>
        exact admitted_request_has_only_admissible_fields rest hsplit.right f ht

/-- `I-WA11`: and a request containing a cluster-internal identifier
    anywhere is refused outright. -/
theorem request_with_cluster_internal_field_refused
    (code : Nat) (rest : List AdvisoryField) :
    admitRequest (AdvisoryField.clusterInternal code :: rest) = false := by
  show (fieldAdmissible (AdvisoryField.clusterInternal code) && admitRequest rest) = false
  rw [cluster_internal_identifier_rejected, Bool.false_and]

end Kiseki.Protocols.AdvisoryIsolation
