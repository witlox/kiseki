/-
  Phase 23c: (N) and (A)'s `π_adm` line, derived from the lemmas in
  `TheoremNLemmas.lean`.

  As in `TheoremDerivation.lean`, each clause takes as explicit arguments
  exactly the lemmas its proof uses, and the unused-variable linter rejects
  any other. Symbolic Ax-C (`AxCsym`) is a hypothesis of each clause, never
  an axiom.

  The proof has two halves.
  - **Keys.** A principal that lacks `K_t` knows no key of `t`'s domain,
    at any depth of unwrapping. `I-T3` covers its base keys and `I-K4`
    covers what unwrapping can reach. After a shred, `I-K15` removes `K_t`
    itself.
  - **Content.** The rows that fix where plaintext may lie put every
    varying plaintext under a seal by a key of `t`'s domain (`I-K1`, `I-L7`,
    `I-K2`, `I-Auth1`, `I-WA5`, `I-A3`, `I-T1`, and after a shred `I-CC12`).
    A seal under an unknown key shows only its key name, nonce and length,
    and D12 (a) fixes the length. Chunk IDs follow the dedup policy
    (`I-K10`), so D12 (b) and (c) cover them.
-/
import TheoremNLemmas

namespace Kiseki.Theorem

/-! ## Keys -/

/-- No key of `t`'s domain is known. -/
def NoDom (kb : KeyName → Bool) (t : TenantId) : Prop :=
  ∀ k : KeyName, k.dom = some t → kb k = false

theorem learned_wrapped {kb : KeyName → Bool} {t : TenantId} (hkb : NoDom kb t) :
    ∀ (m : Term) (k : KeyName), KeysWrapped t m → k ∈ learned kb m →
      k.dom = some t → k = .kek t
  | .hdr _, _, _, hk, _ => nomatch hk
  | .pt _, _, _, hk, _ => nomatch hk
  | .hashId _, _, _, hk, _ => nomatch hk
  | .macId _, _, _, hk, _ => nomatch hk
  | .keyMat k', k, hw, hk, hd => by
      have h : k = k' := List.mem_singleton.mp hk
      subst h
      exact hw hd
  | .seal k' _ m, k, hw, hk, hd => by
      cases h : kb k' with
      | false => simp only [learned, h] at hk; exact nomatch hk
      | true =>
        simp only [learned, h] at hk
        rcases hw with hd' | hw
        · cases (h.symm.trans (hkb k' hd'))
        · exact learned_wrapped hkb m k hw hk hd
  | .pair a b, k, hw, hk, hd => by
      rcases List.mem_append.mp hk with h | h
      · exact learned_wrapped hkb a k hw.1 h hd
      · exact learned_wrapped hkb b k hw.2 h hd

theorem learned_noKek {kb : KeyName → Bool} {t : TenantId} :
    ∀ (m : Term) (k : KeyName), NoKek t m → k ∈ learned kb m → k ≠ .kek t
  | .hdr _, _, _, hk => nomatch hk
  | .pt _, _, _, hk => nomatch hk
  | .hashId _, _, _, hk => nomatch hk
  | .macId _, _, _, hk => nomatch hk
  | .keyMat k', k, hn, hk => by
      have h : k = k' := List.mem_singleton.mp hk
      subst h
      exact hn
  | .seal k' _ m, k, hn, hk => by
      cases h : kb k' with
      | false => simp only [learned, h] at hk; exact nomatch hk
      | true =>
        simp only [learned, h] at hk
        exact learned_noKek m k hn hk
  | .pair a b, k, hn, hk => by
      rcases List.mem_append.mp hk with h | h
      · exact learned_noKek a k hn.1 h
      · exact learned_noKek b k hn.2 h

theorem not_learned_of {A : List (Loc × Term)} {kb : KeyName → Bool} {k : KeyName}
    (h : ∀ a ∈ A, k ∉ learned kb a.2) :
    A.any (fun a => (learned kb a.2).any (fun k' => decide (k' = k))) = false := by
  rw [List.any_eq_false]
  intro a ha hany
  rw [List.any_eq_true] at hany
  obtain ⟨k', hk', hdec⟩ := hany
  have hkk : k' = k := of_decide_eq_true hdec
  subst hkk
  exact h a ha hk'

/-- A key with no derivation is never derived. -/
theorem derivable_nil {dv : KeyName → List KeyName} {kb : KeyName → Bool} {k : KeyName}
    (h : dv k = []) : derivable dv kb k = false := by
  simp [derivable, h]

/-- A list one of whose members fails `kb` does not pass `all kb`. Proved
    by induction: core's `List.all_eq_false` is classical. -/
theorem all_false_of_mem {kb : KeyName → Bool} {k' : KeyName} (hu : kb k' = false) :
    ∀ {l : List KeyName}, k' ∈ l → l.all kb = false
  | [], hm => nomatch hm
  | x :: xs, hm => by
    rw [List.all_cons]
    rcases List.mem_cons.mp hm with h | h
    · subst h
      rw [hu, Bool.false_and]
    · rw [all_false_of_mem hu h, Bool.and_false]

/-- A key one of whose inputs is unknown is not derived. -/
theorem derivable_of_unknown {dv : KeyName → List KeyName} {kb : KeyName → Bool} {k k' : KeyName}
    (hm : k' ∈ dv k) (hu : kb k' = false) : derivable dv kb k = false := by
  unfold derivable
  rw [all_false_of_mem hu hm, Bool.and_false]

/-- `K_t` never becomes known when nothing observed carries it and it
    cannot be derived. -/
theorem knowN_noKek {A : List (Loc × Term)} {b : KeyName → Bool} {dv : KeyName → List KeyName}
    {t : TenantId} (hb : b (.kek t) = false) (hn : ∀ a ∈ A, NoKek t a.2)
    (hd : dv (.kek t) = []) : ∀ n, knowN A b dv n (.kek t) = false
  | 0 => hb
  | n + 1 => by
      show (knowN A b dv n (.kek t) || _ || _) = false
      rw [knowN_noKek hb hn hd n, Bool.false_or, derivable_nil hd, Bool.or_false]
      exact not_learned_of (fun a ha hk => learned_noKek a.2 _ (hn a ha) hk rfl)

/-- A principal that never learns `K_t` learns no key of `t`'s domain. -/
theorem knowN_nodom {A : List (Loc × Term)} {b : KeyName → Bool} {dv : KeyName → List KeyName}
    {t : TenantId} (hb : NoDom b t) (hw : ∀ a ∈ A, KeysWrapped t a.2)
    (hdv : DerivesInDomain dv t)
    (hkek : ∀ n, knowN A b dv n (.kek t) = false) : ∀ n, NoDom (knowN A b dv n) t
  | 0 => hb
  | n + 1 => fun k hd => by
      have ih := knowN_nodom hb hw hdv hkek n
      cases decEq k (.kek t) with
      | isTrue hk => subst hk; exact hkek (n + 1)
      | isFalse hk =>
        have hder : derivable dv (knowN A b dv n) k = false := by
          cases hk' : dv k with
          | nil => exact derivable_nil hk'
          | cons x xs =>
            have hne : dv k ≠ [] := by rw [hk']; exact List.cons_ne_nil x xs
            obtain ⟨_, k', hm, hd'⟩ := hdv k hd hne
            exact derivable_of_unknown hm (ih k' hd')
        show (knowN A b dv n k || _ || _) = false
        rw [ih k hd, Bool.false_or, hder, Bool.or_false]
        exact not_learned_of (fun a ha hl => hk (learned_wrapped ih a.2 k (hw a ha) hl hd))

/-- Under `DerivesInDomain`, `K_t` has no derivation. -/
theorem kek_underivable {dv : KeyName → List KeyName} {t : TenantId}
    (hdv : DerivesInDomain dv t) : dv (.kek t) = [] := by
  cases h : dv (.kek t) with
  | nil => rfl
  | cons x xs =>
    have hne : dv (.kek t) ≠ [] := by rw [h]; exact List.cons_ne_nil x xs
    exact absurd rfl (hdv (.kek t) rfl hne).1

theorem base_nodom {S : SecExec} (hT3 : I_T3 S) {τ : Nat} {P : Principal} {t : TenantId}
    (hk : S.base τ P (.kek t) = false) : NoDom (S.base τ P) t := by
  intro k hd
  cases h : S.base τ P k with
  | false => rfl
  | true =>
    have h' := hT3 τ P k t h hd
    rw [hk] at h'
    cases h'

/-! ## Content -/

theorem fixed_of_not_conf {S : SecExec} {t : TenantId} {C C' : Content} (hax : AxCsym S)
    (he : EquivT S t C C') (r : PRef) (hr : ¬ Conf S t r) : C r = C' r := by
  cases decEq r.owner t with
  | isFalse ho => exact he.off r ho
  | isTrue ho =>
    cases hk : r.kind with
    | payload => exact absurd ⟨ho, Or.inl (by rw [hk]; exact fun h => nomatch h)⟩ hr
    | name ns => exact absurd ⟨ho, Or.inl (by rw [hk]; exact fun h => nomatch h)⟩ hr
    | chunk =>
      cases hopt : S.keyed t with
      | true => exact absurd ⟨ho, Or.inr hopt⟩ hr
      | false => exact hax.hInj _ _ (he.hash r ho hk hopt)

theorem size_eq {S : SecExec} {t : TenantId} {C C' : Content} (he : EquivT S t C C') :
    ∀ m, size S C m = size S C' m
  | .pt r => by
      show S.len (C r) = S.len (C' r)
      cases decEq r.owner t with
      | isTrue ho => exact he.len r ho
      | isFalse ho => rw [he.off r ho]
  | .seal _ _ m => size_eq he m
  | .pair a b => by
      show size S C a + size S C b = size S C' a + size S C' b
      rw [size_eq he a, size_eq he b]
  | .hdr _ => rfl
  | .keyMat _ => rfl
  | .hashId _ => rfl
  | .macId _ => rfl

theorem erase_view {S : SecExec} {t : TenantId} {C C' : Content} (hax : AxCsym S)
    (he : EquivT S t C C') {kb : KeyName → Bool} (hkb : NoDom kb t) :
    ∀ m, ConfinedP t (Conf S t) m → IdsOk S m →
      (view S C kb m).erase = (view S C' kb m).erase
  | .hdr _, _, _ => rfl
  | .keyMat _, _, _ => rfl
  | .macId _, _, _ => rfl
  | .pt r, hc, _ => by
      show Obs.plain (C r) = Obs.plain (C' r)
      rw [fixed_of_not_conf hax he r hc]
  | .hashId r, _, hi => by
      show Obs.hashId (S.H (C r)) = Obs.hashId (S.H (C' r))
      cases decEq r.owner t with
      | isFalse ho => rw [he.off r ho]
      | isTrue ho =>
        have hopt : S.keyed t = false := by rw [← ho]; exact hi.2
        rw [he.hash r ho hi.1 hopt]
  | .seal k n m, hc, hi => by
      cases h : kb k with
      | true =>
        have hc' : ConfinedP t (Conf S t) m := by
          rcases hc with hd | hc
          · cases (h.symm.trans (hkb k hd))
          · exact hc
        simp only [view, h, ite_true, Obs.erase]
        rw [erase_view hax he hkb m hc' hi]
      | false =>
        simp only [view, h, Bool.false_eq_true, ite_false]
        rw [size_eq he m]
  | .pair a b, hc, hi => by
      show Obs.pair _ _ = Obs.pair _ _
      rw [erase_view hax he hkb a hc.1 hi.1, erase_view hax he hkb b hc.2 hi.2]

/-- The keyed-MAC references a holder of `kb` sees in a term. -/
def macRefs (kb : KeyName → Bool) : Term → List PRef
  | .macId r => [r]
  | .seal k _ m => if kb k then macRefs kb m else []
  | .pair a b => macRefs kb a ++ macRefs kb b
  | _ => []

def macVal (S : SecExec) (C : Content) (r : PRef) : TenantId × RefKind × Nat :=
  (r.owner, r.kind, S.Hm r.owner r.kind (C r))

theorem macs_view (S : SecExec) (C : Content) (kb : KeyName → Bool) :
    ∀ m, (view S C kb m).macs = (macRefs kb m).map (macVal S C)
  | .hdr _ => rfl
  | .pt _ => rfl
  | .keyMat _ => rfl
  | .hashId _ => rfl
  | .macId _ => rfl
  | .seal k _ m => by
      cases h : kb k with
      | true =>
        simp only [view, macRefs, h, ite_true, Obs.macs]
        exact macs_view S C kb m
      | false => simp only [view, macRefs, h, Bool.false_eq_true, ite_false, Obs.macs, List.map_nil]
  | .pair a b => by
      simp only [view, macRefs, Obs.macs, List.map_append]
      rw [macs_view S C kb a, macs_view S C kb b]

theorem macRefs_ok {S : SecExec} {kb : KeyName → Bool} :
    ∀ m r, r ∈ macRefs kb m → IdsOk S m → MacOk S r
  | .hdr _, _, hr, _ => nomatch hr
  | .pt _, _, hr, _ => nomatch hr
  | .keyMat _, _, hr, _ => nomatch hr
  | .hashId _, _, hr, _ => nomatch hr
  | .macId r', r, hr, hi => by
      have h : r = r' := List.mem_singleton.mp hr
      subst h
      exact hi
  | .seal k _ m, r, hr, hi => by
      cases h : kb k with
      | true => simp only [macRefs, h, ite_true] at hr; exact macRefs_ok m r hr hi
      | false => simp only [macRefs, h, Bool.false_eq_true, ite_false] at hr; exact nomatch hr
  | .pair a b, r, hr, hi => by
      rcases List.mem_append.mp hr with h | h
      · exact macRefs_ok a r h hi.1
      · exact macRefs_ok b r h hi.2

theorem macVal_iff {S : SecExec} {t : TenantId} {C C' : Content} (hax : AxCsym S)
    (he : EquivT S t C C') (x y : PRef)
    (hx : MacOk S x) :
    (macVal S C x = macVal S C y ↔ macVal S C' x = macVal S C' y) := by
  have key : ∀ D : Content, macVal S D x = macVal S D y ↔
      x.owner = y.owner ∧ x.kind = y.kind ∧ D x = D y := by
    intro D
    constructor
    · intro h
      have ho : x.owner = y.owner := congrArg Prod.fst h
      have hd : x.kind = y.kind := congrArg (fun p => p.2.1) h
      refine ⟨ho, hd, ?_⟩
      have h2 : S.Hm x.owner x.kind (D x) = S.Hm y.owner y.kind (D y) :=
        congrArg (fun p => p.2.2) h
      rw [← ho, ← hd] at h2
      exact hax.mInj _ _ _ _ h2
    · intro h
      unfold macVal
      rw [h.1, h.2.1, h.2.2]
  have same : x.owner = y.owner → x.kind = y.kind → (C x = C y ↔ C' x = C' y) := by
    intro ho hd
    cases decEq x.owner t with
    | isFalse hn =>
      have hn' : y.owner ≠ t := by rw [← ho]; exact hn
      rw [he.off x hn, he.off y hn']
    | isTrue ht =>
      have hy' : y.owner = t := by rw [← ho]; exact ht
      cases hk : x.kind with
      | payload =>
        rcases hx with h | h
        · exact nomatch hk.symm.trans h.1
        · rw [hk] at h; exact nomatch h
      | chunk =>
        rcases hx with h | h
        · have hopt : S.keyed t = true := by rw [← ht]; exact h.2
          exact he.eqp hopt x y ht hy' hk (hd.symm.trans hk)
        · rw [hk] at h; exact nomatch h
      | name ns => exact he.eqn ns x y ht hy' hk (hd.symm.trans hk)
  rw [key C, key C']
  constructor
  · intro h; exact ⟨h.1, h.2.1, (same h.1 h.2.1).mp h.2.2⟩
  · intro h; exact ⟨h.1, h.2.1, (same h.1 h.2.1).mpr h.2.2⟩

theorem pattern_map {α β : Type} (rs : List α) (f g : α → β)
    (h : ∀ x ∈ rs, ∀ y ∈ rs, (f x = f y ↔ g x = g y)) :
    PatternEq (rs.map f) (rs.map g) := by
  refine ⟨by rw [List.length_map, List.length_map], fun i j => ?_⟩
  rw [List.getElem?_map, List.getElem?_map, List.getElem?_map, List.getElem?_map]
  cases hi : rs[i]? with
  | none =>
    cases hj : rs[j]? with
    | none => exact Iff.rfl
    | some y => exact ⟨fun h => (nomatch h), fun h => (nomatch h)⟩
  | some x =>
    cases hj : rs[j]? with
    | none => exact ⟨fun h => (nomatch h), fun h => (nomatch h)⟩
    | some y =>
      have hxy := h x (List.mem_of_getElem? hi) y (List.mem_of_getElem? hj)
      constructor
      · intro e; exact congrArg some (hxy.mp (Option.some.inj e))
      · intro e; exact congrArg some (hxy.mpr (Option.some.inj e))

theorem erase_list {S : SecExec} {t : TenantId} {C C' : Content} (hax : AxCsym S)
    (he : EquivT S t C C') {kb : KeyName → Bool} (hkb : NoDom kb t) :
    ∀ L : List (Loc × Term), (∀ a ∈ L, ConfinedP t (Conf S t) a.2) → (∀ a ∈ L, IdsOk S a.2) →
      (L.map (fun a => view S C kb a.2)).map Obs.erase =
        (L.map (fun a => view S C' kb a.2)).map Obs.erase
  | [], _, _ => rfl
  | a :: L, hc, hi => by
      simp only [List.map_cons]
      rw [erase_view hax he hkb a.2 (hc a (List.mem_cons_self ..)) (hi a (List.mem_cons_self ..)),
        erase_list hax he hkb L (fun b hb => hc b (List.mem_cons_of_mem _ hb))
          (fun b hb => hi b (List.mem_cons_of_mem _ hb))]

theorem macs_list (S : SecExec) (C : Content) (kb : KeyName → Bool) :
    ∀ L : List (Loc × Term),
      (L.map (fun a => view S C kb a.2)).flatMap Obs.macs =
        (L.flatMap (fun a => macRefs kb a.2)).map (macVal S C)
  | [] => rfl
  | a :: L => by
      simp only [List.map_cons, List.flatMap_cons, List.map_append]
      rw [macs_view S C kb a.2, macs_list S C kb L]

/-- The list-level step: every artifact confined and with policy-correct
    IDs gives symbolically equal observations. -/
theorem symEq_of {S : SecExec} {t : TenantId} {C C' : Content} (hax : AxCsym S)
    (he : EquivT S t C C') {kb : KeyName → Bool} (hkb : NoDom kb t) (L : List (Loc × Term))
    (hc : ∀ a ∈ L, ConfinedP t (Conf S t) a.2) (hi : ∀ a ∈ L, IdsOk S a.2) :
    SymEq (L.map (fun a => view S C kb a.2)) (L.map (fun a => view S C' kb a.2)) := by
  refine ⟨erase_list hax he hkb L hc hi, ?_⟩
  rw [macs_list S C kb L, macs_list S C' kb L]
  apply pattern_map
  intro x hx y _
  obtain ⟨a, ha, hxa⟩ := List.mem_flatMap.mp hx
  exact macVal_iff hax he x y (macRefs_ok a.2 x hxa (hi a ha))

/-! ## Placement -/

theorem confined_mono {t : TenantId} {A B : PRef → Prop} (hAB : ∀ r, B r → A r) :
    ∀ m, ConfinedP t A m → ConfinedP t B m
  | .pt r, h => fun hb => h (hAB r hb)
  | .seal _ _ m, h => h.imp id (confined_mono hAB m)
  | .pair a b, h => ⟨confined_mono hAB a h.1, confined_mono hAB b h.2⟩
  | .hdr _, _ => trivial
  | .keyMat _, _ => trivial
  | .hashId _, _ => trivial
  | .macId _, _ => trivial

theorem confined_or {t : TenantId} {A B : PRef → Prop} :
    ∀ m, ConfinedP t A m → ConfinedP t B m → ConfinedP t (fun r => A r ∨ B r) m
  | .pt _, ha, hb => fun h => h.elim ha hb
  | .seal _ _ m, ha, hb => by
      rcases ha with hd | ha
      · exact Or.inl hd
      rcases hb with hd | hb
      · exact Or.inl hd
      exact Or.inr (confined_or m ha hb)
  | .pair a b, ha, hb => ⟨confined_or a ha.1 hb.1, confined_or b ha.2 hb.2⟩
  | .hdr _, _, _ => trivial
  | .keyMat _, _, _ => trivial
  | .hashId _, _, _ => trivial
  | .macId _, _, _ => trivial

/-- Every location but `t`'s own client domain confines `t`'s varying
    plaintext; `hct` supplies that domain when the clause covers it. -/
theorem confined_at {S : SecExec} (hK1 : I_K1 S) (hL7 : I_L7 S) (hK2 : I_K2 S)
    (hAuth1 : I_Auth1 S) (hWA5 : I_WA5 S) (hA3 : I_A3 S) (hT1 : I_T1 S)
    {τ : Nat} {P : Principal} {t : TenantId} (a : Loc × Term) (ha : a ∈ S.arts τ P)
    (hct : a.1 = .cache t → ConfinedP t (Conf S t) a.2) : ConfinedP t (Conf S t) a.2 := by
  match hl : a.1 with
  | .device =>
    have h := confined_or a.2 (hK1 τ P a ha hl t) (hL7 τ P a ha hl t)
    refine confined_mono (fun r hr => ?_) a.2 h
    cases hk : r.kind with
    | chunk => exact Or.inl ⟨hr, rfl⟩
    | payload => exact Or.inr ⟨hr, fun h => nomatch h⟩
    | name ns => exact Or.inr ⟨hr, fun h => nomatch h⟩
  | .wire => exact hK2 τ P a ha hl t
  | .edge => exact hAuth1 τ P a ha hl t
  | .telemetry => exact hWA5 τ P a ha hl t
  | .audit => exact hA3 τ P a ha hl t
  | .cache u =>
    cases decEq t u with
    | isTrue h => subst h; exact hct hl
    | isFalse h => exact hT1 τ P a ha u hl t h

theorem outside_ne {t : TenantId} {l : Loc} (h : outside t l = true) : l ≠ .cache t := by
  intro hl
  subst hl
  simp [outside] at h

/-! ## The clauses -/

theorem n_iso (S : SecExec) (hax : AxCsym S) (hK1 : I_K1 S) (hL7 : I_L7 S) (hK2 : I_K2 S)
    (hAuth1 : I_Auth1 S) (hWA5 : I_WA5 S) (hA3 : I_A3 S) (hT1 : I_T1 S) (hK10 : I_K10 S)
    (hT3 : I_T3 S) (hK4 : I_K4 S) : N_iso S := by
  intro t τ P hlack C C' he n
  have hnd : NoDom (S.know τ P n) t :=
    knowN_nodom (base_nodom hT3 (hlack 0)) (fun a ha => hK4.2 τ P a ha t) (hK4.1 t) hlack n
  apply symEq_of hax he hnd
  · intro a ha
    have hm := List.mem_filter.mp ha
    exact confined_at hK1 hL7 hK2 hAuth1 hWA5 hA3 hT1 a hm.1
      (fun hc => absurd hc (outside_ne hm.2))
  · intro a ha
    exact hK10 τ P a (List.mem_filter.mp ha).1

theorem n_shred (S : SecExec) (hax : AxCsym S) (hK1 : I_K1 S) (hL7 : I_L7 S) (hK2 : I_K2 S)
    (hAuth1 : I_Auth1 S) (hWA5 : I_WA5 S) (hA3 : I_A3 S) (hT1 : I_T1 S) (hCC12 : I_CC12 S)
    (hK10 : I_K10 S) (hT3 : I_T3 S) (hK4 : I_K4 S) (hK15 : I_K15 S) : N_shred S := by
  intro t i τd hd τ hτ P C C' he n
  have hk := hK15 t i τd hd τ hτ P
  have hnd : NoDom (S.know τ P n) t :=
    knowN_nodom (base_nodom hT3 hk.1) (fun a ha => hK4.2 τ P a ha t) (hK4.1 t)
      (knowN_noKek hk.1 hk.2 (kek_underivable (hK4.1 t))) n
  apply symEq_of hax he hnd
  · intro a ha
    have hm := (List.mem_filter.mp ha).1
    exact confined_at hK1 hL7 hK2 hAuth1 hWA5 hA3 hT1 a hm
      (fun hc => hCC12 t i τd hd τ hτ P a hm hc)
  · intro a ha
    exact hK10 τ P a (List.mem_filter.mp ha).1

/-- **(N)**, both lines, from the lemmas. -/
theorem clause_N (S : SecExec) (hax : AxCsym S) (hK1 : I_K1 S) (hL7 : I_L7 S) (hK2 : I_K2 S)
    (hAuth1 : I_Auth1 S) (hWA5 : I_WA5 S) (hA3 : I_A3 S) (hT1 : I_T1 S) (hCC12 : I_CC12 S)
    (hK10 : I_K10 S) (hT3 : I_T3 S) (hK4 : I_K4 S) (hK15 : I_K15 S) : N S :=
  ⟨n_iso S hax hK1 hL7 hK2 hAuth1 hWA5 hA3 hT1 hK10 hT3 hK4,
    n_shred S hax hK1 hL7 hK2 hAuth1 hWA5 hA3 hT1 hCC12 hK10 hT3 hK4 hK15⟩

/-- **(A)'s `π_adm` line** from the lemmas. -/
theorem clause_A_adm (S : SecExec) (hax : AxCsym S) (hA3 : I_A3 S) (hK10 : I_K10 S)
    (hT3 : I_T3 S) (hK4 : I_K4 S) : A_adm S := by
  intro t τ hlack C C' he n
  have hnd : NoDom (S.know τ S.admin n) t :=
    knowN_nodom (base_nodom hT3 (hlack 0)) (fun a ha => hK4.2 τ S.admin a ha t) (hK4.1 t) hlack n
  apply symEq_of hax he hnd
  · intro a ha
    have hm := List.mem_filter.mp ha
    have hl : a.1 = .audit := by
      have h2 := hm.2
      revert h2
      cases a.1 <;> simp
    exact hA3 τ S.admin a hm.1 hl t
  · intro a ha
    exact hK10 τ S.admin a (List.mem_filter.mp ha).1

/-- The (N) lemmas, bundled. -/
structure NLemmas (S : SecExec) : Prop where
  K1 : I_K1 S
  L7 : I_L7 S
  K2 : I_K2 S
  Auth1 : I_Auth1 S
  WA5 : I_WA5 S
  A3 : I_A3 S
  T1 : I_T1 S
  CC12 : I_CC12 S
  K10 : I_K10 S
  T3 : I_T3 S
  K4 : I_K4 S
  K15 : I_K15 S

theorem n_from_lemmas {S : SecExec} (hax : AxCsym S) (h : NLemmas S) : N S ∧ A_adm S :=
  ⟨clause_N S hax h.K1 h.L7 h.K2 h.Auth1 h.WA5 h.A3 h.T1 h.CC12 h.K10 h.T3 h.K4 h.K15,
    clause_A_adm S hax h.A3 h.K10 h.T3 h.K4⟩

end Kiseki.Theorem
