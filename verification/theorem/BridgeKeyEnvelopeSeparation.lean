/-
  Phase 23c: bridge for `KeyEnvelopeSeparation` to the (N) lemmas
  (`I-K1`, `I-L7`, `I-K2`, `I-K4`, `I-T3`; refinements `I-K3→I-L7`,
  `I-K8→I-K4`, `I-K19→I-T3`, obligation `I-K7`).

  **The map.** The module's terms become symbolic `Term`s through three
  sources of artifacts (`Src`):

  * `dev w`: a device write. A chunk write offers a `Payload` to the
    module's `persist`. A delta write offers an `Envelope`: its payload goes
    through `persist`, and the stored envelope is then rewritten by a list of
    the module's `compact` steps. A write that `persist` refuses produces
    no artifact. A delta's header fields become `.hdr` terms (`hdrTerm`).
  * `frame f`: a frame on one of the module's `Edge`s. Only a frame on an
    internal edge (`Edge.isInternal`) that `admitOnWire` admits produces an
    artifact, and it lies at `Loc.wire`.
  * `log l rec`: a log record passed through the module's `emit` and placed
    at location `l`. `keyMaterial b` becomes `.keyMat (kn b)`; `opaqueId`
    and `text` become `.hdr`.

  A module `Payload` becomes a term by `payTerm`. A payload that
  `isAuthenticated` (sealed under an AEAD suite) becomes
  `.seal (keyOf r) n (.pt r)`, and anything else becomes `.pt r`. So a
  ciphertext under a non-AEAD suite gets no credit as a seal, because the
  abstract `seal` *is* AEAD (`I-K7`, Ax-C). The module's `Payload.sealed`
  names no key, so the map takes the key from `keyOf : PRef → KeyName`.

  **What this proves**, each from the module's theorems by name:
  * `bridge_I_K1`, `bridge_I_L7`: if every device artifact is the image of a
    source, then `I_K1` and `I_L7` hold. The device cases use
    `persisted_is_sealed_and_authenticated` (`I-K1`, `I-K7`); the delta case
    also uses `compaction_carries_payload_opaquely` (`I-L7`).
  * `bridge_I_K2`: the same for wire artifacts and `I_K2`, from
    `internal_wire_never_carries_plaintext` and
    `internal_wire_refuses_unauthenticated` (`I-K2`, `I-K7`).
  * `bridge_I_K4`, `bridge_noKek`: if *every* artifact is the image of a
    source, then `I_K4` holds and no artifact carries `K_t`. The log case
    uses `emitted_log_has_no_key_material` (`I-K8`, which refines `I-K4`).
  * `bridge_I_T3`: under the `GroupCustody` hypotheses, `I_T3` follows from
    `tenant_cannot_read_other_tenant_keys` (`I-T3`) and
    `system_master_cannot_read_tenant_keys` (`I-K19`).
  * `witness`: every hypothesis is satisfiable, with a non-empty artifact
    list at every time, on `Witness.execW`.
  * `plaintext_image_not_confined` and `unfiltered_log_not_wrapped`: the
    module's gates carry weight. The term a plaintext would map to fails
    `I_K1`'s placement, and an unredacted log record fails `I_K4`'s.

  **Hypotheses**, and what this does *not* show:
  * `KeyOfOwner keyOf`: a sealed payload is sealed under a key of its
    *owner's* domain. This is assumed. The module's `Payload.sealed` names no
    key, so whether the right tenant's key was used (`I-K3`'s content) is
    outside it.
  * `DerivesInDomain`: deriving a key of `t`'s domain needs a key of
    `t`'s domain (`I_K4`'s derivation half, ADR-003 Rev 2). The module names
    no key derivation at all, so this half of `I_K4` is assumed, not
    bridged. Rev 1 of ADR-003 broke it, and `rev1_breaks_N` in
    `TheoremNReference.lean` shows that (N) fails without it.
  * `ImagesAt` / `Images`: the artifacts are exactly the images of
    `persist`, of `admitOnWire` on internal edges, and of `emit`. The
    module's docstring calls `persist` "the only admission path"; the module
    does not prove that, so the bridge assumes it.
  * Header fields and log `text` fields map to `.hdr`. That assumes they
    carry no tenant plaintext, which is `I-K3`'s reading for headers and an
    assumption for logs: `I-K8` is about keys only.
  * `Images` leaves room for no other artifact. In particular it has no
    wrapped data key, so `bridge_I_K4` covers an execution whose only
    possible source of key material is a log record. It does not show that a
    wrapped key is wrapped under the right KEK. That is `I-K3` and `I-K17`,
    and the module's `unwrap` and AAD binding have no counterpart in the
    abstract `seal`.
  * The module's own `I-K4` theorem, `enforcement_is_payload_independent`,
    is not used. Its reading (an authorization decision reads only the
    header) is not the abstract `I_K4` reading (where key material lies).
    The support for `I_K4` comes from `I-K8`'s `emit`.
  * `GroupCustody`: a principal's base keys are bounded by what its key
    group may read, and a member of `t`'s group holds `K_t`. The module
    supplies only the exclusion between groups. Its `mayRead` is equality, so
    that exclusion is close to definitional.
  * The client edge is not bridged. The module admits plaintext there
    (`client_edge_carries_plaintext_by_design`), which is consistent with
    `I-K2`'s scope. `I_Auth1` needs a session-key seal on every edge
    artifact, and the module does not model one.
  * Nonces come from the sources. Their uniqueness is not shown.
  * (N) itself is not derived here. Neither are `I_K10`, `I_K15` (only its
    `NoKek` conjunct, via `bridge_noKek`), `I_T1`, `I_Auth1`, `I_WA5`,
    `I_A3` or `I_CC12`. `release` (`I-CC2`), `unwrap` (`I-K17`) and
    `composition_has_exactly_one_tenant` (`I-X1`) are not bridged.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremNLemmas
import TheoremWitness
import KeyEnvelopeSeparation

namespace Kiseki.Theorem.BridgeKeyEnvelopeSeparation

open Kiseki.Theorem
open Kiseki.Protocols.KeyEnvelopeSeparation (Payload Cipher Edge Header Envelope LogField
  KeyGroup persist admitOnWire compact emit mayRead persisted_is_sealed_and_authenticated
  internal_wire_never_carries_plaintext internal_wire_refuses_unauthenticated
  compaction_carries_payload_opaquely emitted_log_has_no_key_material
  tenant_cannot_read_other_tenant_keys system_master_cannot_read_tenant_keys)

/-! ## The map -/

/-- The system-visible header: every field a `.hdr` term (`I-K3`). -/
def hdrTerm (h : Header) : Term :=
  .pair (.hdr h.sequence) (.pair (.hdr h.shard) (.pair (.hdr h.hashedKey)
    (.pair (.hdr h.opType) (.hdr h.timestampMs))))

/-- A module payload as a term. Only an authenticated payload is a seal. -/
def payTerm (keyOf : PRef → KeyName) (r : PRef) (n : Nat) (p : Payload) : Term :=
  cond p.isAuthenticated (.seal (keyOf r) n (.pt r)) (.pt r)

def envTerm (keyOf : PRef → KeyName) (r : PRef) (n : Nat) (e : Envelope) : Term :=
  .pair (hdrTerm e.header) (payTerm keyOf r n e.payload)

/-- A sequence of the module's compactions. -/
def compactAll : Envelope → List Nat → Envelope
  | e, [] => e
  | e, s :: ss => compactAll (compact e s) ss

inductive DevWrite where
  /-- A chunk `r` offered to `persist`. -/
  | chunk (r : PRef) (nonce : Nat) (p : Payload)
  /-- A delta whose payload `r` is offered to `persist`, then compacted. -/
  | delta (r : PRef) (nonce : Nat) (e : Envelope) (seqs : List Nat)

structure Frame where
  edge : Edge
  ref : PRef
  nonce : Nat
  payload : Payload

inductive Src where
  | dev (w : DevWrite)
  | frame (f : Frame)
  | log (l : Loc) (rec : List LogField)

def fieldTerm (kn : Nat → KeyName) : LogField → Term
  | .keyMaterial b => .keyMat (kn b)
  | .opaqueId n => .hdr n
  | .text n => .hdr n

def logTerm (kn : Nat → KeyName) : List LogField → Term
  | [] => .hdr 0
  | f :: fs => .pair (fieldTerm kn f) (logTerm kn fs)

def chunkArt (keyOf : PRef → KeyName) (r : PRef) (n : Nat) : Option Payload → Option (Loc × Term)
  | some q => some (.device, payTerm keyOf r n q)
  | none => none

def deltaArt (keyOf : PRef → KeyName) (r : PRef) (n : Nat) (e : Envelope) (ss : List Nat) :
    Option Payload → Option (Loc × Term)
  | some q => some (.device, envTerm keyOf r n (compactAll { e with payload := q } ss))
  | none => none

/-- The artifact a source produces, if the module's gates let it through. -/
def srcImage (keyOf : PRef → KeyName) (kn : Nat → KeyName) : Src → Option (Loc × Term)
  | .dev (.chunk r n p) => chunkArt keyOf r n (persist p)
  | .dev (.delta r n e ss) => deltaArt keyOf r n e ss (persist e.payload)
  | .frame f => cond (f.edge.isInternal && admitOnWire f.edge f.payload)
      (some (.wire, payTerm keyOf f.ref f.nonce f.payload)) none
  | .log l rec => some (l, logTerm kn (emit rec))

/-! ## Hypotheses -/

/-- The key a payload is sealed under belongs to the payload's owner. -/
def KeyOfOwner (keyOf : PRef → KeyName) : Prop := ∀ r, (keyOf r).dom = some r.owner

/-- Every artifact at `l` is the image of a source. -/
def ImagesAt (keyOf : PRef → KeyName) (kn : Nat → KeyName) (S : SecExec) (l : Loc) : Prop :=
  ∀ τ P, ∀ a ∈ S.arts τ P, a.1 = l → ∃ s, srcImage keyOf kn s = some a

/-- Every artifact, at every location, is the image of a source. -/
def Images (keyOf : PRef → KeyName) (kn : Nat → KeyName) (S : SecExec) : Prop :=
  ∀ τ P, ∀ a ∈ S.arts τ P, ∃ s, srcImage keyOf kn s = some a

theorem imagesAt_of_images {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (h : Images keyOf kn S) (l : Loc) : ImagesAt keyOf kn S l :=
  fun τ P a ha _ => h τ P a ha

/-- Key custody by group. `grp τ P` is the module `KeyGroup` principal `P`
    belongs to at `τ`, if any. -/
structure GroupCustody (S : SecExec) (grp : Nat → Principal → Option KeyGroup) : Prop where
  /-- A principal's base keys of `t`'s domain are ones its group may read. -/
  bounded : ∀ τ P k t, S.base τ P k = true → k.dom = some t →
    ∃ g, grp τ P = some g ∧ mayRead g (.tenantKek t) = true
  /-- A member of `t`'s group holds `K_t`. -/
  member : ∀ τ P t, grp τ P = some (.tenantKek t) → S.base τ P (.kek t) = true

/-! ## The module's theorems, in the shape the map needs -/

/-- `I-L7`: a sequence of compactions carries the payload opaquely. -/
theorem compactAll_payload : ∀ (e : Envelope) (ss : List Nat),
    (compactAll e ss).payload = e.payload
  | _, [] => rfl
  | e, s :: ss =>
      (compactAll_payload (compact e s) ss).trans (compaction_carries_payload_opaquely e s)

/-- `I-K2` + `I-K7`: an internal edge admits only authenticated payloads.
    From the module's two wire theorems; the AEAD suites are the remaining
    cases. -/
theorem admitted_internal_authenticated (e : Edge) (p : Payload)
    (he : e.isInternal = true) (ha : admitOnWire e p = true) : p.isAuthenticated = true := by
  cases p with
  | plaintext n =>
    rw [internal_wire_never_carries_plaintext e n he] at ha
    exact absurd ha Bool.false_ne_true
  | sealed b c a =>
    cases c with
    | aes256Gcm => rfl
    | chaCha20Poly1305 => rfl
    | aes256Ctr =>
      rw [internal_wire_refuses_unauthenticated e b a he] at ha
      exact absurd ha Bool.false_ne_true

/-- `I-T3` + `I-K19`: the only group that may read `t`'s group is `t`'s. -/
theorem readable_tenant_group_is_own (g : KeyGroup) (t : TenantId)
    (h : mayRead g (.tenantKek t) = true) : g = .tenantKek t := by
  cases g with
  | tenantKek u =>
    cases Nat.decEq u t with
    | isTrue hu => rw [hu]
    | isFalse hu =>
      rw [tenant_cannot_read_other_tenant_keys u t hu] at h
      exact absurd h Bool.false_ne_true
  | systemMaster =>
    rw [system_master_cannot_read_tenant_keys t] at h
    exact absurd h Bool.false_ne_true

/-! ## Placement of plaintext -/

theorem payTerm_confined {keyOf : PRef → KeyName} (hkey : KeyOfOwner keyOf) {t : TenantId}
    {sel : PRef → Prop} (hsel : ∀ r, sel r → r.owner = t) (r : PRef) (n : Nat) (p : Payload)
    (hp : p.isAuthenticated = true) : ConfinedP t sel (payTerm keyOf r n p) := by
  unfold payTerm
  rw [hp]
  show (keyOf r).dom = some t ∨ ¬ sel r
  cases Nat.decEq r.owner t with
  | isTrue h => exact Or.inl ((hkey r).trans (congrArg some h))
  | isFalse h => exact Or.inr (fun hs => h (hsel r hs))

theorem hdrTerm_confined (t : TenantId) (sel : PRef → Prop) (h : Header) :
    ConfinedP t sel (hdrTerm h) :=
  ⟨trivial, trivial, trivial, trivial, trivial⟩

theorem logTerm_confined (kn : Nat → KeyName) (t : TenantId) (sel : PRef → Prop) :
    ∀ l, ConfinedP t sel (logTerm kn l)
  | [] => trivial
  | .keyMaterial _ :: fs => ⟨trivial, logTerm_confined kn t sel fs⟩
  | .opaqueId _ :: fs => ⟨trivial, logTerm_confined kn t sel fs⟩
  | .text _ :: fs => ⟨trivial, logTerm_confined kn t sel fs⟩

/-- Every source's artifact confines every owner-selected plaintext. -/
theorem srcImage_confined {keyOf : PRef → KeyName} {kn : Nat → KeyName}
    (hkey : KeyOfOwner keyOf) {t : TenantId} {sel : PRef → Prop}
    (hsel : ∀ r, sel r → r.owner = t) :
    ∀ (s : Src) (a : Loc × Term), srcImage keyOf kn s = some a → ConfinedP t sel a.2
  | .dev (.chunk r n p), a, h => by
    change chunkArt keyOf r n (persist p) = some a at h
    cases hq : persist p with
    | none => rw [hq] at h; cases h
    | some q =>
      rw [hq] at h
      cases h
      exact payTerm_confined hkey hsel r n q (persisted_is_sealed_and_authenticated p q hq).2
  | .dev (.delta r n e ss), a, h => by
    change deltaArt keyOf r n e ss (persist e.payload) = some a at h
    cases hq : persist e.payload with
    | none => rw [hq] at h; cases h
    | some q =>
      rw [hq] at h
      cases h
      refine ⟨hdrTerm_confined t sel _, ?_⟩
      show ConfinedP t sel (payTerm keyOf r n (compactAll { e with payload := q } ss).payload)
      rw [compactAll_payload]
      exact payTerm_confined hkey hsel r n q
        (persisted_is_sealed_and_authenticated e.payload q hq).2
  | .frame f, a, h => by
    change cond (f.edge.isInternal && admitOnWire f.edge f.payload)
      (some (Loc.wire, payTerm keyOf f.ref f.nonce f.payload)) none = some a at h
    cases hi : f.edge.isInternal with
    | false => rw [hi] at h; cases h
    | true =>
      cases ha : admitOnWire f.edge f.payload with
      | false => rw [hi, ha] at h; cases h
      | true =>
        rw [hi, ha] at h
        cases h
        exact payTerm_confined hkey hsel _ _ _
          (admitted_internal_authenticated f.edge f.payload hi ha)
  | .log l rec, a, h => by
    cases h
    exact logTerm_confined kn t sel (emit rec)

/-! ## Placement of key material -/

theorem payTerm_keysWrapped (keyOf : PRef → KeyName) (t : TenantId) (r : PRef) (n : Nat)
    (p : Payload) : KeysWrapped t (payTerm keyOf r n p) := by
  unfold payTerm
  cases p.isAuthenticated with
  | true => exact Or.inr trivial
  | false => trivial

theorem payTerm_noKek (keyOf : PRef → KeyName) (t : TenantId) (r : PRef) (n : Nat)
    (p : Payload) : NoKek t (payTerm keyOf r n p) := by
  unfold payTerm
  cases p.isAuthenticated with
  | true => exact (trivial : True)
  | false => trivial

/-- A record none of whose fields is key material maps to a term with no
    key material. -/
theorem logTerm_keysWrapped (kn : Nat → KeyName) (t : TenantId) :
    ∀ l : List LogField, (∀ f ∈ l, f.isKeyMaterial = false) → KeysWrapped t (logTerm kn l)
  | [], _ => trivial
  | .keyMaterial b :: _, h => absurd (h (.keyMaterial b) (.head _)) Bool.noConfusion
  | .opaqueId _ :: fs, h => ⟨trivial, logTerm_keysWrapped kn t fs (fun f hf => h f (.tail _ hf))⟩
  | .text _ :: fs, h => ⟨trivial, logTerm_keysWrapped kn t fs (fun f hf => h f (.tail _ hf))⟩

theorem logTerm_noKek (kn : Nat → KeyName) (t : TenantId) :
    ∀ l : List LogField, (∀ f ∈ l, f.isKeyMaterial = false) → NoKek t (logTerm kn l)
  | [], _ => trivial
  | .keyMaterial b :: _, h => absurd (h (.keyMaterial b) (.head _)) Bool.noConfusion
  | .opaqueId _ :: fs, h => ⟨trivial, logTerm_noKek kn t fs (fun f hf => h f (.tail _ hf))⟩
  | .text _ :: fs, h => ⟨trivial, logTerm_noKek kn t fs (fun f hf => h f (.tail _ hf))⟩

/-- Every source's artifact satisfies `KeysWrapped t` and `NoKek t`. The
    log case is `emitted_log_has_no_key_material`. -/
theorem srcImage_keys {keyOf : PRef → KeyName} {kn : Nat → KeyName} (t : TenantId) :
    ∀ (s : Src) (a : Loc × Term), srcImage keyOf kn s = some a →
      KeysWrapped t a.2 ∧ NoKek t a.2
  | .dev (.chunk r n p), a, h => by
    change chunkArt keyOf r n (persist p) = some a at h
    cases hq : persist p with
    | none => rw [hq] at h; cases h
    | some q =>
      rw [hq] at h
      cases h
      exact ⟨payTerm_keysWrapped keyOf t r n q, payTerm_noKek keyOf t r n q⟩
  | .dev (.delta r n e ss), a, h => by
    change deltaArt keyOf r n e ss (persist e.payload) = some a at h
    cases hq : persist e.payload with
    | none => rw [hq] at h; cases h
    | some q =>
      rw [hq] at h
      cases h
      exact ⟨⟨⟨trivial, trivial, trivial, trivial, trivial⟩, payTerm_keysWrapped keyOf t r n _⟩,
        ⟨⟨trivial, trivial, trivial, trivial, trivial⟩, payTerm_noKek keyOf t r n _⟩⟩
  | .frame f, a, h => by
    change cond (f.edge.isInternal && admitOnWire f.edge f.payload)
      (some (Loc.wire, payTerm keyOf f.ref f.nonce f.payload)) none = some a at h
    cases hb : (f.edge.isInternal && admitOnWire f.edge f.payload) with
    | false => rw [hb] at h; cases h
    | true =>
      rw [hb] at h
      cases h
      exact ⟨payTerm_keysWrapped keyOf t _ _ _, payTerm_noKek keyOf t _ _ _⟩
  | .log l rec, a, h => by
    cases h
    exact ⟨logTerm_keysWrapped kn t (emit rec) (emitted_log_has_no_key_material rec),
      logTerm_noKek kn t (emit rec) (emitted_log_has_no_key_material rec)⟩

/-! ## The lemmas -/

/-- **I-K1** for an execution whose device artifacts all come through the
    module's `persist` (and `compact`, and `emit`). -/
theorem bridge_I_K1 {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (hkey : KeyOfOwner keyOf) (h : ImagesAt keyOf kn S .device) : I_K1 S :=
  fun τ P a ha hl _ =>
    let ⟨s, hs⟩ := h τ P a ha hl
    srcImage_confined hkey (fun _ hr => hr.1.1) s a hs

/-- **I-L7**, under the same hypotheses. -/
theorem bridge_I_L7 {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (hkey : KeyOfOwner keyOf) (h : ImagesAt keyOf kn S .device) : I_L7 S :=
  fun τ P a ha hl _ =>
    let ⟨s, hs⟩ := h τ P a ha hl
    srcImage_confined hkey (fun _ hr => hr.1.1) s a hs

/-- **I-K2** for an execution whose wire artifacts all come through the
    module's `admitOnWire` on internal edges. -/
theorem bridge_I_K2 {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (hkey : KeyOfOwner keyOf) (h : ImagesAt keyOf kn S .wire) : I_K2 S :=
  fun τ P a ha hl _ =>
    let ⟨s, hs⟩ := h τ P a ha hl
    srcImage_confined hkey (fun _ hr => hr.1) s a hs

/-- **I-K4** for an execution all of whose artifacts are module images.
    The placement half comes from the module; the derivation half is the
    hypothesis `hdv`. -/
theorem bridge_I_K4 {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (hdv : ∀ t, DerivesInDomain S.derive t) (h : Images keyOf kn S) : I_K4 S :=
  ⟨hdv, fun τ P a ha t =>
    let ⟨s, hs⟩ := h τ P a ha
    (srcImage_keys t s a hs).1⟩

/-- The `NoKek` conjunct of **I-K15**, at every time rather than only after
    a shred. The `base` conjunct of `I_K15` is not shown. -/
theorem bridge_noKek {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    (h : Images keyOf kn S) : ∀ τ P t, ∀ a ∈ S.arts τ P, NoKek t a.2 :=
  fun τ P t a ha =>
    let ⟨s, hs⟩ := h τ P a ha
    (srcImage_keys t s a hs).2

/-- **I-T3** under group custody. -/
theorem bridge_I_T3 {S : SecExec} {grp : Nat → Principal → Option KeyGroup}
    (hc : GroupCustody S grp) : I_T3 S := by
  intro τ P k t hb hd
  obtain ⟨g, hg, hr⟩ := hc.bounded τ P k t hb hd
  rw [readable_tenant_group_is_own g t hr] at hg
  exact hc.member τ P t hg

/-- All five, from the hypotheses together. -/
theorem bridge_lemmas {keyOf : PRef → KeyName} {kn : Nat → KeyName} {S : SecExec}
    {grp : Nat → Principal → Option KeyGroup}
    (hkey : KeyOfOwner keyOf) (hdv : ∀ t, DerivesInDomain S.derive t)
    (h : Images keyOf kn S) (hc : GroupCustody S grp) :
    I_K1 S ∧ I_L7 S ∧ I_K2 S ∧ I_K4 S ∧ I_T3 S :=
  ⟨bridge_I_K1 hkey (imagesAt_of_images h _), bridge_I_L7 hkey (imagesAt_of_images h _),
    bridge_I_K2 hkey (imagesAt_of_images h _), bridge_I_K4 hdv h, bridge_I_T3 hc⟩

/-! ## Non-vacuity -/

def wKey : PRef → KeyName := fun r => .dek r.owner 0
def wKn : Nat → KeyName := fun b => .dek 0 b
def wChunk : PRef := ⟨0, .chunk, 0⟩
def wPay : PRef := ⟨0, .payload, 0⟩
def wHdr : Header := ⟨1, 0, 42, 2, 1000⟩

/-- A sealed chunk, a compacted delta, a replication frame, and a telemetry
    log record from which `emit` dropped a key. -/
def wArts : List (Loc × Term) :=
  [ (.device, .seal (.dek 0 0) 1 (.pt wChunk)),
    (.device, .pair (.pair (.hdr 5) (.pair (.hdr 0) (.pair (.hdr 42) (.pair (.hdr 2) (.hdr 1000)))))
      (.seal (.dek 0 0) 2 (.pt wPay))),
    (.wire, .seal (.dek 0 0) 3 (.pt wChunk)),
    (.telemetry, .pair (.hdr 3) (.hdr 0)) ]

def wRec : List LogField := [.keyMaterial 11, .opaqueId 3]

def wSrc : List Src :=
  [ .dev (.chunk wChunk 1 (.sealed 7 .aes256Gcm 0)),
    .dev (.delta wPay 2 ⟨wHdr, .sealed 9 .chaCha20Poly1305 0⟩ [5]),
    .frame ⟨.interNodeReplication, wChunk, 3, .sealed 7 .aes256Gcm 0⟩,
    .log .telemetry wRec ]

/-- Principal 0 holds tenant 0's keys. -/
def wBase (_ : Nat) (P : Principal) (k : KeyName) : Bool :=
  decide (P = 0) && decide (k.dom = some 0)

def wGrp (_ : Nat) : Principal → Option KeyGroup
  | 0 => some (.tenantKek 0)
  | 1 => some .systemMaster
  | _ + 2 => none

/-- Tenant 0 is on keyed chunk IDs, the default, so its chunk is in `Conf`.
    No key is derived. -/
def wS : SecExec where
  E := Witness.execW
  arts := fun _ _ => wArts
  base := wBase
  len := id
  H := id
  Hm := fun _ _ v => v
  keyed := fun _ => true
  derive := fun _ => []
  beta := 0
  admin := 2

theorem mem4 {α : Type} {a x₁ x₂ x₃ x₄ : α} (h : a ∈ [x₁, x₂, x₃, x₄]) :
    a = x₁ ∨ a = x₂ ∨ a = x₃ ∨ a = x₄ := by
  cases h with
  | head => exact Or.inl rfl
  | tail _ h =>
    cases h with
    | head => exact Or.inr (Or.inl rfl)
    | tail _ h =>
      cases h with
      | head => exact Or.inr (Or.inr (Or.inl rfl))
      | tail _ h =>
        cases h with
        | head => exact Or.inr (Or.inr (Or.inr rfl))
        | tail _ h => nomatch h

theorem wKey_owner : KeyOfOwner wKey := fun _ => rfl

theorem wS_images : Images wKey wKn wS := by
  intro τ P a ha
  rcases mem4 ha with h | h | h | h <;> rw [h]
  · exact ⟨.dev (.chunk wChunk 1 (.sealed 7 .aes256Gcm 0)), rfl⟩
  · exact ⟨.dev (.delta wPay 2 ⟨wHdr, .sealed 9 .chaCha20Poly1305 0⟩ [5]), rfl⟩
  · exact ⟨.frame ⟨.interNodeReplication, wChunk, 3, .sealed 7 .aes256Gcm 0⟩, rfl⟩
  · exact ⟨.log .telemetry wRec, rfl⟩

theorem wS_custody : GroupCustody wS wGrp where
  bounded := by
    intro τ P k t hb hd
    have hb' : (decide (P = 0) && decide (k.dom = some 0)) = true := hb
    rw [Bool.and_eq_true] at hb'
    have hP : P = 0 := of_decide_eq_true hb'.1
    have hk : k.dom = some 0 := of_decide_eq_true hb'.2
    rw [hd] at hk
    cases hk
    rw [hP]
    exact ⟨.tenantKek 0, rfl, by decide⟩
  member := by
    intro τ P t hg
    match P, hg with
    | 0, hg =>
      cases hg
      rfl
    | 1, hg => cases hg
    | _ + 2, hg => cases hg

/-- The hypotheses are jointly satisfiable, with four artifacts at every
    time, and all five lemmas then hold. -/
theorem witness :
    ∃ (S : SecExec) (keyOf : PRef → KeyName) (kn : Nat → KeyName)
      (grp : Nat → Principal → Option KeyGroup),
      KeyOfOwner keyOf ∧ Images keyOf kn S ∧ GroupCustody S grp
      ∧ (∀ τ P, (S.arts τ P).length = 4)
      ∧ (I_K1 S ∧ I_L7 S ∧ I_K2 S ∧ I_K4 S ∧ I_T3 S) :=
  ⟨wS, wKey, wKn, wGrp, wKey_owner, wS_images, wS_custody, fun _ _ => rfl,
    bridge_lemmas wKey_owner (fun _ _ _ hne => absurd rfl hne) wS_images wS_custody⟩

/-- The witness's sources really are the module's: each is a source in
    `wSrc`, and the log source carried a key that `emit` dropped. -/
theorem witness_sources :
    wSrc.map (srcImage wKey wKn) = wArts.map some ∧ emit wRec = [.opaqueId 3] :=
  ⟨rfl, rfl⟩

/-- `persist` carries weight: the term a plaintext chunk maps to violates
    `I_K1`'s placement on the witness. -/
theorem plaintext_image_not_confined :
    ¬ ConfinedP 0 (fun r => Conf wS 0 r ∧ r.kind = .chunk)
      (payTerm wKey wChunk 1 (.plaintext 7)) :=
  fun h => h ⟨⟨rfl, Or.inr rfl⟩, rfl⟩

/-- `emit` carries weight: the unredacted witness record violates `I_K4`'s
    placement. -/
theorem unfiltered_log_not_wrapped : ¬ KeysWrapped 0 (logTerm wKn wRec) :=
  fun h => KeyName.noConfusion (h.1 rfl)

end Kiseki.Theorem.BridgeKeyEnvelopeSeparation
