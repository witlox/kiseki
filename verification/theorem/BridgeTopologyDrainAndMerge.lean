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
  The module's
  `stepMigration_preserves_rf_floor` keeps `rf ≤ activeVoters` through
  every step of the learner → catch-up → promote → remove protocol, which
  is the `I-SF3` ordering, and that floor gives the abstract majority.

  The map reads voter membership as durable copies, so it covers
  executions without crashes: the module has no crash, and an abstract
  `crash` step lowers `copies` without any membership change. The
  `transferable` conjunct of `I_N3` (a joining replica can obtain the base,
  G2) is not modelled by the module and is not claimed.

  **A group that grows → `I-L15` and `I-A1` (their quorum conjuncts)**, §7 G78.
  Each group carries one module `GrowthState`. How many voters the group has, now
  and in the old set, is the module's `voters` and `outgoing` of that step, and the
  copies are its `complete` voters. `stepGrowth_keeps_majority` then gives as
  many copies as the group needs at each step, for the control plane (`I_L15`, second
  line) and the audit log (`I_A1`, second line). `hollow_growth_breaks_I_L15` shows
  what the time in `Cfg.rf` is for: a control plane of three that gets a fourth
  voter which holds nothing has two copies all along. That is a majority of the
  three it began with, and breaks the lemma once there are four.
  `hollow_shrink_breaks_I_L15` shows what the old set is for, and
  `growth_old_set_majority` that the old set has a majority of its own. Like the drain,
  this covers executions without crashes; a voter that is away from the start is
  one that is not `complete`. The other conjuncts are not claimed: the module has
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
  rf : ∀ t s, cfg.maj t (.shard s) ≤ (T.m0 s).rf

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
    E.cfg.maj t (.shard s) ≤ (E.sys t).copies (.shard s)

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
  have h2 := hV.rf t s
  show cfg.maj t (.shard s) ≤ (T.mig t s).activeVoters
  omega

/-- **A full drain is in the trace class.** RF 3, three voters: learner,
    catch-up, promote (four voters), remove — back to three, drain done. -/
theorem drain_witness :
    stepMigration (stepMigration (stepMigration (stepMigration
      ⟨3, 3, .idle⟩ .addLearner) .catchUpLearner) .promoteReplacementVoter)
      .removeDrainingVoter = ⟨3, 3, .drainingVoterRemoved⟩ := rfl

/-- The same drain as a trace: every shard takes these four steps. -/
def drainTrace : Trace where
  m0 := fun _ => ⟨3, 3, .idle⟩
  op := fun t _ => match t with
    | 0 => some .addLearner
    | 1 => some .catchUpLearner
    | 2 => some .promoteReplacementVoter
    | 3 => some .removeDrainingVoter
    | _ => none

/-- **The drain 3 → 4 → 3 is covered**, for a configuration that has the voters
    that the drain makes: the shard has four at step 3 and three from step 4 on,
    and its group keeps what it needs at every step. Asked for a floor of as many
    copies as voters, this drain would not be in the class (G78). -/
theorem real_drain_valid (cfg : Cfg)
    (h : ∀ t s, cfg.rf t (.shard s) ≤ 4 ∧ cfg.rfOut t (.shard s) ≤ 4) :
    drainTrace.Valid cfg ∧ I_N3_quorum (drainExec drainTrace cfg) ∧
    (∀ s, (drainTrace.mig 3 s).activeVoters = 4) ∧
    (∀ s, (drainTrace.mig 4 s).activeVoters = 3) := by
  have hV : drainTrace.Valid cfg :=
    { floor := fun _ => ⟨Nat.le_refl 3, fun h => nomatch h⟩
      rf := fun t s => Cfg.maj_le (by have := (h t s).1; show _ ≤ 3; omega)
        (by have := (h t s).2; show _ ≤ 3; omega) }
  exact ⟨hV, drain_I_N3_quorum _ _ hV, fun _ => rfl, fun _ => rfl⟩

/-! ## A group that grows (§7 G78) -/

/-- The state of each group at the start, and the step of the join (if any) that
    each group takes at each step. Every group starts with a voter, and with an old
    and a new set that are one voter apart at most. -/
structure GrowthTrace where
  g0 : Group → GrowthState
  op : Nat → Group → Option GrowthStep
  pos : ∀ g, 1 ≤ (g0 g).voters
  byOne : ∀ g, (g0 g).voters ≤ (g0 g).outgoing + 1 ∧ (g0 g).outgoing ≤ (g0 g).voters + 1

def GrowthTrace.st (T : GrowthTrace) : Nat → Group → GrowthState
  | 0 => T.g0
  | t + 1 => fun g =>
    match T.op t g with
    | none => T.st t g
    | some o => stepGrowth (T.st t g) o

/-- A join never leaves a group with fewer voters. -/
theorem stepGrowth_voters (st : GrowthState) (op : GrowthStep) :
    st.voters ≤ (stepGrowth st op).voters := by
  unfold stepGrowth
  split
  · exact Nat.le_refl _
  · exact Nat.le_refl _
  · split
    · exact Nat.le_succ _
    · exact Nat.le_refl _
  · exact Nat.le_refl _
  · exact Nat.le_refl _
  · exact Nat.le_refl _
  · exact Nat.le_refl _

theorem growth_pos (T : GrowthTrace) : ∀ t g, 1 ≤ (T.st t g).voters := by
  intro t
  induction t with
  | zero => exact T.pos
  | succ t ih =>
    intro g
    show 1 ≤ (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o).voters
    cases T.op t g with
    | none => exact ih g
    | some o => exact Nat.le_trans (ih g) (stepGrowth_voters _ _)

/-- A join changes the voters by one. -/
theorem stepGrowth_by_one (st : GrowthState) (op : GrowthStep)
    (h : st.voters ≤ st.outgoing + 1 ∧ st.outgoing ≤ st.voters + 1) :
    (stepGrowth st op).voters ≤ (stepGrowth st op).outgoing + 1 ∧
    (stepGrowth st op).outgoing ≤ (stepGrowth st op).voters + 1 := by
  unfold stepGrowth
  split
  · exact h
  · exact h
  · split
    · exact ⟨Nat.le_refl _, by dsimp only; omega⟩
    · exact h
  · exact ⟨Nat.le_succ _, Nat.le_succ _⟩
  · exact h
  · exact h
  · exact h

theorem growth_by_one (T : GrowthTrace) : ∀ t g, (T.st t g).voters ≤ (T.st t g).outgoing + 1 ∧
    (T.st t g).outgoing ≤ (T.st t g).voters + 1 := by
  intro t
  induction t with
  | zero => exact T.byOne
  | succ t ih =>
    intro g
    show (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o).voters ≤ (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o).outgoing + 1 ∧ (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o).outgoing ≤ (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o).voters + 1
    cases T.op t g with
    | none => exact ih g
    | some o => exact stepGrowth_by_one _ _ (ih g)

/-- **The map.** The voters of a group at step `t`, and the old ones while they
    change, are the module's; its copies are its complete voters. -/
def growthExec (T : GrowthTrace) (base : Cfg) : Exec where
  cfg := { base with
    rf := fun t g => (T.st t g).voters
    rf_pos := growth_pos T
    rfOut := fun t g => (T.st t g).outgoing
    byOne := growth_by_one T }
  sys := fun t => { blank t with copies := fun g => (T.st t g).complete }
  label := fun _ => .noop

/-- **The majority holds at every step**, by the module's
    `stepGrowth_keeps_majority`. -/
theorem growth_majority (T : GrowthTrace) (h0 : ∀ g, GrowthMajority (T.g0 g)) :
    ∀ t g, GrowthMajority (T.st t g) := by
  intro t
  induction t with
  | zero => exact h0
  | succ t ih =>
    intro g
    show GrowthMajority (match T.op t g with
      | none => T.st t g
      | some o => stepGrowth (T.st t g) o)
    cases T.op t g with
    | none => exact ih g
    | some o =>
      exact Kiseki.Protocols.TopologyDrainAndMerge.stepGrowth_keeps_majority _ o (ih g)

theorem growth_quorum (T : GrowthTrace) (base : Cfg) (h0 : ∀ g, GrowthMajority (T.g0 g))
    (t : Nat) (g : Group) :
    (growthExec T base).cfg.maj t g ≤ ((growthExec T base).sys t).copies g := by
  have h := growth_majority T h0 t g
  have h1 : (T.st t g).voters < 2 * (T.st t g).complete := h.1
  have h2 : (T.st t g).outgoing < 2 * (T.st t g).complete := h.2.1
  refine Cfg.maj_le ?_ ?_
  · show (T.st t g).voters / 2 + 1 ≤ (T.st t g).complete
    omega
  · show (T.st t g).outgoing / 2 + 1 ≤ (T.st t g).complete
    omega

/-- **While both sets count, the old one has a majority of its own**: of the
    copies all but the new voter's are old voters', and they are more than half of
    the old set. The count that the group needs (`growth_quorum`) does not say
    that; `GrowthMajority` does, and the condition to catch up before the vote is
    what gives it. -/
theorem growth_old_set_majority (T : GrowthTrace) (base : Cfg)
    (h0 : ∀ g, GrowthMajority (T.g0 g)) (t : Nat) (g : Group)
    (hj : (T.st t g).learner = .joint) :
    (growthExec T base).cfg.rfOut t g < 2 * (((growthExec T base).sys t).copies g - 1) :=
  (growth_majority T h0 t g).2.2 hj

/-- The quorum conjunct of `I_L15`. -/
def I_L15_quorum (E : Exec) : Prop := ∀ t, E.cfg.maj t .cp ≤ (E.sys t).copies .cp

/-- The quorum conjunct of `I_A1`. -/
def I_A1_quorum (E : Exec) : Prop := ∀ t, E.cfg.maj t .audit ≤ (E.sys t).copies .audit

/-- They are what the lemmas say, not a reading of their own. -/
theorem I_L15_has_quorum {E : Exec} (h : I_L15 E) : I_L15_quorum E := h.2.1

theorem I_A1_has_quorum {E : Exec} (h : I_A1 E) : I_A1_quorum E := fun t => (h t).2

/-- **Bridge: a control plane that grows → `I-L15` (quorum conjunct).** At every
    step of a join, what the group had committed is on as many voters as it needs
    at that step. -/
theorem growth_I_L15_quorum (T : GrowthTrace) (base : Cfg)
    (h0 : ∀ g, GrowthMajority (T.g0 g)) : I_L15_quorum (growthExec T base) :=
  fun t => growth_quorum T base h0 t .cp

/-- **Bridge: an audit log that grows → `I-A1` (quorum conjunct).** -/
theorem growth_I_A1_quorum (T : GrowthTrace) (base : Cfg)
    (h0 : ∀ g, GrowthMajority (T.g0 g)) : I_A1_quorum (growthExec T base) :=
  fun t => growth_quorum T base h0 t .audit

/-- **A join is in the trace class**, and one with a voter away. Five voters, four
    of them complete, get two more, one after the other: learner, caught up,
    promoted (both sets count), finished, and the same again. Seven voters and six
    complete ones, and the group needs four. With five to begin with and one away,
    each new voter could be lost again at once and the others would go on. -/
def joinTrace : GrowthTrace where
  g0 := fun _ => ⟨5, 5, 4, .none⟩
  op := fun t _ => match t with
    | 0 => some .addLearner
    | 1 => some .catchUp
    | 2 => some .promote
    | 3 => some .finish
    | 4 => some .addLearner
    | 5 => some .catchUp
    | 6 => some .promote
    | 7 => some .finish
    | _ => none
  pos := fun _ => by decide
  byOne := fun _ => by decide

theorem growth_witness (base : Cfg) :
    I_L15_quorum (growthExec joinTrace base) ∧ I_A1_quorum (growthExec joinTrace base) ∧
    joinTrace.st 3 .cp = ⟨6, 5, 5, .joint⟩ ∧ joinTrace.st 8 .cp = ⟨7, 7, 6, .none⟩ ∧
    (growthExec joinTrace base).cfg.maj 0 .cp = 3 ∧
    (growthExec joinTrace base).cfg.maj 8 .cp = 4 :=
  have h0 : ∀ g, GrowthMajority (joinTrace.g0 g) :=
    fun _ => ⟨show 5 < 2 * 4 by decide, show 5 < 2 * 4 by decide, fun h => nomatch h⟩
  ⟨growth_I_L15_quorum _ _ h0, growth_I_A1_quorum _ _ h0, rfl, rfl,
    Cfg.maj_const (n := 5) rfl rfl, Cfg.maj_const (n := 7) rfl rfl⟩

/-- A fourth voter that holds nothing: two copies all along, of three voters at
    first and of four from step 1 on. -/
def hollowExec (base : Cfg) : Exec where
  cfg := { base with
    rf := fun t _ => if t = 0 then 3 else 4
    rf_pos := fun t _ => by split <;> decide
    rfOut := fun t _ => if t = 0 then 3 else 4
    byOne := fun _ _ => ⟨Nat.le_succ _, Nat.le_succ _⟩ }
  sys := fun t => { blank t with copies := fun _ => 2 }
  label := fun _ => .noop

/-- **What G78 was about.** The copies are a majority of the voters that the group
    began with, at every step, which is all that a fixed size asked for. They are
    not one of the voters it has, and `I_L15` and `I_A1` now say so. -/
theorem hollow_growth_breaks_I_L15 (base : Cfg) :
    (∀ t, (hollowExec base).cfg.maj 0 .cp ≤ ((hollowExec base).sys t).copies .cp) ∧
    ¬ I_L15 (hollowExec base) ∧ ¬ I_A1 (hollowExec base) :=
  have h3 : (hollowExec base).cfg.maj 0 .cp = 2 := Cfg.maj_const (n := 3) rfl rfl
  have h4 (g : Group) : (hollowExec base).cfg.maj 1 g = 3 := Cfg.maj_const (n := 4) rfl rfl
  ⟨fun _ => by rw [h3]; exact Nat.le_refl 2,
    fun h => absurd (h4 .cp ▸ I_L15_has_quorum h 1) (show ¬ 3 ≤ 2 by decide),
    fun h => absurd (h4 .audit ▸ I_A1_has_quorum h 1) (show ¬ 3 ≤ 2 by decide)⟩

/-- A voter of four is on its way out, and two copies are left: a majority of the
    three that stay, and not one of the four that still count. -/
def hollowShrink (base : Cfg) : Exec where
  cfg := { base with
    rf := fun _ _ => 3
    rf_pos := fun _ _ => by decide
    rfOut := fun _ _ => 4
    byOne := fun _ _ => by decide }
  sys := fun t => { blank t with copies := fun _ => 2 }
  label := fun _ => .noop

/-- **The old set counts too** until the change has ended. What the new voters
    alone would need is there at every step, and `I_L15` and `I_A1` fail. -/
theorem hollow_shrink_breaks_I_L15 (base : Cfg) :
    (∀ t, (hollowShrink base).cfg.rf t .cp / 2 + 1 ≤ ((hollowShrink base).sys t).copies .cp) ∧
    ¬ I_L15 (hollowShrink base) ∧ ¬ I_A1 (hollowShrink base) :=
  ⟨fun _ => show 3 / 2 + 1 ≤ 2 by decide,
    fun h => absurd (Nat.le_trans (Cfg.old_le_maj _ 0 .cp) (I_L15_has_quorum h 0))
      (show ¬ 4 / 2 + 1 ≤ 2 by decide),
    fun h => absurd (Nat.le_trans (Cfg.old_le_maj _ 0 .audit) (I_A1_has_quorum h 0))
      (show ¬ 4 / 2 + 1 ≤ 2 by decide)⟩

end Kiseki.Theorem.BridgeTopologyDrainAndMerge
