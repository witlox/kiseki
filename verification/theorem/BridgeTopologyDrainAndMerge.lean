/-
  Phase 23b, rule 6: bridge for `TopologyDrainAndMerge.lean`.

  `specs/theorem.md` §5 gives the module's claims these roles: `I-L14` (T),
  `I-L15` (O), `I-N3` (D); `I-N5`, `I-SF3`, `I-SF5` (ρ→`I-N3`); `I-O1`,
  `I-PN5`, `I-PN9` (P); `I-SF6` (Π).

  Bridged here: **`I-N3` and `I-SF3` → `I-N3` (quorum conjunct).** Each
  abstract shard carries one module `ShardMigrationState`; the abstract
  copy count of the shard's group is the module's `activeVoters`, and what the
  group needs at each step is at most the module's `rf`. That floor is not the
  number of voters, which goes from three to four and back (`real_drain_valid`).
  The module's `stepMigration_preserves_rf_floor` keeps `rf ≤ activeVoters` through
  every step of the learner → catch-up → promote → remove protocol, which
  is the `I-SF3` ordering, and that floor gives the abstract majority.

  The map reads voter membership as durable copies, so it covers
  executions without crashes: the module has no crash, and an abstract
  `crash` step lowers `copies` without any membership change. The
  `transferable` conjunct of `I_N3` (a joining replica can obtain the base,
  G2) is not modelled by the module and is not claimed.

  **A group whose voters change → `I-L15` and `I-A1` (their quorum conjuncts)**,
  §7 G78. Each group carries one module `GrowthState`: its voters, and those of them
  that are complete, for the new set and for the old one while both count.
  `stepGrowth_keeps_majority` gives a majority of each, for the control plane
  (`I_L15`, second line) and the audit log (`I_A1`, second line).
  `hollow_growth_breaks_I_L15` shows what the time in `Cfg.rf` is for: a control
  plane of three that gets a fourth voter which holds nothing has two copies all
  along. That is a majority of the three it began with, and breaks the lemma once
  there are four. `old_set_counts_for_I_L15` shows what the old set and its own
  count are for. Like the drain, this covers executions without crashes; a voter
  that is away from the start is one that is not `complete`. The other conjuncts
  are not claimed: the module has
  neither a log nor a shard map.

  Not bridged, with reasons in the Phase 23b bridge report: `I-L14`
  (`mergeDeltasByHlc_preserves_sorted` proves the merged stream sorted, not
  that it is an interleaving of its inputs, and sortedness neither implies
  nor is needed for `σ(t) = σ(t+1)`); `I-L15` (`split_range_exact_partition`
  is a fact about key ranges, which the abstract map `Key → ShardId` has by
  type; no conjunct of `I_L15` — `L_cp` append-only, control-plane quorum,
  one-in/one-out topology steps — is about it; the quorum one is bridged from the
  growth of a group, above); `I-N5` (its theorem's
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
  stepMigration VoterFloorInvariant DrainPhase GrowthState GrowthStep stepGrowth
  GrowthMajority)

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

/-- Every shard starts at or above its floor, and the floor is at every step as
    many copies as its group needs then. The floor is not the number of voters:
    that goes from three to four and back in a drain, and three copies are what
    four voters need. -/
structure Trace.Valid (T : Trace) (cfg : Cfg) : Prop where
  floor : ∀ s, VoterFloorInvariant (T.m0 s)
  rf : ∀ t s, cfg.rf t (.shard s) / 2 + 1 ≤ (T.m0 s).rf
  rfOut : ∀ t s, cfg.joint t (.shard s) = true → cfg.rfOut t (.shard s) / 2 + 1 ≤ (T.m0 s).rf

/-- **The floor holds at every step**, by the module's
    `stepMigration_preserves_rf_floor`. -/
theorem trace_floor (T : Trace) (cfg : Cfg) (hV : T.Valid cfg) :
    ∀ t s, VoterFloorInvariant (T.mig t s) ∧ (T.mig t s).rf = (T.m0 s).rf := by
  intro t
  induction t with
  | zero => intro s; exact ⟨hV.floor s, rfl⟩
  | succ t ih =>
    intro s
    show VoterFloorInvariant (match T.op t s with
        | none => T.mig t s
        | some o => stepMigration (T.mig t s) o) ∧
      (match T.op t s with
        | none => T.mig t s
        | some o => stepMigration (T.mig t s) o).rf = (T.m0 s).rf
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
    voter count. While two sets count, the old one is the one of the step before, so a
    change is one step long in this map (`drainCfg`). -/
def drainExec (T : Trace) (cfg : Cfg) : Exec where
  cfg := cfg
  sys := fun t =>
    { blank t with
      shards := fun _ => { used := true }
      copies := fun g =>
        match g with
        | .shard s => (T.mig t s).activeVoters
        | _ => 0
      copiesOut := fun g =>
        match g with
        | .shard s => (T.mig (t - 1) s).activeVoters
        | _ => 0 }
  label := fun _ => .noop

/-- The quorum conjunct of `I_N3`. -/
def I_N3_quorum (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
    E.cfg.quorum t (.shard s) (E.sys t)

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
  have floor (u : Nat) : (T.m0 s).rf ≤ (T.mig u s).activeVoters := by
    have ⟨hInv, hrf⟩ := trace_floor T cfg hV u s
    rw [← hrf]; exact hInv.1
  exact ⟨Nat.le_trans (hV.rf t s) (floor t),
    fun hj => Nat.le_trans (hV.rfOut t s hj) (floor (t - 1))⟩

/-- **A full drain is in the trace class.** RF 3, three voters: learner,
    catch-up, promote (four voters), remove — back to three, drain done. -/
theorem drain_witness :
    stepMigration (stepMigration (stepMigration (stepMigration
      ⟨3, 3, .idle⟩ .addLearner) .catchUpLearner) .promoteReplacementVoter)
      .removeDrainingVoter = ⟨3, 3, .drainingVoterRemoved⟩ := rfl

/-- The same drain as a trace: every shard takes these four steps. Each change of the
    voters has a step to end in. -/
def drainTrace : Trace where
  m0 := fun _ => ⟨3, 3, .idle⟩
  op := fun t _ => match t with
    | 0 => some .addLearner
    | 1 => some .catchUpLearner
    | 2 => some .promoteReplacementVoter
    | 4 => some .removeDrainingVoter
    | _ => none

/-- The voters that this drain makes: four from step 3 on, where the old three still
    count, and three from step 5 on, where the old four do. -/
def drainCfg (base : Cfg) : Cfg := { base with
  rf := fun t _ => match t with | 3 => 4 | 4 => 4 | _ => 3
  rf_pos := fun t _ => by split <;> decide
  joint := fun t _ => match t with | 3 => true | 5 => true | _ => false
  rfOut := fun t _ => match t with | 5 => 4 | _ => 3
  rfOut_pos := fun t _ _ => by split <;> decide }

/-- **The drain 3 → 4 → 3 is covered**, with the voters that it makes: each set that
    counts has as many voters as the module says, and its group keeps what it needs
    at every step. Asked for a floor of as many copies as voters, this drain would
    not be in the class (G78). -/
theorem real_drain_valid (base : Cfg) :
    drainTrace.Valid (drainCfg base) ∧ I_N3_quorum (drainExec drainTrace (drainCfg base)) ∧
    (∀ s, (drainTrace.mig 3 s).activeVoters = (drainCfg base).rf 3 (.shard s) ∧
      (drainTrace.mig 2 s).activeVoters = (drainCfg base).rfOut 3 (.shard s)) ∧
    (∀ s, (drainTrace.mig 5 s).activeVoters = (drainCfg base).rf 5 (.shard s) ∧
      (drainTrace.mig 4 s).activeVoters = (drainCfg base).rfOut 5 (.shard s)) ∧
    (∀ s, drainTrace.mig 5 s = ⟨3, 3, .drainingVoterRemoved⟩) := by
  have hV : drainTrace.Valid (drainCfg base) :=
    { floor := fun _ => ⟨Nat.le_refl 3, fun h => nomatch h⟩
      rf := fun t _ => by
        show (match t with | 3 => 4 | 4 => 4 | _ => 3) / 2 + 1 ≤ 3
        split <;> decide
      rfOut := fun t _ _ => by
        show (match t with | 5 => 4 | _ => 3) / 2 + 1 ≤ 3
        split <;> decide }
  exact ⟨hV, drain_I_N3_quorum _ _ hV, fun _ => ⟨rfl, rfl⟩, fun _ => ⟨rfl, rfl⟩, fun _ => rfl⟩

/-! ## A group whose voters change (§7 G78) -/

/-- The state of each group at the start, and the step (if any) that each group
    takes at each step. Every group starts with a voter in each set. -/
structure GrowthTrace where
  g0 : Group → GrowthState
  op : Nat → Group → Option GrowthStep
  pos : ∀ g, 1 ≤ (g0 g).voters ∧ 1 ≤ (g0 g).outgoing

def GrowthTrace.st (T : GrowthTrace) : Nat → Group → GrowthState
  | 0 => T.g0
  | t + 1 => fun g =>
    match T.op t g with
    | none => T.st t g
    | some o => stepGrowth (T.st t g) o

/-- What a step of the module keeps holds along the trace. -/
theorem growth_along (T : GrowthTrace) (P : GrowthState → Prop)
    (h0 : ∀ g, P (T.g0 g)) (hs : ∀ st op, P st → P (stepGrowth st op)) :
    ∀ t g, P (T.st t g) := by
  intro t
  induction t with
  | zero => exact h0
  | succ t ih =>
    intro g
    show P (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o)
    cases T.op t g with
    | none => exact ih g
    | some o => exact hs _ _ (ih g)

/-- No step takes the last voter away. -/
theorem stepGrowth_pos (st : GrowthState) (op : GrowthStep)
    (h : 1 ≤ st.voters ∧ 1 ≤ st.outgoing) :
    1 ≤ (stepGrowth st op).voters ∧ 1 ≤ (stepGrowth st op).outgoing := by
  have change (v c : Nat) (hv : 1 ≤ v) :
      1 ≤ (st.change v c).voters ∧ 1 ≤ (st.change v c).outgoing := by
    unfold GrowthState.change
    split
    · exact ⟨hv, h.1⟩
    · exact h
  unfold stepGrowth
  split
  case h_3 => exact change _ _ (Nat.le_add_left 1 _)
  case h_4 => exact change _ _ h.1
  case h_5 =>
    split
    · exact change _ _ h.1
    · exact h
  case h_6 =>
    split
    · rename_i h2; exact change _ _ (Nat.le_sub_of_add_le h2)
    · exact h
  case h_7 =>
    split
    · rename_i h2
      split
      · exact change _ _ (Nat.le_sub_of_add_le h2)
      · exact h
    · exact h
  case h_9 => exact ⟨h.2, h.2⟩
  all_goals exact h

/-- **The map.** The voters of a group at each step, both sets while it changes,
    are the module's; its copies are the complete voters of each set. -/
def growthExec (T : GrowthTrace) (base : Cfg) : Exec where
  cfg := { base with
    rf := fun t g => (T.st t g).voters
    rf_pos := fun t g => (growth_along T _ T.pos stepGrowth_pos t g).1
    joint := fun t g => decide ((T.st t g).learner = .joint)
    rfOut := fun t g => (T.st t g).outgoing
    rfOut_pos := fun t g _ => (growth_along T _ T.pos stepGrowth_pos t g).2 }
  sys := fun t => { blank t with
    copies := fun g => (T.st t g).complete
    copiesOut := fun g => (T.st t g).completeOut }
  label := fun _ => .noop

/-- Every step of every group leaves it what it needs: a majority of each set that
    counts, by the module's `stepGrowth_keeps_majority`. -/
theorem growth_quorum (T : GrowthTrace) (base : Cfg) (h0 : ∀ g, GrowthMajority (T.g0 g))
    (t : Nat) (g : Group) :
    (growthExec T base).cfg.quorum t g ((growthExec T base).sys t) := by
  have h := growth_along T GrowthMajority h0
    Kiseki.Protocols.TopologyDrainAndMerge.stepGrowth_keeps_majority t g
  constructor
  · have := h.1
    show (T.st t g).voters / 2 + 1 ≤ (T.st t g).complete
    omega
  · intro hj
    have := h.2 (of_decide_eq_true hj)
    show (T.st t g).outgoing / 2 + 1 ≤ (T.st t g).completeOut
    omega

/-- The quorum conjunct of `I_L15`. -/
def I_L15_quorum (E : Exec) : Prop := ∀ t, E.cfg.quorum t .cp (E.sys t)

/-- The quorum conjunct of `I_A1`. -/
def I_A1_quorum (E : Exec) : Prop := ∀ t, E.cfg.quorum t .audit (E.sys t)

theorem I_L15_has_quorum {E : Exec} (h : I_L15 E) : I_L15_quorum E := h.2.1

theorem I_A1_has_quorum {E : Exec} (h : I_A1 E) : I_A1_quorum E := fun t => (h t).2

/-- **Bridge: growth → `I-L15` (quorum conjunct).** The control plane may get voters,
    lose them, and put one in for another: at each step, what it had committed is on
    a majority of the voters that it has at that step, and of the old ones while
    they count. -/
theorem growth_I_L15_quorum (T : GrowthTrace) (base : Cfg)
    (h0 : ∀ g, GrowthMajority (T.g0 g)) : I_L15_quorum (growthExec T base) :=
  fun t => growth_quorum T base h0 t .cp

/-- **Bridge: growth → `I-A1` (quorum conjunct)**, the same for the audit log. -/
theorem growth_I_A1_quorum (T : GrowthTrace) (base : Cfg)
    (h0 : ∀ g, GrowthMajority (T.g0 g)) : I_A1_quorum (growthExec T base) :=
  fun t => growth_quorum T base h0 t .audit

/-- **A join is in the trace class**, with a voter away. Five voters, four of them
    complete. A new node takes the seat of the one that is away, in one change, so
    there are never six. Two more get a vote each, and then one that holds
    everything goes. -/
def joinTrace : GrowthTrace where
  g0 := fun _ => { voters := 5, complete := 4, learner := .none }
  op := fun t _ => match t with
    | 0 | 4 | 8 => some .addLearner
    | 1 | 5 | 9 => some .catchUp
    | 2 => some (.replace false)
    | 6 | 10 => some .promote
    | 12 => some (.shrink true)
    | 3 | 7 | 11 | 13 => some .finish
    | _ => none
  pos := fun _ => by decide

theorem growth_witness (base : Cfg) :
    (∀ g, GrowthMajority (joinTrace.g0 g)) ∧
    joinTrace.st 3 .cp = ⟨5, 5, .joint, 5, 4⟩ ∧ joinTrace.st 7 .cp = ⟨6, 6, .joint, 5, 5⟩ ∧
    (joinTrace.st 12 .cp).voters = 7 ∧ joinTrace.st 13 .cp = ⟨6, 6, .joint, 7, 7⟩ ∧
    (growthExec joinTrace base).cfg.quorum 3 .cp ((growthExec joinTrace base).sys 3) :=
  have h0 : ∀ g, GrowthMajority (joinTrace.g0 g) :=
    fun _ => ⟨show 5 < 2 * 4 by decide, fun h => nomatch h⟩
  ⟨h0, rfl, rfl, rfl, rfl, growth_quorum _ base h0 3 .cp⟩

/-- A fourth voter that holds nothing: two copies all along, of three voters at
    first and of four from step 1 on. -/
def hollowExec (base : Cfg) : Exec where
  cfg := { base with
    rf := fun t _ => if t = 0 then 3 else 4
    rf_pos := fun t _ => by split <;> decide
    joint := fun _ _ => false
    rfOut_pos := fun _ _ h => nomatch h }
  sys := fun t => { blank t with copies := fun _ => 2 }
  label := fun _ => .noop

/-- **What G78 was about.** The copies are a majority of the voters that the group
    started with at every step, which is all that was asked when the number of
    voters had no step, and `I_L15` fails as soon as there are four. -/
theorem hollow_growth_breaks_I_L15 (base : Cfg) :
    (∀ t, (hollowExec base).cfg.rf 0 .cp / 2 + 1 ≤ ((hollowExec base).sys t).copies .cp) ∧
    ¬ I_L15 (hollowExec base) ∧ ¬ I_A1 (hollowExec base) :=
  ⟨fun _ => show 3 / 2 + 1 ≤ 2 by decide,
    fun h => absurd (I_L15_has_quorum h 1).1 (show ¬ 4 / 2 + 1 ≤ 2 by decide),
    fun h => absurd (I_A1_has_quorum h 1).1 (show ¬ 4 / 2 + 1 ≤ 2 by decide)⟩

/-- A change is under way: `old` voters before it and `new` ones after it, with `o`
    and `n` copies among them. -/
def changing (base : Cfg) (new old n o : Nat) (hn : 1 ≤ new) (ho : 1 ≤ old) : Exec where
  cfg := { base with
    rf := fun _ _ => new
    rf_pos := fun _ _ => hn
    joint := fun _ _ => true
    rfOut := fun _ _ => old
    rfOut_pos := fun _ _ _ => ho }
  sys := fun t => { blank t with copies := fun _ => n, copiesOut := fun _ => o }
  label := fun _ => .noop

/-- **The old set counts too**, until the change has ended, and by itself. In the
    first a voter of four leaves, and two copies are a majority of the three that
    stay. In the second one of three is put in for another, and two copies are the
    new voter and one more: a majority of the new three, one of the old three. In
    both `I_L15` and `I_A1` fail. -/
theorem old_set_counts_for_I_L15 (base : Cfg) :
    (3 / 2 + 1 ≤ 2 ∧ ¬ I_L15 (changing base 3 4 2 2 (by decide) (by decide)) ∧
      ¬ I_A1 (changing base 3 4 2 2 (by decide) (by decide))) ∧
    ¬ I_L15 (changing base 3 3 2 1 (by decide) (by decide)) ∧
    ¬ I_A1 (changing base 3 3 2 1 (by decide) (by decide)) :=
  ⟨⟨by decide,
    fun h => absurd ((I_L15_has_quorum h 0).2 rfl) (show ¬ 4 / 2 + 1 ≤ 2 by decide),
    fun h => absurd ((I_A1_has_quorum h 0).2 rfl) (show ¬ 4 / 2 + 1 ≤ 2 by decide)⟩,
    fun h => absurd ((I_L15_has_quorum h 0).2 rfl) (show ¬ 3 / 2 + 1 ≤ 1 by decide),
    fun h => absurd ((I_A1_has_quorum h 0).2 rfl) (show ¬ 3 / 2 + 1 ≤ 1 by decide)⟩

/-- **And no more than Raft asks.** While four voters become five, three copies are
    enough if three of them are among the five and three among the four. If the new
    voter is one of the three, they are not. -/
theorem three_of_five_and_of_four (base : Cfg) :
    I_L15_quorum (changing base 5 4 3 3 (by decide) (by decide)) ∧
    ¬ I_L15_quorum (changing base 5 4 3 2 (by decide) (by decide)) :=
  ⟨fun _ => ⟨show 5 / 2 + 1 ≤ 3 by decide, fun _ => show 4 / 2 + 1 ≤ 3 by decide⟩,
    fun h => absurd ((h 0).2 rfl) (show ¬ 4 / 2 + 1 ≤ 2 by decide)⟩

end Kiseki.Theorem.BridgeTopologyDrainAndMerge
