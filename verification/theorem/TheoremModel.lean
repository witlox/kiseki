/-
  The abstract model of `specs/theorem.md` §1 (Definitions D1–D15).

  Phase 23a. This file defines objects only; it proves nothing about Kiseki.
  It is the vocabulary in which `TheoremClauses.lean` states the clauses and
  `TheoremReference.lean` shows them satisfiable.

  Level of abstraction, stated once so nobody reads more into it:

  * Replication is abstracted to a per-group **count of durable copies**
    (`Sys.copies`), held against how many voters the group has at that step
    (`Cfg.rf`, which changes when a group grows or shrinks, G78), plus
    per-replica committed logs (`Shard.replicas`).
    Consensus itself is not modelled here; it is what the lemmas of
    `specs/invariants.md` (Phase 23b) must supply.
  * A shard's logical log `L_s` (D2) is ghost state: it keeps every
    committed delta, including those pruned below the boundary `b`. What is
    physically held is the suffix `log.drop b` and the base.
  * Time is discrete. An execution is a trace `Nat → Sys` with a label per
    step; `label t` is what happened between `t` and `t + 1`.
  * Keys and shard ids carry their tenant in the first component, so a
    namespace never spans tenants (`I-L15`, D6).

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/

namespace Kiseki.Theorem

abbrev TenantId := Nat
/-- `hashed_key` within a tenant's namespace (D6). -/
abbrev Key := TenantId × Nat
/-- A shard is identified within its tenant. -/
abbrev ShardId := TenantId × Nat
abbrev ChunkId := Nat
abbrev ClientId := Nat

/-- D1. A delta. `idem` is the write's identity: two entries with the same one
    are the same write. In the code it is the perspective sequence, one per
    request, which every further send of that request has (ADR-047 Rev-3,
    G49). `persp` is the perspective sequence, an HLC
    triple flattened to a total order (ADR-047 §1). `epoch` is the system key
    epoch sealing the payload. -/
structure Delta where
  idem : Nat
  key : Key
  client : ClientId
  persp : Nat
  epoch : Nat
  refs : List ChunkId
  tomb : Bool
deriving DecidableEq

/-- The state a shard folds to: the latest live delta per key. -/
abbrev State := Key → Option Delta

def State.empty : State := fun _ => none

/-- D1. `apply` is total: every delta applies. Last-writer-wins on a key is
    how `apply` resolves two writes, not a reason to drop one (G26). -/
def apply (σ : State) (d : Delta) : State :=
  fun k => if k = d.key then (if d.tomb then none else some d) else σ k

/-- `fold(σ, L) = foldl apply σ L`. -/
def fold (σ : State) (L : List Delta) : State := L.foldl apply σ

/-- D8. `c ∈ refs(σ)`. -/
def refsOf (σ : State) (c : ChunkId) : Prop := ∃ k d, σ k = some d ∧ c ∈ d.refs

/-- One shard. Unused ids are the default value. -/
structure Shard where
  used : Bool := false
  retired : Bool := false
  /-- The state the shard was created with: the part of the system state its
      key range held when a split or merge created it (ADR-034). Empty for a
      shard created with its namespace. -/
  init : State := State.empty
  /-- Ghost: idempotency keys of writes folded into `init`. -/
  inherited : List Nat := []
  /-- D2. The logical log, pruned prefix included. -/
  log : List Delta := []
  /-- D3. The GC boundary, as a log position. -/
  b : Nat := 0
  /-- The composition store, through its abstraction function `α_cs` (D15). -/
  cstore : State := State.empty
  /-- D2b. Acknowledged, quorum-durable, not yet incorporated. -/
  intents : List Delta := []
  /-- The base can be obtained by a replica that joins the shard (`I-L4`, G2). -/
  transferable : Bool := true
  /-- `L_s^r` for each replica `r`. -/
  replicas : List (List Delta) := []
  /-- The audit consumer's watermark on this shard's log (`I-A4`). -/
  auditW : Nat := 0

/-- D4. The shard base `κ_s,b`. -/
def Shard.kappa (s : Shard) : State := fold s.init (s.log.take s.b)

/-- D5. The visible state `σ_s = fold(κ, L[b..])`. -/
def Shard.visible (s : Shard) : State := fold s.kappa (s.log.drop s.b)

/-- D9. `σ_s|≤w`, the fold of the truth up to log position `w`. -/
def Shard.viewAt (s : Shard) (w : Nat) : State := fold s.init (s.log.take w)

/-- Every write identity the shard's truth holds. -/
def Shard.truthIdems (s : Shard) : List Nat :=
  s.inherited ++ (s.log ++ s.intents).map Delta.idem

/-- Raft groups whose durable copies are counted: one per shard, the control
    plane (D5b), and the audit log. -/
inductive Group where
  | shard (s : ShardId)
  | cp
  | audit
  /-- The system key manager's group, which holds the system master key
      epochs (`I-K12`, `I-K21`). -/
  | keys
deriving DecidableEq

/-- D9. A pin keeps prefix `w` of a shard readable until `expiry` (`I-V4`). -/
structure Pin where
  shard : ShardId
  w : Nat
  expiry : Nat

/-- A store outside the truth — view, cache, materialization — at its
    watermark, through its abstraction function. -/
structure Derived where
  shard : ShardId
  w : Nat
  content : State

inductive KeyState where
  | live
  | destroyed
  | lost
deriving DecidableEq

/-- D13b. The event classes of `E_sec`, as enumerated in §4 (A). -/
inductive Cls where
  | dataPlane
  /-- Lease acquire and release. Renewals are outside E_sec (G40d). -/
  | lease
  | keyLifecycle
  | tuning
  | adminPoolModification
  | device
  | node
  | advisory
  | policy
  | adminAccess
  | topology
  /-- Blocked federation replication (`ReplicationBlocked`, ADR-057 R2): the
      one windowed class, recorded by route (a) or by (b) within `δ_A`. -/
  | replicationBlocked
deriving DecidableEq

/-- §4 (A), G40b: the classes the E_sec table marks windowed, which alone
    may use route (b) and are owed only from `δ_A` after the event. -/
def Cls.windowed : Cls → Bool
  | .replicationBlocked => true
  | _ => false

/-- §4 (A), G41c (D29b): the classes the E_sec table marks deferred, recorded
    by route (a) only but owed only from `δ_A` after the event. -/
def Cls.deferred : Cls → Bool
  | .dataPlane => true
  | _ => false

/-- A class owed only from `δ_A` after its event: windowed or deferred. -/
def Cls.late (c : Cls) : Bool := c.windowed || c.deferred

/-- An occurrence of a security-relevant event. `anchor` names the shard whose
    truth holds the event as an entry, when there is one (route (c)). -/
structure Event where
  id : Nat
  tenant : TenantId
  cls : Cls
  time : Nat
  anchor : Option ShardId

/-- D13. Audit records: (a) single, (b) aggregate, (d) gap: a log gap left
    by `I-A5`'s safety valve, or a windowed class's window lost to a crash
    (`windowGap`, G40b). `expired` says up to when the records of a class and
    tenant were removed (`I-A8`, G48). -/
inductive Record where
  | single (id : Nat) (tenant : TenantId) (cls : Cls) (time : Nat)
  | aggregate (cls : Cls) (tenant : TenantId) (node : Nat) (fromT toT : Nat) (count : Nat)
  | gap (s : ShardId) (lo hi : Nat)
  | windowGap (cls : Cls) (tenant : TenantId) (node : Nat) (fromT toT : Nat)
  | expired (cls : Cls) (tenant : TenantId) (node : Nat) (toT : Nat)
deriving DecidableEq

def Record.tenant : Record → TenantId
  | .single _ t _ _ => t
  | .aggregate _ t _ _ _ _ => t
  | .gap s _ _ => s.1
  | .windowGap _ t _ _ _ => t
  | .expired _ t _ _ => t

/-- D13c. `r` speaks only of events before the horizon `h` of its tenant,
    class and node, so it may leave `𝒜`. `nd` says which node an event was at. A
    shard's gap record never leaves. -/
def Record.past (nd : Nat → Nat) (h : TenantId → Cls → Nat → Nat) : Record → Bool
  | .single i t c time => decide (time < h t c (nd i))
  | .aggregate c t x _ to _ => decide (to ≤ h t c x)
  | .gap _ _ _ => false
  | .windowGap c t x _ to => decide (to ≤ h t c x)
  | .expired c t x to => decide (to < h t c x)

/-- D5b. A control-plane log entry (shard map updates and the rest). -/
structure CpEntry where
  id : Nat

/-- The whole system at one instant. -/
structure Sys where
  now : Nat
  shards : ShardId → Shard
  /-- D6. The shard map `M`. -/
  map : Key → ShardId
  /-- D7. `durable(C)`. -/
  durable : ChunkId → Bool
  holds : List ChunkId
  pins : List Pin
  derived : List Derived
  /-- System key epochs still held. -/
  sysKeys : List Nat
  tenantKey : TenantId → KeyState
  copies : Group → Nat
  /-- D5b. `L_cp`. -/
  cpLog : List CpEntry
  /-- D13. `𝒜`. -/
  audit : List Record
  /-- D13c. The horizon: records of events of this tenant, class and node before it
      have been removed from `𝒜` (`I-A8`). -/
  horizon : TenantId → Cls → Nat → Nat := fun _ _ _ => 0
  /-- A hold on the tenant's records: none is removed. -/
  auditHold : TenantId → Bool := fun _ => false
  /-- The data-plane records that a node keeps of a tenant take more room than
      they may. -/
  auditFull : TenantId → Nat → Bool := fun _ _ => false
  /-- When a node last could not get its records into `𝒜`: now, while it cannot
      (G48). -/
  lastAway : Nat → Nat := fun _ => 0
  /-- Whether the tenant's records go to an audit pipeline. -/
  pipeline : TenantId → Bool := fun _ => false
  /-- Where reads are switched on to be recorded (D13b). -/
  readsOn : Key → Bool := fun _ => false
  /-- What the audit pipelines outside of Kiseki have taken. -/
  piped : List Record := []
  /-- Records that a tenant's pipeline goes without, because its admin said so (G54). The code
      forgets it when the pipeline is turned off, and tells the receiver what is missing;
      neither is in the model, nor that they cannot be read. -/
  givenUp : List Record := []

/-- D6. `σ(t) = ⨆_{s ∈ M(t)} σ_s(t)`. -/
def Sys.sigma (S : Sys) : State := fun k => (S.shards (S.map k)).visible k

/-- D9. `w ∈ Live(t)` for shard `s`: the current state of a shard in the map,
    or an unexpired pin. -/
def Sys.liveAt (S : Sys) (s : ShardId) (w : Nat) : Prop :=
  ((S.shards s).used = true ∧ (S.shards s).retired = false ∧
      w = (S.shards s).log.length) ∨
    ∃ p ∈ S.pins, p.shard = s ∧ p.w = w ∧ S.now < p.expiry

/-- Some live prefix references `c`. -/
def Sys.refsLive (S : Sys) (c : ChunkId) : Prop :=
  ∃ s w, S.liveAt s w ∧ refsOf ((S.shards s).viewAt w) c

/-- The current state references `c` — `refcount(c) > 0`. -/
def Sys.refsCurrent (S : Sys) (c : ChunkId) : Prop :=
  ∃ s, (S.shards s).used = true ∧ (S.shards s).retired = false ∧
    refsOf (S.shards s).visible c

/-- A pending intent references `c`. -/
def Sys.refsIntent (S : Sys) (c : ChunkId) : Prop :=
  ∃ s, ∃ d ∈ (S.shards s).intents, c ∈ d.refs

inductive Surface where
  /-- POSIX, NFS, FUSE. -/
  | posix
  /-- S3, object, native. -/
  | object
deriving DecidableEq

inductive Answer where
  | error
  | unavailable
  /-- A projection of prefix `w` at the key read: `none` is "not found". -/
  | ok (w : Nat) (v : Option Delta)

/-- A read of one key. A multi-shard read is several of these (§4 (R)). -/
structure Read where
  op : Nat
  key : Key
  client : ClientId
  surface : Surface
  /-- The perspective sequence the client presents, if any (ADR-014). -/
  presented : Option Nat
  /-- The view descriptor's staleness preference (`I-CS2`). -/
  pref : Nat
  /-- The oldest the data's compliance tags let this read be, if any does
      (`I-K9`). -/
  compFloor : Option Nat
  /-- The staleness bound the system applied to this read. -/
  bound : Nat
  answer : Answer
  /-- Whether the read is in `E_sec`: the tenant's or namespace's switch says
      that reads are recorded (D13b, G48). -/
  recorded : Bool := true

/-- How old the read may be: the stricter, so smaller, of the preference and
    the compliance floor (`I-K9`). -/
def Read.maxAge (r : Read) : Nat :=
  match r.compFloor with
  | none => r.pref
  | some f => Nat.min r.pref f

/-- What happened between `t` and `t + 1`. `crash`, `repair`, `kmsLoss` and
    `loseChunk` are the environment: failures and losses. `F`
    (`TheoremFailure.lean`) restricts them. -/
inductive Label where
  | noop
  | tick
  | writeChunk (c : ChunkId)
  /-- An intent became quorum-durable and the write was acknowledged (ADR-047). -/
  | ackIntent (s : ShardId) (d : Delta)
  /-- A POSIX write applied synchronously and acknowledged. -/
  | ackSync (s : ShardId) (d : Delta)
  | incorporate (s : ShardId)
  | addDerived (s : ShardId)
  | advanceDerived (j : Nat) (w : Nat)
  | auditAdvance (s : ShardId) (w : Nat)
  | prune (s : ShardId) (b' : Nat)
  /-- `I-A5`'s safety valve: prune past a stalled audit consumer, leaving a gap. -/
  | pruneWithGap (s : ShardId) (b' : Nat)
  | pin (s : ShardId) (expiry : Nat)
  | gc (c : ChunkId)
  /-- Split or merge: retire `retire`, create `fresh`, install map `map'`. -/
  | retopo (retire fresh : List ShardId) (map' : Key → ShardId) (id : Nat)
  | read (r : Read)
  | rotateKey (epoch : Nat)
  | retireEpoch (epoch : Nat)
  | destroyKey (t : TenantId) (id : Nat)
  /-- Any other security-relevant occurrence (D13b): a lease operation, a
      tuning change, a device or node transition, an advisory event, a
      policy change, a cluster-admin access, and so on. The model does not
      describe what these do, only that they happen and must be audited. -/
  | emit (id : Nat) (t : TenantId) (c : Cls)
  /-- Records of tenant `t`, class `c` and node `x` before `h` leave `𝒜`
      (`I-A8`). -/
  | expire (t : TenantId) (c : Cls) (x : Nat) (h : Nat)
  /-- A node takes on operation `id` of `t`: a record of it is in `𝒜` before it
      is carried out (G48). -/
  | takeOn (id : Nat) (t : TenantId)
  /-- A hold on a tenant's records is set or lifted: a policy change. -/
  | setHold (id : Nat) (t : TenantId) (on : Bool)
  /-- A tenant's audit pipeline is set or taken away: a policy change. -/
  | setPipeline (id : Nat) (t : TenantId) (on : Bool)
  /-- The admin of its tenant has the pipeline go on without `r`: a policy change (G54). -/
  | giveUp (id : Nat) (r : Record)
  /-- Reads of `k` are to be recorded, or not any more: a policy change. -/
  | setReads (id : Nat) (k : Key) (on : Bool)
  /-- A node's records of a tenant pass their limit of room, or are below it. -/
  | setFull (t : TenantId) (x : Nat) (on : Bool)
  /-- Node `x` cannot get its records into `𝒜` now: it is cut off from it (G48). -/
  | auditAway (x : Nat)
  /-- Node `x` has no room for a record of `t` now. It says nothing of any other
      tenant (G48). -/
  | noRoom (t : TenantId) (x : Nat)
  | crash (g : Group)
  | repair (g : Group)
  | kmsLoss (t : TenantId)
  | loseChunk (c : ChunkId)
  /-- The voters of `g` begin to change: from now on the old set and the new one
      both count (`Cfg.rfOut`, `Cfg.rf`), as in Raft's joint consensus (G78). -/
  | changeVoters (g : Group)
  /-- The change of `g`'s voters ends: the old set no longer counts. -/
  | settleVoters (g : Group)

def Label.isRetopo : Label → Bool
  | .retopo .. => true
  | _ => false

/-- D13b. The security-relevant events a step produces. -/
def Label.events (now : Nat) : Label → List Event
  | .ackIntent s d => [⟨d.idem, d.key.1, .dataPlane, now, some s⟩]
  | .ackSync s d => [⟨d.idem, d.key.1, .dataPlane, now, some s⟩]
  | .setHold id t _ => [⟨id, t, .policy, now, none⟩]
  | .setPipeline id t _ => [⟨id, t, .policy, now, none⟩]
  | .giveUp id r => [⟨id, r.tenant, .policy, now, none⟩]
  | .setReads id k _ => [⟨id, k.1, .policy, now, none⟩]
  | .read r => if r.recorded then [⟨r.op, r.key.1, .dataPlane, now, none⟩] else []
  | .destroyKey t id => [⟨id, t, .keyLifecycle, now, none⟩]
  | .retopo retire _ _ id => [⟨id, (retire.headD (0, 0)).1, .topology, now, none⟩]
  | .emit id t c => [⟨id, t, c, now, none⟩]
  | _ => []

/-- Configuration: how many voters a group has at each step, and, static, each
    tenant's audit mode (`I-A5`: `true` is backpressure) and the tenant export
    projection `π_t` of the audit log (D13). -/
structure Cfg where
  /-- How many voters group `g` has at step `t`. A group can grow and shrink
      (G78). While a change is under way these are the new voters. -/
  rf : Nat → Group → Nat
  rf_pos : ∀ t g, 1 ≤ rf t g
  /-- How many voters the old set has while a change is under way, and the same
      as `rf` while none is. -/
  rfOut : Nat → Group → Nat := rf
  /-- A change adds one voter or takes one away. By more at once, or by one for
      another, a count of copies says nothing of the two sets (`by_one_meets`). -/
  byOne : ∀ t g, rf t g ≤ rfOut t g + 1 ∧ rfOut t g ≤ rf t g + 1 := by
    intros; exact ⟨Nat.le_succ _, Nat.le_succ _⟩
  backpressure : TenantId → Bool
  tenantExport : TenantId → List Record → List Record
  /-- `δ_A`, the aggregation window of §4 (A) route (b) (G40b). -/
  aggWindow : Nat := 0
  /-- `I-A8`: how long the records of a tenant and class are kept, unless those
      of the data plane run out of room before that. -/
  retain : TenantId → Cls → Nat := fun _ _ => 0
  /-- Which node an event was at, by the event's id. -/
  nodeOf : Nat → Nat := fun _ => 0
  /-- A tenant with a tag (HIPAA) that asks for a record of every read. -/
  readTag : TenantId → Bool := fun _ => false

/-- D13b, G48. A strict tenant, whose reads are always recorded: one in
    backpressure mode, or one with a tag that asks for it. -/
def Cfg.strict (c : Cfg) (t : TenantId) : Bool := c.backpressure t || c.readTag t

/-- How many copies a group needs at step `t`: as many as a majority of its voters
    at that step, and while they change as many as the larger of the two
    majorities, of the old voters and of the new ones. It is a number: three
    copies can be three voters of the new set and only two of the four old ones.
    What follows, because a change is by one voter, is `by_one_meets`
    (`specs/theorem.md` §8). -/
def Cfg.maj (cfg : Cfg) (t : Nat) (g : Group) : Nat :=
  Nat.max (cfg.rf t g / 2 + 1) (cfg.rfOut t g / 2 + 1)

/-- Every voter there is at step `t`: one of the two sets of a change holds the
    other, because voters are added or removed, not both at once. -/
def Cfg.size (cfg : Cfg) (t : Nat) (g : Group) : Nat := Nat.max (cfg.rf t g) (cfg.rfOut t g)

/-- For a group whose voters do not change `maj` is what it was before G78, at
    every step: `⌊rf/2⌋ + 1`. So each statement that reads it says the same. -/
theorem Cfg.maj_const {cfg : Cfg} {t : Nat} {g : Group} {n : Nat} (h : cfg.rf t g = n)
    (h' : cfg.rfOut t g = n) : cfg.maj t g = n / 2 + 1 := by
  unfold Cfg.maj; rw [h, h']; exact Nat.max_self _

theorem Cfg.size_const {cfg : Cfg} {t : Nat} {g : Group} {n : Nat} (h : cfg.rf t g = n)
    (h' : cfg.rfOut t g = n) : cfg.size t g = n := by
  unfold Cfg.size; rw [h, h']; exact Nat.max_self _

/-- It is never less than half of the voters at that step and one. -/
theorem Cfg.voters_le_maj (cfg : Cfg) (t : Nat) (g : Group) :
    cfg.rf t g / 2 + 1 ≤ cfg.maj t g := Nat.le_max_left _ _

/-- Nor, during a change, than half of the old ones and one. -/
theorem Cfg.old_le_maj (cfg : Cfg) (t : Nat) (g : Group) :
    cfg.rfOut t g / 2 + 1 ≤ cfg.maj t g := Nat.le_max_right _ _

/-- Who has as many copies as either majority has what the group needs. -/
theorem Cfg.maj_le {cfg : Cfg} {t : Nat} {g : Group} {n : Nat} (h : cfg.rf t g / 2 + 1 ≤ n)
    (h' : cfg.rfOut t g / 2 + 1 ≤ n) : cfg.maj t g ≤ n := Nat.max_le.2 ⟨h, h'⟩

theorem Cfg.maj_le_size (cfg : Cfg) (t : Nat) (g : Group) : cfg.maj t g ≤ cfg.size t g := by
  have h := cfg.rf_pos t g
  have h1 : cfg.rf t g ≤ cfg.size t g := Nat.le_max_left _ _
  have h2 : cfg.rfOut t g ≤ cfg.size t g := Nat.le_max_right _ _
  exact Cfg.maj_le (by omega) (by omega)

/-- Two times what a group needs is more than all the voters there are, the old
    ones of a change included. -/
theorem Cfg.size_lt_maj (cfg : Cfg) (t : Nat) (g : Group) :
    cfg.size t g < cfg.maj t g + cfg.maj t g := by
  have h1 := cfg.voters_le_maj t g
  have h2 := cfg.old_le_maj t g
  exact Nat.max_lt.2 ⟨by omega, by omega⟩

/-- **What the count says of the two sets.** While the voters of a group change by
    one, one set is the other and one voter more, so at most one of `held` copies
    is outside of the smaller set. `heldO` of them are old voters and `heldN` are
    new ones. Then `cfg.maj` copies have one in common with each majority of the
    old voters (`qo` of them) and with each of the new ones (`qn`): together they
    are more than the set. So nobody is elected, in either set, without a copy. -/
theorem Cfg.by_one_meets (cfg : Cfg) (t : Nat) (g : Group) (held heldO heldN qo qn : Nat)
    (hh : cfg.maj t g ≤ held)
    (ho : cfg.rfOut t g < cfg.rf t g → held ≤ heldO + 1)
    (ho' : cfg.rf t g ≤ cfg.rfOut t g → held ≤ heldO)
    (hn : cfg.rf t g < cfg.rfOut t g → held ≤ heldN + 1)
    (hn' : cfg.rfOut t g ≤ cfg.rf t g → held ≤ heldN)
    (hqo : cfg.rfOut t g < 2 * qo) (hqn : cfg.rf t g < 2 * qn) :
    cfg.rfOut t g < heldO + qo ∧ cfg.rf t g < heldN + qn := by
  have a := Nat.le_trans (cfg.voters_le_maj t g) hh
  have b := Nat.le_trans (cfg.old_le_maj t g) hh
  obtain ⟨c1, c2⟩ := cfg.byOne t g
  rcases Nat.lt_trichotomy (cfg.rf t g) (cfg.rfOut t g) with h | h | h
  · have x := ho' (Nat.le_of_lt h); have y := hn h
    constructor <;> omega
  · have x := ho' (Nat.le_of_eq h); have y := hn' (Nat.le_of_eq h.symm)
    constructor <;> omega
  · have x := ho h; have y := hn' (Nat.le_of_lt h)
    constructor <;> omega

/-- An execution. -/
structure Exec where
  cfg : Cfg
  sys : Nat → Sys
  label : Nat → Label

/-- D14. `ack(δ, t)` on shard `s`. -/
def Exec.ack (E : Exec) (t : Nat) (s : ShardId) (d : Delta) : Prop :=
  E.label t = .ackIntent s d ∨ E.label t = .ackSync s d

/-- The log position at or below `w` that holds write `id`, or `id` was
    folded into the shard's creation state. -/
def Sys.covers (S : Sys) (s : ShardId) (w : Nat) (id : Nat) : Prop :=
  id ∈ (S.shards s).inherited ∨ id ∈ ((S.shards s).log.take w).map Delta.idem

/-- Route (c)'s and (d)'s view of where a log entry with identity `id` sits. -/
def Sys.entryAt (S : Sys) (s : ShardId) (i : Nat) (id : Nat) : Prop :=
  ((S.shards s).log[i]?).map Delta.idem = some id

/-- §4 (A): `e` is recoverable from the records `recs` together with the
    truth of `S`, by route (a), (b), (c) or (d). -/
def recoverableFrom (nd : Nat → Nat) (recs : List Record) (S : Sys) (bp : TenantId → Bool)
    (e : Event) : Prop :=
  Record.single e.id e.tenant e.cls e.time ∈ recs ∨
  (∃ fr to n, Record.aggregate e.cls e.tenant (nd e.id) fr to n ∈ recs ∧
      fr ≤ e.time ∧ e.time < to ∧ 0 < n) ∨
  (∃ s, e.anchor = some s ∧
      e.id ∈ (((S.shards s).log.drop (S.shards s).b) ++ (S.shards s).intents).map
        Delta.idem) ∨
  (∃ s lo hi i, e.anchor = some s ∧ Record.gap s lo hi ∈ recs ∧ lo ≤ i ∧ i < hi ∧
      S.entryAt s i e.id ∧ bp e.tenant = false)

/-- D13. `π_t(𝒜)`. -/
def exportFor (t : TenantId) (recs : List Record) : List Record :=
  recs.filter (fun r => r.tenant == t)

end Kiseki.Theorem
