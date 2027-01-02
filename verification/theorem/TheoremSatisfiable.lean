/-
  Satisfiability (Phase 23a): every execution of the reference system inside
  the failure model satisfies (T), (O), (D), (R), (I) and (A).

  `TheoremWitness.lean` shows the set of such executions is not empty and
  not degenerate. Together they say the clauses are consistent: one system
  meets all of them at once.
-/
import TheoremClauses
import TheoremPreservation

namespace Kiseki.Theorem

set_option linter.unusedSimpArgs false

variable {cfg : Cfg} {τ : Nat} {S : Sys} {l : Label}

/-! ## The invariant holds along every reference execution in F -/

theorem inv_all {E : Exec} (hR : Reference E) (hF : InF E) : ∀ t, Inv E.cfg t (E.sys t) := by
  intro t
  induction t with
  | zero => rw [hR.1]; exact inv_init E.cfg
  | succ t ih =>
    obtain ⟨he, hs⟩ := hR.2.1 t
    rw [hs]
    exact inv_step ih he (fun g w hg => hF.1 t g w hg) (fun c hc => hF.2 t c hc) (hR.2.2.2 t)

/-! ## What one step does to logs, the audit log and chunks -/

theorem setShard_log_prefix {f : Shard → Shard} (hf : ∀ sh, sh.log <+: (f sh).log)
    (s x : ShardId) : (S.shards x).log <+: ((S.setShard s f).shards x).log := by
  by_cases hx : x = s
  · rw [hx, setShard_self]; exact hf _
  · rw [setShard_other _ _ hx]; exact List.prefix_refl _

theorem step_log_prefix (h : Inv cfg τ S) (he : enabled cfg τ S l) (x : ShardId) :
    (S.shards x).log <+: ((rstep cfg τ S l).shards x).log := by
  cases l with
  | ackIntent s d =>
    dsimp only [rstep]; split
    · exact List.prefix_refl _
    · by_cases hx : x = s <;> simp [Sys.setShard, hx]
  | ackSync s d =>
    dsimp only [rstep]; split
    · exact List.prefix_refl _
    · by_cases hx : x = s <;> simp [Sys.setShard, Shard.appendLog, hx]
  | incorporate s => by_cases hx : x = s <;> simp [rstep, Sys.setShard, Shard.appendLog, hx]
  | auditAdvance s w => by_cases hx : x = s <;> simp [rstep, Sys.setShard, hx]
  | prune s b' => by_cases hx : x = s <;> simp [rstep, Sys.setShard, Shard.pruneTo, hx]
  | pruneWithGap s b' => by_cases hx : x = s <;> simp [rstep, Sys.setShard, Shard.pruneTo, hx]
  | advanceDerived j w =>
    dsimp only [rstep]; split <;> exact List.prefix_refl _
  | retopo retire fresh map' i =>
    show (S.shards x).log <+: ((S.retopo cfg τ retire fresh map' i).shards x).log
    rw [retopo_shards]
    split
    · rename_i hxf
      have hu := he.2.2.1 x hxf
      rw [((h.shard x).unused hu).1]; exact List.nil_prefix
    · split <;> exact List.prefix_refl _
  | _ => exact List.prefix_refl _

theorem step_cpLog_prefix : S.cpLog <+: (rstep cfg τ S l).cpLog := by
  cases l with
  | ackIntent s d => dsimp only [rstep]; split <;> exact List.prefix_refl _
  | ackSync s d => dsimp only [rstep]; split <;> exact List.prefix_refl _
  | advanceDerived j w => dsimp only [rstep]; split <;> exact List.prefix_refl _
  | retopo retire fresh map' i => exact List.prefix_append _ _
  | _ => exact List.prefix_refl _

theorem step_audit_prefix (hx : ∀ t c x h, l ≠ .expire t c x h) :
    S.audit <+: (rstep cfg τ S l).audit := by
  cases l with
  | expire t c x h => exact absurd rfl (hx t c x h)
  | ackIntent s d => dsimp only [rstep]; split <;> exact List.prefix_append _ _
  | ackSync s d => dsimp only [rstep]; split <;> exact List.prefix_append _ _
  | advanceDerived j w => dsimp only [rstep]; split <;> exact List.prefix_refl _
  | auditAdvance s w => exact List.prefix_append _ _
  | pruneWithGap s b' => exact List.prefix_append _ _
  | retopo retire fresh map' i => exact List.prefix_append _ _
  | read r => exact List.prefix_append _ _
  | emit i t c => exact List.prefix_append _ _
  | destroyKey t i => exact List.prefix_append _ _
  | setHold i t on => exact List.prefix_append _ _
  | takeOn i t => exact List.prefix_append _ _
  | setPipeline i t on => exact List.prefix_append _ _
  | giveUp i r => exact List.prefix_append _ _
  | setReads i k on => exact List.prefix_append _ _
  | _ => exact List.prefix_refl _

theorem step_horizon (hx : ∀ t c x h, l ≠ .expire t c x h) :
    (rstep cfg τ S l).horizon = S.horizon := by
  cases l with
  | expire t c x h => exact absurd rfl (hx t c x h)
  | ackIntent s d => dsimp only [rstep]; split <;> rfl
  | ackSync s d => dsimp only [rstep]; split <;> rfl
  | advanceDerived j w => dsimp only [rstep]; split <;> rfl
  | _ => rfl

theorem step_piped (hx : ∀ t c x h, l ≠ .expire t c x h) : (rstep cfg τ S l).piped = S.piped := by
  cases l with
  | expire t c x h => exact absurd rfl (hx t c x h)
  | ackIntent s d => dsimp only [rstep]; split <;> rfl
  | ackSync s d => dsimp only [rstep]; split <;> rfl
  | advanceDerived j w => dsimp only [rstep]; split <;> rfl
  | _ => rfl

theorem step_now : S.now ≤ (rstep cfg τ S l).now := by
  cases l with
  | tick => exact Nat.le_succ _
  | ackIntent s d => dsimp only [rstep]; split <;> exact Nat.le_refl _
  | ackSync s d => dsimp only [rstep]; split <;> exact Nat.le_refl _
  | advanceDerived j w => dsimp only [rstep]; split <;> exact Nat.le_refl _
  | _ => exact Nat.le_refl _

/-- `I-A8`: only its own step says that a node is away, and when. -/
theorem step_away (h : (rstep cfg τ S l).lastAway x ≠ S.lastAway x) :
    l = .auditAway x ∧ (rstep cfg τ S l).lastAway x = S.now := by
  cases l with
  | auditAway y => 
    by_cases hy : x = y
    · subst hy
      exact ⟨rfl, ite_eq_left rfl⟩
    · exact absurd (ite_eq_right hy) h
  | ackIntent s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | ackSync s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | advanceDerived j w => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | _ => exact absurd rfl h

/-- `I-A8`: a hold is set and lifted by a recorded step only. -/
theorem step_hold (h : (rstep cfg τ S l).auditHold t ≠ S.auditHold t) :
    ∃ i, l = .setHold i t ((rstep cfg τ S l).auditHold t) := by
  cases l with
  | setHold i t' on => 
    by_cases hy : t = t'
    · subst hy
      exact ⟨i, by simp [rstep]⟩
    · exact absurd (ite_eq_right hy) h
  | ackIntent s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | ackSync s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | advanceDerived j w => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | _ => exact absurd rfl h

/-- `I-A8`: and so is a pipeline. -/
theorem step_pipeline (h : (rstep cfg τ S l).pipeline t ≠ S.pipeline t) :
    ∃ i, l = .setPipeline i t ((rstep cfg τ S l).pipeline t) := by
  cases l with
  | setPipeline i t' on => 
    by_cases hy : t = t'
    · subst hy
      exact ⟨i, by simp [rstep]⟩
    · exact absurd (ite_eq_right hy) h
  | ackIntent s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | ackSync s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | advanceDerived j w => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | _ => exact absurd rfl h

/-- `I-A8`: and only a recorded step has a pipeline go without a record. -/
theorem step_given {r : Record} (h : r ∈ (rstep cfg τ S l).givenUp) (hn : r ∉ S.givenUp) :
    ∃ i, l = .giveUp i r := by
  cases l with
  | giveUp i r' =>
    rcases List.mem_append.1 h with h | h
    · exact absurd h hn
    · rw [List.mem_singleton.1 h]; exact ⟨i, rfl⟩
  | ackIntent s d => exact absurd (by revert h; dsimp only [rstep]; split <;> exact id) hn
  | ackSync s d => exact absurd (by revert h; dsimp only [rstep]; split <;> exact id) hn
  | advanceDerived j w => exact absurd (by revert h; dsimp only [rstep]; split <;> exact id) hn
  | _ => exact absurd h hn

/-- `I-NG7`: and the switch for reads. -/
theorem step_reads (h : (rstep cfg τ S l).readsOn k ≠ S.readsOn k) :
    ∃ i, l = .setReads i k ((rstep cfg τ S l).readsOn k) := by
  cases l with
  | setReads i k' on => 
    by_cases hy : k = k'
    · subst hy
      exact ⟨i, by simp [rstep]⟩
    · exact absurd (ite_eq_right hy) h
  | ackIntent s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | ackSync s d => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | advanceDerived j w => exact absurd (by dsimp only [rstep]; split <;> rfl) h
  | _ => exact absurd rfl h

/-- `I-A8`: only an expiry says that records were removed. -/
theorem step_marker (hx : ∀ t c x h, l ≠ .expire t c x h) {c : Cls} {t : TenantId} {x to : Nat}
    (h : Record.expired c t x to ∈ (rstep cfg τ S l).audit) : Record.expired c t x to ∈ S.audit := by
  cases l with
  | expire t c x b => exact absurd rfl (hx t c x b)
  | ackIntent s d =>
    dsimp only [rstep] at h; split at h <;> simpa [Sys.setShard] using h
  | ackSync s d =>
    dsimp only [rstep] at h; split at h <;> simpa [Sys.setShard] using h
  | advanceDerived j w => dsimp only [rstep] at h; split at h <;> exact h
  | read r => simpa [rstep] using h
  | auditAdvance s w =>
    rcases List.mem_append.1 h with h | h
    · exact h
    · obtain ⟨d, _, hd⟩ := List.mem_map.1 h
      cases hd
  | pruneWithGap s b' => simpa [rstep, Sys.setShard] using h
  | retopo retire fresh map' i => simpa [rstep, Sys.retopo] using h
  | emit i t c => simpa [rstep] using h
  | destroyKey t i => simpa [rstep] using h
  | setHold i t on => simpa [rstep] using h
  | takeOn i t => simpa [rstep] using h
  | setPipeline i t on => simpa [rstep] using h
  | giveUp i r => simpa [rstep] using h
  | setReads i k on => simpa [rstep] using h
  | _ => exact h

/-- An expiry, or a step that leaves the horizon where it is. -/
theorem expire_or (l : Label) :
    (∃ t c x h, l = .expire t c x h) ∨ ∀ t c x h, l ≠ .expire t c x h := by
  cases l with
  | expire t c x h => exact Or.inl ⟨t, c, x, h, rfl⟩
  | _ => right; intro _ _ _ _ h; cases h

/-- D13c: the reference's audit log loses nothing but what the horizon passed. -/
theorem step_kept :
    Kept cfg.nodeOf (rstep cfg τ S l).horizon S.audit (rstep cfg τ S l).audit := by
  rcases expire_or l with ⟨t, c, x, h, rfl⟩ | hx
  · refine ⟨_, _, rfl, List.filter_sublist, fun r hr hp => ?_⟩
    rw [List.mem_filter]
    refine ⟨hr, ?_⟩
    show (!(r.tenant == t && r.past cfg.nodeOf
      (rstep cfg τ S (.expire t c x h)).horizon)) = true
    rw [hp, Bool.and_false]; rfl
  · exact kept_of_prefix (step_audit_prefix hx)

/-- `I-A8`: a record leaves the reference's log by an expiry only, without a
    hold, and the pipeline has it. -/
theorem step_leaves (he : enabled cfg τ S l) {r : Record} (hr : r ∈ S.audit)
    (hn : r ∉ (rstep cfg τ S l).audit) :
    S.auditHold r.tenant = false ∧ r ∈ (rstep cfg τ S l).piped := by
  rcases expire_or l with ⟨t, c, x, h, rfl⟩ | hx
  · refine ⟨?_, List.mem_append_right _ hr⟩
    cases ht : r.tenant == t with
    | true => rw [Nat.eq_of_beq_eq_true ht]; exact he.1
    | false =>
      refine absurd (List.mem_append_left _ (List.mem_filter.2 ⟨hr, ?_⟩)) hn
      show (!(r.tenant == t && r.past cfg.nodeOf _)) = true
      rw [ht]; rfl
  · exact absurd ((step_audit_prefix hx).subset hr) hn

theorem step_piped_sub {r : Record} (hr : r ∈ S.piped) : r ∈ (rstep cfg τ S l).piped := by
  rcases expire_or l with ⟨t, c, x, h, rfl⟩ | hx
  · exact List.mem_append_left _ hr
  · rw [step_piped hx]; exact hr

/-- After an expiry the horizon is where it was set, and otherwise where it was. -/
theorem expire_horizon {t ten : TenantId} {c c' : Cls} {x x' b : Nat} :
    (ten = t ∧ c' = c ∧ x' = x ∧ (rstep cfg τ S (.expire t c x b)).horizon ten c' x' = b) ∨
    (rstep cfg τ S (.expire t c x b)).horizon ten c' x' = S.horizon ten c' x' := by
  by_cases h : ten = t ∧ c' = c ∧ x' = x
  · exact Or.inl ⟨h.1, h.2.1, h.2.2, ite_eq_left h⟩
  · exact Or.inr (ite_eq_right h)

theorem step_horizon_le (he : enabled cfg τ S l) (ten : TenantId) (c : Cls) (x : Nat) :
    S.horizon ten c x ≤ (rstep cfg τ S l).horizon ten c x := by
  rcases expire_or l with ⟨t, c', x', h, rfl⟩ | hx
  · rcases expire_horizon (cfg := cfg) (S := S) (t := t) (c := c') (x := x') (b := h)
        (ten := ten) (c' := c) (x' := x) with ⟨rfl, rfl, rfl, hb⟩ | hb
    · rw [hb]; exact he.2.1
    · rw [hb]; exact Nat.le_refl _
  · rw [step_horizon hx]; exact Nat.le_refl _

/-- Every security-relevant event is recorded, route (a), by the step that
    produces it. -/
theorem step_records (e : Event) (he : e ∈ l.events S.now) :
    Record.single e.id e.tenant e.cls e.time ∈ (rstep cfg τ S l).audit := by
  cases l with
  | ackIntent s d =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    dsimp only [rstep]; split <;> simp [Sys.setShard]
  | ackSync s d =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    dsimp only [rstep]; split <;> simp [Sys.setShard]
  | read r =>
    simp only [Label.events] at he
    split at he
    · simp only [List.mem_singleton] at he; subst he; simp [rstep]
    · cases he
  | destroyKey t i =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | emit i t c =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | retopo retire fresh map' i =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep, Sys.retopo]
  | setHold i t on =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | setPipeline i t on =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | giveUp i r =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | setReads i k on =>
    simp only [Label.events, List.mem_singleton] at he; subst he
    simp [rstep]
  | _ => simp [Label.events] at he

theorem step_durable (c : ChunkId) (h1 : S.durable c = true)
    (h2 : (rstep cfg τ S l).durable c = false) : l = .gc c ∨ l = .loseChunk c := by
  cases l with
  | ackIntent s d => dsimp only [rstep] at h2; split at h2 <;> simp [Sys.setShard, h1] at h2
  | ackSync s d => dsimp only [rstep] at h2; split at h2 <;> simp [Sys.setShard, h1] at h2
  | advanceDerived j w => dsimp only [rstep] at h2; split at h2 <;> simp [h1] at h2
  | writeChunk c' => simp only [rstep] at h2; split at h2 <;> simp_all
  | gc c' =>
    simp only [rstep] at h2; split at h2
    · rename_i hc; subst hc; exact Or.inl rfl
    · simp_all
  | loseChunk c' =>
    simp only [rstep] at h2; split at h2
    · rename_i hc; subst hc; exact Or.inr rfl
    · simp_all
  | _ => simp_all [rstep, Sys.setShard, Sys.retopo]

/-- The boundary only advances by a prune. -/
theorem step_b (x : ShardId)
    (hb : (S.shards x).b < ((rstep cfg τ S l).shards x).b) :
    (∃ b', l = .prune x b') ∨ (∃ b', l = .pruneWithGap x b') := by
  cases l with
  | prune s b' =>
    by_cases hx : x = s
    · subst hx; exact Or.inl ⟨b', rfl⟩
    · exfalso; simp [rstep, Sys.setShard, hx] at hb
  | pruneWithGap s b' =>
    by_cases hx : x = s
    · subst hx; exact Or.inr ⟨b', rfl⟩
    · exfalso; simp [rstep, Sys.setShard, hx] at hb
  | ackIntent s d =>
    exfalso; dsimp only [rstep] at hb; split at hb
    · exact Nat.lt_irrefl _ hb
    · by_cases hx : x = s
      · subst hx; simp [Sys.setShard] at hb
      · simp [Sys.setShard, hx] at hb
  | ackSync s d =>
    exfalso; dsimp only [rstep] at hb; split at hb
    · exact Nat.lt_irrefl _ hb
    · by_cases hx : x = s
      · subst hx; simp [Sys.setShard, Shard.appendLog] at hb
      · simp [Sys.setShard, hx] at hb
  | incorporate s =>
    exfalso
    by_cases hx : x = s
    · subst hx; simp [rstep, Sys.setShard, Shard.appendLog] at hb
    · simp [rstep, Sys.setShard, hx] at hb
  | auditAdvance s w =>
    exfalso
    by_cases hx : x = s
    · subst hx; simp [rstep, Sys.setShard] at hb
    · simp [rstep, Sys.setShard, hx] at hb
  | advanceDerived j w =>
    exfalso; dsimp only [rstep] at hb; split at hb <;> exact Nat.lt_irrefl _ hb
  | retopo retire fresh map' i =>
    exfalso
    change (S.shards x).b < ((S.retopo cfg τ retire fresh map' i).shards x).b at hb
    rw [retopo_shards] at hb
    split at hb
    · exact Nat.not_lt_zero _ hb
    · split at hb <;> exact Nat.lt_irrefl _ hb
  | _ => exact absurd hb (Nat.lt_irrefl _)

/-! ## Truth membership follows a key across steps (for (D) and (R)) -/

/-- A write identity held by a shard's log or intents is still held by that
    shard's log or intents after any step. -/
theorem step_memLI_at (h : Inv cfg τ S) (he : enabled cfg τ S l) {i : Nat} (x : ShardId)
    (hx : i ∈ ((S.shards x).log ++ (S.shards x).intents).map Delta.idem) :
    i ∈ (((rstep cfg τ S l).shards x).log ++ ((rstep cfg τ S l).shards x).intents).map
      Delta.idem := by
  rw [List.map_append, List.mem_append] at hx
  rcases hx with hx | hx
  · have hs := ((step_log_prefix h he x).map Delta.idem).subset hx
    rw [List.map_append]; exact List.mem_append_left _ hs
  · -- an intent: still an intent, or incorporated into the same shard's log
    cases l with
    | incorporate s =>
      dsimp only [rstep]
      by_cases hxs : x = s
      · subst hxs
        rw [setShard_self, List.map_append]
        apply List.mem_append_left
        simp only [Shard.appendLog, List.map_append]
        apply List.mem_append_right
        obtain ⟨d, hd, rfl⟩ := List.mem_map.1 hx
        exact List.mem_map_of_mem ((perm_sortP _).mem_iff.2 hd)
      · exact (by rw [setShard_other _ _ hxs, List.map_append]; exact List.mem_append_right _ hx)
    | ackIntent s d =>
      dsimp only [rstep]; split
      · rw [List.map_append]; exact List.mem_append_right _ hx
      · by_cases hxs : x = s
        · subst hxs; rw [setShard_self]; simp only [List.map_append, List.mem_append]
          exact Or.inr (Or.inl hx)
        · rw [setShard_other _ _ hxs, List.map_append]; exact List.mem_append_right _ hx
    | ackSync s d =>
      dsimp only [rstep]; split
      · rw [List.map_append]; exact List.mem_append_right _ hx
      · by_cases hxs : x = s
        · subst hxs; rw [setShard_self]; simp only [Shard.appendLog, List.map_append,
            List.mem_append]
          exact Or.inr hx
        · rw [setShard_other _ _ hxs, List.map_append]; exact List.mem_append_right _ hx
    | auditAdvance s w =>
      by_cases hxs : x = s
      · subst hxs; simp only [rstep, Sys.setShard, ite_true, List.map_append, List.mem_append]
        exact Or.inr hx
      · simp only [rstep, Sys.setShard, hxs, ite_false, List.map_append, List.mem_append]
        exact Or.inr hx
    | prune s b' =>
      dsimp only [rstep]
      by_cases hxs : x = s
      · subst hxs; rw [setShard_self]; simp only [Shard.pruneTo, List.map_append,
          List.mem_append]
        exact Or.inr hx
      · rw [setShard_other _ _ hxs, List.map_append]; exact List.mem_append_right _ hx
    | pruneWithGap s b' =>
      by_cases hxs : x = s
      · subst hxs; simp only [rstep, Sys.setShard, ite_true, Shard.pruneTo, List.map_append,
          List.mem_append]
        exact Or.inr hx
      · simp only [rstep, Sys.setShard, hxs, ite_false, List.map_append, List.mem_append]
        exact Or.inr hx
    | advanceDerived j w =>
      dsimp only [rstep]; split <;> (rw [List.map_append]; exact List.mem_append_right _ hx)
    | retopo retire fresh map' i =>
      obtain ⟨d, hd, rfl⟩ := List.mem_map.1 hx
      have hu : (S.shards x).used = true := by
        cases hu : (S.shards x).used
        · rw [((h.shard x).unused hu).2] at hd; cases hd
        · rfl
      have hxf : x ∉ fresh := fun hf => by have := he.2.2.1 x hf; rw [hu] at this; cases this
      have hxr : x ∉ retire := fun hr => by
        rw [(he.2.1 x hr).2.2] at hd; cases hd
      show _ ∈ (((S.retopo cfg τ retire fresh map' i).shards x).log ++
        ((S.retopo cfg τ retire fresh map' i).shards x).intents).map Delta.idem
      rw [retopo_shards, ite_eq_right hxf, ite_eq_right hxr, List.map_append]
      exact List.mem_append_right _ (List.mem_map_of_mem hd)
    | _ => exact (by rw [List.map_append]; exact List.mem_append_right _ hx)

theorem step_memLI (h : Inv cfg τ S) (he : enabled cfg τ S l) {i : Nat}
    (hm : ∃ x, i ∈ ((S.shards x).log ++ (S.shards x).intents).map Delta.idem) :
    ∃ x, i ∈ (((rstep cfg τ S l).shards x).log ++ ((rstep cfg τ S l).shards x).intents).map
      Delta.idem :=
  let ⟨x, hx⟩ := hm; ⟨x, step_memLI_at h he x hx⟩

/-! ## A key's write identities follow it through splits and merges -/

theorem retopo_follow (h : Inv cfg τ S) {retire fresh : List ShardId} {map' : Key → ShardId}
    {j : Nat} (G : RetopoOK S retire fresh map') (k : Key) {i : Nat}
    (hm : i ∈ (S.shards (S.map k)).truthIdems) :
    i ∈ ((S.retopo cfg τ retire fresh map' j).shards (map' k)).truthIdems := by
  obtain ⟨hu, _, _⟩ := h.mapLive k
  rcases G.hMoves k with hk | ⟨hr, hf⟩
  · have hnr : S.map k ∉ retire := fun hm' => notFresh G hu (hk ▸ G.hCovers k hm')
    rw [hk, retopo_shards, ite_eq_right (notFresh G hu), ite_eq_right hnr]
    exact hm
  · rw [retopo_shards, ite_eq_left hf]
    have hi := (G.hRetire _ hr).2.2
    unfold Shard.truthIdems at hm ⊢
    rw [hi, List.append_nil] at hm
    apply List.mem_append_left
    simp only [freshShard, List.mem_flatten, List.mem_map]
    exact ⟨_, ⟨S.map k, hr, rfl⟩, hm⟩

theorem setShard_follow {f : Shard → Shard} {s : ShardId}
    (hf : ∀ i, i ∈ (S.shards s).truthIdems → i ∈ (f (S.shards s)).truthIdems)
    (k : Key) {i : Nat} (hm : i ∈ (S.shards (S.map k)).truthIdems) :
    i ∈ ((S.setShard s f).shards ((S.setShard s f).map k)).truthIdems := by
  rw [setShard_map]
  by_cases hx : S.map k = s
  · rw [hx, setShard_self]; rw [hx] at hm; exact hf i hm
  · rw [setShard_other _ _ hx]; exact hm

theorem truth_mono_of {sh sh' : Shard} (hinh : sh'.inherited = sh.inherited)
    (hli : ∀ d ∈ sh.log ++ sh.intents, d ∈ sh'.log ++ sh'.intents) :
    ∀ i, i ∈ sh.truthIdems → i ∈ sh'.truthIdems := by
  intro i hi
  unfold Shard.truthIdems at hi ⊢
  rw [hinh]
  rcases List.mem_append.1 hi with hi | hi
  · exact List.mem_append_left _ hi
  · obtain ⟨d, hd, rfl⟩ := List.mem_map.1 hi
    exact List.mem_append_right _ (List.mem_map_of_mem (hli d hd))

theorem step_follow (h : Inv cfg τ S) (he : enabled cfg τ S l) (k : Key) {i : Nat}
    (hm : i ∈ (S.shards (S.map k)).truthIdems) :
    i ∈ ((rstep cfg τ S l).shards ((rstep cfg τ S l).map k)).truthIdems := by
  cases l with
  | ackIntent s d =>
    dsimp only [rstep]; split
    · exact hm
    · refine setShard_follow (truth_mono_of rfl ?_) k hm
      intro d' hd'
      rcases List.mem_append.1 hd' with hd' | hd'
      · exact List.mem_append_left _ hd'
      · exact List.mem_append_right _ (List.mem_append_left _ hd')
  | ackSync s d =>
    dsimp only [rstep]; split
    · exact hm
    · refine setShard_follow (truth_mono_of rfl ?_) k hm
      intro d' hd'
      simp only [Shard.appendLog, List.mem_append] at hd' ⊢
      rcases hd' with hd' | hd'
      · exact Or.inl (Or.inl hd')
      · exact Or.inr hd'
  | incorporate s =>
    refine setShard_follow (f := fun sh => { sh.appendLog (sortP sh.intents) with intents := [] })
      (truth_mono_of rfl ?_) k hm
    intro d' hd'
    simp only [Shard.appendLog, List.mem_append, List.not_mem_nil, or_false] at hd' ⊢
    rcases hd' with hd' | hd'
    · exact Or.inl hd'
    · exact Or.inr ((perm_sortP _).mem_iff.2 hd')
  | auditAdvance s w =>
    show i ∈ ((S.setShard s (fun sh => { sh with auditW := w })).shards
      ((S.setShard s (fun sh => { sh with auditW := w })).map k)).truthIdems
    exact setShard_follow (truth_mono_of rfl (fun _ hd => hd)) k hm
  | prune s b' =>
    show i ∈ ((S.setShard s (fun sh => sh.pruneTo b')).shards
      ((S.setShard s (fun sh => sh.pruneTo b')).map k)).truthIdems
    exact setShard_follow (truth_mono_of rfl (fun _ hd => hd)) k hm
  | pruneWithGap s b' =>
    show i ∈ ((S.setShard s (fun sh => { sh.pruneTo b' with auditW := b' })).shards
      ((S.setShard s (fun sh => { sh.pruneTo b' with auditW := b' })).map k)).truthIdems
    exact setShard_follow (truth_mono_of rfl (fun _ hd => hd)) k hm
  | advanceDerived j w => dsimp only [rstep]; split <;> exact hm
  | retopo retire fresh map' j =>
    obtain ⟨_, hR, hF, hM, hC, hT⟩ := he
    exact retopo_follow h ⟨hR, hF, hM, hC, hT⟩ k hm
  | _ => exact hm

/-- An acknowledged write is in the truth of its key's shard right after. -/
theorem ack_follow {s : ShardId} {d : Delta}
    (hl : l = .ackIntent s d ∨ l = .ackSync s d) (he : enabled cfg τ S l) :
    d.idem ∈ ((rstep cfg τ S l).shards ((rstep cfg τ S l).map d.key)).truthIdems := by
  rcases hl with rfl | rfl
  · have hmap : S.map d.key = s := he.2.2.1
    dsimp only [rstep]; split
    · rename_i hm; rw [hmap]; exact hm
    · rw [setShard_map, hmap, setShard_self]
      unfold Shard.truthIdems
      simp
  · have hmap : S.map d.key = s := he.1.2.2.1
    dsimp only [rstep]; split
    · rename_i hm; rw [hmap]; exact hm
    · rw [setShard_map, hmap, setShard_self]
      unfold Shard.truthIdems
      simp [Shard.appendLog]

/-! ## Monotonicity along a trace -/

theorem prefix_mono {α : Type} (f : Nat → List α) (hs : ∀ t, f t <+: f (t + 1)) :
    ∀ t t', t ≤ t' → f t <+: f t' := by
  intro t t' h
  induction h with
  | refl => exact List.prefix_refl _
  | step _ ih => exact ih.trans (hs _)

theorem prop_mono (P : Nat → Prop) (hs : ∀ t, P t → P (t + 1)) :
    ∀ t t', t ≤ t' → P t → P t' := by
  intro t t' h
  induction h with
  | refl => exact id
  | step _ ih => exact fun hp => hs _ (ih hp)

section Trace

variable {E : Exec} (hR : Reference E) (hF : InF E)
include hR hF

theorem trace_inv (t : Nat) : Inv E.cfg t (E.sys t) := inv_all hR hF t

omit hF in
theorem trace_step (t : Nat) :
    enabled E.cfg t (E.sys t) (E.label t) ∧
      E.sys (t + 1) = rstep E.cfg t (E.sys t) (E.label t) := hR.2.1 t

theorem trace_log_prefix (x : ShardId) :
    ∀ t t', t ≤ t' → ((E.sys t).shards x).log <+: ((E.sys t').shards x).log :=
  prefix_mono (fun t => ((E.sys t).shards x).log) (fun t => by
    rw [(trace_step hR t).2]
    exact step_log_prefix (trace_inv hR hF t) (trace_step hR t).1 x)

omit hF in
omit hF in
theorem trace_kept (t : Nat) :
    Kept E.cfg.nodeOf (E.sys (t + 1)).horizon (E.sys t).audit (E.sys (t + 1)).audit := by
  rw [(trace_step hR t).2]; exact step_kept

omit hF in
theorem trace_horizon (t : Nat) (ten : TenantId) (c : Cls) (x : Nat) :
    (E.sys t).horizon ten c x ≤ (E.sys (t + 1)).horizon ten c x := by
  rw [(trace_step hR t).2]; exact step_horizon_le (trace_step hR t).1 ten c x

omit hF in
/-- `I-A8`: a horizon is never ahead of the clock, and the log says where it
    is. -/
theorem trace_expired : ∀ t ten c x, 0 < (E.sys t).horizon ten c x →
    (E.sys t).horizon ten c x ≤ (E.sys t).now ∧
    Record.expired c ten x ((E.sys t).horizon ten c x) ∈ (E.sys t).audit := by
  intro t
  induction t with
  | zero => intro ten c x h; rw [hR.1] at h; exact absurd h (Nat.lt_irrefl 0)
  | succ t ih =>
    intro ten c x h
    obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at h ⊢
    rcases expire_or (E.label t) with ⟨t', c', x', b, hl⟩ | hx
    · rw [hl] at he h ⊢
      rcases expire_horizon (cfg := E.cfg) (S := E.sys t) (t := t') (c := c') (x := x')
          (b := b) (ten := ten) (c' := c) (x' := x) with ⟨rfl, rfl, rfl, hb⟩ | hb
      · rw [hb]
        exact ⟨Nat.le_trans (Nat.le_add_right _ _) he.2.2.1,
          List.mem_append_right _ (List.mem_singleton_self _)⟩
      · rw [hb] at h ⊢
        obtain ⟨h1, h3⟩ := ih ten c x h
        obtain ⟨kept, new, ha, _, hk⟩ :=
          step_kept (cfg := E.cfg) (S := E.sys t) (l := .expire t' c' x' b)
        refine ⟨h1, ha ▸ List.mem_append_left _ (hk _ h3 ?_)⟩
        simp only [Record.past, decide_eq_false_iff_not]
        rw [hb]; exact Nat.lt_irrefl _
    · rw [step_horizon hx] at h ⊢
      obtain ⟨h1, h3⟩ := ih ten c x h
      exact ⟨Nat.le_trans h1 step_now, (step_audit_prefix hx).subset h3⟩

omit hF in
/-- `I-A8`: and the log never says that more was removed. -/
theorem trace_marker : ∀ t ten c x to, Record.expired c ten x to ∈ (E.sys t).audit →
    to ≤ (E.sys t).horizon ten c x := by
  intro t
  induction t with
  | zero => intro ten c x to h; rw [hR.1] at h; cases h
  | succ t ih =>
    intro ten c x to h
    obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at h ⊢
    rcases expire_or (E.label t) with ⟨t', c', x', b, hl⟩ | hx
    · rw [hl] at he h ⊢
      rcases List.mem_append.1 h with h | h
      · exact Nat.le_trans (ih ten c x to (List.mem_filter.1 h).1) (step_horizon_le he ten c x)
      · cases List.mem_singleton.1 h
        exact Nat.le_of_eq (ite_eq_left ⟨rfl, rfl, rfl⟩).symm
    · exact Nat.le_trans (ih ten c x to (step_marker hx h)) (step_horizon_le he ten c x)

omit hF in
/-- `I-A8`: a node was last away in the past. -/
theorem trace_away : ∀ t x, (E.sys t).lastAway x ≤ (E.sys t).now := by
  intro t
  induction t with
  | zero => intro x; rw [hR.1]; exact Nat.le_refl 0
  | succ t ih =>
    intro x
    rw [(trace_step hR t).2]
    refine Nat.le_trans ?_ step_now
    cases Nat.decEq ((rstep E.cfg t (E.sys t) (E.label t)).lastAway x) ((E.sys t).lastAway x) with
    | isFalse h => rw [(step_away h).2]; exact Nat.le_refl _
    | isTrue h => rw [h]; exact ih x

omit hF in
theorem trace_horizon_now (t : Nat) (ten : TenantId) (c : Cls) (x : Nat) :
    (E.sys t).horizon ten c x ≤ (E.sys t).now := by
  rcases Nat.eq_zero_or_pos ((E.sys t).horizon ten c x) with h | h
  · rw [h]; exact Nat.zero_le _
  · exact (trace_expired hR t ten c x h).1

omit hF in
/-- Until the horizon passes an event its record is in the audit log. -/
theorem trace_record {t₀ t : Nat} (h : t₀ < t) {e : Event} (he : e ∈ E.eventsAt t₀)
    (hin : E.inHorizon e t) :
    Record.single e.id e.tenant e.cls e.time ∈ (E.sys t).audit := by
  refine kept_along (trace_kept hR) (trace_horizon hR) h ?_ (single_kept hin)
  rw [(trace_step hR t₀).2]; exact step_records e he

/-- History: every write acknowledged before `t` is in the truth of its key's
    shard at `t`. -/
theorem trace_hist : ∀ t, ∀ t₀, t₀ < t → ∀ s₀ d, E.ack t₀ s₀ d →
    d.idem ∈ ((E.sys t).shards ((E.sys t).map d.key)).truthIdems := by
  intro t
  induction t with
  | zero => intro t₀ h; exact absurd h (Nat.not_lt_zero _)
  | succ t ih =>
    intro t₀ h s₀ d hack
    obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs]
    rcases Nat.lt_succ_iff_lt_or_eq.1 h with h | h
    · exact step_follow (trace_inv hR hF t) he d.key (ih t₀ h s₀ d hack)
    · subst h
      exact ack_follow hack he

end Trace

/-! ## The clauses -/

theorem retopo_sigma (h : Inv cfg τ S) {retire fresh : List ShardId} {map' : Key → ShardId}
    {j : Nat} (G : RetopoOK S retire fresh map') :
    S.sigma = (S.retopo cfg τ retire fresh map' j).sigma := by
  funext k
  obtain ⟨hu, _, _⟩ := h.mapLive k
  show (S.shards (S.map k)).visible k =
    ((S.retopo cfg τ retire fresh map' j).shards (map' k)).visible k
  rcases G.hMoves k with hk | ⟨_, hf⟩
  · have hnr : S.map k ∉ retire := fun hm' => notFresh G hu (hk ▸ G.hCovers k hm')
    rw [hk, retopo_shards, ite_eq_right (notFresh G hu), ite_eq_right hnr]
  · rw [retopo_shards, ite_eq_left hf]
    simp [Shard.visible, Shard.kappa, freshShard, fold, restrict, Sys.sigma]

theorem ref_T {E : Exec} (hR : Reference E) (hF : InF E) : T E := by
  refine ⟨fun t s hu => ((trace_inv hR hF t).shard s).refine hu,
    fun t X hX => ?_, fun t ht => ?_, fun t s hr => ((trace_inv hR hF t).shard s).retired hr,
    fun κ L b b' h => fold_compaction κ L b b' h⟩
  · obtain ⟨_, a, b, c⟩ := (trace_inv hR hF t).derived X hX
    exact ⟨a, b, c⟩
  · obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs]
    cases hl : E.label t with
    | retopo retire fresh map' j =>
      rw [hl] at he
      obtain ⟨_, hR', hF', hM, hC, hT⟩ := he
      exact retopo_sigma (trace_inv hR hF t) ⟨hR', hF', hM, hC, hT⟩
    | _ => rw [hl] at ht; cases ht

theorem ref_O {E : Exec} (hR : Reference E) (hF : InF E) : O E := by
  refine ⟨fun t t' h => ⟨fun s => trace_log_prefix hR hF s t t' h, ?_⟩, ?_, ⟨?_, ?_⟩, ?_⟩
  · exact prefix_mono (fun t => (E.sys t).cpLog) (fun t => by
      rw [(trace_step hR t).2]; exact step_cpLog_prefix) t t' h
  · intro t s r hr r' hr'
    have e1 := ((trace_inv hR hF t).shard s).replicas r hr
    have e2 := ((trace_inv hR hF t).shard s).replicas r' hr'
    rw [e1, e2]; exact Or.inl (List.prefix_refl _)
  · intro t s
    have hn := ((trace_inv hR hF t).shard s).nodup
    rw [List.map_append, List.nodup_append] at hn
    exact hn.1
  · intro t t' s i h hi
    exact ((trace_log_prefix hR hF s t t' h).map Delta.idem).subset hi
  · intro t s hl
    obtain ⟨_, hs⟩ := trace_step hR t
    rw [hs, hl]
    show ((((E.sys t).setShard s fun sh =>
        { sh.appendLog (sortP sh.intents) with intents := [] }).shards s).log.drop
        ((E.sys t).shards s).log.length).Pairwise _
    rw [setShard_self]
    simp only [Shard.appendLog, List.drop_left]
    exact (List.pairwise_mergeSort
      (fun a b c hab hbc => by simp only [decide_eq_true_eq] at *; omega)
      (fun a b => by simp only [Bool.or_eq_true, decide_eq_true_eq]; omega) _).imp
      (fun h => by simpa using h)

theorem ref_D {E : Exec} (hR : Reference E) (hF : InF E) : D E := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · intro t s d hack t' ht'
    have h1 : ∃ x, d.idem ∈ (((E.sys (t + 1)).shards x).log ++
        ((E.sys (t + 1)).shards x).intents).map Delta.idem := by
      have hm := trace_hist hR hF (t + 1) t (Nat.lt_succ_self t) s d hack
      unfold Shard.truthIdems at hm
      rcases List.mem_append.1 hm with hm | hm
      · obtain ⟨x, hx⟩ := (trace_inv hR hF (t + 1)).inhLogged _ _ hm
        exact ⟨x, by rw [List.map_append]; exact List.mem_append_left _ hx⟩
      · exact ⟨_, hm⟩
    exact prop_mono (fun u => ∃ x, d.idem ∈ (((E.sys u).shards x).log ++
        ((E.sys u).shards x).intents).map Delta.idem)
      (fun u hu => by
        obtain ⟨he, hs⟩ := trace_step hR u
        rw [hs]; exact step_memLI (trace_inv hR hF u) he hu) (t + 1) t' ht' h1
  · intro t s d _ t' _ c _ hc
    exact (trace_inv hR hF t').chunks c hc
  · intro t s d hd hl
    exact (trace_inv hR hF t).keys s d hd hl
  · intro t
    exact ⟨fun s _ _ => ⟨(trace_inv hR hF t).copies _,
      ((trace_inv hR hF t).shard s).transferable⟩, (trace_inv hR hF t).copies _,
      (trace_inv hR hF t).copies _⟩

theorem ref_R {E : Exec} (hR : Reference E) (hF : InF E) : R E := by
  intro t r hl
  obtain ⟨he, _⟩ := trace_step hR t
  rw [hl] at he
  have ha : r.answer = refAnswer (E.sys t) r := he.1
  unfold refAnswer at ha
  dsimp only at ha
  split at ha
  · rename_i hi
    rw [ha]
    -- covers, for any write in the truth of shard `s`, at the latest prefix
    have cov : ∀ i, i ∈ ((E.sys t).shards ((E.sys t).map r.key)).truthIdems →
        (E.sys t).covers ((E.sys t).map r.key)
          ((E.sys t).shards ((E.sys t).map r.key)).log.length i := by
      intro i hi'
      unfold Shard.truthIdems at hi'
      rw [hi, List.append_nil] at hi'
      unfold Sys.covers
      rw [List.take_length]
      exact List.mem_append.1 hi'
    refine ⟨Nat.le_refl _, rfl, ?_⟩
    unfold floorOK
    cases r.surface with
    | posix =>
      intro t₀ h₀ s₀ d hd hk
      have hack : E.ack t₀ s₀ d := by
        rcases hd with ⟨hd, _⟩ | hd
        · exact Or.inl hd
        · exact Or.inr hd
      have hm := trace_hist hR hF t t₀ h₀ s₀ d hack
      rw [hk] at hm
      exact cov _ hm
    | object =>
      refine ⟨fun i hi' => ?_, fun p _ t₀ h₀ s₀ d hack _ _ hk => ?_⟩
      · exact Nat.lt_of_lt_of_le hi'
          (trace_log_prefix hR hF _ (t - r.maxAge) t (Nat.sub_le t _)).length_le
      · have hm := trace_hist hR hF t t₀ h₀ s₀ d hack
        rw [hk] at hm
        exact cov _ hm
  · rw [ha]; trivial

theorem ref_I {E : Exec} (hR : Reference E) (hF : InF E) : I E := by
  refine ⟨fun t c hc => (trace_inv hR hF t).chunks c (Or.inl hc), ?_, ?_⟩
  · intro t c h1 h2
    obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at h2
    rcases step_durable c h1 h2 with hl | hl
    · rw [hl] at he
      obtain ⟨hlive, _, hhold⟩ := he
      refine ⟨fun ⟨x, hu, hr, hc⟩ => hlive ⟨x, _, Or.inl ⟨hu, hr, rfl⟩, ?_⟩, hhold, hlive⟩
      rw [← Shard.visible_eq_viewAt]; exact hc
    · exact absurd hl (hF.2 t c)
  · intro t s hb
    obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at hb ⊢
    rcases step_b s hb with ⟨b', hl⟩ | ⟨b', hl⟩
    · have hm := fun q => quorum_same (S := E.sys t) (hR.2.2.2 t (.shard s) (by rw [hl]; exact fun _ _ e => nomatch e)
        (by rw [hl]; exact fun e => nomatch e)) q
      rw [hl] at he ⊢
      obtain ⟨_, _, hba, ⟨hcd, hcp⟩, hmaj, htr⟩ := he
      dsimp only [rstep]
      simp only [setShard_self, setShard_derived, setShard_pins, setShard_now,
        setShard_copies, Shard.pruneTo]
      exact ⟨hcd, hcp, hba, Cfg.quorum_frame rfl rfl (hm hmaj), htr⟩
    · have hm := fun q => quorum_same (S := E.sys t) (hR.2.2.2 t (.shard s) (by rw [hl]; exact fun _ _ e => nomatch e)
        (by rw [hl]; exact fun e => nomatch e)) q
      rw [hl] at he ⊢
      obtain ⟨_, _, _, _, ⟨hcd, hcp⟩, hmaj, htr, _⟩ := he
      dsimp only [rstep]
      simp only [Sys.setShard, ite_true, Shard.pruneTo]
      exact ⟨hcd, hcp, Nat.le_refl _, Cfg.quorum_frame rfl rfl (hm hmaj), htr⟩

theorem ref_A {E : Exec} (hR : Reference E) (hF : InF E)
    (hX : E.cfg.tenantExport = exportFor) : A E := by
  refine ⟨fun t₀ t h e he _ hin => Or.inl (Or.inl (trace_record hR h he hin)),
    fun t => ⟨trace_kept hR t, (trace_inv hR hF t).copies _⟩,
    ⟨trace_horizon hR, fun t ten c x hh => ?_, trace_expired hR, trace_marker hR,
      fun t r hr hn => ?_, fun t r hr => ?_,
      trace_away hR,
      fun t x h => by rw [(trace_step hR t).2] at h ⊢; exact step_away h,
      fun t ten h => by rw [(trace_step hR t).2] at h ⊢; exact step_hold h,
      fun t ten h => by rw [(trace_step hR t).2] at h ⊢; exact step_pipeline h,
      fun t r h hn => by rw [(trace_step hR t).2] at h; exact step_given h hn,
      by rw [hR.1]; rfl⟩,
    ⟨fun t r hl hs => ?_, fun t k h => by rw [(trace_step hR t).2] at h ⊢; exact step_reads h⟩,
    hR.2.2.1,
    fun t₀ t h e he _ hin => Or.inl (Or.inl ?_)⟩
  · obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at hh ⊢
    rcases expire_or (E.label t) with ⟨t', c', x', b, hl⟩ | hx
    · rw [hl] at he hh ⊢
      rcases expire_horizon (cfg := E.cfg) (S := E.sys t) (t := t') (c := c') (x := x')
          (b := b) (ten := ten) (c' := c) (x' := x) with ⟨rfl, rfl, rfl, hb⟩ | hb
      · rw [hb]; exact ⟨he.1, he.2.2.1, fun _ => he.2.2.2.1, he.2.2.2.2⟩
      · rw [hb] at hh; exact absurd hh (Nat.lt_irrefl _)
    · rw [step_horizon hx] at hh; exact absurd hh (Nat.lt_irrefl _)
  · obtain ⟨he, hs⟩ := trace_step hR t
    rw [hs] at hn ⊢
    have h1 := step_leaves he hr hn
    exact ⟨h1.1, fun _ => Or.inl h1.2⟩
  · rw [(trace_step hR t).2]; exact step_piped_sub hr
  · have he := (trace_step hR t).1
    rw [hl] at he
    exact he.2.2 hs
  · rw [hX]; unfold exportFor
    rw [List.mem_filter]
    exact ⟨trace_record hR h he hin, Nat.beq_refl e.tenant⟩

/-- **Satisfiability.** Every execution of the reference system — whose
    tenant export is the tenant filter of the audit log — inside the
    failure model satisfies the safety clauses (T), (O), (D), (R), (I), (A). -/
theorem reference_satisfies {E : Exec} (hR : Reference E) (hF : InF E)
    (hX : E.cfg.tenantExport = exportFor) : SafetyTODRIA E :=
  ⟨ref_T hR hF, ref_O hR hF, ref_D hR hF, ref_R hR hF, ref_I hR hF, ref_A hR hF hX⟩

end Kiseki.Theorem
