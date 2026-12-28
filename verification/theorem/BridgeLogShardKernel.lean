/-
  Phase 24 step 2: kernel ⇒ lemma bridge for `I-L4`, from two Anneal units:
  - `inplace_log_shard_kernel` (`crates/kiseki-log/src/shard_kernel.rs`):
    `is_gc_eligible`-style consumer check `SatisfiesIL4AndIA4`;
  - `inplace_view_pin_kernel` (`crates/kiseki-common/src/view_pin_kernel.rs`):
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

  **`I-CS1`, ack conjunct (Phase 25), `bridge_I_CS1_ack_kernel`.** The
  intent coalescer acks iff `intent_quorum_met(durable, min_acks, voters)`.
  `DecoupledAckRaft`'s quorum invariant needs `|U| < 2 · minAcks`, which
  no code guaranteed: `KISEKI_MIN_ACKS` admitted a minority. If the
  module's ack threshold is a count the kernel accepts for the shard's
  voters, the kernel gives that conjunct, and the module's
  `bridge_I_CS1_ack` gives the ack conjunct of `I_CS1`. The rest of the
  quorum invariant (replica sets, live replicas, prefix logs) stays a
  hypothesis about the protocol. `I_CS1`'s POSIX read-after-sync conjunct
  has no kernel: `bridge_I_CS1_kernel` takes it as a named hypothesis.

  **`I-X3` (Phase 25), `bridge_I_X3`.** The watermark round proposes a
  prune boundary only if every voter's report admits it:
  `watermark_admits(candidate, current, voter_pos)`. So the boundary `b` only
  moves forward and never passes a voter's applied position; with positions
  monotone, `b ≤ pos v` holds for every voter at every step (induction).
  `I_X3`'s `cstore = κ_b` then follows from the storage abstraction
  `hstore`: a shard whose voters have all applied through `b` has
  composition store `κ_b`. That hypothesis is the map, not a kernel fact,
  and is recorded in the obligation row. Replace the kernel predicate by
  `True` and the induction fails.

  **`I-C2` (Phase 25, restated 2026-12-25), `bridge_I_C2_kernel`.** Every
  node frees its own copy of a chunk, after a look at the rows of all
  shards: each of them is absent or tombstoned, and a row is tombstoned only
  by `chunk_tombstones(refcount)` in the state machine. Two hypotheses say
  what the code does for it: `RowsCount` (the log counts what a shard's state
  names) and `SweepAsksEveryShard`. The first statement of this bridge spoke
  of one row, and a chunk with an object in another shard was lost under it
  (2026-12-23). The third hypothesis, for a write that is not in the log yet,
  is half of the lemma itself: that half rests on code and tests.

  **`I-V2` (2026-12-24), `bridge_I_V2`.** The hydrator applies an entry only
  if `hydrator_admits(applied, seq)`: the one that follows what its store
  holds. By induction every view is the fold of its log up to its watermark.
  That only the hydrator writes a view, and that a read is answered from a
  view, are hypotheses about the code. Replace the kernel predicate by
  `True` and the induction fails.

  **`I-L16` (2026-12-24), `bridge_I_L16`.** The state machine appends an
  intent only if `intent_enters(below_floor, in_log)`, and takes a batch only
  if each intent in it `intent_follows` the one before. The first gives "at
  most once", the second the order. The lemma's third line, that a retired
  shard has no intents, is a hypothesis: no kernel decides it.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers. The view-pin ones are imported from `BridgeViewPinKernel`.
-/
import BridgeViewPinKernel
import BridgeDecoupledAckRaft

namespace Kiseki.Theorem.BridgeLogShardKernel

open Kiseki.Theorem
open Kiseki.Theorem.BridgeViewPinKernel

/-! ## The kernel's predicate (copied from `inplace_log_shard_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_log_shard_kernel u64Max
def u64Max : Nat := 18446744073709551615

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIL3NextSeq
def SatisfiesIL3NextSeq (tip next : Nat) : Prop :=
  (tip < u64Max → next = tip + 1 ∧ tip < next) ∧
  (tip = u64Max → next = u64Max)

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIV2Admits
def SatisfiesIV2Admits (applied seq : Nat) (admits : Bool) : Prop :=
  admits = true ↔ seq = applied + 1

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIL16Follows
def SatisfiesIL16Follows (pm pl pn m l n : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (pm < m ∨ (pm = m ∧ (pl < l ∨ (pl = l ∧ pn < n))))

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIL16Enters
def SatisfiesIL16Enters (below inLog ok : Bool) : Prop :=
  ok = true ↔ (below = false ∧ inLog = false)

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesICS1IntentQuorum
def SatisfiesICS1IntentQuorum (durable minAcks voters : Nat) (met : Bool) : Prop :=
  met = true ↔ (minAcks ≤ durable ∧ (voters ≤ durable ∨ voters - durable < durable))

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIX3Admits
def SatisfiesIX3Admits (candidate current voterPos : Nat) (admits : Bool) : Prop :=
  admits = true ↔ (current < candidate ∧ candidate ≤ voterPos)

-- kernel-bridge-sync: inplace_log_shard_kernel SatisfiesIC2Tombstone
def SatisfiesIC2Tombstone (refcount : Nat) (tomb : Bool) : Prop :=
  tomb = true ↔ refcount = 0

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

/-! ## `I-CS1`: the intent quorum is a voter majority -/

/-- A count the kernel accepts for `v > 0` voters is a strict majority. -/
theorem intent_quorum_majority (k m v : Nat) (hv : 0 < v)
    (hk : SatisfiesICS1IntentQuorum k m v true) : v < k + k := by
  have h := (hk.mp rfl).2
  cases Nat.le_total v k with
  | inl hvk =>
    exact Nat.lt_of_le_of_lt hvk (Nat.lt_add_of_pos_right (Nat.lt_of_lt_of_le hv hvk))
  | inr hkv =>
    cases h with
    | inl hvk =>
      exact Nat.lt_of_le_of_lt hvk (Nat.lt_add_of_pos_right (Nat.lt_of_lt_of_le hv hvk))
    | inr hs =>
      rw [← Nat.sub_add_cancel hkv]
      exact Nat.add_lt_add_right hs k

open Kiseki.Protocols.DecoupledAckRaft (ShardProtocolState NoDup QuorumInv)

/-- `QuorumInv` without its majority conjunct: the protocol's part. -/
def QuorumRest (st : ShardProtocolState) : Prop :=
  NoDup st.universeReplicas ∧
  NoDup st.live ∧ (∀ r, r ∈ st.live → r ∈ st.universeReplicas) ∧
  st.minAcks ≤ st.live.length ∧
  (∀ p, p ∈ st.intents → NoDup p.2 ∧ (∀ r, r ∈ p.2 → r ∈ st.universeReplicas) ∧
      st.minAcks ≤ p.2.length ∧ p.1.chunks.all st.chunkDurable = true) ∧
  (∀ r, st.replicaLog r <+: st.committedLog)

/-- **`I-CS1`, ack conjunct**, with the majority from the kernel: the
    module's ack threshold is a count `intent_quorum_met` accepts for the
    shard's voters (`m` is the configured `min_acks`). -/
theorem bridge_I_CS1_ack_kernel (cfg : Cfg) (s0 : ShardId)
    (R : BridgeDecoupledAckRaft.Run) (m : Nat)
    (hv : 0 < R.st0.universeReplicas.length)
    (hk : SatisfiesICS1IntentQuorum R.st0.minAcks m R.st0.universeReplicas.length true)
    (hrest : QuorumRest R.st0) :
    ∀ t s d, (BridgeDecoupledAckRaft.toExec cfg s0 R).ack t s d → ∃ s',
      d.idem ∈ ((((BridgeDecoupledAckRaft.toExec cfg s0 R).sys (t + 1)).shards s').log ++
        (((BridgeDecoupledAckRaft.toExec cfg s0 R).sys (t + 1)).shards s').intents).map
          Delta.idem := by
  have hmaj := intent_quorum_majority _ _ _ hv hk
  obtain ⟨h1, h3, h4, h5, h6, h7⟩ := hrest
  exact BridgeDecoupledAckRaft.bridge_I_CS1_ack cfg s0 R ⟨h1, hmaj, h3, h4, h5, h6, h7⟩

/-- **`I-CS1`** from the kernel: the ack conjunct as above; the POSIX
    read-after-sync conjunct (`hposix`) is not a kernel decision. -/
theorem bridge_I_CS1_kernel (cfg : Cfg) (s0 : ShardId)
    (R : BridgeDecoupledAckRaft.Run) (m : Nat)
    (hv : 0 < R.st0.universeReplicas.length)
    (hk : SatisfiesICS1IntentQuorum R.st0.minAcks m R.st0.universeReplicas.length true)
    (hrest : QuorumRest R.st0)
    (hposix : ∀ t r w v, (BridgeDecoupledAckRaft.toExec cfg s0 R).label t = .read r →
      r.answer = .ok w v → r.surface = .posix →
      ∀ t₀, t₀ < t → ∀ s₀ d, (BridgeDecoupledAckRaft.toExec cfg s0 R).label t₀ = .ackSync s₀ d →
        ((BridgeDecoupledAckRaft.toExec cfg s0 R).sys t).map d.key =
            ((BridgeDecoupledAckRaft.toExec cfg s0 R).sys t).map r.key →
          ((BridgeDecoupledAckRaft.toExec cfg s0 R).sys t).covers
            (((BridgeDecoupledAckRaft.toExec cfg s0 R).sys t).map r.key) w d.idem) :
    I_CS1 (BridgeDecoupledAckRaft.toExec cfg s0 R) :=
  ⟨bridge_I_CS1_ack_kernel cfg s0 R m hv hk hrest, hposix⟩

/-! ## `I-X3`: the prune boundary never passes a voter that holds the base -/

/-- The boundary stays at or below the applied position of every voter in
    `held`: the voters whose positions bounded the last advance. A round
    leaves out a voter only after it was unreachable for the configured
    wait (GH #540), and then `held` is the others. -/
theorem boundary_below_voters (E : Exec) (held : Nat → ShardId → List Nat)
    (pos : Nat → ShardId → Nat → Nat)
    (h0 : ∀ s v, v ∈ held 0 s → ((E.sys 0).shards s).b ≤ pos 0 s v)
    (hmono : ∀ t s v, pos t s v ≤ pos (t + 1) s v)
    (hstep : ∀ t s, (((E.sys (t + 1)).shards s).b = ((E.sys t).shards s).b ∧
        ∀ v, v ∈ held (t + 1) s → v ∈ held t s) ∨
      ∀ v, v ∈ held (t + 1) s → SatisfiesIX3Admits ((E.sys (t + 1)).shards s).b
        ((E.sys t).shards s).b (pos t s v) true) :
    ∀ t s v, v ∈ held t s → ((E.sys t).shards s).b ≤ pos t s v := by
  intro t
  induction t with
  | zero => exact h0
  | succ n ih =>
    intro s v hv
    cases hstep n s with
    | inl hs =>
      rw [hs.1]
      exact Nat.le_trans (ih s v (hs.2 v hv)) (hmono n s v)
    | inr ha => exact Nat.le_trans (((ha v hv).mp rfl).2) (hmono n s v)

/-- `held` is a majority of `voters`: distinct, voters each, and enough. -/
def MajorityOf (maj : Nat) (voters held : List Nat) : Prop :=
  held.Nodup ∧ (∀ v, v ∈ held → v ∈ voters) ∧ maj ≤ held.length

/-- **`I-X3`** from the kernel, with the store abstraction `hstore`: a shard
    whose base is held by a majority of its voters, each applied through the
    boundary, has composition store `κ_b`.

    `hmaj` is a hypothesis at every step, and the shipped code answers for
    part of it: a round that leaves a voter out asks for the majority when it
    advances the boundary, and a drain asks for it before it promotes or
    removes a voter. Between those, that voters keep the store they had is
    assumed, as `hmono` already does. -/
theorem bridge_I_X3 (E : Exec) (voters held : Nat → ShardId → List Nat)
    (pos : Nat → ShardId → Nat → Nat)
    (h0 : ∀ s v, v ∈ held 0 s → ((E.sys 0).shards s).b ≤ pos 0 s v)
    (hmono : ∀ t s v, pos t s v ≤ pos (t + 1) s v)
    (hstep : ∀ t s, (((E.sys (t + 1)).shards s).b = ((E.sys t).shards s).b ∧
        ∀ v, v ∈ held (t + 1) s → v ∈ held t s) ∨
      ∀ v, v ∈ held (t + 1) s → SatisfiesIX3Admits ((E.sys (t + 1)).shards s).b
        ((E.sys t).shards s).b (pos t s v) true)
    (hmaj : ∀ t s, ((E.sys t).shards s).used = true →
      MajorityOf (E.cfg.maj (.shard s)) (voters t s) (held t s))
    (hstore : ∀ t s, ((E.sys t).shards s).used = true →
      MajorityOf (E.cfg.maj (.shard s)) (voters t s) (held t s) →
      (∀ v, v ∈ held t s → ((E.sys t).shards s).b ≤ pos t s v) →
        ((E.sys t).shards s).cstore = ((E.sys t).shards s).kappa) :
    I_X3 E :=
  fun t s hu => hstore t s hu (hmaj t s hu)
    (boundary_below_voters E held pos h0 hmono hstep t s)

/-! ## `I-L4` from the round's kernel (D27a = (a)) -/

/-- **`I-L4`** from `watermark_admits`, as the shipped round decides it.

    Under D27a = (a), a shard's derived views are the hydrators of its
    replica-holding members (voters and learners), each with its applied
    position as watermark. The leader's round advances `b` only when the
    kernel admits the new boundary against every member's reported
    position (`hstep`), and a reported position is at most the reporting
    member's view watermark after the step (`hderived`: reports lag the
    applied position). The other four conjuncts are named hypotheses
    rather than kernel results: no pin is live on the shipped path
    (`hpins`, D2: pins are unbuilt), the audit capture point bounds the
    boundary (`haudit`, D1), the advance is a quorum-committed proposal
    (`hquorum`), and the shard base is transferable (`htransfer`,
    ADR-040 §D6.2). `members t s` are the bounds of the round that took
    step `t`: every member it gathered and, when it left out a member that
    was unreachable for the configured wait (GH #540), one bound more for
    the members left out. That bound is the log's tip from before any
    confirmation they may still answer reads on was given; behind it their
    views serve nothing, so they are not in `derived` until they installed a
    shard base or caught up. A member added between the gather and the
    commit is not covered by `hstep`; it joins through the transferable
    base (`htransfer`), so `hderived` is assumed for it. -/
theorem bridge_I_L4_members (E : Exec) (members : Nat → ShardId → List Nat)
    (pos : Nat → ShardId → Nat → Nat)
    (hstep : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ∀ v, v ∈ members t s → SatisfiesIX3Admits ((E.sys (t + 1)).shards s).b
        ((E.sys t).shards s).b (pos t s v) true)
    (hderived : ∀ t s, ∀ X ∈ (E.sys (t + 1)).derived, X.shard = s →
      ∃ v, v ∈ members t s ∧ pos t s v ≤ X.w)
    (hpins : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ∀ p ∈ (E.sys (t + 1)).pins, p.shard ≠ s)
    (haudit : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ((E.sys (t + 1)).shards s).b ≤ ((E.sys (t + 1)).shards s).auditW)
    (hquorum : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      E.cfg.maj (.shard s) ≤ (E.sys (t + 1)).copies (.shard s))
    (htransfer : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ((E.sys (t + 1)).shards s).transferable = true) :
    I_L4 E := by
  intro t s hlt
  refine ⟨?_, ?_, haudit t s hlt, hquorum t s hlt, htransfer t s hlt⟩
  · intro X hX hXs
    obtain ⟨v, hv, hle⟩ := hderived t s X hX hXs
    exact Nat.le_trans ((hstep t s hlt v hv).mp rfl).2 hle
  · intro p hp hps _
    exact absurd hps (hpins t s hlt p hp)

/-- Non-vacuity: a member at 12 admits an advance from 7 to 10, and a
    view at 11 is then above the new boundary. -/
theorem witness_members_admit :
    SatisfiesIX3Admits 10 7 12 true ∧ 10 ≤ 11 := by
  refine ⟨?_, by decide⟩
  unfold SatisfiesIX3Admits
  exact ⟨fun _ => ⟨by decide, by decide⟩, fun _ => rfl⟩

/-! ## `I-V1` from the round's kernel (D27a = (a)) -/

/-- **`I-V1`** from `watermark_admits`, over the same members as `I-L4`.

    `derived` holds the hydrators that serve reads. A hydrator halted
    behind the boundary is not among them until it has installed a shard
    base. So a view at `t + 1` either continues a view of the same shard
    that was no further ahead, or enters at or above the boundary
    (`hkeep`; no assumption that a node's position never goes back, since
    a node that lost its store restarts at `0`). The boundary advances
    only when the kernel admits it against every member's reported
    position (`hstep`), which is at most the reporting member's watermark
    (`hderived`). `members t s` is read as in `bridge_I_L4_members`: a
    member left out of the round answers only from a view at or above the
    bound that stands for it.

    The model's `b` counts pruned deltas, and `kappa` folds that prefix.
    The shipped `gc_boundary` `G` is the first sequence kept, so `b` is
    `G - 1`. An admission of `G` against a member is then one of `G - 1`
    whenever the boundary moves, and a base installed at `p ≥ G - 1`
    enters at or above `b`. -/
theorem bridge_I_V1_members (E : Exec) (members : Nat → ShardId → List Nat)
    (pos : Nat → ShardId → Nat → Nat)
    (h0 : ∀ X ∈ (E.sys 0).derived, ((E.sys 0).shards X.shard).b ≤ X.w)
    (hstep : ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
      ∀ v, v ∈ members t s → SatisfiesIX3Admits ((E.sys (t + 1)).shards s).b
        ((E.sys t).shards s).b (pos t s v) true)
    (hderived : ∀ t s, ∀ X ∈ (E.sys (t + 1)).derived, X.shard = s →
      ∃ v, v ∈ members t s ∧ pos t s v ≤ X.w)
    (hkeep : ∀ t, ∀ X ∈ (E.sys (t + 1)).derived,
      (∃ Y ∈ (E.sys t).derived, Y.shard = X.shard ∧ Y.w ≤ X.w) ∨
        ((E.sys (t + 1)).shards X.shard).b ≤ X.w) :
    I_V1 E := by
  intro t
  induction t with
  | zero => exact h0
  | succ n ih =>
    intro X hX
    cases Nat.lt_or_ge ((E.sys n).shards X.shard).b
        ((E.sys (n + 1)).shards X.shard).b with
    | inl hlt =>
      obtain ⟨v, hv, hle⟩ := hderived n X.shard X hX rfl
      exact Nat.le_trans ((hstep n X.shard hlt v hv).mp rfl).2 hle
    | inr hge =>
      cases hkeep n X hX with
      | inl hY =>
        obtain ⟨Y, hYm, hYs, hYw⟩ := hY
        have hb := ih Y hYm
        rw [hYs] at hb
        exact Nat.le_trans hge (Nat.le_trans hb hYw)
      | inr hb => exact hb

/-! ## `I-C2`: a referenced chunk is never released -/

/-- The reference counts of the shards: `rows t s c` is what the row for `c`
    in shard `s` says at step `t`, 0 if there is none. -/
abbrev Rows := Nat → ShardId → ChunkId → Nat

/-- The count is not below what the shard's state names. The log's part
    (`apply_chunk_refs` counts a Create, `released_with` is what its removal
    gives up, once). -/
def RowsCount (E : Exec) (rows : Rows) : Prop :=
  ∀ t s c, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
    refsOf ((E.sys t).shards s).visible c → 0 < rows t s c

/-- A chunk goes only if the kernel's rule holds for its count in every shard
    in use. The sweep's part (`ReclaimSweep::run_once`): it asks all shards
    that the control plane's log has, after it has caught up with that log and
    with the leader of each. A chunk's id is the same in all of them. -/
def SweepAsksEveryShard (E : Exec) (rows : Rows) : Prop :=
  ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ∀ s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
      SatisfiesIC2Tombstone (rows t s c) true

/-- **`I-C2`** from the tombstone kernel, asked of every shard's row.
    `hintent` is not the kernel's, and it is half of the lemma: no row counts a
    write that is not in the log yet. The grace period carries it. What a write
    asked for within it is not freed, and a write that took longer asks again
    before it is acknowledged. -/
theorem bridge_I_C2_kernel (E : Exec) (rows : Rows) (hcount : RowsCount E rows)
    (hsweep : SweepAsksEveryShard E rows)
    (hintent : ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
      ¬ (E.sys t).refsIntent c) : I_C2 E := by
  intro t c hd hd'
  refine ⟨fun hr => ?_, hintent t c hd hd'⟩
  obtain ⟨s, hu, hn, hv⟩ := hr
  have h0 : rows t s c = 0 := (hsweep t c hd hd' s hu hn).mp rfl
  have hp := hcount t s c hu hn hv
  rw [h0] at hp
  exact Nat.lt_irrefl 0 hp

/-! ## `I-L3`: a committed delta is never changed, through a sequence-keyed log

The Raft apply (`state_machine.rs::append_delta_inner`) sets the tip to
`next_delta_sequence(tip)` and appends one delta keyed by it. As with
`I-A1`'s audit log (`BridgeAuditPolicyKernel`), the kernel gives an append
only below `u64::MAX`; at the maximum it returns the tip itself.

**Pruning is a named hypothesis.** The model's shard log is the logical log
`1..tip`. GC drops a prefix of the physical vector below the boundary `b`
(`I_L4`), and `hstep` reads the logical log, not the physical one: the map
`DeltaStore.abs` takes every sequence `1..tip`, pruned or not.

**A shard that a split makes is born, not appended to** (`state_machine.rs::birth`):
its tip goes from 0 to the cut in one step, and `1..cut` is what it takes over from
the shard that was split. `hstep` has that case of its own. Where nothing was
committed, nothing is changed. -/

/-- The production shape: deltas keyed by sequence `1..tip`. -/
structure DeltaStore where
  entry : Nat → Delta
  tip : Nat

/-- The map into a shard's logical log. -/
def DeltaStore.abs (s : DeltaStore) : List Delta :=
  (List.range s.tip).map (fun i => s.entry (i + 1))

/-- The apply: delta `d` at sequence `next`. -/
def DeltaStore.write (s : DeltaStore) (next : Nat) (d : Delta) : DeltaStore :=
  { entry := fun j => if j = next then d else s.entry j
    tip := max s.tip next }

/-- Below the maximum, an apply at the kernel's next sequence appends. -/
theorem apply_at_next_appends (s : DeltaStore) (next : Nat) (d : Delta)
    (hk : SatisfiesIL3NextSeq s.tip next) (hlt : s.tip < u64Max) :
    (s.write next d).abs = s.abs ++ [d] := by
  obtain ⟨hn, _⟩ := hk.1 hlt
  subst hn
  unfold DeltaStore.abs DeltaStore.write
  simp only [Nat.max_def, Nat.le_succ, ite_true]
  rw [List.range_succ, List.map_append]
  congr 1
  · apply List.map_congr_left
    intro i hi
    have : i < s.tip := List.mem_range.mp hi
    simp only [Nat.add_right_cancel_iff]
    simp [Nat.ne_of_lt this]
  · simp

/-- **Bridge to `I_L3`.** Hypothesis `hstep`: at every step each shard's
    logical log is the abstraction of a sequence-keyed store below the
    maximum, and the next step's is either the same store, or the store after
    one apply at the kernel's next sequence, or that of a shard which had no
    entry until now and is born with its log. -/
theorem bridge_I_L3 (E : Exec)
    (hstep : ∀ t s, ∃ st : DeltaStore, ((E.sys t).shards s).log = st.abs ∧ st.tip < u64Max ∧
      (((E.sys (t + 1)).shards s).log = st.abs ∨
        (∃ next d, SatisfiesIL3NextSeq st.tip next ∧
          ((E.sys (t + 1)).shards s).log = (st.write next d).abs) ∨
        st.tip = 0)) :
    I_L3 E := by
  intro t s
  obtain ⟨st, hs, hlt, hnext⟩ := hstep t s
  rcases hnext with h | ⟨next, d, hk, h⟩ | hborn
  · rw [hs, h]
    exact List.prefix_refl _
  · rw [hs, h, apply_at_next_appends st next d hk hlt]
    exact List.prefix_append _ _
  · have : st.abs = [] := by simp [DeltaStore.abs, hborn]
    rw [hs, this]
    exact List.nil_prefix

/-! ## `I-V2`: a view is the fold of its log up to its watermark

Under D27a = (a) a shard's views are the composition stores of the nodes that
hold it, each written by that node's hydrator (`hydrator.rs`,
`CompositionHydrator::poll`). For every entry of the log's answer the hydrator
asks `hydrator_admits(applied, seq)`, and stops at one that is refused. The
position and the rows are committed in one batch (`I-CP1`). -/

/-- What one poll does to a store at position `w` with content `σ`: it applies
    entries of the log, each admitted by the kernel. The entry at sequence
    `seq` is at place `seq - 1` (`I-L3`, `DeltaStore.abs`). -/
inductive Applied (L : List Delta) (w : Nat) (σ : State) : Nat → State → Prop
  | none : Applied L w σ w σ
  | next {w' : Nat} {σ' : State} (seq : Nat) (d : Delta) :
      Applied L w σ w' σ' → SatisfiesIV2Admits w' seq true → L[seq - 1]? = some d →
      Applied L w σ seq (apply σ' d)

/-- A poll takes the fold of a prefix to the fold of a longer one. This is
    where the kernel is needed: with a gap, `apply σ' d` is not the fold of
    `L.take seq`. -/
theorem applied_is_fold (init : State) (L : List Delta) (w w' : Nat) (σ σ' : State)
    (h : Applied L w σ w' σ') (hw : w ≤ L.length) (hσ : σ = fold init (L.take w)) :
    w' ≤ L.length ∧ σ' = fold init (L.take w') := by
  induction h with
  | none => exact ⟨hw, hσ⟩
  | next seq d _ hk hd ih =>
    obtain ⟨_, hc⟩ := ih
    have hs := hk.mp rfl
    subst hs
    rw [Nat.add_sub_cancel] at hd
    obtain ⟨hlt, _⟩ := List.getElem?_eq_some_iff.mp hd
    refine ⟨hlt, ?_⟩
    rw [List.take_add_one, hd, hc]
    unfold fold
    rw [List.foldl_append]
    rfl

/-- **Bridge to `I_V2`** from `hydrator_admits`.
    - `h3`: committed entries stay (`I-L3`).
    - `hinit`: the state a shard was created with stays, while a view of it
      exists.
    - `hview`: a view is new and empty but for that state, or it comes from a
      view of the same shard one step earlier by what a poll does. A store
      that installed a peer's base (ADR-040 §D6.2) comes from that peer's.
      So nothing but the hydrator writes a view, and an entry that it passes
      without a change is one that every node passes: it is read here as an
      entry that changes nothing.
    - `hread`: a read is answered from a view of the key's shard, at its
      watermark. In code: from the store, never from a row the node holds
      until the log has it.

    `hview` and `hread` are premises about the code, not consequences of the
    kernel; `hread` is most of the lemma's second half. Read with a key that
    is an object's id: which object a name leads to is decided by more than
    the entry itself (a name's perspective, a condition, a rename that touches
    two names), and `apply` has no such entries. So the lookup of a name is
    not covered. What the code does for it: every entry about a name is in
    the shard of the name's token, every later entry about an object in the
    shard of its Create (ADR-033 §6), and each node judges them in that
    shard's order.

    The one entry that nodes may read differently is a shredded
    tenant's: a node that applied it before the shred keeps rows that nobody
    can open. The map reads both as the tenant's data being gone, which is
    `I-K5`'s to show and not proved here. -/
theorem bridge_I_V2 (E : Exec) (h3 : I_L3 E)
    (hinit : ∀ t, ∀ Y ∈ (E.sys t).derived,
      ((E.sys (t + 1)).shards Y.shard).init = ((E.sys t).shards Y.shard).init)
    (hnew : ∀ X ∈ (E.sys 0).derived,
      X.w = 0 ∧ X.content = ((E.sys 0).shards X.shard).init)
    (hview : ∀ t, ∀ X ∈ (E.sys (t + 1)).derived,
      (X.w = 0 ∧ X.content = ((E.sys (t + 1)).shards X.shard).init) ∨
      ∃ Y ∈ (E.sys t).derived, Y.shard = X.shard ∧
        Applied ((E.sys (t + 1)).shards X.shard).log Y.w Y.content X.w X.content)
    (hread : ∀ t r w v, E.label t = .read r → r.answer = .ok w v →
      ∃ X ∈ (E.sys t).derived, X.shard = (E.sys t).map r.key ∧ X.w = w ∧
        v = X.content r.key) :
    I_V2 E := by
  have hfresh : ∀ (S : Shard) (X : Derived), X.w = 0 ∧ X.content = S.init →
      X.w ≤ S.log.length ∧ X.content = S.viewAt X.w := by
    intro S X h
    obtain ⟨hw, hc⟩ := h
    rw [hw, hc]
    exact ⟨Nat.zero_le _, rfl⟩
  have hall : ∀ t, ∀ X ∈ (E.sys t).derived,
      X.w ≤ ((E.sys t).shards X.shard).log.length ∧
      X.content = ((E.sys t).shards X.shard).viewAt X.w := by
    intro t
    induction t with
    | zero => exact fun X hX => hfresh _ X (hnew X hX)
    | succ n ih =>
      intro X hX
      rcases hview n X hX with h | ⟨Y, hY, hs, happ⟩
      · exact hfresh _ X h
      · obtain ⟨hw, hc⟩ := ih Y hY
        have hi := hinit n Y hY
        rw [hs] at hw hc hi
        obtain ⟨more, hlog⟩ := h3 n X.shard
        have hw' : Y.w ≤ ((E.sys (n + 1)).shards X.shard).log.length := by
          rw [← hlog, List.length_append]
          exact Nat.le_trans hw (Nat.le_add_right _ _)
        refine applied_is_fold _ _ _ _ _ _ happ hw' ?_
        rw [hc, hi, ← hlog, List.take_append_of_le_length hw]
        rfl
  refine ⟨hall, ?_⟩
  intro t r w v hl ha
  obtain ⟨X, hX, hs, hw, hv⟩ := hread t r w v hl ha
  obtain ⟨h1, h2⟩ := hall t X hX
  rw [hs, hw] at h1 h2
  exact ⟨h1, by rw [hv, h2]⟩

/-- Non-vacuity: a poll does apply two entries, and the kernel refuses the
    second one as the first. -/
theorem witness_applied (σ : State) (d d' : Delta) :
    Applied [d, d'] 0 σ 2 (apply (apply σ d) d') ∧ ¬ SatisfiesIV2Admits 0 2 true := by
  refine ⟨?_, ?_⟩
  · exact .next 2 d' (.next 1 d .none ⟨fun _ => rfl, fun _ => rfl⟩ rfl)
      ⟨fun _ => rfl, fun _ => rfl⟩ rfl
  · intro h
    exact absurd (h.mp rfl) (by decide)

/-! An execution that meets every hypothesis of `bridge_I_V2` with a view
that moves and a read that it answers. -/

def viewDelta : Delta := ⟨0, (0, 0), 0, 0, 0, [], false⟩

def viewCfg : Cfg where
  rf := fun _ => 1
  rf_pos := fun _ => Nat.le_refl 1
  backpressure := fun _ => false
  tenantExport := fun _ r => r

def viewSys (t : Nat) : Sys :=
  { now := t, shards := fun _ => { used := true, log := [viewDelta] }, map := fun _ => (0, 0),
    durable := fun _ => false, holds := [], pins := [],
    derived := [match t with
      | 0 => ⟨(0, 0), 0, State.empty⟩
      | _ + 1 => ⟨(0, 0), 1, apply State.empty viewDelta⟩],
    sysKeys := [], tenantKey := fun _ => .live, copies := fun _ => 1, cpLog := [], audit := [] }

def viewRead : Read :=
  ⟨0, (0, 0), 0, .object, none, 0, none, 0, .ok 1 (some viewDelta), true⟩

def viewExec : Exec :=
  ⟨viewCfg, viewSys, fun t => match t with | 1 => .read viewRead | _ => .noop⟩

theorem witness_I_V2 : I_V2 viewExec := by
  refine bridge_I_V2 viewExec (fun _ _ => List.prefix_refl _) (fun _ _ _ => rfl) ?_ ?_ ?_
  · intro X hX
    cases hX with
    | head => exact ⟨rfl, rfl⟩
    | tail _ h => cases h
  · intro t X hX
    cases hX with
    | tail _ h => cases h
    | head =>
      right
      cases t with
      | zero =>
        exact ⟨_, .head _, rfl, .next 1 viewDelta .none ⟨fun _ => rfl, fun _ => rfl⟩ rfl⟩
      | succ t => exact ⟨_, .head _, rfl, .none⟩
  · intro t r w v hl ha
    match t with
    | 0 => cases hl
    | 1 =>
      cases hl
      cases ha
      exact ⟨_, .head _, rfl, rfl, rfl⟩
    | t + 2 => cases hl

/-! ## `I-L16`: a write enters the log once, and a batch in its order

`state_machine.rs` applies a batch of intents only if every intent in it
`intent_follows` the one before (`LogCommand::IncorporateIntents`), and each of
them only if `intent_enters(below_floor, in_log)` (`Settled::enter`). -/

/-- A perspective sequence as the code has it. -/
structure Seq where
  ms : Nat
  logical : Nat
  node : Nat

/-- The order of the code's sequences (ADR-047 §1). -/
def Seq.before (a b : Seq) : Prop :=
  a.ms < b.ms ∨ (a.ms = b.ms ∧ (a.logical < b.logical ∨
    (a.logical = b.logical ∧ a.node < b.node)))

/-- Each intent of a batch follows the one before it, by the kernel. -/
def InOrder (seq : Delta → Seq) : List Delta → Prop
  | [] => True
  | [_] => True
  | a :: b :: l =>
    SatisfiesIL16Follows (seq a).ms (seq a).logical (seq a).node
      (seq b).ms (seq b).logical (seq b).node true ∧ InOrder seq (b :: l)

/-- Each delta enters behind the ones before it, by the kernel. A write that
    is in the log by then is `below` the settled floor or `inLog`, in the set
    above it: the floor takes a sequence out of the set only by passing it
    (`Settled::settle`). So both halves of the kernel are needed. -/
def Entered : List Delta → List Delta → Prop
  | _, [] => True
  | log, d :: l =>
    (∃ below inLog, SatisfiesIL16Enters below inLog true ∧
      (d.idem ∈ log.map Delta.idem → below = true ∨ inLog = true)) ∧ Entered (log ++ [d]) l

/-- The check of neighbours orders the whole batch. -/
theorem in_order_pairwise (seq : Delta → Seq)
    (hflat : ∀ a b : Delta, (seq a).before (seq b) → a.persp ≤ b.persp) :
    ∀ l, InOrder seq l → l.Pairwise (fun a b => a.persp ≤ b.persp)
  | [], _ => List.Pairwise.nil
  | [_], _ => List.Pairwise.cons (fun _ h => nomatch h) List.Pairwise.nil
  | a :: b :: l, h => by
    have ih := in_order_pairwise seq hflat (b :: l) h.2
    have hab : a.persp ≤ b.persp := hflat a b (h.1.mp rfl)
    refine List.Pairwise.cons ?_ ih
    intro x hx
    cases hx with
    | head => exact hab
    | tail _ hx => exact Nat.le_trans hab ((List.pairwise_cons.mp ih).1 x hx)

/-- What enters by the kernel is not there twice. -/
theorem entered_nodup : ∀ (batch log : List Delta), (log.map Delta.idem).Nodup →
    Entered log batch → ((log ++ batch).map Delta.idem).Nodup
  | [], log, h, _ => by rw [List.append_nil]; exact h
  | d :: l, log, h, he => by
    obtain ⟨⟨below, inLog, hk, hin⟩, hrest⟩ := he
    have hnew : d.idem ∉ log.map Delta.idem := fun hm =>
      match hin hm with
      | Or.inl h => Bool.noConfusion (h.symm.trans (hk.mp rfl).1)
      | Or.inr h => Bool.noConfusion (h.symm.trans (hk.mp rfl).2)
    have h' : ((log ++ [d]).map Delta.idem).Nodup := by
      rw [List.map_append]
      refine List.nodup_append.mpr ⟨h, List.nodup_cons.mpr ⟨(fun hx => nomatch hx), List.nodup_nil⟩, ?_⟩
      intro a ha b hb hab
      have hb' : b = d.idem := List.mem_singleton.mp hb
      exact hnew (hb' ▸ hab ▸ ha)
    have := entered_nodup l (log ++ [d]) h' hrest
    rw [List.append_assoc] at this
    exact this

/-- **Bridge to `I_L16`** from `intent_enters` and `intent_follows`.
    - `hflat`: `persp` is the code's triple, flattened in its order.
    - `h0`: a shard begins without a write that is there twice.
    - `hstep`: whatever a step appends enters by the kernel. An incorporation
      appends a part of the batch that was `sent`, in its order, and that
      batch is in order by the kernel. That a write in the log is below the
      floor or in the set is part of this premise: it is how `settled.rs`
      keeps its two fields, and no kernel says it.
    - `hretired`: a retired shard has no intents. **Not the kernel's.** What
      stands for it: a merge cuts the lower shard only once its voters
      acknowledge nothing more for the range and the log has what they held
      (`Cutting::due`, `verification/mutants/I-L14-*`).

    `hstep` reads `idem` as what `in_log` looks at, the perspective sequence:
    one per request (G49). The kernel decides for an intent and for an append
    that the server may send again (`Once`: an NFS flush, rename, removal).
    Any other synchronous append (`AppendDelta`, `ChunkAndDelta`) has no
    sequence, so for it `hstep` is a premise about its sender. Forwarding
    does not send again what was proposed (`propose_as_leader`,
    `verification/mutants/I-C2-proposed-and-then-forwarded.patch`). A failed
    namespace creation, a delete by id that a shard could not judge, and a
    move by the slab compactor can be sent again: one more entry, which gives
    up nothing a second time. An entry that a shard could not judge, because
    the key had gone to another one, is in its log too. The change goes on
    under another sequence, so here it is another write. -/
theorem bridge_I_L16 (E : Exec) (seq : Delta → Seq)
    (hflat : ∀ a b : Delta, (seq a).before (seq b) → a.persp ≤ b.persp)
    (h0 : ∀ s, (((E.sys 0).shards s).log.map Delta.idem).Nodup)
    (hstep : ∀ t s, ∃ sent batch,
      ((E.sys (t + 1)).shards s).log = ((E.sys t).shards s).log ++ batch ∧
      Entered ((E.sys t).shards s).log batch ∧
      (E.label t = .incorporate s → InOrder seq sent ∧ batch.Sublist sent))
    (hretired : ∀ t s, ((E.sys t).shards s).retired = true →
      ((E.sys t).shards s).intents = []) :
    I_L16 E := by
  refine ⟨?_, ?_, hretired⟩
  · intro t s
    induction t with
    | zero => exact h0 s
    | succ t ih =>
      obtain ⟨_, batch, hlog, hent, _⟩ := hstep t s
      rw [hlog]
      exact entered_nodup batch _ ih hent
  · intro t s hl
    obtain ⟨sent, batch, hlog, _, hord⟩ := hstep t s
    rw [hlog, List.drop_left]
    exact List.Pairwise.sublist (hord hl).2 (in_order_pairwise seq hflat sent (hord hl).1)

/-- The premises can be met by a batch that changes the log, and a batch out
    of order or with a second copy does not meet them, whether the first copy
    is in the set or below the floor. -/
theorem witness_incorporation :
    let d : Nat → Delta := fun i => ⟨i, (0, i), 0, i, 0, [], false⟩
    let seq : Delta → Seq := fun x => ⟨x.persp, 0, 0⟩
    (Entered [d 1] [d 2, d 3] ∧ InOrder seq [d 2, d 3]) ∧
      ¬ InOrder seq [d 3, d 2] ∧ ¬ Entered [d 1] [d 1] := by
  refine ⟨⟨⟨⟨false, false, by simp [SatisfiesIL16Enters], by decide⟩,
    ⟨false, false, by simp [SatisfiesIL16Enters], by decide⟩, trivial⟩, ?_⟩, ?_, ?_⟩
  · exact ⟨by simp [SatisfiesIL16Follows], trivial⟩
  · intro h
    have := h.1.mp rfl
    revert this
    decide
  · intro h
    obtain ⟨⟨_, _, hk, hin⟩, _⟩ := h
    cases hin (by decide) with
    | inl h => exact Bool.noConfusion (h.symm.trans (hk.mp rfl).1)
    | inr h => exact Bool.noConfusion (h.symm.trans (hk.mp rfl).2)

end Kiseki.Theorem.BridgeLogShardKernel
