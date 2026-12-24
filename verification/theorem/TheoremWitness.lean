/-
  Non-vacuity (Phase 23a, rule 5): an explicit execution of the reference
  system, inside the failure model, that does every thing the clauses guard.
  It acknowledges a write synchronously, answers a read with it, prunes past a stalled
  audit consumer (recording a gap, `I-A5`), pins, splits a shard and destroys
  a tenant key. A theorem over an empty or degenerate set of executions would
  prove nothing; this one shows the set satisfying `reference_satisfies` is
  neither.
-/
import TheoremSatisfiable

namespace Kiseki.Theorem

namespace Witness

def cfgW : Cfg where
  rf := fun _ => 3
  rf_pos := fun _ => by decide
  backpressure := fun _ => false
  tenantExport := exportFor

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
  | _ => .noop

def sysW : Nat → Sys
  | 0 => sys0 cfgW
  | t + 1 => rstep cfgW (sysW t) (labelW t)

def execW : Exec := { cfg := cfgW, sys := sysW, label := labelW }

theorem map_before_split : ∀ t, t ≤ 6 → (sysW t).map = fun k => (k.1, 0) := by
  intro t ht
  match t, ht with
  | 0, _ | 1, _ | 2, _ | 3, _ | 4, _ | 5, _ | 6, _ => rfl

theorem enabled_W : ∀ t, enabled cfgW (sysW t) (labelW t) := by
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
  | 3 => exact ⟨show r1.answer = refAnswer (sysW 3) r1 from rfl, Nat.le_refl _⟩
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
  | _ + 8 => trivial

theorem reference_W : Reference execW :=
  ⟨rfl, fun t => ⟨enabled_W t, rfl⟩⟩

theorem inF_W : InF execW := by
  refine ⟨fun t g h => ?_, fun t c h => ?_⟩
  · match t, h with
    | _ + 8, h => cases h
  · match t, h with
    | _ + 8, h => cases h

end Witness

open Witness in
/-- **Non-vacuity.** Some execution of the reference system inside `F`
    acknowledges a write, answers a read from a prefix, prunes, records an
    audit gap, pins, splits and destroys a tenant key — and, by
    `reference_satisfies`, satisfies every safety clause while doing so. -/
theorem witness :
    ∃ E : Exec, Reference E ∧ InF E ∧ SafetyTODRIA E ∧
      (∃ t s d, E.ack t s d) ∧
      (∃ t r w v, E.label t = .read r ∧ r.answer = .ok w v) ∧
      (∃ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b) ∧
      (∃ t s lo hi, Record.gap s lo hi ∈ (E.sys t).audit) ∧
      (∃ t s e, E.label t = .pin s e) ∧
      (∃ t, (E.label t).isRetopo = true) ∧
      (∃ t ten i, E.label t = .destroyKey ten i) :=
  ⟨execW, reference_W, inF_W, reference_satisfies reference_W inF_W rfl,
    ⟨1, (0, 0), d1, Or.inr rfl⟩,
    ⟨3, r1, 1, some d1, rfl, rfl⟩,
    ⟨4, (0, 0), by decide⟩,
    ⟨5, (0, 0), 0, 1, List.mem_append_right _ (List.mem_singleton_self _)⟩,
    ⟨5, (0, 0), 100, rfl⟩,
    ⟨6, rfl⟩,
    ⟨7, 0, 300, rfl⟩⟩

end Kiseki.Theorem
