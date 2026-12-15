/-
  Phase 23b, rule 6: bridge for `TopologyDrainAndMerge.lean`.

  `specs/theorem.md` §5 gives the module's claims these roles: `I-L14` (T),
  `I-L15` (O), `I-N3` (D); `I-N5`, `I-SF3`, `I-SF5` (ρ→`I-N3`); `I-O1`,
  `I-PN5`, `I-PN9` (P); `I-SF6` (Π).

  Bridged here: **`I-N3` and `I-SF3` → `I-N3` (quorum conjunct).** Each
  abstract shard carries one module `ShardMigrationState`; the abstract
  copy count of the shard's group is the module's `activeVoters`, and the
  group's replication factor is the module's `rf`. The module's
  `stepMigration_preserves_rf_floor` keeps `rf ≤ activeVoters` through
  every step of the learner → catch-up → promote → remove protocol, which
  is the `I-SF3` ordering, and that floor gives the abstract majority.

  The map reads voter membership as durable copies, so it covers
  executions without crashes: the module has no crash, and an abstract
  `crash` step lowers `copies` without any membership change. The
  `transferable` conjunct of `I_N3` (a joining replica can obtain the base,
  G2) is not modelled by the module and is not claimed.

  Not bridged, with reasons in the Phase 23b bridge report: `I-L14`
  (`mergeDeltasByHlc_preserves_sorted` proves the merged stream sorted, not
  that it is an interleaving of its inputs, and sortedness neither implies
  nor is needed for `σ(t) = σ(t+1)`); `I-L15` (`split_range_exact_partition`
  is a fact about key ranges, which the abstract map `Key → ShardId` has by
  type; no conjunct of `I_L15` — `L_cp` append-only, control-plane quorum,
  one-in/one-out topology steps — is about it); `I-N5` (its theorem's
  floor conclusion is a projection of its own hypothesis; its gate is about
  node eviction, which the abstract model has no object for); `I-SF5`,
  `I-SF6` (`inline_redb_gc_preserves_all_live_deltas` is
  `Nat.not_lt_of_ge`). `I-O1`, `I-PN5`, `I-PN9` are P and deferred.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import TopologyDrainAndMerge

namespace Kiseki.Theorem.BridgeTopologyDrainAndMerge

open Kiseki.Theorem
open Kiseki.Protocols.TopologyDrainAndMerge (ShardMigrationState MigrationStep
  stepMigration VoterFloorInvariant DrainPhase)

/-- The replication factor is a constant of the protocol. -/
theorem stepMigration_rf (st : ShardMigrationState) (op : MigrationStep) :
    (stepMigration st op).rf = st.rf := by
  unfold stepMigration
  split
  · rfl
  · rfl
  · rfl
  · split <;> rfl
  · rfl

/-- A drain trace: each abstract shard's migration state at the start, and
    the protocol step (if any) each shard takes at each step. -/
structure Trace where
  m0 : ShardId → ShardMigrationState
  op : Nat → ShardId → Option MigrationStep

def Trace.mig (T : Trace) : Nat → ShardId → ShardMigrationState
  | 0 => T.m0
  | t + 1 => fun s =>
    match T.op t s with
    | none => T.mig t s
    | some o => stepMigration (T.mig t s) o

/-- Every shard starts at or above its floor, with the replication factor
    the configuration declares for its group. -/
structure Trace.Valid (T : Trace) (cfg : Cfg) : Prop where
  floor : ∀ s, VoterFloorInvariant (T.m0 s)
  rf : ∀ s, (T.m0 s).rf = cfg.rf (.shard s)

/-- **The floor holds at every step**, by the module's
    `stepMigration_preserves_rf_floor`. -/
theorem trace_floor (T : Trace) (cfg : Cfg) (hV : T.Valid cfg) :
    ∀ t s, VoterFloorInvariant (T.mig t s) ∧ (T.mig t s).rf = cfg.rf (.shard s) := by
  intro t
  induction t with
  | zero => intro s; exact ⟨hV.floor s, hV.rf s⟩
  | succ t ih =>
    intro s
    show VoterFloorInvariant (match T.op t s with
        | none => T.mig t s
        | some o => stepMigration (T.mig t s) o) ∧
      (match T.op t s with
        | none => T.mig t s
        | some o => stepMigration (T.mig t s) o).rf = cfg.rf (.shard s)
    cases T.op t s with
    | none => exact ih s
    | some o =>
      exact ⟨Kiseki.Protocols.TopologyDrainAndMerge.stepMigration_preserves_rf_floor
          (T.mig t s) o (ih s).1,
        by rw [stepMigration_rf]; exact (ih s).2⟩

/-- Fields the module does not model, at their defaults. -/
def blank (t : Nat) : Sys where
  now := t
  shards := fun _ => {}
  map := fun k => (k.1, 0)
  durable := fun _ => false
  holds := []
  pins := []
  derived := []
  sysKeys := []
  tenantKey := fun _ => .live
  copies := fun _ => 0
  cpLog := []
  audit := []

/-- **The map.** Every shard is in use; its group's copy count is its
    voter count. -/
def drainExec (T : Trace) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t =>
    { blank t with
      shards := fun _ => { used := true }
      copies := fun g =>
        match g with
        | .shard s => (T.mig t s).activeVoters
        | _ => 0 }
  label := fun _ => .noop

/-- The quorum conjunct of `I_N3`. -/
def I_N3_quorum (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
    E.cfg.maj (.shard s) ≤ (E.sys t).copies (.shard s)

/-- The base-transferability conjunct of `I_N3`. -/
def I_N3_transferable (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
    ((E.sys t).shards s).transferable = true

theorem I_N3_iff (E : Exec) : I_N3 E ↔ I_N3_quorum E ∧ I_N3_transferable E :=
  ⟨fun h => ⟨fun t s hu hr => (h t s hu hr).1, fun t s hu hr => (h t s hu hr).2⟩,
   fun h t s hu hr => ⟨h.1 t s hu hr, h.2 t s hu hr⟩⟩

/-- **Bridge: `I-N3`, `I-SF3` → `I-N3` (quorum conjunct).** In a drain
    trace that starts at the floor, every shard's group keeps a majority of
    its configured voters at every step. -/
theorem drain_I_N3_quorum (T : Trace) (cfg : Cfg) (hV : T.Valid cfg) :
    I_N3_quorum (drainExec T cfg) := by
  intro t s _ _
  have ⟨hInv, hrf⟩ := trace_floor T cfg hV t s
  have h1 : (T.mig t s).rf ≤ (T.mig t s).activeVoters := hInv.1
  have h3 := cfg.rf_pos (.shard s)
  show cfg.rf (.shard s) / 2 + 1 ≤ (T.mig t s).activeVoters
  omega

/-- **A full drain is in the trace class.** RF 3, three voters: learner,
    catch-up, promote (four voters), remove — back to three, drain done. -/
theorem drain_witness :
    stepMigration (stepMigration (stepMigration (stepMigration
      ⟨3, 3, .idle⟩ .addLearner) .catchUpLearner) .promoteReplacementVoter)
      .removeDrainingVoter = ⟨3, 3, .drainingVoterRemoved⟩ := rfl

end Kiseki.Theorem.BridgeTopologyDrainAndMerge
