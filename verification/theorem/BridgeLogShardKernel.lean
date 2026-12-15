/-
  Phase 24 step 2: kernel ⇒ lemma bridge for `I-L4`, from two Anneal units:
  - `inplace_log_shard_kernel` (`crates/kiseki-log/src/shard_kernel.rs`):
    `is_gc_eligible`-style consumer check `SatisfiesIL4AndIA4`;
  - `inplace_view_pin_kernel` (`crates/kiseki-view/src/view_pin_kernel.rs`):
    `pin_protects_sequence` and `is_pin_expired`, restated in
    `BridgeViewPinKernel.lean`.

  `I_L4` has five conjuncts for a step that advances a shard's GC boundary
  `b` to `b'`: `b'` is at most every derived view's watermark, every live
  pin's prefix and the audit watermark, and the shard keeps a quorum and a
  transferable base. The kernels bear on the first three. `bridge_I_L4_retention`
  proves those three. The last two are not the kernels'.

  **Finding: the pin rule is stricter than `I_L4`, and freezes GC.** The
  kernel protects a sequence `cand` while the pin is live and
  `cand ≤ pin_pos`. `I_L4` needs only `b' ≤ p.w`: entries below the pin
  may be folded into the base. Under the kernel's rule the first pruned
  sequence, `b`, is protected by every live pin whose prefix the base has
  not passed, so **no live pin can coexist with an advance**
  (`gc_frozen_by_live_pin`). That is safe for (I). Under a steady stream of
  pins it is a progress concern for GC, recorded and not settled here.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers. The view-pin ones are imported from `BridgeViewPinKernel`.
-/
import BridgeViewPinKernel

namespace Kiseki.Theorem.BridgeLogShardKernel

open Kiseki.Theorem
open Kiseki.Theorem.BridgeViewPinKernel

/-! ## The kernel's predicate (copied from `inplace_log_shard_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIL4AndIA4
def SatisfiesIL4AndIA4 (seq wmNfs wmS3 wmAudit : Nat) (eligible : Bool) : Prop :=
  (eligible = true ↔ (seq < wmNfs ∧ seq < wmS3 ∧ seq < wmAudit)) ∧
  ((wmNfs ≤ seq ∨ wmS3 ≤ seq ∨ wmAudit ≤ seq) → eligible = false)

/-! ## Views and audit: the consumer check -/

/-- The highest sequence an advance to `b'` folds is `b' - 1`. If the kernel
    calls it eligible against consumer watermarks, `b'` is at most each. -/
theorem eligible_top_bounds (b' wmN wmS wmA : Nat) (elig : Bool)
    (hk : SatisfiesIL4AndIA4 (b' - 1) wmN wmS wmA elig) (he : elig = true) :
    b' ≤ wmN ∧ b' ≤ wmS ∧ b' ≤ wmA := by
  obtain ⟨h1, h2, h3⟩ := hk.1.mp he
  exact ⟨Nat.le_of_pred_lt h1, Nat.le_of_pred_lt h2, Nat.le_of_pred_lt h3⟩

/-! ## Pins: the kernel's rule freezes GC under a live pin -/

/-- If the first folded sequence `b` is unprotected by the kernel for a
    pin whose prefix the base has not passed (`b ≤ p.w`), the pin is not
    live. -/
theorem gc_frozen_by_live_pin (k : KPin) (now b pw : Nat) (exp prot : Bool)
    (he : SatisfiesIV4Expired k.acquired k.ttl now exp)
    (hp : SatisfiesIV4Protects pw exp b prot) (hun : prot = false) (hb : b ≤ pw) :
    ¬ now < k.expiry := by
  intro hlive
  have := (protects_iff_live_prefix k now pw b exp prot he hp).mpr ⟨hlive, hb⟩
  rw [hun] at this
  cases this

/-! ## The bridge -/

/-- **Bridge to `I_L4`'s first three conjuncts.** For a step `t` that
    advances shard `s`'s boundary from `b` to `b'`:
    - `hcons`: GC checked `b' - 1` with `SatisfiesIL4AndIA4` and got
      eligible, against an NFS and an S3 watermark each at most the
      watermark of every derived view of `s` of that family, and an audit
      watermark at most `s`'s `auditW`, all at `t + 1`;
    - `hpin`: GC checked `b` against every live pin of `s` at `t + 1` with
      the view-pin kernel and found it unprotected;
    - `hinv`: every pin of `s` at `t + 1` has a prefix the old base has not
      passed. That is `I_L4`'s own pin conjunct, inductively, plus the rule
      that a new pin is taken at or above the base. -/
theorem bridge_I_L4_retention (E : Exec)
    (hcons : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ∃ wmN wmS wmA elig,
        SatisfiesIL4AndIA4 (((E.sys (t + 1)).shards s).b - 1) wmN wmS wmA elig ∧ elig = true ∧
        (∀ X ∈ (E.sys (t + 1)).derived, X.shard = s → wmN ≤ X.w ∨ wmS ≤ X.w) ∧
        wmA ≤ ((E.sys (t + 1)).shards s).auditW)
    (hpin : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ∀ p ∈ (E.sys (t + 1)).pins, p.shard = s →
        ∃ k : KPin, p.expiry = k.expiry ∧ ∃ exp prot,
          SatisfiesIV4Expired k.acquired k.ttl (E.sys (t + 1)).now exp ∧
          SatisfiesIV4Protects p.w exp ((E.sys t).shards s).b prot ∧ prot = false)
    (hinv : ∀ t s, ∀ p ∈ (E.sys (t + 1)).pins, p.shard = s → ((E.sys t).shards s).b ≤ p.w) :
    ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      (∀ X ∈ (E.sys (t + 1)).derived, X.shard = s →
          ((E.sys (t + 1)).shards s).b ≤ X.w) ∧
      (∀ p ∈ (E.sys (t + 1)).pins, p.shard = s → (E.sys (t + 1)).now < p.expiry →
          ((E.sys (t + 1)).shards s).b ≤ p.w) ∧
      ((E.sys (t + 1)).shards s).b ≤ ((E.sys (t + 1)).shards s).auditW := by
  intro t s hlt
  obtain ⟨wmN, wmS, wmA, elig, hk, he, hX, hA⟩ := hcons t s hlt
  obtain ⟨hN, hS, hAw⟩ := eligible_top_bounds _ wmN wmS wmA elig hk he
  refine ⟨?_, ?_, Nat.le_trans hAw hA⟩
  · intro X hXm hXs
    rcases hX X hXm hXs with h | h
    · exact Nat.le_trans hN h
    · exact Nat.le_trans hS h
  · intro p hp hps hlive
    obtain ⟨k, hk', exp, prot, hexp, hprot, hun⟩ := hpin t s hlt p hp hps
    rw [hk'] at hlive
    exact absurd hlive (gc_frozen_by_live_pin k _ _ _ exp prot hexp hprot hun (hinv t s p hp hps))

/-! ## Non-vacuity -/

/-- Consumers at 10, 12 and 11 admit folding through sequence 9: an
    advance to `b' = 10` is eligible, and 10 is at most each watermark. -/
theorem witness_advance :
    SatisfiesIL4AndIA4 9 10 12 11 true ∧ (10 ≤ 10 ∧ 10 ≤ 12 ∧ 10 ≤ 11) := by
  refine ⟨⟨⟨fun _ => ⟨by decide, by decide, by decide⟩, fun _ => rfl⟩, ?_⟩, by decide⟩
  intro h
  rcases h with h | h | h <;> exact absurd h (by decide)

/-- The finding, concretely: a pin acquired at 0 with TTL 5, prefix 20, is
    live at 3, and protects base 4. An advance from 4 is refused even though
    `I_L4` would allow any `b' ≤ 20`. -/
theorem witness_frozen :
    SatisfiesIV4Expired 0 5 3 false ∧ SatisfiesIV4Protects 20 false 4 true := by
  refine ⟨?_, ?_, ?_⟩
  · simp [SatisfiesIV4Expired]
  · intro h; cases h
  · simp

end Kiseki.Theorem.BridgeLogShardKernel
