/-
  Phase 23b, rule 6: bridge for `BootOrderAndPlacement.lean`.

  Only one of the module's claims has an abstract target. `specs/theorem.md`
  §5 lists `I-CP-Move→I-X3` (ρ): the path-move guard is how a node meets
  `I-X3` ("the composition store is the base", `cstore = κ`) across a reboot
  that re-resolves a tier's fjall path. The abstract model has no devices,
  paths or boot sequence, so this file supplies them as a refinement layer
  and shows the module's guard is what keeps `I-X3`.

  The module's other claims (`I-DI1`, `I-DI3`, `I-DI5`, `I-DI13`, `I-SF8`) are
  Π and are **not** bridged here: none of them restricts an abstract step.
  The reasons are in the Phase 23b bridge report, not invented as guards.

  The refinement map. For each instant `t` and shard `s`, a node holds a
  `Keyspace`: what the fjall keyspace at each resolved path contains
  (through `α_cs`), the pointer record `kiseki-tier-paths.json`, and the path
  the boot sequence opened. The mapped execution is `E` with each shard's
  composition store replaced by the keyspace actually opened.

  Three facts about the disk are hypotheses (`Keyspace.Faithful`), not
  consequences of the guard:
  * the recorded prior path holds the store the node last ran with;
  * the emptiness check the pointer record carries tells the truth;
  * a path other than the recorded one holds no keyspace (first boot, or
    the operator ran `kiseki-admin storage migrate`, which rewrites the
    pointer — ADR-049 §D8.1). The guard does not inspect the new path, so
    a stale keyspace there is outside what `I-CP-Move` covers.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import BootOrderAndPlacement

namespace Kiseki.Theorem.BridgeBootOrderAndPlacement

open Kiseki.Theorem
open Kiseki.Protocols.BootOrderAndPlacement (TierPaths PathId mayOpenAtNewPath)

/-- One node's composition-store tier for one shard, as boot sees it. -/
structure Keyspace where
  /-- What a fjall keyspace at each resolved path holds, through `α_cs`. -/
  content : PathId → State
  /-- `kiseki-tier-paths.json` and the emptiness check on its prior path. -/
  record : TierPaths
  /-- The resolved path the boot sequence opens. -/
  opened : PathId

/-- The composition store the node serves from: the keyspace it opened. -/
def Keyspace.store (k : Keyspace) : State := k.content k.opened

/-- The disk agrees with the pointer record, and the recorded path holds `cs`,
    the store the node last ran with. -/
structure Keyspace.Faithful (k : Keyspace) (cs : State) : Prop where
  prior_holds : k.content k.record.priorPath = cs
  empty_check : k.record.priorNonEmpty = false → k.content k.record.priorPath = State.empty
  fresh_new : k.opened ≠ k.record.priorPath → k.content k.opened = State.empty

/-- The refinement map: `E` with every shard's composition store replaced by
    the keyspace its node opened. Nothing else changes. -/
def withStores (E : Exec) (L : Nat → ShardId → Keyspace) : Exec where
  cfg := E.cfg
  sys := fun t =>
    { E.sys t with
      shards := fun s => { (E.sys t).shards s with cstore := (L t s).store } }
  label := E.label

/-- **One reopen.** If the guard admits the open, the store opened is the
    store the node last ran with. Uses the module's
    `cannot_move_while_prior_path_nonempty`: a move away from a non-empty
    prior path is exactly what the guard refuses. -/
theorem admitted_reopen_preserves_store (k : Keyspace) (cs : State)
    (hF : k.Faithful cs) (hAdm : mayOpenAtNewPath k.record k.opened = true) :
    k.store = cs := by
  unfold Keyspace.store
  by_cases hp : k.opened = k.record.priorPath
  · rw [hp]; exact hF.prior_holds
  · cases hne : k.record.priorNonEmpty
    · rw [hF.fresh_new hp, ← hF.prior_holds, hF.empty_check hne]
    · rw [Kiseki.Protocols.BootOrderAndPlacement.cannot_move_while_prior_path_nonempty
        k.record k.opened hne (fun h => hp h.symm)] at hAdm
      cases hAdm

/-- **The guard is not vacuous.** Moving to a new path while the store holds
    any entry yields a store that is not the one the node ran with — the
    ADR-049 §D8.1 failure — and in exactly that case the guard refuses. -/
theorem unguarded_move_loses_store (k : Keyspace) (cs : State) (hF : k.Faithful cs)
    (hp : k.opened ≠ k.record.priorPath) (key : Key) (d : Delta) (hcs : cs key = some d) :
    k.store ≠ cs ∧ mayOpenAtNewPath k.record k.opened = false := by
  have hne : k.record.priorNonEmpty = true := by
    cases h : k.record.priorNonEmpty
    · have he := hF.empty_check h
      rw [hF.prior_holds] at he
      rw [he] at hcs
      cases hcs
    · rfl
  refine ⟨?_, Kiseki.Protocols.BootOrderAndPlacement.cannot_move_while_prior_path_nonempty
    k.record k.opened hne (fun h => hp h.symm)⟩
  intro heq
  have hs : k.store key = some d := by rw [heq]; exact hcs
  unfold Keyspace.store at hs
  rw [hF.fresh_new hp] at hs
  cases hs

/-- **Bridge: `I-CP-Move → I-X3`.** If `E` satisfies `I-X3`, every used
    shard's node reopened at a path the module's guard admits, and the disk
    agrees with the pointer record, then the execution whose composition
    stores are the keyspaces actually opened satisfies `I-X3`. -/
theorem cp_move_supports_I_X3 (E : Exec) (L : Nat → ShardId → Keyspace)
    (hX3 : I_X3 E)
    (hF : ∀ t s, ((E.sys t).shards s).used = true →
      (L t s).Faithful ((E.sys t).shards s).cstore)
    (hAdm : ∀ t s, ((E.sys t).shards s).used = true →
      mayOpenAtNewPath (L t s).record (L t s).opened = true) :
    I_X3 (withStores E L) := by
  intro t s hu
  show (L t s).store = ((E.sys t).shards s).kappa
  rw [admitted_reopen_preserves_store (L t s) _ (hF t s hu) (hAdm t s hu)]
  exact hX3 t s hu

/-- **Without the guard, `I-X3` fails** for the mapped execution as soon as
    one used shard moves path while its store holds an entry. -/
theorem move_without_guard_falsifies_I_X3 (E : Exec) (L : Nat → ShardId → Keyspace)
    (hX3 : I_X3 E) (t : Nat) (s : ShardId) (hu : ((E.sys t).shards s).used = true)
    (hF : (L t s).Faithful ((E.sys t).shards s).cstore)
    (hp : (L t s).opened ≠ (L t s).record.priorPath)
    (key : Key) (d : Delta) (hcs : ((E.sys t).shards s).cstore key = some d) :
    ¬ I_X3 (withStores E L) := by
  intro h
  have h1 : (L t s).store = ((E.sys t).shards s).kappa := h t s hu
  rw [← hX3 t s hu] at h1
  exact (unguarded_move_loses_store (L t s) _ hF hp key d hcs).1 h1

/-- **The hypotheses are not contradictory.** An ordinary restart — the
    store reopened at its recorded path — is faithful for any store and is
    admitted by the guard (the module's `reopening_same_path_is_always_allowed`),
    so `cp_move_supports_I_X3` applies to every execution satisfying `I-X3`. -/
theorem ordinary_restart_meets_hypotheses (E : Exec) (p : PathId) :
    let L : Nat → ShardId → Keyspace := fun t s =>
      ⟨fun _ => ((E.sys t).shards s).cstore, ⟨p, true⟩, p⟩
    (∀ t s, (L t s).Faithful ((E.sys t).shards s).cstore) ∧
    (∀ t s, mayOpenAtNewPath (L t s).record (L t s).opened = true) := by
  refine ⟨fun t s => ⟨rfl, fun h => ?_, fun h => absurd rfl h⟩, fun _ _ => ?_⟩
  · cases h
  · exact Kiseki.Protocols.BootOrderAndPlacement.reopening_same_path_is_always_allowed ⟨p, true⟩

/-- **The whole theorem for the mapped execution.** Every other safety lemma
    is blind to the composition store, so a reference execution in `F` whose
    nodes reopen under the guard satisfies every safety lemma and every
    clause, with `I-X3` supplied by `I-CP-Move`. -/
theorem cp_move_reference_safety (E : Exec) (L : Nat → ShardId → Keyspace)
    (hR : Reference E) (hInF : InF E) (hX : E.cfg.tenantExport = exportFor)
    (hF : ∀ t s, ((E.sys t).shards s).used = true →
      (L t s).Faithful ((E.sys t).shards s).cstore)
    (hAdm : ∀ t s, ((E.sys t).shards s).used = true →
      mayOpenAtNewPath (L t s).record (L t s).opened = true) :
    SafetyLemmas (withStores E L) ∧ SafetyTODRIA (withStores E L) := by
  have h := reference_lemmas hR hInF hX
  have hm : SafetyLemmas (withStores E L) :=
    ⟨cp_move_supports_I_X3 E L h.X3 hF hAdm, h.V1, h.V2, h.L14, h.L17, h.L15, h.L16,
      h.L3, h.L1, h.CS1, h.L2, h.L5, h.C2, h.C2b, h.V4, h.K6, h.K21, h.N3, h.V3, h.CS2,
      h.K9, h.V5, h.L4, h.A1, h.A8, h.A2, h.NG7, h.NG23, h.A6, h.T4c, h.D2, h.N6, h.WA8,
      h.A7⟩
  exact ⟨hm, safety_from_lemmas hm⟩

end Kiseki.Theorem.BridgeBootOrderAndPlacement
