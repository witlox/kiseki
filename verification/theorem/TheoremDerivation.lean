/-
  Phase 23b — derivation: the safety lemmas imply the safety clauses, for
  every execution, not only the reference system's.

  Each clause theorem takes as explicit arguments exactly the lemmas its
  proof uses, and the build's unused-variable linter rejects one that is not
  used. The lemma index in `specs/theorem.md` §5 is checked against these
  signatures by `verification/lemma-index.py`: an ID's role is a clause whose
  proof takes it.

  `T_compaction` needs no lemma: it is a fact about `fold` (D4–D5), proved in
  `TheoremReference.lean`'s model section and imported from there.
-/
import TheoremLemmas
import TheoremReference

namespace Kiseki.Theorem

theorem mono_prefix {α : Type} (f : Nat → List α) (hs : ∀ t, f t <+: f (t + 1)) :
    ∀ t t', t ≤ t' → f t <+: f t' := by
  intro t t' h
  induction h with
  | refl => exact List.prefix_refl _
  | step _ ih => exact ih.trans (hs _)

theorem mono_prop (P : Nat → Prop) (hs : ∀ t, P t → P (t + 1)) :
    ∀ t t', t ≤ t' → P t → P t' := by
  intro t t' h
  induction h with
  | refl => exact id
  | step _ ih => exact fun hp => hs _ (ih hp)

variable {E : Exec}

/-! ## (T) -/

theorem clause_T (hX3 : I_X3 E) (hV1 : I_V1 E) (hV2 : I_V2 E) (hL14 : I_L14 E)
    (hL17 : I_L17 E) (hL15 : I_L15 E) (hL16 : I_L16 E) : T E := by
  refine ⟨hX3, fun t X hX => ⟨hV1 t X hX, hV2.1 t X hX⟩, fun t ht => ?_,
    hL16.2.2, fun κ L b b' h => fold_compaction κ L b b' h⟩
  cases hl : E.label t with
  | retopo retire fresh map' i =>
    rcases hL15.2.2 t retire fresh map' i hl with h1 | h1
    · exact hL17 t retire fresh map' i hl h1
    · exact hL14 t retire fresh map' i hl h1
  | _ => rw [hl] at ht; cases ht

/-! ## (O) -/

theorem clause_O (hL3 : I_L3 E) (hL1 : I_L1 E) (hL15 : I_L15 E) (hL16 : I_L16 E) : O E := by
  refine ⟨fun t t' h => ⟨fun s => mono_prefix (fun u => ((E.sys u).shards s).log)
      (fun u => hL3 u s) t t' h,
      mono_prefix (fun u => (E.sys u).cpLog) hL15.1 t t' h⟩,
    hL1, ⟨hL16.1, fun t t' s i h hi => ?_⟩, hL16.2.1⟩
  exact ((mono_prefix (fun u => ((E.sys u).shards s).log) (fun u => hL3 u s) t t' h).map
    Delta.idem).subset hi

/-! ## (D) -/

/-- Chunks referenced by a live prefix or a pending intent are durable at
    every step: newly referenced ones by `I-L5`, and a referenced one is never
    lost, by `I-C2` (current state and intents) and `I-V4` (live prefixes). -/
theorem refs_durable (hL5 : I_L5 E) (hC2 : I_C2 E) (hV4 : I_V4 E) :
    ∀ t c, ((E.sys t).refsLive c ∨ (E.sys t).refsIntent c) → (E.sys t).durable c = true := by
  intro t
  induction t with
  | zero => exact hL5.1
  | succ t ih =>
    intro c hc
    rcases hL5.2 t c hc with hp | hd
    · have hd := ih c hp
      cases hd' : (E.sys (t + 1)).durable c with
      | true => rfl
      | false =>
        exfalso
        rcases hp with hp | hp
        · exact hV4 t c hd hd' hp
        · exact (hC2 t c hd hd').2 hp
    · exact hd

theorem clause_D (hCS1 : I_CS1 E) (hL2 : I_L2 E) (hL3 : I_L3 E) (hL5 : I_L5 E)
    (hC2 : I_C2 E) (hV4 : I_V4 E) (hK6 : I_K6 E) (hN3 : I_N3 E) (hL15 : I_L15 E) (hK21 : I_K21 E) : D E := by
  refine ⟨?_, ?_, hK6, fun t => ⟨fun s hu hr => hN3 t s hu hr, hL15.2.1 t, hK21 t⟩⟩
  · intro t s d hack t' ht'
    refine mono_prop (fun u => ∃ s', d.idem ∈ (((E.sys u).shards s').log ++
        ((E.sys u).shards s').intents).map Delta.idem) (fun u hu => ?_) (t + 1) t' ht'
        (hCS1.1 t s d hack)
    obtain ⟨x, hx⟩ := hu
    rw [List.map_append, List.mem_append] at hx
    rcases hx with hx | hx
    · refine ⟨x, ?_⟩
      rw [List.map_append]
      exact List.mem_append_left _ (((hL3 u x).map Delta.idem).subset hx)
    · exact ⟨x, hL2 u x d.idem hx⟩
  · intro t s d _ t' _ c _ hc
    exact refs_durable hL5 hC2 hV4 t' c hc

/-! ## (R) -/

theorem clause_R (hV2 : I_V2 E) (hV3 : I_V3 E) (hCS1 : I_CS1 E) (hCS2 : I_CS2 E)
    (hK9 : I_K9 E) (hL3 : I_L3 E) (hV5 : I_V5 E) : R E := by
  intro t r hl
  cases ha : r.answer with
  | ok w v =>
    obtain ⟨hw, hv⟩ := hV2.2 t r w v hl ha
    refine ⟨hw, hv, ?_⟩
    unfold floorOK
    cases hs : r.surface with
    | posix =>
      intro t₀ h₀ s₀ d hd hk
      rcases hd with ⟨hd, hc⟩ | hd
      · exact hV3 t r w v hl ha hs t₀ h₀ s₀ d hd hc hk
      · exact hCS1.2 t r w v hl ha hs t₀ h₀ s₀ d hd hk
    | object =>
      refine ⟨fun i hi => hCS2 t r w v hl ha hs i (Nat.lt_of_lt_of_le hi ?_),
        fun p hp t₀ h₀ s₀ d hack hc hpe hk => hV5 t r w v hl ha hs p hp t₀ h₀ s₀ d hack hc hpe hk⟩
      have hle : t - r.maxAge ≤ t - r.bound :=
        Nat.sub_le_sub_left (hK9 t r hl) t
      exact (mono_prefix (fun u => ((E.sys u).shards ((E.sys t).map r.key)).log)
        (fun u => hL3 u _) _ _ hle).length_le
  | _ => trivial

/-! ## (I) -/

theorem clause_I (hL5 : I_L5 E) (hC2 : I_C2 E) (hC2b : I_C2b E) (hV4 : I_V4 E)
    (hL4 : I_L4 E) : I E :=
  ⟨fun t c hc => refs_durable hL5 hC2 hV4 t c (Or.inl hc),
    fun t c h1 h2 => ⟨(hC2 t c h1 h2).1, hC2b t c h1 h2, hV4 t c h1 h2⟩, hL4⟩

/-! ## (A) -/

/-- Every security-relevant event of a class that is neither windowed nor
    deferred is recorded by the step that produces it: one lemma per class
    of `E_sec` (`theorem.md` §4 (A)). -/
theorem recorded_all (hNG23 : I_NG23 E) (hA6 : I_A6 E) (hT4c : I_T4c E)
    (hD2 : I_D2 E) (hN6 : I_N6 E) (hWA8 : I_WA8 E) (hA7 : I_A7 E) :
    ∀ t, ∀ e ∈ E.eventsAt t, e.cls.late = false → InAudit E.cfg.nodeOf (E.sys (t + 1)).audit e := by
  intro t e he hw
  cases hc : e.cls with
  | dataPlane => exact absurd hw (by rw [hc]; decide)
  | lease => exact Or.inl (hNG23 t e he hc)
  | keyLifecycle => exact Or.inl (hA7.1 t e he hc)
  | tuning => exact Or.inl (hA6 t e he hc)
  | adminPoolModification => exact Or.inl (hT4c t e he hc)
  | device => exact Or.inl (hD2 t e he hc)
  | node => exact Or.inl (hN6 t e he hc)
  | advisory => exact Or.inl (hWA8 t e he hc)
  | policy => exact Or.inl (hA7.2.1 t e he hc)
  | adminAccess => exact Or.inl (hA7.2.2.1 t e he hc)
  | topology => exact Or.inl (hA7.2.2.2.1 t e he hc)
  | replicationBlocked => exact absurd hw (by rw [hc]; decide)

/-- An append-only audit log turns route (a) by the next step into the
    windowed form: a windowed class may always be recorded at once. -/
theorem windowed_of_recorded {c : Cls} (hA1 : I_A1 E) (hA8 : I_A8 E) (h : Recorded E c) :
    WindowedRecorded E c :=
  fun t₀ _ ht e he hc _ hin =>
    Or.inl (Or.inl (kept_along (fun u => (hA1 u).1) hA8.1 ht (h t₀ e he hc) (single_kept hin)))

/-- What the audit log says of `e` stays until the horizon passes `e`. -/
theorem inAudit_kept (hA1 : I_A1 E) (hA8 : I_A8 E) {t t' : Nat} (h : t ≤ t') {e : Event}
    (hin : E.inHorizon e t') (he : InAudit E.cfg.nodeOf (E.sys t).audit e) :
    InAudit E.cfg.nodeOf (E.sys t').audit e := by
  rcases he with h1 | ⟨fr, to, n, hm, hfr, hto, hn⟩
  · exact Or.inl (kept_along (fun u => (hA1 u).1) hA8.1 h h1 (single_kept hin))
  · refine Or.inr ⟨fr, to, n, kept_along (fun u => (hA1 u).1) hA8.1 h hm ?_, hfr, hto, hn⟩
    simp only [Record.past, decide_eq_false_iff_not]
    exact Nat.not_le.2 (Nat.lt_of_le_of_lt hin hto)

theorem clause_A (hA1 : I_A1 E) (hA8 : I_A8 E) (hA2 : I_A2 E) (hNG7 : I_NG7 E) (hNG23 : I_NG23 E)
    (hA6 : I_A6 E) (hT4c : I_T4c E) (hD2 : I_D2 E) (hN6 : I_N6 E) (hWA8 : I_WA8 E)
    (hA7 : I_A7 E) : A E := by
  have hrec : ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, E.due e t → E.inHorizon e t →
      InAudit E.cfg.nodeOf (E.sys t).audit e ∨ E.windowLost (E.sys t).audit t₀ t e := by
    intro t₀ t h e he hdue hin
    cases hw : e.cls.late with
    | false =>
      exact Or.inl (inAudit_kept hA1 hA8 h hin
        (recorded_all hNG23 hA6 hT4c hD2 hN6 hWA8 hA7 t₀ e he hw))
    | true =>
      cases hc : e.cls with
      | dataPlane =>
        rcases hNG7.1 t₀ t h e he hc hdue hin with h1 | h1
        · exact Or.inl (Or.inl h1)
        · exact Or.inr h1
      | replicationBlocked => exact hA7.2.2.2.2 t₀ t h e he hc hdue hin
      | lease => exact absurd hw (by rw [hc]; decide)
      | keyLifecycle => exact absurd hw (by rw [hc]; decide)
      | tuning => exact absurd hw (by rw [hc]; decide)
      | adminPoolModification => exact absurd hw (by rw [hc]; decide)
      | device => exact absurd hw (by rw [hc]; decide)
      | node => exact absurd hw (by rw [hc]; decide)
      | advisory => exact absurd hw (by rw [hc]; decide)
      | policy => exact absurd hw (by rw [hc]; decide)
      | adminAccess => exact absurd hw (by rw [hc]; decide)
      | topology => exact absurd hw (by rw [hc]; decide)
  refine ⟨fun t₀ t h e he hd hin => ?_, hA1, hA8, hNG7.2.1, hNG7.2.2, fun t₀ t h e he hd hin => ?_⟩
  · rcases hrec t₀ t h e he hd hin with (h1 | h1) | h1
    · exact Or.inl (Or.inl h1)
    · exact Or.inl (Or.inr (Or.inl h1))
    · exact Or.inr h1
  · rcases hrec t₀ t h e he hd hin with (h1 | ⟨fr, to, n, hm, h2⟩) |
        ⟨hw, hcr, fr, to, hm, h2⟩
    · exact Or.inl (Or.inl (hA2.1 _ _ _ h1 rfl))
    · exact Or.inl (Or.inr (Or.inl ⟨fr, to, n, hA2.1 _ _ _ hm rfl, h2⟩))
    · exact Or.inr ⟨hw, hcr, fr, to, hA2.1 _ _ _ hm rfl, h2⟩

/-! ## The six together -/

/-- The safety lemmas, as one hypothesis bundle. -/
structure SafetyLemmas (E : Exec) : Prop where
  X3 : I_X3 E
  V1 : I_V1 E
  V2 : I_V2 E
  L14 : I_L14 E
  L17 : I_L17 E
  L15 : I_L15 E
  L16 : I_L16 E
  L3 : I_L3 E
  L1 : I_L1 E
  CS1 : I_CS1 E
  L2 : I_L2 E
  L5 : I_L5 E
  C2 : I_C2 E
  C2b : I_C2b E
  V4 : I_V4 E
  K6 : I_K6 E
  K21 : I_K21 E
  N3 : I_N3 E
  V3 : I_V3 E
  CS2 : I_CS2 E
  K9 : I_K9 E
  V5 : I_V5 E
  L4 : I_L4 E
  A1 : I_A1 E
  A8 : I_A8 E
  A2 : I_A2 E
  NG7 : I_NG7 E
  NG23 : I_NG23 E
  A6 : I_A6 E
  T4c : I_T4c E
  D2 : I_D2 E
  N6 : I_N6 E
  WA8 : I_WA8 E
  A7 : I_A7 E

/-- **Derivation.** Any execution whose safety lemmas hold satisfies
    (T), (O), (D), (R), (I) and (A). -/
theorem safety_from_lemmas (h : SafetyLemmas E) : SafetyTODRIA E :=
  ⟨clause_T h.X3 h.V1 h.V2 h.L14 h.L17 h.L15 h.L16,
    clause_O h.L3 h.L1 h.L15 h.L16,
    clause_D h.CS1 h.L2 h.L3 h.L5 h.C2 h.V4 h.K6 h.N3 h.L15 h.K21,
    clause_R h.V2 h.V3 h.CS1 h.CS2 h.K9 h.L3 h.V5,
    clause_I h.L5 h.C2 h.C2b h.V4 h.L4,
    clause_A h.A1 h.A8 h.A2 h.NG7 h.NG23 h.A6 h.T4c h.D2 h.N6 h.WA8 h.A7⟩

end Kiseki.Theorem
