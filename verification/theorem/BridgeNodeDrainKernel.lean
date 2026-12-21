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

/-- How the drain driver calls the kernel. A shard becomes live with at
    least RF copies. After that each step keeps or raises its copy count,
    or removes voters through a kernel-admitted removal that leaves
    `healthy` of them, all counted in the new copy count. Every live shard
    can hand its base to a joining replica. -/
def DrainByFloor (E : Exec) : Prop :=
  (∀ s, Live E 0 s → E.cfg.rf (.shard s) ≤ (E.sys 0).copies (.shard s)) ∧
  (∀ t s, Live E (t + 1) s →
    (¬ Live E t s ∧ E.cfg.rf (.shard s) ≤ (E.sys (t + 1)).copies (.shard s)) ∨
    (Live E t s ∧ (E.sys t).copies (.shard s) ≤ (E.sys (t + 1)).copies (.shard s)) ∨
    (Live E t s ∧ ∃ healthy ok, SatisfiesIN3RemovalFloor healthy (E.cfg.rf (.shard s)) ok ∧
      ok = true ∧ healthy ≤ (E.sys (t + 1)).copies (.shard s))) ∧
  (∀ t s, Live E t s → ((E.sys t).shards s).transferable = true)

/-- Under `DrainByFloor`, every live shard holds at least RF copies. -/
theorem floor_holds (E : Exec) (h : DrainByFloor E) :
    ∀ t s, Live E t s → E.cfg.rf (.shard s) ≤ (E.sys t).copies (.shard s) := by
  intro t
  induction t with
  | zero => exact h.1
  | succ n ih =>
    intro s hl
    rcases h.2.1 n s hl with ⟨_, hf⟩ | ⟨hl', hle⟩ | ⟨_, healthy, ok, hk, hok, hc⟩
    · exact hf
    · exact Nat.le_trans (ih s hl') hle
    · exact Nat.le_trans (hk.mp hok) hc

/-- **Bridge to `I_N3`.** -/
theorem bridge_I_N3 (E : Exec) (h : DrainByFloor E) : I_N3 E := by
  intro t s hu hr
  have hl : Live E t s := ⟨hu, hr⟩
  refine ⟨?_, h.2.2 t s hl⟩
  have hf := floor_holds E h t s hl
  have hpos := E.cfg.rf_pos (.shard s)
  show E.cfg.rf (.shard s) / 2 + 1 ≤ (E.sys t).copies (.shard s)
  omega

/-- The kernel refuses a removal that would leave fewer than RF voters. -/
theorem floor_refuses_below_rf (healthy rf : Nat) (ok : Bool)
    (hk : SatisfiesIN3RemovalFloor healthy rf ok) (hlt : healthy < rf) : ok = false := by
  cases ok with
  | false => rfl
  | true => exact absurd (hk.mp rfl) (Nat.not_le_of_lt hlt)

end Kiseki.Theorem.BridgeNodeDrainKernel
