/-
  Phase 23c, rule 6: bridge for `AdvisoryIsolation` (`I-WA2`, `I-WA11`).

  The module proves five invariants. Two of them have a target in the
  theorem; three do not.
  - `I-WA11 → I-WA5` is a ρ edge of the lemma index (`theorem.md`). Its
    target is `I_WA5` of `TheoremNLemmas.lean`.
  - `I-WA2` is a (P) lemma. Its target is the last sentence of (P) in
    `TheoremProgress.lean`.
  - `I-WA3`, `I-WA4` and `I-WA9` are not bridged. The security layer has no
    notion of authorization, registration or placement hints, so there is
    nothing in `SecExec` for them to map onto.

  ## Part 1: `I-WA11 → I_WA5`

  **The map** is the relation `Enc` from the module's `AdvisoryField` to the
  security layer's `Term`. It is a relation, not a function, because the
  module's constructors carry fewer parameters than the terms. For example,
  `keyMaterial` names no key, so it is mapped to the material of *every*
  key.
  - An owned reference or an enum bucket is a header value.
  - A cluster-internal identifier is a header value (shard id, log position,
    node id, …), a global chunk ID or a keyed chunk ID.
  - Key material is `keyMat k`.
  - A raw delta payload is `t`'s payload plaintext, bare or sealed under any
    key.

  `EncReq req` closes `Enc` under `pair`: a term built from fields of the
  request `req`.

  **The hypothesis** is `TelemetryFromAdmitted`: every telemetry artifact is
  built from the fields of some request that the module's `admitRequest`
  accepts. It is an assumption about the *response* path. The module, and
  `I-WA11`'s first two sentences, restrict *request* fields. Only the row's
  last sentence ("the channel exposes no key material, no plaintext, and no
  raw delta payload") speaks of the channel as a whole, and the module states
  that sentence as field admissibility, which again is request-side.

  **What this proves.**
  - `bridge_WA5`: the hypothesis gives `I_WA5` whole. It uses
    `admitted_request_has_only_admissible_fields` and
    `no_key_material_or_payload_on_channel` (payload half).
  - `telemetry_keys` and `bridge_K4`: the telemetry part of `I_K4`, plus
    `NoKek` on telemetry. They use the key half of the same theorem.
  - `telemetry_ids` and `bridge_K10`: the telemetry part of `I_K10`. They use
    `cluster_internal_identifier_rejected`.

  **What it does not prove.**
  - The hypothesis is not derived from anything. Whether the shipped
    telemetry responses are built only from admissible fields is outside
    the module and outside this file.
  - Terms that `Enc` gives no preimage are excluded *by the map*, not by a
    module theorem: a plaintext *chunk*, sealed key material, and any term
    nested in a seal other than a payload. In particular, the spec row's
    "no plaintext" for chunks has no module theorem behind it. The module's
    vocabulary has no constructor for a plaintext chunk.
  - `I_WA5`'s symbolic reading is plaintext confinement only. The rest of the
    `I-WA5` row is not in the lemma, so this file does not touch it:
    authorization scoping, k-anonymous bucketing, and the fixed response
    shape under low k.
  - `unverified_owned_ref_rejected` is not used. Ownership verification has
    no counterpart in `SecExec`, and an owned reference maps to a header
    either way.

  ## Part 2: `I-WA2 →` the last sentence of (P)

  (P) is stated and not proved (`TheoremProgress.lean`). Its last sentence,
  "no advisory, telemetry or cache component can delay the data path", is the
  quantifier order `∃ bound, ∀ aux`.

  **The map.** `sysOf admit lat dec D` builds a system `AuxTrace → ProgExec`
  from three things:
  - a data path `D`;
  - a decoding `dec` of the auxiliary trace into the module's
    `AdvisoryHealth`;
  - the data path's admission and latency functions.
  The trace reaches the data path only through `admit` and `lat`, applied to
  the advisory health at the moment a request is issued.

  **What this proves.**
  - `sysOf_aux_independent`: if `admit` never blocks and `lat` never depends
    on health (the *statements* of the module's I-WA2 theorems), the system
    is the same execution under every auxiliary trace.
  - `P_iff_one_aux`: so `P` for it reduces to a bound for one fixed trace.
  - `module_P_iff_one_aux` instantiates this with the module's
    `dataPathAdmits` and `dataPathLatencyMs`, discharging both hypotheses
    with `advisory_failure_never_blocks` and
    `advisory_failure_never_delays`.

  **What it does not prove.**
  - It does not prove `P_exec` for any bound. (P) stays unproved.
  - The module's data-path functions ignore their health argument *by
    definition*, and its I-WA2 theorems are `rfl`. Part 2 shows that the
    module's model meets (P)'s last sentence. It does not show that the
    shipped data path consults no advisory state.
  - That the trace has no route into the data path except `admit` and `lat`
    is a property of `sysOf`, that is, of the map. The cache and telemetry
    components of `AuxTrace` are covered only in that sense.
  - `advisory_failure_never_reorders` is not used. (P) observes requests
    only by membership in `reqs`, so it has no order for I-WA2's "reorder"
    to act on. Order belongs to (O).
  - I-WA2's "fail" is not modelled separately from "block".

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremNReference
import TheoremProgress
import AdvisoryIsolation

namespace Kiseki.Theorem.BridgeAdvisoryIsolation

open Kiseki.Theorem
open Kiseki.Protocols.AdvisoryIsolation (AdvisoryField AdvisoryHealth fieldAdmissible
  admitRequest dataPathAdmits dataPathLatencyMs admitted_request_has_only_admissible_fields
  no_key_material_or_payload_on_channel cluster_internal_identifier_rejected
  advisory_failure_never_blocks advisory_failure_never_delays)

/-! ## Part 1: the map from the advisory field vocabulary to terms -/

/-- How one advisory field may appear as a symbolic term. -/
inductive Enc : AdvisoryField → Term → Prop where
  | ownedRef (kind : Nat) (v : Bool) : Enc (.ownedRef kind v) (.hdr kind)
  | enumBucket (code : Nat) : Enc (.enumBucket code) (.hdr code)
  /-- Shard ids, log positions, node ids, device ids, rack labels. -/
  | internalHdr (code : Nat) : Enc (.clusterInternal code) (.hdr code)
  /-- Chunk IDs and dedup hashes, global. -/
  | internalHash (code : Nat) (r : PRef) : Enc (.clusterInternal code) (.hashId r)
  /-- Chunk IDs, keyed. -/
  | internalMac (code : Nat) (r : PRef) : Enc (.clusterInternal code) (.macId r)
  | key (k : KeyName) : Enc .keyMaterial (.keyMat k)
  | payload (r : PRef) : r.kind = .payload → Enc .rawDeltaPayload (.pt r)
  | payloadSealed (k : KeyName) (n : Nat) (r : PRef) : r.kind = .payload →
      Enc .rawDeltaPayload (.seal k n (.pt r))

/-- A term built from the fields of request `req`. -/
inductive EncReq (req : List AdvisoryField) : Term → Prop where
  | one {f : AdvisoryField} {m : Term} : f ∈ req → Enc f m → EncReq req m
  | pair {a b : Term} : EncReq req a → EncReq req b → EncReq req (.pair a b)

/-- **The hypothesis.** Every telemetry artifact is built from the fields of
    a request the module's admission filter accepts. An assumption about
    the response path; nothing here derives it. -/
def TelemetryFromAdmitted (S : SecExec) : Prop :=
  ∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .telemetry →
    ∃ req, admitRequest req = true ∧ EncReq req a.2

/-! ## Part 1: the module's exclusions, read through the map -/

theorem payload_inadmissible : fieldAdmissible .rawDeltaPayload = true → False :=
  fun h => nomatch h.symm.trans no_key_material_or_payload_on_channel.2

theorem key_inadmissible : fieldAdmissible .keyMaterial = true → False :=
  fun h => nomatch h.symm.trans no_key_material_or_payload_on_channel.1

theorem internal_inadmissible (code : Nat) :
    fieldAdmissible (.clusterInternal code) = true → False :=
  fun h => nomatch h.symm.trans (cluster_internal_identifier_rejected code)

/-- A property of every leaf of an admitted request holds of the whole
    term. The leaf is admissible by `admitted_request_has_only_admissible_fields`. -/
theorem encReq_lift {req : List AdvisoryField} (hreq : admitRequest req = true)
    {Q : Term → Prop}
    (hleaf : ∀ f m, fieldAdmissible f = true → Enc f m → Q m)
    (hpair : ∀ a b, Q a → Q b → Q (.pair a b)) {m : Term} (h : EncReq req m) : Q m := by
  induction h with
  | one hf he => exact hleaf _ _ (admitted_request_has_only_admissible_fields req hreq _ hf) he
  | pair _ _ iha ihb => exact hpair _ _ iha ihb

/-- An admissible field confines every plaintext: the only field that maps
    to plaintext is a raw delta payload, which the module rejects. -/
theorem leaf_confined (t : TenantId) (A : PRef → Prop) :
    ∀ f m, fieldAdmissible f = true → Enc f m → ConfinedP t A m := by
  intro f m hf he
  cases he with
  | ownedRef => trivial
  | enumBucket => trivial
  | internalHdr => trivial
  | internalHash => trivial
  | internalMac => trivial
  | key => trivial
  | payload => exact (payload_inadmissible hf).elim
  | payloadSealed => exact (payload_inadmissible hf).elim

/-- An admissible field carries no key material of `t`: the only field that
    maps to key material is `keyMaterial`, which the module rejects. -/
theorem leaf_keys (t : TenantId) :
    ∀ f m, fieldAdmissible f = true → Enc f m → KeysWrapped t m ∧ NoKek t m := by
  intro f m hf he
  cases he with
  | ownedRef => exact ⟨trivial, trivial⟩
  | enumBucket => exact ⟨trivial, trivial⟩
  | internalHdr => exact ⟨trivial, trivial⟩
  | internalHash => exact ⟨trivial, trivial⟩
  | internalMac => exact ⟨trivial, trivial⟩
  | key => exact (key_inadmissible hf).elim
  | payload => exact ⟨trivial, trivial⟩
  | payloadSealed => exact ⟨Or.inr trivial, trivial⟩

/-- An admissible field carries no chunk ID: chunk IDs are cluster-internal,
    which the module rejects. -/
theorem leaf_ids (S : SecExec) :
    ∀ f m, fieldAdmissible f = true → Enc f m → IdsOk S m := by
  intro f m hf he
  cases he with
  | ownedRef => trivial
  | enumBucket => trivial
  | internalHdr => trivial
  | internalHash code => exact (internal_inadmissible code hf).elim
  | internalMac code => exact (internal_inadmissible code hf).elim
  | key => trivial
  | payload => trivial
  | payloadSealed => trivial

/-! ## Part 1: the bridge theorems -/

/-- **Bridge: `I_WA5`** (the ρ edge `I-WA11 → I-WA5`). Telemetry artifacts
    built from admitted requests confine every tenant's varying plaintext. -/
theorem bridge_WA5 (S : SecExec) (hT : TelemetryFromAdmitted S) : I_WA5 S := by
  intro τ P a ha hl t
  obtain ⟨req, hreq, he⟩ := hT τ P a ha hl
  exact encReq_lift hreq (leaf_confined t (Conf S t)) (fun _ _ h₁ h₂ => ⟨h₁, h₂⟩) he

/-- Telemetry artifacts carry no tenant key material, wrapped or not, and
    in particular no `K_t`. -/
theorem telemetry_keys (S : SecExec) (hT : TelemetryFromAdmitted S) :
    ∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .telemetry → ∀ t, KeysWrapped t a.2 ∧ NoKek t a.2 := by
  intro τ P a ha hl t
  obtain ⟨req, hreq, he⟩ := hT τ P a ha hl
  exact encReq_lift hreq (leaf_keys t)
    (fun _ _ h₁ h₂ => ⟨⟨h₁.1, h₂.1⟩, ⟨h₁.2, h₂.2⟩⟩) he

/-- **Bridge: the telemetry conjunct of `I_K4`.** With `I_K4` assumed at
    every other location, and its derivation half assumed (the module names
    no key derivation), the module's key exclusion supplies the rest. -/
theorem bridge_K4 (S : SecExec) (hT : TelemetryFromAdmitted S)
    (hDv : ∀ t, DerivesInDomain S.derive t)
    (hRest : ∀ τ P, ∀ a ∈ S.arts τ P, a.1 ≠ .telemetry → ∀ t, KeysWrapped t a.2) :
    I_K4 S := by
  refine ⟨hDv, ?_⟩
  intro τ P a ha t
  match decEq a.1 Loc.telemetry with
  | isTrue hl => exact (telemetry_keys S hT τ P a ha hl t).1
  | isFalse hl => exact hRest τ P a ha hl t

/-- Telemetry artifacts follow the dedup policy, vacuously: they carry no
    chunk ID at all. -/
theorem telemetry_ids (S : SecExec) (hT : TelemetryFromAdmitted S) :
    ∀ τ P, ∀ a ∈ S.arts τ P, a.1 = .telemetry → IdsOk S a.2 := by
  intro τ P a ha hl
  obtain ⟨req, hreq, he⟩ := hT τ P a ha hl
  exact encReq_lift hreq (leaf_ids S) (fun _ _ h₁ h₂ => ⟨h₁, h₂⟩) he

/-- **Bridge: the telemetry conjunct of `I_K10`.** -/
theorem bridge_K10 (S : SecExec) (hT : TelemetryFromAdmitted S)
    (hRest : ∀ τ P, ∀ a ∈ S.arts τ P, a.1 ≠ .telemetry → IdsOk S a.2) :
    I_K10 S := by
  intro τ P a ha
  match decEq a.1 Loc.telemetry with
  | isTrue hl => exact telemetry_ids S hT τ P a ha hl
  | isFalse hl => exact hRest τ P a ha hl

/-! ## Part 1: not vacuous -/

theorem common_telemetry :
    ∀ a ∈ commonArts, decide (a.1 = .telemetry → a.2 = .hdr 3) = true :=
  List.all_eq_true.mp (by decide)

/-- The (N) reference layer `refS` meets the hypothesis. Its one telemetry
    artifact is the enum bucket `3`. -/
theorem refS_telemetry_from_admitted : TelemetryFromAdmitted refS := by
  intro τ P a ha hl
  rcases mem_refArts ha with h | ⟨rfl, _⟩
  · have h3 : a.2 = .hdr 3 := of_decide_eq_true (common_telemetry a h) hl
    refine ⟨[.enumBucket 3], rfl, ?_⟩
    rw [h3]
    exact EncReq.one (List.Mem.head _) (Enc.enumBucket 3)
  · exact Loc.noConfusion hl

/-- **Non-vacuity, Part 1.** The hypothesis holds of `refS`, `refS` has a
    telemetry artifact, and the bridge gives `I_WA5` for it. -/
theorem wa5_witness :
    TelemetryFromAdmitted refS ∧ (Loc.telemetry, Term.hdr 3) ∈ refS.arts 0 0 ∧ I_WA5 refS :=
  ⟨refS_telemetry_from_admitted, by decide, bridge_WA5 refS refS_telemetry_from_admitted⟩

/-- **The module theorem bites.** A raw delta payload *is* encoded as
    plaintext by the map. It is kept off the telemetry channel only because
    admission refuses it, so no admitted request encodes that plaintext. -/
theorem payload_kept_out_by_admission :
    EncReq [.rawDeltaPayload] (.pt pay0) ∧ admitRequest [.rawDeltaPayload] = false ∧
    ∀ req, admitRequest req = true → ¬ EncReq req (.pt pay0) := by
  refine ⟨EncReq.one (List.Mem.head _) (Enc.payload pay0 rfl), rfl, ?_⟩
  intro req hreq h
  cases h with
  | one hf he =>
    cases he with
    | payload => exact payload_inadmissible (admitted_request_has_only_admissible_fields req hreq _ hf)

/-! ## Part 2: the map into (P) -/

/-- The data path before advisory health is applied: what it answers to
    request `id`, when the request was issued, and how long it takes. -/
structure DataPath where
  E : Exec
  reqs : List Req
  gst : Nat
  quorum : Nat → ShardId → Bool
  issuedAt : Nat → Nat
  service : Nat → Nat
  answer : Nat → Option Resp

/-- The system: the auxiliary trace, decoded to an advisory health, reaches
    the data path only through `admit` and `lat`. -/
def sysOf (admit : AdvisoryHealth → Bool) (lat : Nat → AdvisoryHealth → Nat)
    (dec : Nat → AdvisoryHealth) (D : DataPath) (aux : AuxTrace) : ProgExec where
  E := D.E
  reqs := D.reqs
  gst := D.gst
  quorum := D.quorum
  resp := fun id =>
    match admit (dec (aux (D.issuedAt id))) with
    | true => (D.answer id).map
        (fun r => (D.issuedAt id + lat (D.service id) (dec (aux (D.issuedAt id))), r))
    | false => none

/-- If admission never blocks and latency does not depend on health, the
    system is one execution under every auxiliary trace. -/
theorem sysOf_aux_independent {admit : AdvisoryHealth → Bool}
    {lat : Nat → AdvisoryHealth → Nat}
    (hBlock : ∀ h, admit h = true) (hDelay : ∀ b h₁ h₂, lat b h₁ = lat b h₂)
    (dec : Nat → AdvisoryHealth) (D : DataPath) (aux aux' : AuxTrace) :
    sysOf admit lat dec D aux = sysOf admit lat dec D aux' := by
  unfold sysOf
  congr 1
  funext id
  rw [hBlock, hBlock, hDelay (D.service id) (dec (aux (D.issuedAt id))) (dec (aux' (D.issuedAt id)))]

/-- (P)'s quantifier order costs nothing for such a system: one bound for
    one trace is one bound for every trace. -/
theorem P_iff_one_aux {admit : AdvisoryHealth → Bool} {lat : Nat → AdvisoryHealth → Nat}
    (hBlock : ∀ h, admit h = true) (hDelay : ∀ b h₁ h₂, lat b h₁ = lat b h₂)
    (dec : Nat → AdvisoryHealth) (D : DataPath) :
    P (sysOf admit lat dec D) ↔ ∃ bound, P_exec (sysOf admit lat dec D (fun _ => 0)) bound :=
  ⟨fun ⟨b, h⟩ => ⟨b, h _⟩,
   fun ⟨b, h⟩ => ⟨b, fun aux => by
     rw [sysOf_aux_independent hBlock hDelay dec D aux (fun _ => 0)]
     exact h⟩⟩

/-- **Bridge: (P)'s last sentence, for the module's data path.** With the
    module's `dataPathAdmits` and `dataPathLatencyMs`, (P) reduces to a
    bound for a single auxiliary trace. `P_exec` itself is not shown. -/
theorem module_P_iff_one_aux (dec : Nat → AdvisoryHealth) (D : DataPath) :
    P (sysOf dataPathAdmits dataPathLatencyMs dec D) ↔
      ∃ bound, P_exec (sysOf dataPathAdmits dataPathLatencyMs dec D (fun _ => 0)) bound :=
  P_iff_one_aux advisory_failure_never_blocks advisory_failure_never_delays dec D

/-! ## Part 2: the hypotheses bite -/

def dpW : DataPath where
  E := Witness.execW
  reqs := []
  gst := 0
  quorum := fun _ _ => true
  issuedAt := fun _ => 0
  service := fun _ => 1
  answer := fun _ => some .typedError

def decW : Nat → AdvisoryHealth
  | 0 => .healthy
  | _ + 1 => .outage

def blockOnOutage : AdvisoryHealth → Bool
  | .outage => false
  | _ => true

def slowOnOutage (b : Nat) : AdvisoryHealth → Nat
  | .outage => b + 1
  | _ => b

/-- **Non-vacuity, Part 2.** A data path that blocks on an advisory outage,
    or slows down in one, is a different execution under a healthy trace
    than under an outage. So `sysOf_aux_independent`'s hypotheses are what
    remove the dependence. -/
theorem hypotheses_bite :
    sysOf blockOnOutage dataPathLatencyMs decW dpW (fun _ => 0)
      ≠ sysOf blockOnOutage dataPathLatencyMs decW dpW (fun _ => 1) ∧
    sysOf dataPathAdmits slowOnOutage decW dpW (fun _ => 0)
      ≠ sysOf dataPathAdmits slowOnOutage decW dpW (fun _ => 1) := by
  refine ⟨fun h => ?_, fun h => ?_⟩
  · have h0 : some ((0 : Nat) + 1, Resp.typedError) = none :=
      congrArg (fun X => X.resp 0) h
    exact nomatch h0
  · have h0 : some ((0 : Nat) + 1, Resp.typedError) = some ((0 : Nat) + 2, Resp.typedError) :=
      congrArg (fun X => X.resp 0) h
    exact absurd (Prod.mk.inj (Option.some.inj h0)).1 (by decide)

end Kiseki.Theorem.BridgeAdvisoryIsolation
