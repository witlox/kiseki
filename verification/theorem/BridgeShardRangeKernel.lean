/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_shard_range_kernel`
  (`crates/kiseki-common/src/shard_range_kernel.rs`), ADR-033 §3a.

  **`I-L17`: bridged, conditional** (`bridge_I_L17`). A split cuts the range
  `[s, e)` of a shard at `m`. Two decisions must agree on every key:
  - *the cut*: every node gives the rows of the keys in `[m, e)` to the new
    shard and leaves the others (`GivenPart`, `give_rows`);
  - *the map*: `route_to_shard` answers a shard only if the key is in that
    shard's range, `[s, m)` or `[m, e)`.

  Both call `key_in_shard_range_bytes32`, which is `key_before` twice and
  `key_in_range`. The bridge derives from the kernel's predicates that a key
  the map sends to a half has its row in that half. It uses that the answers
  are functions of the two keys, and that the order is transitive, because
  the two places can have different ends (below). It does not use that the
  order is the numerical one. Replace either predicate by `True` and the
  proof fails.

  `split_halves_partition` adds that no key of the shard is without a half
  and none has two, wherever `m` is.

  Hypotheses, not kernel facts:
  - cut and map ask about one key, `word k`. The cut takes the token of the
    row's name and writes it into the row; the map takes the key of the
    request, which is made from the same name;
  - cut and map have one midpoint, which the control plane reserves and the
    log takes over;
  - the end that the log knows is not before the end in the map. It can be
    after it: a shard is made with the end of the key space as its end, or
    with the end that its parent's log knew;
  - `route_to_shard` first picks a shard by the starts of the ranges, which
    no kernel decides. What is used is that it answers no shard whose range
    does not have the key;
  - the rows at the cut are the parent's visible state there: every node
    gives them when its store holds the log up to the cut, and a write to
    the part that goes waits from the cut to the map;
  - a split touches no key of another shard;
  - `m` is not the end of the key space (`begin_split` refuses a midpoint
    that is not inside the range).

  The model retires the parent and makes two fresh shards. The code keeps
  the parent's id for the lower half, which is `low` here. The model's one
  step is the time from the cut to the map.

  **`I-L14`: bridged, conditional** (`bridge_I_L14`). A merge gives the whole
  range `[s, m)` of a shard to the one above it, which has `[m, e)`. The bridge
  derives from the same predicates that a key of either range is in `[s, e)`,
  so the map sends it to the shard that is left; that the cut gives every row
  of a key in `[s, m)`; and that no row that comes in has a key of the upper
  range, so none is replaced. Hypotheses, not kernel facts:
  - no row of the lower shard has a key outside its range;
  - the ranges are not empty and touch (`PrepareMerge` checks that they
    touch);
  - what the lower shard's log had up to the cut is what the other one takes
    at the join, and no write to the lower range is acknowledged from the cut
    to the map;
  - `route_to_shard` answers the shard whose range has the key.
  The model's one step is the change of the map: the upper shard goes on
  taking writes for its own range between the cut and that. The bridge says
  nothing about a node that is behind, nor about a write that is sent twice.
  The tests of the hydrator and of the log do.
  The code keeps the upper shard's id, which is `r` here as well as `up`.

  The predicates are restated byte-identical under `kernel-bridge-sync`
  markers.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeShardRangeKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_shard_range_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_shard_range_kernel SatisfiesIL17KeyBefore
def SatisfiesIL17KeyBefore (a0 a1 a2 a3 b0 b1 b2 b3 : Nat) (before : Bool) : Prop :=
  before = true ↔
    (a0 < b0 ∨ (a0 = b0 ∧ (a1 < b1 ∨ (a1 = b1 ∧ (a2 < b2 ∨ (a2 = b2 ∧ a3 < b3))))))

-- kernel-bridge-sync: inplace_shard_range_kernel SatisfiesIL17InRange
def SatisfiesIL17InRange (beforeStart beforeEnd toTheEnd ok : Bool) : Prop :=
  ok = true ↔ (beforeStart = false ∧ (toTheEnd = true ∨ beforeEnd = true))

/-- A 256-bit key as its four big-endian words. -/
structure Word4 where
  w0 : Nat
  w1 : Nat
  w2 : Nat
  w3 : Nat

/-- `key_before` answered `r` for the keys `a` and `b`. -/
def Before (a b : Word4) (r : Bool) : Prop :=
  SatisfiesIL17KeyBefore a.w0 a.w1 a.w2 a.w3 b.w0 b.w1 b.w2 b.w3 r

/-- `key_in_shard_range_bytes32` answered `ok` for the key `k` and the range
    from `s` to `e`: two calls of `key_before`, then `key_in_range`. -/
def InRange (k s e : Word4) (toTheEnd ok : Bool) : Prop :=
  ∃ bs be, Before k s bs ∧ Before k e be ∧ SatisfiesIL17InRange bs be toTheEnd ok

/-- The kernel's answer is a function of the two keys. -/
theorem before_unique {a b : Word4} {r r' : Bool} (h : Before a b r) (h' : Before a b r') :
    r = r' := by
  cases r with
  | true => exact (h'.mpr (h.mp rfl)).symm
  | false =>
    cases r' with
    | false => rfl
    | true => exact h.mpr (h'.mp rfl)

/-- What the lower half's range admits, the upper half's refuses. -/
theorem lower_is_not_upper {k s m e : Word4} {last ok : Bool}
    (hl : InRange k s m false true) (hu : InRange k m e last ok) : ok = false := by
  obtain ⟨_, bm, _, hbm, hin⟩ := hl
  obtain ⟨bm', _, hbm', _, hin'⟩ := hu
  have h1 : bm = true := (hin.mp rfl).2.resolve_left (fun h => nomatch h)
  have h2 : bm' = true := (before_unique hbm hbm').symm.trans h1
  cases ok with
  | false => rfl
  | true => exact absurd ((hin'.mp rfl).1.symm.trans h2) (fun h => nomatch h)

/-- How a split uses the kernel. `word k` is the key, `goes k` the cut's
    answer, `s`, `m`, `e` the range of the shard `r` in the map and its
    midpoint, `e'` the end that the shard's log knows. -/
def SplitByKernel (E : Exec) : Prop :=
  ∀ t retire fresh map' i, E.label t = .retopo retire fresh map' i → retire.length = 1 →
    ∃ (r low up : ShardId) (word : Key → Word4) (s m e e' : Word4)
      (last last' : Bool) (goes : Key → Bool),
      -- the log's end is the map's, or after it, or the end of the key space
      (last' = true ∨ (last = false ∧ (e = e' ∨ Before e e' true))) ∧
      -- the cut
      (∀ k, InRange (word k) m e' last' (goes k)) ∧
      (∀ k, (E.sys t).map k = r → goes k = true →
        ((E.sys (t + 1)).shards up).visible k = ((E.sys t).shards r).visible k) ∧
      (∀ k, (E.sys t).map k = r → goes k = false →
        ((E.sys (t + 1)).shards low).visible k = ((E.sys t).shards r).visible k) ∧
      -- the map
      (∀ k, (E.sys t).map k = r →
        ((E.sys (t + 1)).map k = low ∧ InRange (word k) s m false true) ∨
        ((E.sys (t + 1)).map k = up ∧ InRange (word k) m e last true)) ∧
      -- the other shards
      (∀ k, (E.sys t).map k ≠ r →
        (E.sys (t + 1)).map k = (E.sys t).map k ∧
        ((E.sys (t + 1)).shards ((E.sys t).map k)).visible k =
          ((E.sys t).shards ((E.sys t).map k)).visible k)

/-- One word of the order's transitivity. -/
theorem word_trans {a b c : Nat} {p q z : Prop} (hz : p → q → z)
    (h : a < b ∨ (a = b ∧ p)) (h' : b < c ∨ (b = c ∧ q)) : a < c ∨ (a = c ∧ z) := by
  cases h with
  | inl hab =>
    cases h' with
    | inl hbc => exact Or.inl (Nat.lt_trans hab hbc)
    | inr hbc => exact Or.inl (hbc.1 ▸ hab)
  | inr hab =>
    cases h' with
    | inl hbc => exact Or.inl (hab.1.symm ▸ hbc)
    | inr hbc => exact Or.inr ⟨hab.1.trans hbc.1, hz hab.2 hbc.2⟩

theorem before_trans {a b c : Word4} {r : Bool} (h : Before a b true) (h' : Before b c true)
    (hr : Before a c r) : r = true :=
  hr.mpr (word_trans (word_trans (word_trans Nat.lt_trans)) (h.mp rfl) (h'.mp rfl))

/-- What the upper half's range in the map admits, the cut gave to it. -/
theorem upper_is_given {k m e e' : Word4} {last last' ok : Bool}
    (hend : last' = true ∨ (last = false ∧ (e = e' ∨ Before e e' true)))
    (hu : InRange k m e last true) (hc : InRange k m e' last' ok) : ok = true := by
  obtain ⟨a, b, ha, hb, hin⟩ := hu
  obtain ⟨a', b', ha', hb', hin'⟩ := hc
  have h := hin.mp rfl
  refine hin'.mpr ⟨(before_unique ha ha').symm.trans h.1, ?_⟩
  cases hend with
  | inl hl => exact Or.inl hl
  | inr hr =>
    have hbt : b = true := h.2.resolve_left (fun h1 => nomatch hr.1.symm.trans h1)
    rw [hbt] at hb
    cases hr.2 with
    | inl he => rw [← he] at hb'; exact Or.inr (before_unique hb hb').symm
    | inr he => exact Or.inr (before_trans hb he hb')

/-- **Bridge to `I_L17`.** -/
theorem bridge_I_L17 (E : Exec) (h : SplitByKernel E) : I_L17 E := by
  intro t retire fresh map' i hl h1
  obtain ⟨r, low, up, word, s, m, e, e', last, last', goes, hend, hcut, hup, hlow, hmap, hrest⟩ :=
    h t retire fresh map' i hl h1
  funext k
  show ((E.sys t).shards ((E.sys t).map k)).visible k =
    ((E.sys (t + 1)).shards ((E.sys (t + 1)).map k)).visible k
  cases decEq ((E.sys t).map k) r with
  | isFalse hne =>
    have hr := hrest k hne
    rw [hr.1, hr.2]
  | isTrue he =>
    cases hmap k he with
    | inl hL => rw [hL.1, he, hlow k he (lower_is_not_upper hL.2 (hcut k))]
    | inr hU => rw [hU.1, he, hup k he (upper_is_given hend hU.2 (hcut k))]

/-! ## A merge (`I-L14`, ADR-034 §2a) -/

/-- The order answers about any two keys. -/
theorem before_total (a b : Word4) : ∃ r, Before a b r :=
  ⟨decide _, decide_eq_true_iff⟩

/-- How a merge uses the kernel. The shard `low` has `[s, m)` in the map and
    `up` has `[m, e)`; the one that is left is `r`. `goes k` is the cut's
    answer, for the range from `z` to the end of the key space, and `has k`
    says that `low` has a row of `k`. -/
def MergeByKernel (E : Exec) : Prop :=
  ∀ t retire fresh map' i, E.label t = .retopo retire fresh map' i → fresh.length = 1 →
    ∃ (low up r : ShardId) (word : Key → Word4) (z s m e e' : Word4)
      (last : Bool) (goes has : Key → Bool),
      -- the ranges are not empty, and the cut leaves nothing out
      Before s m true ∧ (last = true ∨ Before m e true) ∧ (z = s ∨ Before z s true) ∧
      -- the cut
      (∀ k, InRange (word k) z e' true (goes k)) ∧
      (∀ k, (E.sys t).map k = low → goes k = true →
        ((E.sys (t + 1)).shards r).visible k = ((E.sys t).shards low).visible k) ∧
      -- what comes in replaces nothing but rows of the same key
      (∀ k, has k = true → InRange (word k) s m false true) ∧
      (∀ k, (E.sys t).map k = up → has k = false →
        ((E.sys (t + 1)).shards r).visible k = ((E.sys t).shards up).visible k) ∧
      -- the map before, and after
      (∀ k, (E.sys t).map k = low → InRange (word k) s m false true) ∧
      (∀ k, (E.sys t).map k = up → InRange (word k) m e last true) ∧
      (∀ k, InRange (word k) s e last true → (E.sys (t + 1)).map k = r) ∧
      -- the other shards
      (∀ k, (E.sys t).map k ≠ low → (E.sys t).map k ≠ up →
        (E.sys (t + 1)).map k = (E.sys t).map k ∧
        ((E.sys (t + 1)).shards ((E.sys t).map k)).visible k =
          ((E.sys t).shards ((E.sys t).map k)).visible k)

/-- A key that is not before `b` is not before an earlier `a`. -/
theorem not_before_earlier {k a b : Word4} (hk : Before k b false) (hab : Before a b true) :
    Before k a false := by
  obtain ⟨r, hr⟩ := before_total k a
  cases r with
  | false => exact hr
  | true => exact absurd (before_trans hr hab hk) (fun h => nomatch h)

/-- The joined range has the keys of the lower one. -/
theorem lower_in_joined {k s m e : Word4} {last : Bool}
    (hme : last = true ∨ Before m e true) (h : InRange k s m false true) :
    InRange k s e last true := by
  obtain ⟨a, b, ha, hb, hin⟩ := h
  obtain ⟨be, hbe⟩ := before_total k e
  refine ⟨a, be, ha, hbe, ⟨fun _ => ⟨(hin.mp rfl).1, ?_⟩, fun _ => rfl⟩⟩
  have hbt : b = true := (hin.mp rfl).2.resolve_left (fun h => nomatch h)
  rw [hbt] at hb
  cases hme with
  | inl hl => exact Or.inl hl
  | inr he => exact Or.inr (before_trans hb he hbe)

/-- And those of the upper one. -/
theorem upper_in_joined {k s m e : Word4} {last : Bool}
    (hsm : Before s m true) (h : InRange k m e last true) : InRange k s e last true := by
  obtain ⟨a, b, ha, hb, hin⟩ := h
  have ha' := ha
  rw [(hin.mp rfl).1] at ha'
  exact ⟨false, b, not_before_earlier ha' hsm, hb,
    ⟨fun _ => ⟨rfl, (hin.mp rfl).2⟩, fun _ => rfl⟩⟩

/-- The cut gives every row of the lower shard. -/
theorem lower_is_given {k z s m e' : Word4} {ok : Bool}
    (hz : z = s ∨ Before z s true) (h : InRange k s m false true)
    (hc : InRange k z e' true ok) : ok = true := by
  obtain ⟨a, _, ha, _, hin⟩ := h
  obtain ⟨a', _, ha', _, hin'⟩ := hc
  rw [(hin.mp rfl).1] at ha
  refine hin'.mpr ⟨?_, Or.inl rfl⟩
  cases hz with
  | inl he => rw [he] at ha'; exact before_unique ha' ha
  | inr hb => exact before_unique ha' (not_before_earlier ha hb)

/-- **Bridge to `I_L14`.** -/
theorem bridge_I_L14 (E : Exec) (h : MergeByKernel E) : I_L14 E := by
  intro t retire fresh map' i hl h1
  obtain ⟨low, up, r, word, z, s, m, e, e', last, goes, has, hsm, hme, hz, hcut, hlow, hhas, hup,
    hml, hmu, hmap, hrest⟩ := h t retire fresh map' i hl h1
  funext k
  show ((E.sys t).shards ((E.sys t).map k)).visible k =
    ((E.sys (t + 1)).shards ((E.sys (t + 1)).map k)).visible k
  cases decEq ((E.sys t).map k) low with
  | isTrue he =>
    have hk := hml k he
    rw [hmap k (lower_in_joined hme hk), he, hlow k he (lower_is_given hz hk (hcut k))]
  | isFalse hnl =>
    cases decEq ((E.sys t).map k) up with
    | isTrue he =>
      have hk := hmu k he
      have hno : has k = false := by
        cases hh : has k with
        | false => rfl
        | true => exact absurd (lower_is_not_upper (hhas k hh) hk) (fun h => nomatch h)
      rw [hmap k (upper_in_joined hsm hk), he, hup k he hno]
    | isFalse hnu =>
      have hr := hrest k hnl hnu
      rw [hr.1, hr.2]

/-! ## No key is without a half -/

/-- A key of the shard is in exactly one half. -/
theorem split_halves_partition {k s m e : Word4} {last lo hi : Bool}
    (hk : InRange k s e last true)
    (hlo : InRange k s m false lo) (hhi : InRange k m e last hi) : lo = !hi := by
  obtain ⟨ks, ke, hks, hke, hin⟩ := hk
  obtain ⟨ks', km, hks', hkm, hinl⟩ := hlo
  obtain ⟨km', ke', hkm', hke', hinh⟩ := hhi
  have hs : ks' = false := (before_unique hks hks').symm.trans (hin.mp rfl).1
  rw [← before_unique hkm hkm', ← before_unique hke hke'] at hinh
  cases km with
  | true =>
    have h1 : lo = true := hinl.mpr ⟨hs, Or.inr rfl⟩
    cases hi with
    | false => exact h1
    | true => exact absurd (hinh.mp rfl).1 (fun h => nomatch h)
  | false =>
    have h1 : hi = true := hinh.mpr ⟨rfl, (hin.mp rfl).2⟩
    cases lo with
    | false => rw [h1]; rfl
    | true => exact (hinl.mp rfl).2.elim (fun h => nomatch h) (fun h => nomatch h)

end Kiseki.Theorem.BridgeShardRangeKernel
