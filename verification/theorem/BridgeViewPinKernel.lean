/-
  Phase 24 step 2: kernel ⇒ lemma bridge for the Anneal unit
  `inplace_view_pin_kernel` (`crates/kiseki-common/src/view_pin_kernel.rs`).

  The unit's README row claims `I-V1`, `I-V2`, `I-V3`, `I-V4`, `I-CS2`,
  `I-K9` and `I-L4`. Each claim is checked here against the theorem's
  statement of the lemma (`TheoremLemmas.lean`), and the outcome is:
  - `I-V4`: **bridged, conditionally.** The kernel's expiry decision is
    exactly the model's pin liveness (`Sys.liveAt`), with no off-by-one.
    Given that garbage collection drops a chunk only after the kernel has
    called every referencing pin expired, and only when no current state
    references it, `I_V4` follows (`bridge_I_V4`).
  - `I-CS2`: **bridged, conditionally.** Given `I_L3` (logs only grow) and
    that an object read is served by a view caught up to its log at some
    instant the staleness kernel accepts, `I_CS2` follows (`bridge_I_CS2`).
  - `I-V2`: **narrowed.** The watermark kernel keeps a view's watermark
    within its log and monotone (`watermark_within_log`). It says nothing
    about the view's *content*, which is `I_V2`'s other half, so it does
    not give `I_V2`.
  - `I-V1`: **not supported.** `I_V1` says a derived view's watermark is at
    or above its shard's GC boundary. The kernel's view state machine
    (`Discarded` absorbing; `Building` becomes `Active` once the watermark
    is positive) does not mention the boundary.
  - `I-V3`: **bridged, conditionally** (2026-12-22, after the unit gained
    `posix_read_floor_met`). Given that a POSIX read is answered only after
    the read-floor kernel accepted a required position covering every write
    the reading client had acknowledged on the key's shard, `I_V3` follows
    (`bridge_I_V3`): what the floor's position covers, every larger
    watermark covers (`covers_mono`).
  - `I-V5`: **bridged, conditionally** (2026-12-23), by the same kernel: a
    read that presents a perspective sequence is answered only after the
    read-floor kernel accepted a required position covering every write at or
    below that sequence which the client had acknowledged on the key's shard
    (`bridge_I_V5`).
  - `I-K9`, `I-L4`: not examined here; they are not in this batch.

  **The kernel predicates are restated, not imported.** Anneal builds the
  unit's `Spec.lean` in its own module environment (`prelude`,
  `Trusted.MirSemantics`), which the theorem modules cannot import. The seven
  `Satisfies*` definitions below are byte-identical copies of the unit's.
  `verification/kernel-bridge-sync.py` fails if a copy drifts from its
  source.

  **What the unit's own theorems give, and what they do not.** Anneal proves
  that the Rust bodies meet these predicates on every input. The bridge
  proves that the predicates support the lemma. Neither shows that
  production calls the kernel at the decision point; that is step 3's
  caller evidence.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeViewPinKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_view_pin_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV4ClampTtl
def SatisfiesIV4ClampTtl (req maxTtl out : Nat) : Prop :=
  out ≤ maxTtl ∧
  (req ≤ maxTtl → out = req) ∧
  (maxTtl < req → out = maxTtl)

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV4Expired
def SatisfiesIV4Expired (acquired ttl now : Nat) (exp : Bool) : Prop :=
  exp = true ↔ acquired + ttl < now

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV4Protects
def SatisfiesIV4Protects (pinPos : Nat) (expired : Bool) (cand : Nat) (prot : Bool) : Prop :=
  (expired = true → prot = false) ∧
  (prot = true ↔ (expired = false ∧ cand ≤ pinPos))

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV4KeepsDropped
def SatisfiesIV4KeepsDropped (pinnedAt : Nat) (expired : Bool) (droppedAt : Nat) (keeps : Bool) : Prop :=
  keeps = true ↔ (expired = false ∧ pinnedAt < droppedAt)

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV3Staleness
def SatisfiesIV3Staleness (lastAdv now maxStale : Nat) (ok : Bool) : Prop :=
  ok = true ↔ now ≤ lastAdv + maxStale

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV3ReadFloor
def SatisfiesIV3ReadFloor (applied required : Nat) (ok : Bool) : Prop :=
  ok = true ↔ required ≤ applied

-- kernel-bridge-sync: inplace_view_pin_kernel SatisfiesIV2Watermark
def SatisfiesIV2Watermark (curr pos next : Nat) : Prop :=
  curr ≤ next ∧ pos ≤ next ∧ (next = curr ∨ next = pos)

/-! ## The map -/

/-- The kernel's view of a pin: when it was acquired, and its TTL after
    `clamp_pin_ttl_ms`. -/
structure KPin where
  acquired : Nat
  ttl : Nat

/-- The map into the model: a model pin's `expiry` is the first instant at
    which the kernel calls the pin expired. -/
def KPin.expiry (k : KPin) : Nat := k.acquired + k.ttl + 1

/-! ## `I-V4`: pin liveness is exactly the kernel's decision -/

/-- The kernel calls a pin unexpired exactly when the model calls it live. -/
theorem unexpired_iff_live (k : KPin) (now : Nat) (exp : Bool)
    (h : SatisfiesIV4Expired k.acquired k.ttl now exp) :
    exp = false ↔ now < k.expiry := by
  unfold SatisfiesIV4Expired at h
  unfold KPin.expiry
  cases exp
  · have : ¬ (k.acquired + k.ttl < now) := fun hlt => Bool.false_ne_true (h.mpr hlt)
    exact ⟨fun _ => by omega, fun _ => rfl⟩
  · have := h.mp rfl
    exact ⟨fun h' => (by cases h'), fun _ => by omega⟩

/-- A pin protects a sequence exactly when the pin is live in the model and
    the sequence is within the pinned prefix. -/
theorem protects_iff_live_prefix (k : KPin) (now pinPos cand : Nat) (exp prot : Bool)
    (he : SatisfiesIV4Expired k.acquired k.ttl now exp)
    (hp : SatisfiesIV4Protects pinPos exp cand prot) :
    prot = true ↔ (now < k.expiry ∧ cand ≤ pinPos) := by
  rw [hp.2, unexpired_iff_live k now exp he]

/-- The clamped TTL bounds every pin's lifetime. -/
theorem clamp_bounds_expiry (k : KPin) (req maxTtl : Nat)
    (h : SatisfiesIV4ClampTtl req maxTtl k.ttl) :
    k.expiry ≤ k.acquired + maxTtl + 1 := by
  unfold KPin.expiry
  have := h.1
  omega

/-- **Bridge to `I_V4`.** Hypothesis `hgc`, about garbage collection: a
    durable chunk is dropped between `t` and `t + 1` only if
    - no used, unretired shard's current prefix references it, and
    - for every pin whose prefix references it, the kernel was asked with its
      expiry at the system's clock, with the index `i` of the pin's entry in the
      shard's Raft log and the index `d` of the entry that took the chunk's last
      reference, and it said that the pin does not keep the chunk. `d` is after
      `i`: a chunk that the pinned prefix references had a reference then.

    The kernel decides the second half; the first is the refcount path and
    is not this unit's. In code the pin's age is counted by the shard's leader
    and is never more than has passed since the entry, and a client is told an
    earlier end than that (ADR-060), so the model's expiry is the earlier. -/
theorem bridge_I_V4 (E : Exec)
    (hgc : ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
      (∀ s, ¬ (((E.sys t).shards s).used = true ∧ ((E.sys t).shards s).retired = false ∧
          refsOf (((E.sys t).shards s).viewAt ((E.sys t).shards s).log.length) c)) ∧
      (∀ p ∈ (E.sys t).pins, refsOf (((E.sys t).shards p.shard).viewAt p.w) c →
        ∃ k : KPin, p.expiry ≤ k.expiry ∧
          ∃ exp i d keeps, SatisfiesIV4Expired k.acquired k.ttl (E.sys t).now exp ∧ i < d ∧
            SatisfiesIV4KeepsDropped i exp d keeps ∧ keeps = false)) :
    I_V4 E := by
  intro t c hd hd' hlive
  obtain ⟨s, w, hl, hr⟩ := hlive
  obtain ⟨hcur, hpin⟩ := hgc t c hd hd'
  rcases hl with ⟨hu, hret, hw⟩ | ⟨p, hp, hps, hpw, hnow⟩
  · subst hw
    exact hcur s ⟨hu, hret, hr⟩
  · subst hps hpw
    obtain ⟨k, hk, exp, i, d, keeps, hsat, hid, hkeeps, hno⟩ := hpin p hp hr
    have hlive := (unexpired_iff_live k (E.sys t).now exp hsat).mpr (Nat.lt_of_lt_of_le hnow hk)
    have := hkeeps.mpr ⟨hlive, hid⟩
    rw [hno] at this
    cases this

/-! ## `I-CS2`: the staleness kernel bounds what a read can miss -/

/-- `I_L3` makes each shard's log length monotone in time. -/
theorem log_length_mono (E : Exec) (h3 : I_L3 E) (s : ShardId) :
    ∀ a b, a ≤ b → ((E.sys a).shards s).log.length ≤ ((E.sys b).shards s).log.length := by
  intro a b hab
  induction b with
  | zero =>
    have : a = 0 := by omega
    subst this
    exact Nat.le_refl _
  | succ n ih =>
    rcases Nat.lt_or_ge a (n + 1) with hlt | hge
    · exact Nat.le_trans (ih (by omega)) (h3 n s).length_le
    · have : a = n + 1 := by omega
      subst this
      exact Nat.le_refl _

/-- **Bridge to `I_CS2`.** Hypothesis `hserve`: an object read answered at
    watermark `w` at step `t` was served by a view that, at some step
    `lastAdv`, had caught up to the whole log of the key's current shard,
    and the staleness kernel, fed `lastAdv`, `t` and the read's applied
    bound, accepted it. Steps stand for the kernel's clock: an assumption
    about the abstraction, not a property of the code. -/
theorem bridge_I_CS2 (E : Exec) (h3 : I_L3 E)
    (hserve : ∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .object →
      ∃ lastAdv ok, ((E.sys lastAdv).shards ((E.sys t).map r.key)).log.length ≤ w ∧
        SatisfiesIV3Staleness lastAdv t r.bound ok ∧ ok = true) :
    I_CS2 E := by
  intro t r w v hl ha hs i hi
  obtain ⟨lastAdv, ok, hcaught, hsat, hok⟩ := hserve t r w v hl ha hs
  have hle : t ≤ lastAdv + r.bound := hsat.mp hok
  have hmono := log_length_mono E h3 ((E.sys t).map r.key) (t - r.bound) lastAdv (by omega)
  omega

/-! ## `I-V3`: the read floor gives POSIX read-your-writes -/

/-- What a log prefix of length `a` covers, every longer prefix covers. -/
theorem covers_mono (S : Sys) (s : ShardId) (a b id : Nat) (hab : a ≤ b)
    (h : S.covers s a id) : S.covers s b id := by
  rcases h with hin | htake
  · exact Or.inl hin
  · refine Or.inr ?_
    obtain ⟨x, hx, hxid⟩ := List.mem_map.mp htake
    have hpre : (S.shards s).log.take a = ((S.shards s).log.take b).take a := by
      rw [List.take_take, Nat.min_eq_left hab]
    rw [hpre] at hx
    exact List.mem_map.mpr ⟨x, List.mem_of_mem_take hx, hxid⟩

/-- **Bridge to `I_V3`.** Hypothesis `hfloor`: a POSIX read answered at
    watermark `w` at step `t` was answered only after the read-floor kernel,
    fed `w` as the applied position and some `req` as the required one,
    accepted, and `req` covers every write the reading client had
    acknowledged earlier on the key's current shard. In code, `req` is the
    shard leader's read barrier, which incorporates every acked intent
    (ADR-047); that it does is the premise, not a consequence. -/
theorem bridge_I_V3 (E : Exec)
    (hfloor : ∀ t r w v, E.label t = .read r → r.answer = .ok w v → r.surface = .posix →
      ∃ req ok, SatisfiesIV3ReadFloor w req ok ∧ ok = true ∧
        ∀ t₀, t₀ < t → ∀ s₀ d, E.label t₀ = .ackIntent s₀ d → d.client = r.client →
          (E.sys t).map d.key = (E.sys t).map r.key →
            (E.sys t).covers ((E.sys t).map r.key) req d.idem) :
    I_V3 E := by
  intro t r w v hl ha hs t₀ ht₀ s₀ d hack hcl hmap
  obtain ⟨req, ok, hsat, hok, hcov⟩ := hfloor t r w v hl ha hs
  exact covers_mono _ _ req w d.idem (hsat.mp hok) (hcov t₀ ht₀ s₀ d hack hcl hmap)

/-- **Bridge to `I_V5`.** Hypothesis `hfloor`: an object read that presents
    a perspective sequence `p` and is answered at watermark `w` at step `t`
    was answered only after the read-floor kernel, fed `w` as the applied
    position and some `req` as the required one, accepted, and `req` covers
    every write at or below `p` that the reading client had acknowledged
    earlier on the key's current shard.

    In code, `req` is the shard leader's read barrier, which covers what was
    acknowledged before the barrier **began**. The premise therefore also
    assumes that the client does not have a write at or below `p`
    acknowledged between then and the answer: a client that reads while its
    own write is still open, with a sequence taken from elsewhere, is outside
    it. That the barrier covers acknowledged writes is, as in `bridge_I_V3`,
    the premise and not a consequence. -/
theorem bridge_I_V5 (E : Exec)
    (hfloor : ∀ t r w v p, E.label t = .read r → r.answer = .ok w v → r.surface = .object →
      r.presented = some p →
      ∃ req ok, SatisfiesIV3ReadFloor w req ok ∧ ok = true ∧
        ∀ t₀, t₀ < t → ∀ s₀ d, E.ack t₀ s₀ d → d.client = r.client → d.persp ≤ p →
          (E.sys t).map d.key = (E.sys t).map r.key →
            (E.sys t).covers ((E.sys t).map r.key) req d.idem) :
    I_V5 E := by
  intro t r w v hl ha hs p hp t₀ ht₀ s₀ d hack hcl hle hmap
  obtain ⟨req, ok, hsat, hok, hcov⟩ := hfloor t r w v p hl ha hs hp
  exact covers_mono _ _ req w d.idem (hsat.mp hok) (hcov t₀ ht₀ s₀ d hack hcl hle hmap)

/-! ## `I-V2`, narrowed: the watermark stays within the log -/

/-- The watermark kernel never moves a view backwards, and never past the
    log when both inputs are within it. This is the `w ≤ log.length` half
    of `I_V2`'s first conjunct; the content half is not the kernel's. -/
theorem watermark_within_log (curr pos next len : Nat)
    (h : SatisfiesIV2Watermark curr pos next) (hc : curr ≤ len) (hp : pos ≤ len) :
    curr ≤ next ∧ next ≤ len := by
  refine ⟨h.1, ?_⟩
  rcases h.2.2 with he | he <;> omega

/-! ## Non-vacuity -/

/-- The hypotheses are satisfiable at the kernel level: a pin acquired at 0
    with TTL 5 is live at 5 and expired at 6, and the kernel agrees. -/
theorem witness_pin_boundary :
    SatisfiesIV4Expired 0 5 5 false ∧ SatisfiesIV4Expired 0 5 6 true ∧
      (5 < KPin.expiry ⟨0, 5⟩) ∧ ¬ (6 < KPin.expiry ⟨0, 5⟩) := by
  refine ⟨?_, ?_, ?_, ?_⟩ <;> simp [SatisfiesIV4Expired, KPin.expiry]

/-- A kernel off by one (`acquired + ttl ≤ now`) would call the pin expired
    at 5, while the model still calls it live: the exact boundary matters. -/
theorem off_by_one_kernel_disagrees :
    (0 + 5 ≤ 5) ∧ (5 < KPin.expiry ⟨0, 5⟩) := by
  simp [KPin.expiry]

end Kiseki.Theorem.BridgeViewPinKernel
