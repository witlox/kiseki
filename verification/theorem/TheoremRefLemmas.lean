/-
  Phase 23b, rule 5: the reference system satisfies every safety lemma the
  derivation uses — not only the clauses. A lemma set no system meets would
  make `safety_from_lemmas` vacuous; this shows the reference meets all 32,
  and `TheoremWitness.lean` shows its executions are not degenerate.
-/
import TheoremSatisfiable
import TheoremDerivation

namespace Kiseki.Theorem

section Ref

variable {E : Exec} (hR : Reference E) (hF : InF E)
include hR hF

omit hF in
/-- What a reference read that answers `ok` returns: the latest prefix of the
    key's shard, which covers every write identity in that shard's truth. -/
theorem ref_read_ok {t : Nat} {r : Read} {w : Nat} {v : Option Delta}
    (hl : E.label t = .read r) (ha : r.answer = .ok w v) :
    w = ((E.sys t).shards ((E.sys t).map r.key)).log.length ∧
    v = ((E.sys t).shards ((E.sys t).map r.key)).viewAt w r.key ∧
    ∀ i ∈ ((E.sys t).shards ((E.sys t).map r.key)).truthIdems,
      (E.sys t).covers ((E.sys t).map r.key) w i := by
  obtain ⟨he, _⟩ := trace_step hR t
  rw [hl] at he
  have hr : r.answer = refAnswer (E.sys t) r := he.1
  unfold refAnswer at hr
  dsimp only at hr
  split at hr
  · rename_i hi
    rw [ha] at hr
    injection hr with hw hv
    subst hw; subst hv
    refine ⟨rfl, rfl, fun i hi' => ?_⟩
    unfold Shard.truthIdems at hi'
    rw [hi, List.append_nil] at hi'
    unfold Sys.covers
    rw [List.take_length]
    exact List.mem_append.1 hi'
  · rw [ha] at hr; cases hr

/-- A write acknowledged before a read is covered by the read's `ok` answer
    when its key is served by the same shard. -/
theorem ref_read_covers {t : Nat} {r : Read} {w : Nat} {v : Option Delta}
    (hl : E.label t = .read r) (ha : r.answer = .ok w v) {t₀ : Nat} (h₀ : t₀ < t)
    {s₀ : ShardId} {d : Delta} (hack : E.ack t₀ s₀ d)
    (hk : (E.sys t).map d.key = (E.sys t).map r.key) :
    (E.sys t).covers ((E.sys t).map r.key) w d.idem := by
  have hm := trace_hist hR hF t t₀ h₀ s₀ d hack
  rw [hk] at hm
  exact (ref_read_ok hR hl ha).2.2 _ hm

theorem ref_retopo_sigma {t : Nat} {retire fresh : List ShardId} {map' : Key → ShardId}
    {i : Nat} (hl : E.label t = .retopo retire fresh map' i) :
    (E.sys t).sigma = (E.sys (t + 1)).sigma := by
  obtain ⟨he, hs⟩ := trace_step hR t
  rw [hs, hl]
  rw [hl] at he
  obtain ⟨_, hR', hF', hM, hC, hT⟩ := he
  exact retopo_sigma (trace_inv hR hF t) ⟨hR', hF', hM, hC, hT⟩

theorem ref_gc {t : Nat} {c : ChunkId} (h1 : (E.sys t).durable c = true)
    (h2 : (E.sys (t + 1)).durable c = false) : ¬ (E.sys t).refsIntent c := by
  obtain ⟨he, hs⟩ := trace_step hR t
  rw [hs] at h2
  rcases step_durable c h1 h2 with hl | hl
  · rw [hl] at he; exact he.2.1
  · exact absurd hl (hF.2 t c)

omit hF in
theorem ref_recorded (c : Cls) : Recorded E c := by
  intro t e he _
  rw [(trace_step hR t).2]
  exact step_records e he

/-- **Rule 5.** Every execution of the reference system in `F`, with the
    tenant export the tenant filter, satisfies every safety lemma. -/
theorem reference_lemmas (hX : E.cfg.tenantExport = exportFor) : SafetyLemmas E where
  X3 := fun t s hu => ((trace_inv hR hF t).shard s).refine hu
  V1 := fun t X hX => ((ref_T hR hF).2.1 t X hX).1
  V2 := ⟨fun t X hX => ((ref_T hR hF).2.1 t X hX).2,
    fun t r w v hl ha => by
      obtain ⟨hw, hv, _⟩ := ref_read_ok hR hl ha
      exact ⟨hw ▸ Nat.le_refl _, hv⟩⟩
  L14 := fun _ _ _ _ _ hl _ => ref_retopo_sigma hR hF hl
  L17 := fun _ _ _ _ _ hl _ => ref_retopo_sigma hR hF hl
  L15 := ⟨fun t => (ref_O hR hF).1 t (t + 1) (Nat.le_succ t) |>.2,
    fun t => (ref_D hR hF).2.2.2 t |>.2.1,
    fun t retire fresh map' i hl => by
      have he := (trace_step hR t).1
      rw [hl] at he
      exact he.1⟩
  L16 := ⟨(ref_O hR hF).2.2.1.1, (ref_O hR hF).2.2.2, (ref_T hR hF).2.2.2.1⟩
  L3 := fun t s => (ref_O hR hF).1 t (t + 1) (Nat.le_succ t) |>.1 s
  L1 := (ref_O hR hF).2.1
  CS1 := ⟨fun t s d hack => by
      have hm := trace_hist hR hF (t + 1) t (Nat.lt_succ_self t) s d hack
      unfold Shard.truthIdems at hm
      rcases List.mem_append.1 hm with hm | hm
      · obtain ⟨x, hx⟩ := (trace_inv hR hF (t + 1)).inhLogged _ _ hm
        exact ⟨x, by rw [List.map_append]; exact List.mem_append_left _ hx⟩
      · exact ⟨_, hm⟩,
    fun t r w v hl ha _ t₀ h₀ s₀ d hd hk =>
      ref_read_covers hR hF hl ha h₀ (Or.inr hd) hk⟩
  L2 := fun t s i hi => by
    have he := (trace_step hR t).1
    rw [(trace_step hR t).2]
    exact step_memLI_at (trace_inv hR hF t) he s
      (by rw [List.map_append]; exact List.mem_append_right _ hi)
  L5 := ⟨fun c hc => (trace_inv hR hF 0).chunks c hc,
    fun t c hc => Or.inr ((trace_inv hR hF (t + 1)).chunks c hc)⟩
  C2 := fun t c h1 h2 => ⟨((ref_I hR hF).2.1 t c h1 h2).1, ref_gc hR hF h1 h2⟩
  C2b := fun t c h1 h2 => ((ref_I hR hF).2.1 t c h1 h2).2.1
  V4 := fun t c h1 h2 => ((ref_I hR hF).2.1 t c h1 h2).2.2
  K6 := (ref_D hR hF).2.2.1
  K21 := fun t => (ref_D hR hF).2.2.2 t |>.2.2
  N3 := fun t s hu hr => (ref_D hR hF).2.2.2 t |>.1 s hu hr
  V3 := fun t r w v hl ha _ t₀ h₀ s₀ d hd _ hk =>
    ref_read_covers hR hF hl ha h₀ (Or.inl hd) hk
  CS2 := fun t r w v hl ha _ i hi => by
    obtain ⟨hw, _, _⟩ := ref_read_ok hR hl ha
    rw [hw]
    exact Nat.lt_of_lt_of_le hi
      (trace_log_prefix hR hF _ (t - r.bound) t (Nat.sub_le t _)).length_le
  K9 := fun t r hl => by
    have he := (trace_step hR t).1
    rw [hl] at he
    exact he.2.1
  V5 := fun t r w v hl ha _ _ _ t₀ h₀ s₀ d hack _ _ hk =>
    ref_read_covers hR hF hl ha h₀ hack hk
  L4 := (ref_I hR hF).2.2
  A1 := (ref_A hR hF hX).2.1
  A2 := ⟨fun ten recs r hr ht => by
      rw [hX]
      unfold exportFor
      rw [List.mem_filter]
      exact ⟨hr, ht ▸ Nat.beq_refl ten⟩,
    fun ten recs r hr => by
      rw [hX] at hr
      unfold exportFor at hr
      rw [List.mem_filter] at hr
      exact beq_iff_eq.mp hr.2⟩
  A8 := (ref_A hR hF hX).2.2.1
  NG7 := ⟨deferred_of_recorded (fun u => ((ref_A hR hF hX).2.1 u).1) (trace_horizon hR)
      (ref_recorded hR _), (ref_A hR hF hX).2.2.2.1, hR.2.2.1⟩
  NG23 := ref_recorded hR _
  A6 := ref_recorded hR _
  T4c := ref_recorded hR _
  D2 := ref_recorded hR _
  N6 := ref_recorded hR _
  WA8 := ref_recorded hR _
  A7 := ⟨ref_recorded hR _, ref_recorded hR _, ref_recorded hR _,
    ref_recorded hR _, windowed_of_recorded (ref_A hR hF hX).2.1 (ref_A hR hF hX).2.2.1
      (ref_recorded hR _)⟩

end Ref

/-- The same satisfiability result, now through the lemmas: the reference
    meets every lemma, and the lemmas imply the clauses. -/
theorem reference_satisfies_via_lemmas {E : Exec} (hR : Reference E) (hF : InF E)
    (hX : E.cfg.tenantExport = exportFor) : SafetyTODRIA E :=
  safety_from_lemmas (reference_lemmas hR hF hX)

end Kiseki.Theorem
