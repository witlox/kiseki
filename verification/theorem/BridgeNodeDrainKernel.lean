/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_node_drain_kernel`
  (`crates/kiseki-control/src/node_drain_kernel.rs`), ADR-035.
  - `I-N3`: **bridged, conditional** (`bridge_I_N3`). The drain driver
    (`crates/kiseki-server/src/drain_driver.rs::plan`) removes a draining
    voter only when `voter_removal_keeps_floor(healthy, rf)` admits it,
    where `healthy` counts the voters that remain. Under `DrainByFloor`, a
    live shard starts at or above RF, and every later step keeps its copy
    count, raises it, or is a removal that the kernel admitted with
    `healthy` voters left. By induction every live shard then holds at
    least RF copies, so at least a majority. Replace the predicate by
    `True` and the removal case fails: the kernel's `rf ≤ healthy` is what
    keeps the floor.
  `transferable` (G2: a joining replica can obtain the base) is not
  modelled by the kernel and is a named hypothesis. The hypothesis excludes
  a crash that lowers a shard's copies below its previous count without a
  removal, as the protocol bridge `BridgeTopologyDrainAndMerge` does. The
  predicate is restated byte-identical under a `kernel-bridge-sync` marker.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeNodeDrainKernel

open Kiseki.Theorem

/-! ## The kernel's predicate (copied from `inplace_node_drain_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_node_drain_kernel SatisfiesIN3RemovalFloor
def SatisfiesIN3RemovalFloor (healthy rf : Nat) (ok : Bool) : Prop :=
  ok = true ↔ rf ≤ healthy

/-- A shard is live: in use and not retired. -/
def Live (E : Exec) (t : Nat) (s : ShardId) : Prop :=
  ((E.sys t).shards s).used = true ∧ ((E.sys t).shards s).retired = false

/-- The copies of a shard, and while its voters change those of the set that has
    fewer. -/
def least (E : Exec) (t : Nat) (s : ShardId) : Nat := E.cfg.least t (.shard s) (E.sys t)

/-- While the voters do not change these are the copies. -/
theorem least_const {E : Exec} {t : Nat} {s : ShardId}
    (h : E.cfg.joint t (.shard s) = false) : least E t s = (E.sys t).copies (.shard s) := by
  unfold least Cfg.least; rw [h]; rfl

/-- How the drain driver calls the kernel. A shard becomes live with at
    least RF copies, in each set while its voters change. After that each step keeps or
    raises that count, or removes voters through a kernel-admitted removal that leaves
    `healthy` of them, all counted in the new copy count. `rf s` is the floor that
    the driver passes to the kernel, the same at every step. It is not the number
    of voters, which goes from three to four and back in a drain: it only has to
    be a majority of each set at each step (G78), and three are a majority of
    four. Every live shard can hand its base to a joining replica. -/
def DrainByFloor (E : Exec) (rf : ShardId → Nat) : Prop :=
  (∀ t s, Live E t s → E.cfg.rf t (.shard s) / 2 + 1 ≤ rf s ∧
    (E.cfg.joint t (.shard s) = true → E.cfg.rfOut t (.shard s) / 2 + 1 ≤ rf s)) ∧
  (∀ s, Live E 0 s → rf s ≤ least E 0 s) ∧
  (∀ t s, Live E (t + 1) s →
    (¬ Live E t s ∧ rf s ≤ least E (t + 1) s) ∨
    (Live E t s ∧ least E t s ≤ least E (t + 1) s) ∨
    (Live E t s ∧ ∃ healthy ok, SatisfiesIN3RemovalFloor healthy (rf s) ok ∧
      ok = true ∧ healthy ≤ least E (t + 1) s)) ∧
  (∀ t s, Live E t s → ((E.sys t).shards s).transferable = true)

/-- Under `DrainByFloor`, every live shard holds at least RF copies. -/
theorem floor_holds (E : Exec) (rf : ShardId → Nat) (h : DrainByFloor E rf) :
    ∀ t s, Live E t s → rf s ≤ least E t s := by
  intro t
  induction t with
  | zero => exact h.2.1
  | succ n ih =>
    intro s hl
    rcases h.2.2.1 n s hl with ⟨_, hf⟩ | ⟨hl', hle⟩ | ⟨_, healthy, ok, hk, hok, hc⟩
    · exact hf
    · exact Nat.le_trans (ih s hl') hle
    · exact Nat.le_trans (hk.mp hok) hc

/-- **Bridge to `I_N3`.** -/
theorem bridge_I_N3 (E : Exec) (rf : ShardId → Nat) (h : DrainByFloor E rf) : I_N3 E := by
  intro t s hu hr
  have hl : Live E t s := ⟨hu, hr⟩
  exact ⟨Cfg.quorum_of_least (h.1 t s hl).1 (h.1 t s hl).2 (floor_holds E rf h t s hl),
    h.2.2.2 t s hl⟩

/-! ### The drain as it runs is one (G78) -/

/-- A drain of a shard of three: the replacement gets its vote (step 0), so that
    there are four voters, and the old three count until step 2; the drained voter
    goes (step 2), and the old four count until step 4. Until then it has its
    copy. -/
def drainRun (base : Cfg) : Exec where
  cfg := { base with
    rf := fun t _ => match t with | 1 => 4 | 2 => 4 | _ => 3
    rf_pos := fun t _ => by split <;> decide
    joint := fun t _ => match t with | 1 => true | 3 => true | _ => false
    rfOut := fun t _ => match t with | 3 => 4 | _ => 3
    rfOut_pos := fun t _ _ => by split <;> decide }
  sys := fun t =>
    { now := t, shards := fun _ => { used := true }, map := fun k => (k.1, 0),
      durable := fun _ => false, holds := [], pins := [], derived := [], sysKeys := [],
      tenantKey := fun _ => .live, cpLog := [], audit := [],
      copies := fun _ => match t with | 1 => 4 | 2 => 4 | _ => 3
      copiesOut := fun _ => match t with | 3 => 4 | _ => 3 }
  label := fun _ => .noop

/-- **The drain 3 → 4 → 3 is covered**, with the floor of three that the driver
    passes: the kernel admits the removal with three healthy voters. So the
    shard meets `I_N3` while it has four voters. -/
theorem real_drain_by_floor (base : Cfg) :
    DrainByFloor (drainRun base) (fun _ => 3) ∧ I_N3 (drainRun base) ∧
    (drainRun base).cfg.rf 2 (.shard (0, 0)) = 4 ∧
    (drainRun base).cfg.rf 4 (.shard (0, 0)) = 3 := by
  have h : DrainByFloor (drainRun base) (fun _ => 3) := by
    refine ⟨fun t s _ => ?_, fun _ _ => Nat.le_refl 3, fun t s _ => Or.inr ?_, fun _ _ _ => rfl⟩
    · match t with
      | 0 => exact ⟨show 3 / 2 + 1 ≤ 3 by decide, fun h => nomatch h⟩
      | 1 => exact ⟨show 4 / 2 + 1 ≤ 3 by decide, fun _ => show 3 / 2 + 1 ≤ 3 by decide⟩
      | 2 => exact ⟨show 4 / 2 + 1 ≤ 3 by decide, fun h => nomatch h⟩
      | 3 => exact ⟨show 3 / 2 + 1 ≤ 3 by decide, fun _ => show 4 / 2 + 1 ≤ 3 by decide⟩
      | _ + 4 => exact ⟨show 3 / 2 + 1 ≤ 3 by decide, fun h => nomatch h⟩
    · match t with
      | 0 => exact Or.inl ⟨⟨rfl, rfl⟩, show 3 ≤ 3 by decide⟩
      | 1 => exact Or.inl ⟨⟨rfl, rfl⟩, show 3 ≤ 4 by decide⟩
      | 2 => exact Or.inr ⟨⟨rfl, rfl⟩, 3, true, ⟨fun _ => Nat.le_refl 3, fun _ => rfl⟩, rfl,
          show 3 ≤ 3 by decide⟩
      | 3 => exact Or.inl ⟨⟨rfl, rfl⟩, show 3 ≤ 3 by decide⟩
      | _ + 4 => exact Or.inl ⟨⟨rfl, rfl⟩, show 3 ≤ 3 by decide⟩
  exact ⟨h, bridge_I_N3 _ _ h, rfl, rfl⟩

/-- The kernel refuses a removal that would leave fewer than RF voters. -/
theorem floor_refuses_below_rf (healthy rf : Nat) (ok : Bool)
    (hk : SatisfiesIN3RemovalFloor healthy rf ok) (hlt : healthy < rf) : ok = false := by
  cases ok with
  | false => rfl
  | true => exact absurd (hk.mp rfl) (Nat.not_le_of_lt hlt)

end Kiseki.Theorem.BridgeNodeDrainKernel
