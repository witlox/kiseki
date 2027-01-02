/-
  Non-vacuity (Phase 23a, rule 5): an explicit execution of the reference
  system, inside the failure model, that does every thing the clauses guard.
  It acknowledges a write synchronously, answers a read with it, prunes past a stalled
  audit consumer (recording a gap, `I-A5`), pins, splits a shard, destroys
  a tenant key, and removes an audit record that is past its retention
  (`I-A8`). The control plane grows from three voters to four, loses a copy
  while both sets count, and shrinks again (G78). A theorem over an empty or degenerate set of executions would
  prove nothing; this one shows the set satisfying `reference_satisfies` is
  neither.
-/
import TheoremSatisfiable

namespace Kiseki.Theorem

namespace Witness

/-- The control plane has three voters, grows to four, and goes back to three.
    Every other group stays at three. -/
def votersW (t : Nat) : Group → Nat
  | .cp => if t ≤ 22 then 3 else if t ≤ 28 then 4 else 3
  | _ => 3

/-- The old voters, which count until the change of step 22 ends at step 24 and
    that of step 28 at step 29. -/
def oldVotersW (t : Nat) : Group → Nat
  | .cp => if t ≤ 24 then 3 else if t ≤ 29 then 4 else 3
  | _ => 3

def cfgW : Cfg where
  rf := votersW
  rf_pos := fun t g => by
    unfold votersW; repeat' split
    all_goals decide
  rfOut := oldVotersW
  byOne := fun t g => by
    unfold votersW oldVotersW; repeat' split
    all_goals first | contradiction | decide | omega
  backpressure := fun _ => false
  tenantExport := exportFor
  retain := fun _ _ => 2
  aggWindow := 1

def d1 : Delta :=
  { idem := 1, key := (0, 1), client := 1, persp := 1, epoch := 0, refs := [7], tomb := false }

def r1 : Read :=
  { op := 100, key := (0, 1), client := 1, surface := .posix, presented := none,
    pref := 2, compFloor := some 1, bound := 1,
    answer := .ok 1 (some d1) }

/-- Split tenant 0's namespace at name 5. -/
def splitMap : Key → ShardId :=
  fun k => if k.1 = 0 then (if k.2 < 5 then (0, 1) else (0, 2)) else (k.1, 0)

def labelW : Nat → Label
  | 0 => .writeChunk 7
  | 1 => .ackSync (0, 0) d1
  | 2 => .auditAdvance (0, 0) 0
  | 3 => .read r1
  | 4 => .pruneWithGap (0, 0) 1
  | 5 => .pin (0, 0) 100
  | 6 => .retopo [(0, 0)] [(0, 1), (0, 2)] splitMap 200
  | 7 => .destroyKey 0 300
  | 8 => .tick
  | 9 => .tick
  | 10 => .setPipeline 400 0 true
  | 11 => .tick
  | 12 => .expire 0 .dataPlane 0 1
  | 13 => .setHold 401 1 true
  | 14 => .setReads 402 (0, 1) true
  | 15 => .emit 403 0 .dataPlane
  | 16 => .auditAway 0
  | 17 => .tick
  | 18 => .tick
  | 19 => .setFull 0 0 true
  | 20 => .expire 0 .dataPlane 0 4
  | 21 => .noRoom 0 0
  | 22 => .changeVoters .cp
  | 23 => .crash .cp
  | 24 => .settleVoters .cp
  | 25 => .repair .cp
  | 26 => .crash .cp
  | 27 => .repair .cp
  | 28 => .changeVoters .cp
  | 29 => .settleVoters .cp
  | _ => .noop

def sysW : Nat → Sys
  | 0 => sys0 cfgW
  | t + 1 => rstep cfgW t (sysW t) (labelW t)

def execW : Exec := { cfg := cfgW, sys := sysW, label := labelW }

theorem map_before_split : ∀ t, t ≤ 6 → (sysW t).map = fun k => (k.1, 0) := by
  intro t ht
  match t, ht with
  | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ | 5, _ | 6, _ => rfl

theorem enabled_W : ∀ t, enabled cfgW t (sysW t) (labelW t) := by
  intro t
  match t with
  | 0 => trivial
  | 1 =>
    refine ⟨⟨rfl, rfl, rfl, ?_, ?_, rfl⟩, rfl⟩
    · intro c hc
      simp only [d1, List.mem_singleton] at hc
      subst hc; rfl
    · exact List.mem_singleton_self _
  | 2 => exact ⟨Nat.le_refl _, Nat.zero_le _⟩
  | 3 => exact ⟨show r1.answer = refAnswer (sysW 3) r1 from rfl, Nat.le_refl _, fun _ => rfl⟩
  | 4 =>
    refine ⟨rfl, Nat.zero_le _, by decide, by decide, ⟨?_, ?_⟩, by decide, rfl, rfl⟩
    · intro X hX; cases hX
    · intro p hp; cases hp
  | 5 => exact ⟨rfl, rfl⟩
  | 6 =>
    have hm := map_before_split 6 (Nat.le_refl 6)
    refine ⟨Or.inl rfl, ?_, ?_, ?_, ?_, ?_⟩
    · intro s hs
      simp only [List.mem_singleton] at hs
      subst hs; exact ⟨rfl, rfl, rfl⟩
    · intro s hs
      simp only [List.mem_cons, List.not_mem_nil, or_false] at hs
      rcases hs with rfl | rfl <;> rfl
    · intro k
      rw [hm]
      by_cases h0 : k.1 = 0
      · right
        refine ⟨by simp [h0], ?_⟩
        simp only [splitMap, h0, ite_true]
        split <;> simp
      · left
        simp [splitMap, h0]
    · intro k hk
      rw [hm] at hk
      simp only [List.mem_singleton, Prod.mk.injEq, and_true] at hk
      simp only [splitMap, hk, ite_true]
      split <;> simp
    · intro k
      unfold splitMap
      split
      · rename_i h0; split <;> exact h0.symm
      · rfl
  | 7 => trivial
  | 8 => trivial
  | 9 => trivial
  | 10 => trivial
  | 11 => trivial
  | 12 => exact ⟨rfl, by decide, by decide, by decide, Or.inl (by decide)⟩
  | 13 => trivial
  | 14 => trivial
  | 15 => trivial
  | 16 => trivial
  | 17 => trivial
  | 18 => trivial
  | 19 => trivial
  | 20 => exact ⟨rfl, by decide, by decide, by decide, Or.inr ⟨rfl, rfl⟩⟩
  | 21 => trivial
  | 22 => exact ⟨rfl, rfl, Or.inl rfl⟩
  | 23 => trivial
  | 24 => exact ⟨rfl, rfl, by decide⟩
  | 25 => trivial
  | 26 => trivial
  | 27 => trivial
  | 28 => exact ⟨rfl, rfl, Or.inr rfl⟩
  | 29 => exact ⟨rfl, rfl, by decide⟩
  | _ + 30 => trivial

theorem voters_by_label_W : VotersByLabel execW := by
  intro t g h1 h2
  cases g with
  | cp =>
    have h22 : t ≠ 22 := fun e => h1 (by subst e; rfl)
    have h24 : t ≠ 24 := fun e => h2 (by subst e; rfl)
    have h28 : t ≠ 28 := fun e => h1 (by subst e; rfl)
    have h29 : t ≠ 29 := fun e => h2 (by subst e; rfl)
    constructor
    · show (if t + 1 ≤ 22 then 3 else if t + 1 ≤ 28 then 4 else 3) =
        (if t ≤ 22 then 3 else if t ≤ 28 then 4 else 3)
      repeat' split
      all_goals omega
    · show (if t + 1 ≤ 24 then 3 else if t + 1 ≤ 29 then 4 else 3) =
        (if t ≤ 24 then 3 else if t ≤ 29 then 4 else 3)
      repeat' split
      all_goals omega
  | shard s => exact ⟨rfl, rfl⟩
  | audit => exact ⟨rfl, rfl⟩
  | keys => exact ⟨rfl, rfl⟩

theorem reference_W : Reference execW :=
  ⟨rfl, fun t => ⟨enabled_W t, rfl⟩, (fun _ _ _ h => nomatch h.2), voters_by_label_W⟩

theorem inF_W : InF execW := by
  refine ⟨fun t g h => ?_, fun t c h => ?_⟩
  · match t, h with
    | 23, h => cases h; decide
    | 26, h => cases h; decide
    | _ + 30, h => cases h
  · match t, h with
    | _ + 30, h => cases h

/-! A second one, for a tenant in backpressure mode and for the switch: reads of a
key are switched on, the node takes a read of it on, and then answers it. -/

def cfgR : Cfg where
  rf := fun _ _ => 3
  rf_pos := fun _ _ => by decide
  backpressure := fun _ => true
  tenantExport := exportFor

def switched : Sys :=
  rstep cfgR 2 (rstep cfgR 1 (rstep cfgR 0 (sys0 cfgR) (.setReads 1 (0, 1) true)) (.takeOn 2 0)) .tick

def ask2 : Read :=
  { op := 2, key := (0, 1), client := 1, surface := .posix, presented := none,
    pref := 2, compFloor := none, bound := 1, answer := .ok 0 none }

def r2 : Read := { ask2 with answer := refAnswer switched ask2 }

def labelR : Nat → Label
  | 0 => .setReads 1 (0, 1) true
  | 1 => .takeOn 2 0
  | 2 => .tick
  | 3 => .read r2
  | _ => .noop

def sysR : Nat → Sys
  | 0 => sys0 cfgR
  | t + 1 => rstep cfgR t (sysR t) (labelR t)

def execR : Exec := { cfg := cfgR, sys := sysR, label := labelR }

theorem reference_R : Reference execR := by
  refine ⟨rfl, fun t => ⟨?_, rfl⟩, fun t e he hf => ?_, fun _ _ _ _ => ⟨rfl, rfl⟩⟩
  case refine_2 =>
    match t, he with
    | 0, he =>
      cases List.mem_singleton.1 he
      exact nomatch hf.1
    | 1, he => cases he
    | 2, he => cases he
    | 3, he =>
      cases List.mem_singleton.1 he
      exact ⟨0, Nat.zero_le _, by decide⟩
    | _ + 4, he => cases he
  match t with
  | 0 => trivial
  | 1 => trivial
  | 2 => trivial
  | 3 => exact ⟨show r2.answer = refAnswer (sysR 3) r2 from rfl, show (1 : Nat) ≤ 2 by decide, fun _ => rfl⟩
  | _ + 4 => trivial

theorem inF_R : InF execR := by
  refine ⟨fun t g h => ?_, fun t c h => ?_⟩
  · match t, h with
    | _ + 4, h => cases h
  · match t, h with
    | _ + 4, h => cases h

end Witness

open Witness in
/-- **Non-vacuity.** Some execution of the reference system inside `F`
    acknowledges a write, answers a read from a prefix, prunes, records an
    audit gap, pins, splits, destroys a tenant key, removes an old audit
    record that the pipeline has, and one that is not old, for want of room,
    grows the control plane, with a crash in the middle of it, and shrinks it —
    and, by `reference_satisfies`, satisfies every safety clause while doing so.
    In another a tenant in backpressure mode reads where reads are switched on,
    and the read is recorded before it is answered, at an earlier time. -/
theorem witness :
    (∃ E : Exec, Reference E ∧ InF E ∧ SafetyTODRIA E ∧
      (∃ t s d, E.ack t s d) ∧
      (∃ t r w v, E.label t = .read r ∧ r.answer = .ok w v) ∧
      (∃ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b) ∧
      (∃ t s lo hi, Record.gap s lo hi ∈ (E.sys t).audit) ∧
      (∃ t s e, E.label t = .pin s e) ∧
      (∃ t, (E.label t).isRetopo = true) ∧
      (∃ t ten i, E.label t = .destroyKey ten i) ∧
      (∃ t r, r ∈ (E.sys t).audit ∧ r ∉ (E.sys (t + 1)).audit ∧ r ∈ (E.sys (t + 1)).piped) ∧
      (∃ t i ten c, Record.single i ten c 3 ∈ (E.sys t).audit ∧
        Record.single i ten c 3 ∉ (E.sys (t + 1)).audit ∧ (E.sys t).now < 3 + E.cfg.retain ten c + 1) ∧
      (∃ t₁ t₂ t₃, t₁ < t₂ ∧ t₂ < t₃ ∧ E.label t₁ = .changeVoters .cp ∧
        E.cfg.rf t₁ .cp < E.cfg.rf t₃ .cp ∧ E.cfg.maj t₁ .cp < E.cfg.maj t₃ .cp ∧
        E.label t₂ = .crash .cp ∧ E.label t₃ = .settleVoters .cp) ∧
      (∃ t₁ t₂, t₁ < t₂ ∧ E.label t₁ = .changeVoters .cp ∧ E.label t₂ = .settleVoters .cp ∧
        E.cfg.rf (t₂ + 1) .cp < E.cfg.rf t₁ .cp)) ∧
    (∃ E : Exec, Reference E ∧ InF E ∧ SafetyTODRIA E ∧
      (∃ t r since, E.label t = .read r ∧ (E.sys t).readsOn r.key = true ∧
        E.cfg.backpressure r.key.1 = true ∧ since < (E.sys t).now ∧
        Record.single r.op r.key.1 .dataPlane since ∈ (E.sys t).audit)) :=
  ⟨⟨execW, reference_W, inF_W, reference_satisfies reference_W inF_W rfl,
    ⟨1, (0, 0), d1, Or.inr rfl⟩,
    ⟨3, r1, 1, some d1, rfl, rfl⟩,
    ⟨4, (0, 0), by decide⟩,
    ⟨5, (0, 0), 0, 1, List.mem_append_right _ (List.mem_singleton_self _)⟩,
    ⟨5, (0, 0), 100, rfl⟩,
    ⟨6, rfl⟩,
    ⟨7, 0, 300, rfl⟩,
    ⟨12, .single 1 0 .dataPlane 0, by decide, by decide, by decide⟩,
    ⟨20, 403, 0, .dataPlane, by decide, by decide, by decide⟩,
    ⟨22, 23, 24, by decide, by decide, rfl, by decide, by decide, rfl, rfl⟩,
    ⟨28, 29, by decide, rfl, rfl, by decide⟩⟩,
   ⟨execR, reference_R, inF_R, reference_satisfies reference_R inF_R rfl,
    ⟨3, r2, 0, rfl, rfl, rfl, by decide, by decide⟩⟩⟩

end Kiseki.Theorem
