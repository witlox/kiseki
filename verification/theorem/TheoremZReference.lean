/-
  (Z) can be met, and is not empty.

  `refX` is the reference execution of `TheoremWitness.lean` with two
  identities of one tenant. Alice makes an object and reads it. Bob, who may
  enter the namespace, asks for the same object and is told that there is none.
  Alice asks to delete it; the lists do not say so, nor does the policy, and
  since she may see the namespace's entries she is told what refused her.

  `openX` is the same execution in a system that lets everybody through, which
  is what the code does until (Z) is built. It meets every lemma but `I-Acc4`
  and violates (Z).
-/
import TheoremZDerivation
import TheoremNReference

namespace Kiseki.Theorem

open Witness

/-! ## What the witness execution's logs hold -/

def OnlyD1 (sh : Shard) : Prop :=
  sh.intents = [] ∧ (sh.log = [] ∨ (sh.log = [d1] ∧ sh.init = State.empty))

theorem onlyD1_W : ∀ t s, OnlyD1 ((sysW t).shards s)
  | 0, s => by
    show OnlyD1 (if s.2 = 0 then _ else _)
    split <;> exact ⟨rfl, Or.inl rfl⟩
  | 1, s => onlyD1_W 0 s
  | 2, s => by
    by_cases h : s = (0, 0)
    · subst h; exact ⟨rfl, Or.inr ⟨rfl, rfl⟩⟩
    · have : (sysW 2).shards s = (sysW 1).shards s := ite_eq_right h
      rw [this]; exact onlyD1_W 1 s
  | 3, s => by
    have h := onlyD1_W 2 s
    show OnlyD1 (if s = (0, 0) then _ else _)
    split
    · exact h
    · exact h
  | 4, s => onlyD1_W 3 s
  | 5, s => by
    have h := onlyD1_W 4 s
    show OnlyD1 (if s = (0, 0) then _ else _)
    split
    · exact h
    · exact h
  | 6, s => onlyD1_W 5 s
  | 7, s => by
    have h := onlyD1_W 6 s
    show OnlyD1 (if s ∈ _ then _ else if s ∈ _ then _ else _)
    split
    · exact ⟨rfl, Or.inl rfl⟩
    · split
      · exact h
      · exact h
  | 8, s => onlyD1_W 7 s
  | 9, s => onlyD1_W 8 s
  | 10, s => onlyD1_W 9 s
  | 11, s => onlyD1_W 10 s
  | 12, s => onlyD1_W 11 s
  | 13, s => onlyD1_W 12 s
  | 14, s => onlyD1_W 13 s
  | 15, s => onlyD1_W 14 s
  | 16, s => onlyD1_W 15 s
  | 17, s => onlyD1_W 16 s
  | 18, s => onlyD1_W 17 s
  | 19, s => onlyD1_W 18 s
  | 20, s => onlyD1_W 19 s
  | 21, s => onlyD1_W 20 s
  | 22, s => onlyD1_W 21 s
  | 23, s => onlyD1_W 22 s
  | 24, s => onlyD1_W 23 s
  | 25, s => onlyD1_W 24 s
  | 26, s => onlyD1_W 25 s
  | 27, s => onlyD1_W 26 s
  | 28, s => onlyD1_W 27 s
  | 29, s => onlyD1_W 28 s
  | 30, s => onlyD1_W 29 s
  | 31, s => onlyD1_W 30 s
  | t + 32, s => onlyD1_W (t + 31) s

theorem truth_W {t : Nat} {s : ShardId} {d : Delta}
    (h : d ∈ ((sysW t).shards s).log ++ ((sysW t).shards s).intents) : 2 ≤ t ∧ d = d1 := by
  obtain ⟨hi, hl⟩ := onlyD1_W t s
  rw [hi, List.append_nil] at h
  refine ⟨?_, ?_⟩
  · match t with
    | 0 | 1 =>
      exfalso
      have : ((sys0 cfgW).shards s).log = [] := by
        show (if s.2 = 0 then _ else _ : Shard).log = []
        split <;> rfl
      exact nomatch (this ▸ h : d ∈ [])
    | t + 2 => exact Nat.le_add_left 2 t
  · rcases hl with hl | ⟨hl, _⟩
    · rw [hl] at h; exact nomatch h
    · rw [hl] at h; exact List.mem_singleton.mp h

/-! ## The reference access layer -/

def alice : Ident := ⟨0, 1, some [7], false⟩
def bob : Ident := ⟨0, 2, some [], false⟩

def listW : List Entry := [⟨.ident 0 1, true, [.read, .write, .rights], true⟩]

def nsW : NsRights where
  list := [⟨.group 0 7, true, [.pass, .add, .list], true⟩, ⟨.every, true, [.pass], true⟩]
  policy := some fun _ _ x => decide (x ≠ .delete)

def kW : Key := (0, 1)
/-- A part of `kW`'s name that nobody has made a directory of. -/
def kU : Key := (0, 2)

def refusedW : List Refusal :=
  [⟨⟨some bob, 2, 3⟩, kW, [(some kW, .read)], 0, true, none⟩,
   ⟨⟨some alice, 1, 3⟩, kW, [(some kW, .delete)], 0, true, some (some kW)⟩]

def layerW : AccExec where
  S := refS
  rq := fun _ => ⟨some alice, 1, 3⟩
  shown := fun _ => true
  wq := fun _ => ⟨some alice, 1, 1⟩
  ask := fun _ => .put true listW
  listOf := fun _ => listW
  above := fun k => if k = kW then [kU] else []
  root := kU
  isDir := fun _ => false
  ns := fun _ _ => nsW
  refusals := fun t => if t = 3 then refusedW else []
  vouched := fun _ c => if c = 1 then some (alice, 1000) else some (bob, 1000)
  deltaZ := 60
  decide := fun _ _ _ _ _ => false

def refX : AccExec := { layerW with decide := layerW.may }

/-- Every request at step 3 is judged by all of the log. -/
theorem covers_W (X : AccExec) (hS : X.S = refS) {a : Bool} : X.covers a 3 3 (fun _ => 1) kW := by
  intro t₁ h s d ha _ _
  have hE : X.E = execW := congrArg SecExec.E hS
  rw [hE] at ha ⊢
  match t₁, h with
  | 0, _ => rcases ha with ha | ha <;> exact nomatch ha
  | 1, _ =>
    rcases ha with ha | ha
    · exact nomatch ha
    · cases ha
      exact Or.inr (List.mem_singleton_self 1)
  | 2, _ => rcases ha with ha | ha <;> exact nomatch ha

/-- And so by all of it that was there when `d1` was written. -/
theorem covers_d1 (X : AccExec) (hS : X.S = refS) {a : Bool} : X.covers a 1 3 (fun _ => 1) kW :=
  fun t₁ h => covers_W X hS t₁ (Nat.lt_of_lt_of_le h (by decide))

theorem read_W {t : Nat} {r : Read} (h : labelW t = .read r) : t = 3 ∧ r = r1 := by
  match t, h with
  | 3, h => cases h; exact ⟨rfl, rfl⟩
  | _ + 31, h => cases h

def bobAsks : Refusal := ⟨⟨some bob, 2, 3⟩, kW, [(some kW, .read)], 0, true, none⟩
def aliceAsks : Refusal :=
  ⟨⟨some alice, 1, 3⟩, kW, [(some kW, .delete)], 0, true, some (some kW)⟩

theorem refused_W {t : Nat} {f : Refusal} (h : f ∈ refX.refusals t) :
    t = 3 ∧ (f = bobAsks ∨ f = aliceAsks) := by
  have h' : f ∈ (if t = 3 then refusedW else []) := h
  by_cases ht : t = 3
  · rw [ite_eq_left ht] at h'
    refine ⟨ht, ?_⟩
    rcases List.mem_cons.mp h' with h1 | h1
    · exact Or.inl h1
    · exact Or.inr (List.mem_singleton.mp h1)
  · rw [ite_eq_right ht] at h'
    exact nomatch h'

theorem ref_Acc1 : I_Acc1 refX := by
  intro q k h i hi
  rcases h with ⟨_, _, _, rfl, _⟩ | ⟨_, _, _, _, rfl, _⟩ | ⟨t, f, hf, rfl, _⟩
  · cases hi; exact ⟨1000, rfl, show 3 ≤ 1000 by decide⟩
  · cases hi; exact ⟨1000, rfl, show 1 ≤ 1000 by decide⟩
  · rcases (refused_W hf).2 with rfl | rfl <;> cases hi <;>
      exact ⟨1000, rfl, show 3 ≤ 1000 by decide⟩

theorem ref_Acc2 : I_Acc2 refX := by
  intro t r w d hl ha
  obtain ⟨rfl, rfl⟩ := read_W hl
  cases ha
  exact Or.inl ⟨rfl, Nat.le_refl 3, fun _ => 1, covers_W refX rfl, 3, Nat.le_refl 3,
    by decide, rfl, covers_d1 refX rfl, (fun _ h => nomatch h), rfl⟩

theorem ref_Acc3 : I_Acc3 refX := by
  intro t s d hd
  obtain ⟨ht, rfl⟩ := truth_W hd
  refine ⟨1, Nat.le_of_succ_le ht, Nat.le_refl 1, fun _ => 0, ?_, 1, Nat.le_refl 1,
    by decide, (fun h => nomatch h), rfl, fun h => nomatch h.2.1⟩
  intro t₁ h s d ha
  match t₁, h with
  | 0, _ => rcases ha with ha | ha <;> exact nomatch ha

theorem ref_Acc4 : I_Acc4 refX := fun _ _ _ _ _ => rfl

theorem ref_Acc5 : I_Acc5 refX := by
  intro t f hf
  obtain ⟨rfl, rfl | rfl⟩ := refused_W hf
  · exact ⟨Or.inl ⟨rfl, rfl⟩, Nat.le_refl 3, fun _ => 1, covers_W refX rfl, 3, Nat.le_refl 3,
      by decide, rfl, fun _ => rfl⟩
  · exact ⟨Or.inl ⟨rfl, rfl⟩, Nat.le_refl 3, fun _ => 1, covers_W refX rfl, 3, Nat.le_refl 3,
      by decide, rfl, List.mem_cons_self, rfl⟩

theorem ref_Acc7 : I_Acc7 refX := by
  intro t s i d _ _
  refine ⟨?_, fun _ h => nomatch h⟩
  show listW = (Ask.put true listW).after
    ((((sysW t).shards s).viewAt i d.key).map fun _ => listW)
  cases ((sysW t).shards s).viewAt i d.key <;> rfl

theorem ref_ZLemmas : ZLemmas refX :=
  ⟨ref_Acc1, ref_Acc2, ref_Acc3, ref_Acc4, ref_Acc5, ref_Acc7⟩

/-- **Non-vacuity of (Z).** One identity is shown an object; another of the
    same tenant is refused it and told that there is none; and a request that is
    told what refused it is there too. -/
theorem z_witness :
    ∃ X : AccExec, ZLemmas X ∧ Z X ∧
      (∃ t r w d, X.E.label t = .read r ∧ r.answer = .ok w (some d) ∧ X.shown t = true ∧
        ∃ f ∈ X.refusals t, f.key = r.key ∧ f.req.who ≠ (X.rq t).who ∧ f.told = none) ∧
      (∃ t, ∃ f ∈ X.refusals t, f.told = some (some f.key)) :=
  ⟨refX, ref_ZLemmas, z_from_lemmas ref_ZLemmas,
    ⟨3, r1, 1, d1, rfl, rfl, rfl, _, List.mem_cons_self, rfl, by decide, rfl⟩,
    ⟨3, _, List.mem_cons_of_mem _ List.mem_cons_self, rfl⟩⟩

/-! ## The system that asks nobody -/

/-- Bob reads what Alice wrote, and nobody is ever refused. -/
def openX : AccExec :=
  { layerW with
    rq := fun _ => ⟨some bob, 2, 3⟩
    refusals := fun _ => []
    decide := fun _ _ _ _ _ => true }

theorem open_other_lemmas :
    I_Acc1 openX ∧ I_Acc2 openX ∧ I_Acc3 openX ∧ I_Acc5 openX ∧ I_Acc7 openX := by
  refine ⟨?_, ?_, ?_, fun _ _ h => (nomatch h), ref_Acc7⟩
  · intro q k h i hi
    rcases h with ⟨_, _, _, rfl, _⟩ | ⟨_, _, _, _, rfl, _⟩ | ⟨_, _, hf, _⟩
    · cases hi; exact ⟨1000, rfl, show 3 ≤ 1000 by decide⟩
    · cases hi; exact ⟨1000, rfl, show 1 ≤ 1000 by decide⟩
    · exact nomatch hf
  · intro t r w d hl ha
    obtain ⟨rfl, rfl⟩ := read_W hl
    cases ha
    exact Or.inl ⟨rfl, Nat.le_refl 3, fun _ => 1, covers_W openX rfl, 3, Nat.le_refl 3,
      by decide, rfl, covers_d1 openX rfl, (fun _ h => nomatch h), rfl⟩
  · intro t s d hd
    obtain ⟨τ, h1, h2, W, h3, t', h4, h5, _⟩ := ref_Acc3 t s d hd
    exact ⟨τ, h1, h2, W, h3, t', h4, h5, (fun h => nomatch h), rfl, fun _ => rfl⟩

/-- **`I-Acc4` is needed.** A system that lets everybody through meets every
    other lemma of (Z), and in it one identity reads what only another may. -/
theorem everybody_breaks_Z : ¬ Z openX := by
  intro h
  rcases h.1 3 r1 1 d1 rfl rfl with ⟨_, _, W, _, t', _, _, hw, _, _, hm⟩ | ⟨h, _⟩
  · have hv : (sysW 3).viewW W kW = some d1 := by
      show ((sysW 3).shards (0, 0)).viewAt (W (0, 0)) kW = some d1
      rw [show W (0, 0) = 1 from hw]
      rfl
    have hl : openX.list ((sysW 3).viewW W) (openX.ns t' kW) (some kW) = listW := by
      show (match (sysW 3).viewW W kW with | some d => openX.listOf d.idem | none => []) = listW
      rw [hv]
      rfl
    have h1 := (Bool.and_eq_true _ _ ▸ hm : _ ∧ _).1
    have h2 := List.all_eq_true.mp h1 (some kW, .read) (List.mem_singleton_self _)
    have h3 : (firstFor (openX.list ((sysW 3).viewW W) (openX.ns t' kW) (some kW)) (some bob)
        .read && (openX.through ((sysW 3).viewW W) (some kW, .read)).all fun a =>
          firstFor (openX.list ((sysW 3).viewW W) (openX.ns t' kW) a) (some bob) .pass) = true := h2
    have h4 := (Bool.and_eq_true _ _ ▸ h3 : _ ∧ _).1
    rw [hl] at h4
    exact absurd h4 (by decide)
  · exact nomatch h

end Kiseki.Theorem
