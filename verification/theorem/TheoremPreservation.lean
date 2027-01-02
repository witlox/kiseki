/-
  Every step of the reference system preserves `Inv`, inside the failure
  model (Phase 23a).
-/
import TheoremInvariant

namespace Kiseki.Theorem

-- The step proofs share one simp set across cases; not every case uses every lemma.
set_option linter.unusedSimpArgs false

/-! ## Frame: steps that leave shards, map, derived stores and pins alone -/

theorem refsLive_of_frame {S S' : Sys} (hsh : S'.shards = S.shards)
    (hpins : S'.pins = S.pins) (hnow : S.now ≤ S'.now) {c : ChunkId} :
    S'.refsLive c → S.refsLive c := by
  rintro ⟨s, w, hl, hr⟩
  refine ⟨s, w, ?_, by rw [hsh] at hr; exact hr⟩
  rcases hl with ⟨h1, h2, h3⟩ | ⟨p, hp, h1, h2, h3⟩
  · left; rw [hsh] at h1 h2 h3; exact ⟨h1, h2, h3⟩
  · right; rw [hpins] at hp; exact ⟨p, hp, h1, h2, by omega⟩

theorem inv_frame {cfg : Cfg} {τ υ : Nat} {S S' : Sys} (h : Inv cfg τ S)
    (hsh : S'.shards = S.shards) (hmap : S'.map = S.map) (hder : S'.derived = S.derived)
    (hpins : S'.pins = S.pins) (hnow : S.now ≤ S'.now)
    (hdur : ∀ c, S.refsLive c ∨ S.refsIntent c → S'.durable c = true)
    (hcop : ∀ g, cfg.quorum υ g S')
    (hkeys : ∀ s, ∀ d ∈ (S.shards s).log ++ (S.shards s).intents,
      S'.tenantKey d.key.1 = .live → d.epoch ∈ S'.sysKeys) : Inv cfg υ S' where
  shard := by rw [hsh]; exact h.shard
  mapLive := by rw [hsh, hmap]; exact h.mapLive
  inhLogged := by rw [hsh]; exact h.inhLogged
  derived := by rw [hsh, hder]; exact h.derived
  pins := by rw [hsh, hpins]; exact h.pins
  chunks := fun c hc => hdur c (by
    rcases hc with hc | ⟨s, d, hd, hc⟩
    · exact Or.inl (refsLive_of_frame hsh hpins hnow hc)
    · exact Or.inr ⟨s, d, by rw [hsh] at hd; exact hd, hc⟩)
  copies := hcop
  keys := by rw [hsh]; exact hkeys

/-! ## Shards whose log grows by `ds` -/

/-- Shard `s` is replaced by one with the same creation state, flags and a
    log extended by `ds`; every other shard, the pins and the clock are as
    before. Then whatever is live afterwards was live before, or is
    referenced by `ds`. -/
theorem refsLive_extend {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId} {ds : List Delta}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hused : (S'.shards s).used = (S.shards s).used)
    (hret : (S'.shards s).retired = (S.shards s).retired)
    (hinit : (S'.shards s).init = (S.shards s).init)
    (hlog : (S'.shards s).log = (S.shards s).log ++ ds)
    (hpins : S'.pins = S.pins) (hnow : S'.now = S.now) {c : ChunkId} :
    S'.refsLive c → S.refsLive c ∨ ∃ d ∈ ds, c ∈ d.refs := by
  rintro ⟨x, w, hl, hr⟩
  by_cases hx : x = s
  · subst hx
    rcases hl with ⟨hu, hrt, hw⟩ | ⟨p, hp, hps, hpw, hpe⟩
    · have hv : (S'.shards x).viewAt w =
          fold ((S.shards x).viewAt (S.shards x).log.length) ds := by
        unfold Shard.viewAt
        rw [hw, hinit, hlog, List.take_length, List.take_length, fold_append]
      rw [hv] at hr
      rcases refsOf_fold hr with h1 | h1
      · left
        exact ⟨x, _, Or.inl ⟨hused ▸ hu, hret ▸ hrt, rfl⟩, h1⟩
      · exact Or.inr h1
    · rw [hpins] at hp
      have hle := (h.pins p hp).2
      rw [hps] at hle
      have hv : (S'.shards x).viewAt w = (S.shards x).viewAt w := by
        unfold Shard.viewAt
        rw [hinit, hlog, List.take_append_of_le_length (hpw ▸ hle)]
      rw [hv] at hr
      left
      exact ⟨x, w, Or.inr ⟨p, hp, hps, hpw, hnow ▸ hpe⟩, hr⟩
  · left
    refine ⟨x, w, ?_, by rw [hother x hx] at hr; exact hr⟩
    rcases hl with ⟨a, b, c⟩ | ⟨p, hp, hps, hpw, hpe⟩
    · left; rw [hother x hx] at a b c; exact ⟨a, b, c⟩
    · right; exact ⟨p, hpins ▸ hp, hps, hpw, hnow ▸ hpe⟩

/-- Derived stores survive a log extension of shard `s` whose boundary does
    not pass them. -/
theorem derived_extend {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId} {ds : List Delta}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hused : (S'.shards s).used = (S.shards s).used)
    (hinit : (S'.shards s).init = (S.shards s).init)
    (hlog : (S'.shards s).log = (S.shards s).log ++ ds)
    (hb : ∀ X ∈ S.derived, X.shard = s → (S'.shards s).b ≤ X.w)
    (hder : S'.derived = S.derived) :
    ∀ X ∈ S'.derived, (S'.shards X.shard).used = true ∧ (S'.shards X.shard).b ≤ X.w ∧
      X.w ≤ (S'.shards X.shard).log.length ∧
      X.content = (S'.shards X.shard).viewAt X.w := by
  intro X hX
  rw [hder] at hX
  obtain ⟨hu, hbX, hwX, hcX⟩ := h.derived X hX
  by_cases hx : X.shard = s
  · rw [hx] at hu hbX hwX hcX ⊢
    refine ⟨hused ▸ hu, hb X hX hx, ?_, ?_⟩
    · rw [hlog, List.length_append]; omega
    · rw [hcX]; unfold Shard.viewAt; rw [hinit, hlog, List.take_append_of_le_length hwX]
  · rw [hother _ hx]; exact ⟨hu, hbX, hwX, hcX⟩

theorem pins_extend {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId} {ds : List Delta}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hused : (S'.shards s).used = (S.shards s).used)
    (hlog : (S'.shards s).log = (S.shards s).log ++ ds)
    (hpins : S'.pins = S.pins) :
    ∀ p ∈ S'.pins, (S'.shards p.shard).used = true ∧
      p.w ≤ (S'.shards p.shard).log.length := by
  intro p hp
  rw [hpins] at hp
  obtain ⟨hu, hw⟩ := h.pins p hp
  by_cases hx : p.shard = s
  · rw [hx] at hu hw ⊢
    refine ⟨hused ▸ hu, ?_⟩
    rw [hlog, List.length_append]; omega
  · rw [hother _ hx]; exact ⟨hu, hw⟩

theorem mapLive_extend {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hused : (S'.shards s).used = (S.shards s).used)
    (hret : (S'.shards s).retired = (S.shards s).retired)
    (hmap : S'.map = S.map) :
    ∀ k, (S'.shards (S'.map k)).used = true ∧ (S'.shards (S'.map k)).retired = false ∧
      (S'.map k).1 = k.1 := by
  intro k
  rw [hmap]
  obtain ⟨a, b, c⟩ := h.mapLive k
  by_cases hx : S.map k = s
  · rw [hx] at a b ⊢; exact ⟨hused ▸ a, hret ▸ b, hx ▸ c⟩
  · rw [hother _ hx]; exact ⟨a, b, c⟩

theorem inhLogged_extend {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId} {ds : List Delta}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hinh : (S'.shards s).inherited = (S.shards s).inherited)
    (hlog : (S'.shards s).log = (S.shards s).log ++ ds) :
    ∀ x, ∀ id ∈ (S'.shards x).inherited, ∃ s', id ∈ (S'.shards s').log.map Delta.idem := by
  have grow : ∀ y id, id ∈ (S.shards y).log.map Delta.idem →
      id ∈ (S'.shards y).log.map Delta.idem := by
    intro y id hy
    by_cases hy' : y = s
    · rw [hy'] at hy ⊢; rw [hlog, List.map_append]; exact List.mem_append_left _ hy
    · rw [hother _ hy']; exact hy
  intro x id hid
  have hid' : id ∈ (S.shards x).inherited := by
    by_cases hx : x = s
    · rw [hx] at hid ⊢; rw [hinh] at hid; exact hid
    · rw [hother _ hx] at hid; exact hid
  obtain ⟨s', hs'⟩ := h.inhLogged x id hid'
  exact ⟨s', grow s' id hs'⟩

/-! ## One shard changes -/

/-- A step that changes only shard `s` (and possibly the audit log, the
    clock-free bookkeeping) preserves `Inv`, given the new shard's own
    invariant and what its new entries reference. -/
theorem inv_shardStep {cfg : Cfg} {τ : Nat} {S S' : Sys} {s : ShardId} {ds : List Delta}
    (h : Inv cfg τ S)
    (hother : ∀ x, x ≠ s → S'.shards x = S.shards x)
    (hmap : S'.map = S.map) (hder : S'.derived = S.derived) (hpins : S'.pins = S.pins)
    (hnow : S'.now = S.now) (hdurE : S'.durable = S.durable)
    (hkeysE : S'.sysKeys = S.sysKeys) (htk : S'.tenantKey = S.tenantKey)
    (hcop : S'.copies = S.copies)
    (hsi : ShardInv (S'.shards s))
    (hused : (S'.shards s).used = (S.shards s).used)
    (hret : (S'.shards s).retired = (S.shards s).retired)
    (hinit : (S'.shards s).init = (S.shards s).init)
    (hinh : (S'.shards s).inherited = (S.shards s).inherited)
    (hlog : (S'.shards s).log = (S.shards s).log ++ ds)
    (hb : ∀ X ∈ S.derived, X.shard = s → (S'.shards s).b ≤ X.w)
    (hdsDur : ∀ d ∈ ds, ∀ c ∈ d.refs, S.durable c = true)
    (hintDur : ∀ d ∈ (S'.shards s).intents, ∀ c ∈ d.refs, S.durable c = true)
    (hkeyS : ∀ d ∈ (S'.shards s).log ++ (S'.shards s).intents,
      S.tenantKey d.key.1 = .live → d.epoch ∈ S.sysKeys)
    (hcopO : S'.copiesOut = S.copiesOut := by rfl) : Inv cfg τ S' where
  shard := fun x => by
    by_cases hx : x = s
    · rw [hx]; exact hsi
    · rw [hother x hx]; exact h.shard x
  mapLive := mapLive_extend h hother hused hret hmap
  inhLogged := inhLogged_extend h hother hinh hlog
  derived := derived_extend h hother hused hinit hlog hb hder
  pins := pins_extend h hother hused hlog hpins
  chunks := fun c hc => by
    rw [hdurE]
    rcases hc with hc | ⟨x, d, hd, hcd⟩
    · rcases refsLive_extend h hother hused hret hinit hlog hpins hnow hc with h1 | ⟨d, hd, hcd⟩
      · exact h.chunks c (Or.inl h1)
      · exact hdsDur d hd c hcd
    · by_cases hx : x = s
      · rw [hx] at hd; exact hintDur d hd c hcd
      · rw [hother x hx] at hd; exact h.chunks c (Or.inr ⟨x, d, hd, hcd⟩)
  copies := fun g => Cfg.quorum_frame hcop hcopO (h.copies g)
  keys := fun x d hd hl => by
    rw [hkeysE]; rw [htk] at hl
    by_cases hx : x = s
    · rw [hx] at hd; exact hkeyS d hd hl
    · rw [hother x hx] at hd; exact h.keys x d hd hl

theorem nodup_snoc {l : List Nat} {a : Nat} (hl : l.Nodup) (ha : a ∉ l) :
    (l ++ [a]).Nodup := by
  rw [List.nodup_append]
  refine ⟨hl, by simp, ?_⟩
  intro x hx y hy hxy
  rw [List.mem_singleton] at hy
  subst hy; subst hxy
  exact ha hx

theorem not_mem_truth {sh : Shard} {id : Nat} (h : id ∉ sh.truthIdems) :
    id ∉ sh.inherited ∧ id ∉ (sh.log ++ sh.intents).map Delta.idem := by
  unfold Shard.truthIdems at h
  exact ⟨fun h' => h (List.mem_append_left _ h'), fun h' => h (List.mem_append_right _ h')⟩

theorem kappa_append {sh : Shard} (hb : sh.b ≤ sh.log.length) (ds : List Delta) :
    fold sh.init ((sh.log ++ ds).take sh.b) = sh.kappa := by
  unfold Shard.kappa; rw [List.take_append_of_le_length hb]

/-- `List.take_add`, proved constructively: core's version depends on
    `Classical.choice`, which the proof audit does not admit. -/
theorem take_add_c {α : Type} (l : List α) (i j : Nat) :
    l.take (i + j) = l.take i ++ (l.drop i).take j := by
  induction i generalizing l with
  | zero => simp
  | succ i ih =>
    cases l with
    | nil => simp
    | cons a l =>
      rw [Nat.succ_add]
      simp only [List.take_succ_cons, List.drop_succ_cons, List.cons_append]
      rw [ih]

theorem pruneTo_refine {sh : Shard} (hr : sh.cstore = sh.kappa) {b' : Nat} (hb : sh.b ≤ b') :
    (sh.pruneTo b').cstore = (sh.pruneTo b').kappa := by
  unfold Shard.pruneTo Shard.kappa; dsimp only
  rw [hr]; unfold Shard.kappa
  rw [← fold_append, ← take_add_c, Nat.add_sub_cancel' hb]

/-- The shard after an acknowledged new intent. -/
theorem shardInv_ackIntent {sh : Shard} (si : ShardInv sh) (hu : sh.used = true)
    (hr : sh.retired = false) {d : Delta} (hn : d.idem ∉ sh.truthIdems) :
    ShardInv { sh with intents := sh.intents ++ [d] } where
  unused := fun h => by simp [hu] at h
  refine := fun _ => si.refine hu
  retired := fun h => by simp [hr] at h
  nodup := by
    have := (not_mem_truth hn).2
    have e : (sh.log ++ (sh.intents ++ [d])).map Delta.idem =
        (sh.log ++ sh.intents).map Delta.idem ++ [d.idem] := by simp
    rw [e]; exact nodup_snoc si.nodup this
  inhFresh := fun id hid hm => by
    have e : (sh.log ++ (sh.intents ++ [d])).map Delta.idem =
        (sh.log ++ sh.intents).map Delta.idem ++ [d.idem] := by simp
    rw [e, List.mem_append, List.mem_singleton] at hm
    rcases hm with hm | hm
    · exact si.inhFresh id hid hm
    · subst hm; exact (not_mem_truth hn).1 hid
  replicas := si.replicas
  bLen := si.bLen
  auditLen := si.auditLen
  transferable := si.transferable

/-- The shard after a synchronous POSIX append. -/
theorem shardInv_ackSync {sh : Shard} (si : ShardInv sh) (hu : sh.used = true)
    (hr : sh.retired = false) (hi : sh.intents = []) {d : Delta}
    (hn : d.idem ∉ sh.truthIdems) : ShardInv (sh.appendLog [d]) where
  unused := fun h => by simp [Shard.appendLog, hu] at h
  refine := fun _ => by
    unfold Shard.appendLog Shard.kappa; dsimp only
    rw [List.take_append_of_le_length si.bLen]; exact si.refine hu
  retired := fun h => by simp [Shard.appendLog, hr] at h
  nodup := by
    have := (not_mem_truth hn).2
    have e : ((sh.appendLog [d]).log ++ (sh.appendLog [d]).intents).map Delta.idem =
        (sh.log ++ sh.intents).map Delta.idem ++ [d.idem] := by
      simp [Shard.appendLog, hi]
    rw [e]; exact nodup_snoc si.nodup this
  inhFresh := fun id hid hm => by
    have e : ((sh.appendLog [d]).log ++ (sh.appendLog [d]).intents).map Delta.idem =
        (sh.log ++ sh.intents).map Delta.idem ++ [d.idem] := by
      simp [Shard.appendLog, hi]
    have hid' : id ∈ sh.inherited := hid
    rw [e, List.mem_append, List.mem_singleton] at hm
    rcases hm with hm | hm
    · exact si.inhFresh id hid' hm
    · subst hm; exact (not_mem_truth hn).1 hid'
  replicas := fun r hr' => by
    simp only [Shard.appendLog, List.mem_map] at hr'
    obtain ⟨_, _, e⟩ := hr'
    exact e.symm
  bLen := by simp only [Shard.appendLog, List.length_append]; have := si.bLen; omega
  auditLen := by simp only [Shard.appendLog, List.length_append]; have := si.auditLen; omega
  transferable := si.transferable

theorem perm_sortP (l : List Delta) : (sortP l).Perm l := List.mergeSort_perm _ _

/-- The shard after incorporation. -/
theorem shardInv_incorporate {sh : Shard} (si : ShardInv sh) (hu : sh.used = true) :
    ShardInv { sh.appendLog (sortP sh.intents) with intents := [] } where
  unused := fun h => by simp [Shard.appendLog, hu] at h
  refine := fun _ => by
    unfold Shard.appendLog Shard.kappa; dsimp only
    rw [List.take_append_of_le_length si.bLen]; exact si.refine hu
  retired := fun _ => rfl
  nodup := by
    have hp : ((sh.log ++ sortP sh.intents ++ []).map Delta.idem).Perm
        ((sh.log ++ sh.intents).map Delta.idem) := by
      rw [List.append_nil]
      exact ((perm_sortP sh.intents).append_left sh.log).map _
    exact hp.nodup_iff.2 si.nodup
  inhFresh := fun id hid hm => by
    have hp : ((sh.log ++ sortP sh.intents ++ []).map Delta.idem).Perm
        ((sh.log ++ sh.intents).map Delta.idem) := by
      rw [List.append_nil]
      exact ((perm_sortP sh.intents).append_left sh.log).map _
    exact si.inhFresh id hid (hp.mem_iff.1 hm)
  replicas := fun r hr' => by
    simp only [Shard.appendLog, List.mem_map] at hr'
    obtain ⟨_, _, e⟩ := hr'
    exact e.symm
  bLen := by simp only [Shard.appendLog, List.length_append]; have := si.bLen; omega
  auditLen := by simp only [Shard.appendLog, List.length_append]; have := si.auditLen; omega
  transferable := si.transferable

theorem shardInv_auditW {sh : Shard} (si : ShardInv sh) {w : Nat} (hw : w ≤ sh.log.length) :
    ShardInv { sh with auditW := w } where
  unused := si.unused
  refine := si.refine
  retired := si.retired
  nodup := si.nodup
  inhFresh := si.inhFresh
  replicas := si.replicas
  bLen := si.bLen
  auditLen := hw
  transferable := si.transferable

theorem shardInv_pruneTo {sh : Shard} (si : ShardInv sh) (hu : sh.used = true) {b' : Nat}
    (hb : sh.b ≤ b') (hb' : b' ≤ sh.log.length) : ShardInv (sh.pruneTo b') where
  unused := fun h => by simp [Shard.pruneTo, hu] at h
  refine := fun _ => pruneTo_refine (si.refine hu) hb
  retired := si.retired
  nodup := si.nodup
  inhFresh := si.inhFresh
  replicas := si.replicas
  bLen := hb'
  auditLen := si.auditLen
  transferable := si.transferable

/-! ## Split and merge -/

section Retopo

variable {cfg : Cfg} {τ : Nat} {S : Sys} {retire fresh : List ShardId} {map' : Key → ShardId} {id : Nat}

/-- The shard a split or merge creates. -/
def freshShard (S : Sys) (retire : List ShardId) (map' : Key → ShardId) (x : ShardId) : Shard :=
  { used := true, init := restrict S map' x,
    inherited := (retire.map (fun s => (S.shards s).inherited ++
      (S.shards s).log.map Delta.idem)).flatten,
    cstore := restrict S map' x, replicas := [[]] }

theorem retopo_shards (x : ShardId) :
    (S.retopo cfg τ retire fresh map' id).shards x =
      if x ∈ fresh then freshShard S retire map' x
      else if x ∈ retire then { S.shards x with retired := true } else S.shards x := rfl

@[simp] theorem retopo_map : (S.retopo cfg τ retire fresh map' id).map = map' := rfl
@[simp] theorem retopo_derived : (S.retopo cfg τ retire fresh map' id).derived = S.derived := rfl
@[simp] theorem retopo_pins : (S.retopo cfg τ retire fresh map' id).pins = S.pins := rfl
@[simp] theorem retopo_now : (S.retopo cfg τ retire fresh map' id).now = S.now := rfl
@[simp] theorem retopo_durable : (S.retopo cfg τ retire fresh map' id).durable = S.durable := rfl
@[simp] theorem retopo_sysKeys : (S.retopo cfg τ retire fresh map' id).sysKeys = S.sysKeys := rfl
@[simp] theorem retopo_tenantKey :
    (S.retopo cfg τ retire fresh map' id).tenantKey = S.tenantKey := rfl

theorem shardInv_fresh (x : ShardId) : ShardInv (freshShard S retire map' x) where
  unused := fun h => by cases h
  refine := fun _ => by simp [freshShard, Shard.kappa, fold]
  retired := fun h => by cases h
  nodup := List.Pairwise.nil
  inhFresh := fun _ _ h => by simp [freshShard] at h
  replicas := fun r h => by simp [freshShard] at h; simp [freshShard, h]
  bLen := Nat.le_refl 0
  auditLen := Nat.le_refl 0
  transferable := rfl

theorem shardInv_retire {sh : Shard} (si : ShardInv sh) (hi : sh.intents = []) :
    ShardInv { sh with retired := true } where
  unused := si.unused
  refine := si.refine
  retired := fun _ => hi
  nodup := si.nodup
  inhFresh := si.inhFresh
  replicas := si.replicas
  bLen := si.bLen
  auditLen := si.auditLen
  transferable := si.transferable

/-- The guard of a split or merge, as named hypotheses. -/
structure RetopoOK (S : Sys) (retire fresh : List ShardId) (map' : Key → ShardId) : Prop where
  hRetire : ∀ s ∈ retire, (S.shards s).used = true ∧ (S.shards s).retired = false ∧
    (S.shards s).intents = []
  hFresh : ∀ s ∈ fresh, (S.shards s).used = false
  hMoves : ∀ k, map' k = S.map k ∨ (S.map k ∈ retire ∧ map' k ∈ fresh)
  hCovers : ∀ k, S.map k ∈ retire → map' k ∈ fresh
  hTenant : ∀ k, (map' k).1 = k.1

theorem notFresh (G : RetopoOK S retire fresh map') {x : ShardId}
    (hu : (S.shards x).used = true) : x ∉ fresh := fun hx => by
  have := G.hFresh x hx; rw [hu] at this; cases this

/-- A shard that was in use keeps its log, creation state and boundary. -/
theorem retopo_used (G : RetopoOK S retire fresh map') {x : ShardId}
    (hu : (S.shards x).used = true) :
    let sh' := (S.retopo cfg τ retire fresh map' id).shards x
    sh'.used = true ∧ sh'.log = (S.shards x).log ∧ sh'.init = (S.shards x).init ∧
      sh'.b = (S.shards x).b ∧ sh'.intents = (S.shards x).intents ∧
      sh'.inherited = (S.shards x).inherited := by
  simp only [retopo_shards, ite_eq_right (notFresh G hu)]
  split <;> exact ⟨hu, rfl, rfl, rfl, rfl, rfl⟩

theorem used_of_log {h : Inv cfg τ S} {x : ShardId} {i : Nat}
    (hi : i ∈ (S.shards x).log.map Delta.idem) : (S.shards x).used = true := by
  cases hu : (S.shards x).used
  · rw [((h.shard x).unused hu).1] at hi; cases hi
  · rfl

theorem inv_retopo (h : Inv cfg τ S) (G : RetopoOK S retire fresh map') :
    Inv cfg τ (S.retopo cfg τ retire fresh map' id) where
  shard := fun x => by
    rw [retopo_shards]
    split
    · exact shardInv_fresh x
    · split
      · rename_i hx
        exact shardInv_retire (h.shard x) (G.hRetire x hx).2.2
      · exact h.shard x
  mapLive := fun k => by
    simp only [retopo_map]
    rcases G.hMoves k with hk | ⟨_, hf⟩
    · obtain ⟨hu, hr, ht⟩ := h.mapLive k
      have hnr : S.map k ∉ retire := fun hm => notFresh G hu (hk ▸ G.hCovers k hm)
      rw [hk, retopo_shards, ite_eq_right (notFresh G hu), ite_eq_right hnr]
      exact ⟨hu, hr, ht⟩
    · rw [retopo_shards, ite_eq_left hf]
      exact ⟨rfl, rfl, G.hTenant k⟩
  inhLogged := fun x i hi => by
    have keep : ∀ s' j, j ∈ (S.shards s').log.map Delta.idem →
        j ∈ ((S.retopo cfg τ retire fresh map' id).shards s').log.map Delta.idem := by
      intro s' j hj
      rw [(retopo_used (id := id) G (used_of_log (h := h) hj)).2.1]; exact hj
    by_cases hxf : x ∈ fresh
    · rw [retopo_shards, ite_eq_left hxf] at hi
      simp only [freshShard, List.mem_flatten, List.mem_map] at hi
      obtain ⟨_, ⟨r, _, rfl⟩, hm⟩ := hi
      rcases List.mem_append.1 hm with hm | hm
      · obtain ⟨s', hs'⟩ := h.inhLogged r i hm
        exact ⟨s', keep s' i hs'⟩
      · exact ⟨r, keep r i hm⟩
    · have hi' : i ∈ (S.shards x).inherited := by
        rw [retopo_shards, ite_eq_right hxf] at hi
        split at hi
        · exact hi
        · exact hi
      obtain ⟨s', hs'⟩ := h.inhLogged x i hi'
      exact ⟨s', keep s' i hs'⟩
  derived := fun X hX => by
    simp only [retopo_derived] at hX
    obtain ⟨hu, hb, hw, hc⟩ := h.derived X hX
    obtain ⟨u', l', i', b', _, _⟩ := retopo_used (cfg := cfg) (id := id) G hu
    refine ⟨u', b' ▸ hb, l' ▸ hw, ?_⟩
    rw [hc]; unfold Shard.viewAt; rw [l', i']
  pins := fun p hp => by
    simp only [retopo_pins] at hp
    obtain ⟨hu, hw⟩ := h.pins p hp
    obtain ⟨u', l', _⟩ := retopo_used (cfg := cfg) (id := id) G hu
    exact ⟨u', l' ▸ hw⟩
  chunks := fun c hc => by
    simp only [retopo_durable]
    apply h.chunks c
    rcases hc with ⟨x, w, hl, hr⟩ | ⟨x, d, hd, hcd⟩
    · by_cases hxf : x ∈ fresh
      · rcases hl with ⟨_, _, hw⟩ | ⟨p, hp, hps, _, _⟩
        · rw [retopo_shards, ite_eq_left hxf] at hr hw
          simp only [freshShard, List.length_nil] at hw
          subst hw
          simp only [Shard.viewAt, freshShard, List.take_nil, fold_nil] at hr
          obtain ⟨k, d, hk, hcd⟩ := hr
          simp only [restrict] at hk
          split at hk
          · obtain ⟨hu, hr', _⟩ := h.mapLive k
            left
            refine ⟨S.map k, (S.shards (S.map k)).log.length, Or.inl ⟨hu, hr', rfl⟩, ?_⟩
            rw [← Shard.visible_eq_viewAt]
            exact ⟨k, d, hk, hcd⟩
          · cases hk
        · simp only [retopo_pins] at hp
          have := (h.pins p hp).1
          rw [hps] at this
          exact absurd hxf (notFresh G this)
      · rcases hl with ⟨hu', hr', hw⟩ | ⟨p, hp, hps, hpw, hpe⟩
        · rw [retopo_shards, ite_eq_right hxf] at hu' hr' hw hr
          by_cases hxr : x ∈ retire
          · rw [ite_eq_left hxr] at hr'; cases hr'
          · rw [ite_eq_right hxr] at hu' hr' hw hr
            left; exact ⟨x, w, Or.inl ⟨hu', hr', hw⟩, hr⟩
        · simp only [retopo_pins, retopo_now] at hp hpe
          have hu := (h.pins p hp).1
          rw [hps] at hu
          obtain ⟨_, l', i', _⟩ := retopo_used (cfg := cfg) (id := id) G hu
          have hv : ((S.retopo cfg τ retire fresh map' id).shards x).viewAt w =
              (S.shards x).viewAt w := by unfold Shard.viewAt; rw [l', i']
          rw [hv] at hr
          left; exact ⟨x, w, Or.inr ⟨p, hp, hps, hpw, hpe⟩, hr⟩
    · by_cases hxf : x ∈ fresh
      · rw [retopo_shards, ite_eq_left hxf] at hd; simp [freshShard] at hd
      · rw [retopo_shards, ite_eq_right hxf] at hd
        right
        split at hd
        · exact ⟨x, d, hd, hcd⟩
        · exact ⟨x, d, hd, hcd⟩
  copies := fun g => by
    cases g with
    | shard x =>
      by_cases hx : x ∈ fresh
      · exact Cfg.quorum_all (ite_eq_left hx) (ite_eq_left hx)
      · exact ⟨Nat.le_trans (h.copies (.shard x)).1 (Nat.le_of_eq (ite_eq_right hx).symm),
          fun hj => Nat.le_trans ((h.copies (.shard x)).2 hj) (Nat.le_of_eq (ite_eq_right hx).symm)⟩
    | cp => exact h.copies .cp
    | audit => exact h.copies .audit
    | keys => exact h.copies .keys
  keys := fun x d hd hl => by
    simp only [retopo_sysKeys]
    simp only [retopo_tenantKey] at hl
    by_cases hxf : x ∈ fresh
    · rw [retopo_shards, ite_eq_left hxf] at hd; simp [freshShard] at hd
    · rw [retopo_shards, ite_eq_right hxf] at hd
      split at hd
      · exact h.keys x d hd hl
      · exact h.keys x d hd hl

end Retopo

/-! ## Derived stores and pins -/

theorem setShard_self (S : Sys) (s : ShardId) (f : Shard → Shard) :
    (S.setShard s f).shards s = f (S.shards s) := by simp [Sys.setShard]

theorem setShard_other (S : Sys) {s x : ShardId} (f : Shard → Shard) (hx : x ≠ s) :
    (S.setShard s f).shards x = S.shards x := by simp [Sys.setShard, hx]

theorem inv_derivedPins {cfg : Cfg} {τ : Nat} {S S' : Sys} (h : Inv cfg τ S)
    (hsh : S'.shards = S.shards) (hmap : S'.map = S.map)
    (hdurE : S'.durable = S.durable) (hkeysE : S'.sysKeys = S.sysKeys)
    (htk : S'.tenantKey = S.tenantKey) (hcop : S'.copies = S.copies)
    (hder : ∀ X ∈ S'.derived, (S.shards X.shard).used = true ∧ (S.shards X.shard).b ≤ X.w ∧
      X.w ≤ (S.shards X.shard).log.length ∧ X.content = (S.shards X.shard).viewAt X.w)
    (hpins : ∀ p ∈ S'.pins, (S.shards p.shard).used = true ∧
      p.w ≤ (S.shards p.shard).log.length)
    (hlive : ∀ c, S'.refsLive c → S.refsLive c)
    (hcopO : S'.copiesOut = S.copiesOut := by rfl) : Inv cfg τ S' where
  shard := by rw [hsh]; exact h.shard
  mapLive := by rw [hsh, hmap]; exact h.mapLive
  inhLogged := by rw [hsh]; exact h.inhLogged
  derived := by rw [hsh]; exact hder
  pins := by rw [hsh]; exact hpins
  chunks := fun c hc => by
    rw [hdurE]
    rcases hc with hc | ⟨x, d, hd, hcd⟩
    · exact h.chunks c (Or.inl (hlive c hc))
    · rw [hsh] at hd; exact h.chunks c (Or.inr ⟨x, d, hd, hcd⟩)
  copies := fun g => Cfg.quorum_frame hcop hcopO (h.copies g)
  keys := by rw [hsh, hkeysE, htk]; exact h.keys

/-! ## Every step preserves the invariant -/

/-- A step that leaves the voters as they are keeps the invariant, for the voters
    of the step at which it is taken. -/
theorem inv_step_same {cfg : Cfg} {τ : Nat} {S : Sys} {l : Label} (h : Inv cfg τ S) (he : enabled cfg τ S l)
    (hF2 : ∀ g w, l = .crash g w →
      (cfg.joint τ g = false ∨ w.inNew = true → cfg.rf τ g / 2 + 1 < S.copies g) ∧
      (cfg.joint τ g = true → w.inOld = true → cfg.rfOut τ g / 2 + 1 < S.copiesOut g))
    (hF3 : ∀ c, l ≠ .loseChunk c) (hCh : ∀ g come go, l ≠ .changeVoters g come go)
    (hSe : ∀ g, l ≠ .settleVoters g) : Inv cfg τ (rstep cfg τ S l) := by
  cases l with
  | changeVoters g come go => exact absurd rfl (hCh g come go)
  | settleVoters g => exact absurd rfl (hSe g)
  | noop => exact h
  | tick => exact inv_frame h rfl rfl rfl rfl (Nat.le_succ _) h.chunks h.copies h.keys
  | writeChunk c =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) (fun c' hc => ?_) h.copies h.keys
    show (if c' = c then true else S.durable c') = true
    split
    · rfl
    · exact h.chunks c' hc
  | rotateKey e =>
    exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies
      (fun s d hd hl => List.mem_append_left _ (h.keys s d hd hl))
  | retireEpoch e =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies ?_
    intro s d hd hl
    show d.epoch ∈ S.sysKeys.filter (fun x => x != e)
    rw [List.mem_filter]
    exact ⟨h.keys s d hd hl, by simpa using he s d hd⟩
  | destroyKey t i =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies ?_
    intro s d hd hl
    have hl' : (if d.key.1 = t then KeyState.destroyed else S.tenantKey d.key.1) = .live := hl
    split at hl'
    · cases hl'
    · exact h.keys s d hd hl'
  | kmsLoss t =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies ?_
    intro s d hd hl
    have hl' : (if d.key.1 = t then KeyState.lost else S.tenantKey d.key.1) = .live := hl
    split at hl'
    · cases hl'
    · exact h.keys s d hd hl'
  | crash g w =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks ?_ h.keys
    intro g'
    obtain ⟨q, q'⟩ := h.copies g'
    constructor
    · show _ ≤ (if g' = g then (if (!cfg.joint τ g' || w.inNew) = true then S.copies g' - 1
        else S.copies g') else S.copies g')
      split
      · rename_i hg; subst hg
        split
        · rename_i hw
          have := (hF2 g' w rfl).1 (by
            cases hj : cfg.joint τ g' with
            | false => exact Or.inl rfl
            | true => rw [hj] at hw; exact Or.inr hw)
          omega
        · exact q
      · exact q
    · intro hj
      show _ ≤ (if g' = g then (if w.inOld = true then S.copiesOut g' - 1
        else S.copiesOut g') else S.copiesOut g')
      split
      · rename_i hg; subst hg
        split
        · rename_i hw
          have := (hF2 g' w rfl).2 hj hw
          omega
        · exact q' hj
      · exact q' hj
  | repair g =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks ?_ h.keys
    intro g'
    by_cases hg : g' = g
    · exact Cfg.quorum_all (ite_eq_left hg) (ite_eq_left hg)
    · exact ⟨Nat.le_trans (h.copies g').1 (Nat.le_of_eq (ite_eq_right hg).symm),
        fun hj => Nat.le_trans ((h.copies g').2 hj) (Nat.le_of_eq (ite_eq_right hg).symm)⟩
  | loseChunk c => exact absurd rfl (hF3 c)
  | gc c =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) (fun c' hc => ?_) h.copies h.keys
    show (if c' = c then false else S.durable c') = true
    split
    · rename_i hcc; subst hcc
      exfalso
      rcases hc with hc | hc
      · exact he.1 hc
      · exact he.2.1 hc
    · exact h.chunks c' hc
  | read r => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | expire t c x b => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | setHold i t on => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | setPipeline i t on => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | giveUp i r => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | setReads i k on => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | setFull t x on => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | noRoom t x => exact h
  | takeOn i t => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | auditAway x => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | emit i t c => exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
  | ackIntent s d =>
    dsimp only [rstep]
    split
    · exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
    · rename_i hm
      obtain ⟨hu, hr, _, hdur, hep, _⟩ := he
      refine inv_shardStep (s := s) (ds := []) h (fun x hx => setShard_other _ _ hx) rfl rfl rfl rfl rfl
        rfl rfl rfl ?_ (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
        (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo, List.append_nil])
        ?_ (fun _ hd => by cases hd) ?_ ?_
      · simp only [setShard_self]; exact shardInv_ackIntent (h.shard s) hu hr hm
      · intro X hX hx
        simp only [setShard_self]
        have := (h.derived X hX).2.1; rw [hx] at this; exact this
      · intro d' hd' c hc
        simp only [setShard_self] at hd'
        rcases List.mem_append.1 hd' with hd' | hd'
        · exact h.chunks c (Or.inr ⟨s, d', hd', hc⟩)
        · rw [List.mem_singleton] at hd'; subst hd'; exact hdur c hc
      · intro d' hd' hl
        simp only [setShard_self] at hd'
        rcases List.mem_append.1 hd' with hd' | hd'
        · exact h.keys s d' (List.mem_append_left _ hd') hl
        · rcases List.mem_append.1 hd' with hd' | hd'
          · exact h.keys s d' (List.mem_append_right _ hd') hl
          · rw [List.mem_singleton] at hd'; subst hd'; exact hep
  | ackSync s d =>
    dsimp only [rstep]
    split
    · exact inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks h.copies h.keys
    · rename_i hm
      obtain ⟨⟨hu, hr, _, hdur, hep, _⟩, hi⟩ := he
      refine inv_shardStep (s := s) (ds := [d]) h (fun x hx => setShard_other _ _ hx) rfl rfl rfl rfl rfl
        rfl rfl rfl ?_ (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
        (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
        ?_ ?_ ?_ ?_
      · simp only [setShard_self]; exact shardInv_ackSync (h.shard s) hu hr hi hm
      · intro X hX hx
        simp only [setShard_self]
        have := (h.derived X hX).2.1; rw [hx] at this; exact this
      · intro d' hd' c hc
        rw [List.mem_singleton] at hd'; subst hd'; exact hdur c hc
      · intro d' hd'
        simp only [setShard_self, Shard.appendLog] at hd'
        rw [hi] at hd'; cases hd'
      · intro d' hd' hl
        simp only [setShard_self] at hd'
        show d'.epoch ∈ S.sysKeys
        have hd'' : d' ∈ (S.shards s).log ++ [d] ++ (S.shards s).intents := hd'
        rcases List.mem_append.1 hd'' with hd'' | hd''
        · rcases List.mem_append.1 hd'' with hd'' | hd''
          · exact h.keys s d' (List.mem_append_left _ hd'') hl
          · rw [List.mem_singleton] at hd''; subst hd''; exact hep
        · exact h.keys s d' (List.mem_append_right _ hd'') hl
  | incorporate s =>
    dsimp only [rstep]
    obtain ⟨hu, _⟩ := he
    refine inv_shardStep (s := s) (ds := sortP (S.shards s).intents) h
      (fun x hx => setShard_other _ _ hx) rfl rfl rfl rfl rfl rfl rfl rfl ?_
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
      ?_ ?_ ?_ ?_
    · simp only [setShard_self]; exact shardInv_incorporate (h.shard s) hu
    · intro X hX hx
      simp only [setShard_self]
      have := (h.derived X hX).2.1; rw [hx] at this; exact this
    · intro d hd c hc
      exact h.chunks c (Or.inr ⟨s, d, (perm_sortP _).mem_iff.1 hd, hc⟩)
    · intro d hd; simp only [setShard_self] at hd; cases hd
    · intro d hd hl
      simp only [setShard_self] at hd
      have hd' : d ∈ (S.shards s).log ++ sortP (S.shards s).intents ++ [] := hd
      rw [List.append_nil] at hd'
      rcases List.mem_append.1 hd' with hd' | hd'
      · exact h.keys s d (List.mem_append_left _ hd') hl
      · exact h.keys s d (List.mem_append_right _ ((perm_sortP _).mem_iff.1 hd')) hl
  | auditAdvance s w =>
    dsimp only [rstep]
    obtain ⟨_, hw⟩ := he
    refine inv_shardStep (s := s) (ds := []) h
      (fun x hx => by simp [Sys.setShard, hx]) rfl rfl rfl rfl rfl rfl rfl rfl ?_
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo, List.append_nil])
      ?_ (fun _ hd => by cases hd) ?_ ?_
    · simp only [setShard_self]; exact shardInv_auditW (h.shard s) hw
    · intro X hX hx
      simp only [setShard_self]
      have := (h.derived X hX).2.1; rw [hx] at this; exact this
    · intro d hd c hc; simp only [setShard_self] at hd; exact h.chunks c (Or.inr ⟨s, d, hd, hc⟩)
    · intro d hd hl; simp only [setShard_self] at hd; exact h.keys s d hd hl
  | prune s b' =>
    dsimp only [rstep]
    obtain ⟨hu, hb, hba, ⟨hcd, _⟩, _, _⟩ := he
    have hlen : b' ≤ (S.shards s).log.length := Nat.le_trans hba (h.shard s).auditLen
    refine inv_shardStep (s := s) (ds := []) h
      (fun x hx => setShard_other _ _ hx) rfl rfl rfl rfl rfl rfl rfl rfl ?_
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo, List.append_nil])
      ?_ (fun _ hd => by cases hd) ?_ ?_
    · simp only [setShard_self]; exact shardInv_pruneTo (h.shard s) hu hb hlen
    · intro X hX hx; simp only [setShard_self]; exact hcd X hX hx
    · intro d hd c hc; simp only [setShard_self] at hd; exact h.chunks c (Or.inr ⟨s, d, hd, hc⟩)
    · intro d hd hl; simp only [setShard_self] at hd; exact h.keys s d hd hl
  | pruneWithGap s b' =>
    dsimp only [rstep]
    obtain ⟨hu, hb, _, hlen, ⟨hcd, _⟩, _, _, _⟩ := he
    refine inv_shardStep (s := s) (ds := []) h
      (fun x hx => by simp [Sys.setShard, hx]) rfl rfl rfl rfl rfl rfl rfl rfl ?_
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo])
      (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo]) (by simp only [setShard_self, Shard.appendLog, Shard.pruneTo, List.append_nil])
      ?_ (fun _ hd => by cases hd) ?_ ?_
    · simp only [setShard_self]
      exact shardInv_auditW (shardInv_pruneTo (h.shard s) hu hb hlen) hlen
    · intro X hX hx; simp only [setShard_self]; exact hcd X hX hx
    · intro d hd c hc; simp only [setShard_self] at hd; exact h.chunks c (Or.inr ⟨s, d, hd, hc⟩)
    · intro d hd hl; simp only [setShard_self] at hd; exact h.keys s d hd hl
  | addDerived s =>
    obtain ⟨hu, _⟩ := he
    refine inv_derivedPins h rfl rfl rfl rfl rfl rfl ?_ h.pins
      (fun c hc => refsLive_of_frame rfl rfl (Nat.le_refl _) hc)
    intro X hX
    rcases List.mem_append.1 hX with hX | hX
    · exact h.derived X hX
    · rw [List.mem_singleton] at hX; subst hX
      exact ⟨hu, (h.shard s).bLen, Nat.le_refl _, rfl⟩
  | advanceDerived j w =>
    obtain ⟨X0, hj, hb, hw⟩ := he
    dsimp only [rstep]
    rw [hj]
    refine inv_derivedPins h rfl rfl rfl rfl rfl rfl ?_ h.pins
      (fun c hc => refsLive_of_frame rfl rfl (Nat.le_refl _) hc)
    intro X hX
    rcases List.mem_or_eq_of_mem_set hX with hX | hX
    · exact h.derived X hX
    · subst hX
      have hm : X0 ∈ S.derived := List.mem_of_getElem? hj
      exact ⟨(h.derived X0 hm).1, hb, hw, rfl⟩
  | pin s exp =>
    obtain ⟨hu, hr⟩ := he
    refine inv_derivedPins h rfl rfl rfl rfl rfl rfl h.derived ?_ ?_
    · intro p hp
      rcases List.mem_append.1 hp with hp | hp
      · exact h.pins p hp
      · rw [List.mem_singleton] at hp; subst hp; exact ⟨hu, Nat.le_refl _⟩
    · rintro c ⟨x, w, hl, hrf⟩
      refine ⟨x, w, ?_, hrf⟩
      rcases hl with hl | ⟨p, hp, hps, hpw, hpe⟩
      · exact Or.inl hl
      · rcases List.mem_append.1 hp with hp | hp
        · exact Or.inr ⟨p, hp, hps, hpw, hpe⟩
        · rw [List.mem_singleton] at hp; subst hp
          exact Or.inl ⟨hps ▸ hu, hps ▸ hr, by rw [← hpw, ← hps]⟩
  | retopo retire fresh map' i =>
    obtain ⟨_, hR, hF, hM, hC, hT⟩ := he
    exact inv_retopo h ⟨hR, hF, hM, hC, hT⟩

/-- The same voters need the same quorum. -/
theorem quorum_same {cfg : Cfg} {τ : Nat} {g : Group} {S : Sys}
    (h : cfg.rf (τ + 1) g = cfg.rf τ g ∧ cfg.rfOut (τ + 1) g = cfg.rfOut τ g ∧
      cfg.joint (τ + 1) g = cfg.joint τ g) (q : cfg.quorum τ g S) : cfg.quorum (τ + 1) g S := by
  unfold Cfg.quorum; rw [h.1, h.2.1, h.2.2]; exact q

/-- **Every step keeps the invariant for the voters of the next step** (G78).
    When a change begins, the old set keeps the majority it had and the new one has
    one of its own; when it ends, the new one has it still. -/
theorem inv_step {cfg : Cfg} {τ : Nat} {S : Sys} {l : Label} (h : Inv cfg τ S)
    (he : enabled cfg τ S l)
    (hF2 : ∀ g w, l = .crash g w →
      (cfg.joint τ g = false ∨ w.inNew = true → cfg.rf τ g / 2 + 1 < S.copies g) ∧
      (cfg.joint τ g = true → w.inOld = true → cfg.rfOut τ g / 2 + 1 < S.copiesOut g))
    (hF3 : ∀ c, l ≠ .loseChunk c)
    (hV : ∀ g, (∀ come go, l ≠ .changeVoters g come go) → l ≠ .settleVoters g →
      cfg.rf (τ + 1) g = cfg.rf τ g ∧ cfg.rfOut (τ + 1) g = cfg.rfOut τ g ∧
      cfg.joint (τ + 1) g = cfg.joint τ g) :
    Inv cfg (τ + 1) (rstep cfg τ S l) := by
  have same (hc : ∀ g come go, l ≠ .changeVoters g come go) (hs : ∀ g, l ≠ .settleVoters g) :
      Inv cfg (τ + 1) (rstep cfg τ S l) :=
    have h' := inv_step_same h he hF2 hF3 hc hs
    { h' with copies := fun g => quorum_same (hV g (hc g) (hs g)) (h'.copies g) }
  cases l with
  | changeVoters g come go =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks ?_ h.keys
    intro g'
    by_cases hg : g' = g
    · subst hg
      obtain ⟨_, _, ho, _, hq⟩ := he
      exact ⟨Nat.le_trans hq (Nat.le_of_eq (ite_eq_left rfl).symm), fun _ => by
        rw [ho]; exact Nat.le_trans (h.copies g').1 (Nat.le_of_eq (ite_eq_left rfl).symm)⟩
    · have q := quorum_same (hV g' (fun _ _ e => hg (Label.changeVoters.inj e).1.symm)
        (fun e => nomatch e)) (h.copies g')
      exact ⟨Nat.le_trans q.1 (Nat.le_of_eq (ite_eq_right hg).symm),
        fun hj => Nat.le_trans (q.2 hj) (Nat.le_of_eq (ite_eq_right hg).symm)⟩
  | settleVoters g =>
    refine inv_frame h rfl rfl rfl rfl (Nat.le_refl _) h.chunks ?_ h.keys
    intro g'
    by_cases hg : g' = g
    · subst hg
      exact (Cfg.quorum_const he.2.1).2 (by rw [he.2.2]; exact (h.copies g').1)
    · exact quorum_same (hV g' (fun _ _ e => nomatch e)
        (fun e => hg (Label.settleVoters.inj e).symm)) (h.copies g')
  | _ => exact same (fun _ _ _ e => nomatch e) (fun _ e => nomatch e)

end Kiseki.Theorem
