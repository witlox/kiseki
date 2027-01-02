/-
  A reference system: one execution model that the clauses of
  `specs/theorem.md` are proved to hold for (Phase 23a, satisfiability).

  It is **idealized on purpose**. Replication is perfect — every replica's
  log is the log — and every security-relevant event is recorded in the
  audit log at the step that produces it. It shows the clauses can all hold
  at once without being trivial: the witnesses in `TheoremWitness.lean`
  exhibit an execution of it that acknowledges writes, answers reads,
  prunes, splits, pins, shreds and records an audit gap. It says nothing
  about Kiseki's code.

  The environment's steps (`crash`, `repair`, `kmsLoss`, `loseChunk`) are
  always enabled here; the failure model `F` is what restricts them, and the
  proofs take it as a hypothesis.
-/
import TheoremClauses
import TheoremModel
import TheoremFailure

namespace Kiseki.Theorem

/-! ## Fold lemmas -/

theorem fold_append (σ : State) (L L' : List Delta) :
    fold σ (L ++ L') = fold (fold σ L) L' := by
  unfold fold; exact List.foldl_append

theorem fold_nil (σ : State) : fold σ [] = σ := rfl

/-- `T_compaction`, as a fact about `foldl`. -/
theorem fold_compaction (κ : State) (L : List Delta) (b b' : Nat) (h : b ≤ b') :
    fold κ (L.drop b) = fold (fold κ ((L.drop b).take (b' - b))) (L.drop b') := by
  have hsplit := List.take_append_drop (b' - b) (L.drop b)
  have hd : (L.drop b).drop (b' - b) = L.drop b' := by
    rw [List.drop_drop]; congr 1; omega
  rw [← fold_append, ← hd, hsplit]

theorem Shard.visible_eq_viewAt (sh : Shard) : sh.visible = sh.viewAt sh.log.length := by
  unfold Shard.visible Shard.kappa Shard.viewAt
  rw [← fold_append, List.take_append_drop, List.take_length]

theorem refsOf_apply {σ : State} {d : Delta} {c : ChunkId} :
    refsOf (apply σ d) c → refsOf σ c ∨ c ∈ d.refs := by
  rintro ⟨k, d', h, hc⟩
  unfold apply at h
  by_cases hk : k = d.key
  · subst hk
    cases ht : d.tomb <;> simp [ht] at h
    subst h
    exact Or.inr hc
  · simp [hk] at h
    exact Or.inl ⟨k, d', h, hc⟩

theorem refsOf_fold {σ : State} {L : List Delta} {c : ChunkId} :
    refsOf (fold σ L) c → refsOf σ c ∨ ∃ d ∈ L, c ∈ d.refs := by
  induction L generalizing σ with
  | nil => intro h; exact Or.inl h
  | cons d L ih =>
    intro h
    have h' : refsOf (fold (apply σ d) L) c := h
    rcases ih h' with h1 | ⟨d', hd', hc⟩
    · rcases refsOf_apply h1 with h2 | h2
      · exact Or.inl h2
      · exact Or.inr ⟨d, List.mem_cons_self, h2⟩
    · exact Or.inr ⟨d', List.mem_cons_of_mem _ hd', hc⟩

/-! ## The reference system -/

def sortP (l : List Delta) : List Delta :=
  l.mergeSort (fun a b => decide (a.persp ≤ b.persp))

def Shard.appendLog (sh : Shard) (ds : List Delta) : Shard :=
  { sh with log := sh.log ++ ds, replicas := sh.replicas.map (fun _ => sh.log ++ ds) }

/-- Advance the boundary to `b'`, folding the pruned range into the base. -/
def Shard.pruneTo (sh : Shard) (b' : Nat) : Shard :=
  { sh with b := b', cstore := fold sh.cstore ((sh.log.drop sh.b).take (b' - sh.b)) }

def Sys.setShard (S : Sys) (s : ShardId) (f : Shard → Shard) : Sys :=
  { S with shards := fun x => if x = s then f (S.shards x) else S.shards x }

def recordsOf (now : Nat) (s : ShardId) (ds : List Delta) : List Record :=
  ds.map (fun d => .single d.idem s.1 .dataPlane now)

/-- Every consumer of shard `s`, unexpired pins included, is at or past `b'`. -/
def Sys.consumersPassed (S : Sys) (s : ShardId) (b' : Nat) : Prop :=
  (∀ X ∈ S.derived, X.shard = s → b' ≤ X.w) ∧
  (∀ p ∈ S.pins, p.shard = s → S.now < p.expiry → b' ≤ p.w)

/-- A write to shard `s` may be acknowledged. -/
def Sys.writable (S : Sys) (s : ShardId) (d : Delta) : Prop :=
  (S.shards s).used = true ∧ (S.shards s).retired = false ∧ S.map d.key = s ∧
  (∀ c ∈ d.refs, S.durable c = true) ∧ d.epoch ∈ S.sysKeys ∧
  S.tenantKey d.key.1 = .live

/-- The reference answers from the latest prefix, and is unavailable while
    the shard holds unincorporated intents. -/
def refAnswer (S : Sys) (r : Read) : Answer :=
  let sh := S.shards (S.map r.key)
  if sh.intents = [] then .ok sh.log.length (sh.viewAt sh.log.length r.key)
  else .unavailable

/-- The state a fresh shard `x` is created with. -/
def restrict (S : Sys) (map' : Key → ShardId) (x : ShardId) : State :=
  fun k => if map' k = x then S.sigma k else none

def Sys.retopo (cfg : Cfg) (τ : Nat) (S : Sys) (retire fresh : List ShardId)
    (map' : Key → ShardId) (id : Nat) : Sys :=
  let src := (retire.map (fun s => (S.shards s).inherited ++
    (S.shards s).log.map Delta.idem)).flatten
  { S with
    shards := fun x =>
      if x ∈ fresh then
        { used := true, init := restrict S map' x, inherited := src,
          cstore := restrict S map' x, replicas := [[]] }
      else if x ∈ retire then { S.shards x with retired := true }
      else S.shards x
    map := map'
    copies := fun g => match g with
      | .shard x => if x ∈ fresh then cfg.rf τ (.shard x) else S.copies (.shard x)
      | g => S.copies g
    copiesOut := fun g => match g with
      | .shard x => if x ∈ fresh then cfg.rfOut τ (.shard x) else S.copiesOut (.shard x)
      | g => S.copiesOut g
    cpLog := S.cpLog ++ [⟨id⟩]
    audit := S.audit ++ [.single id (retire.headD (0, 0)).1 .topology S.now] }

/-- What may happen at step `τ`. Voters begin to change when no other change is
    under way, to any number, if the voters there will be have a majority that
    holds everything. The old ones have theirs. Raft asks for both before it
    commits the entry with both sets, and that commit is this step (G78). A change
    that goes back, or on to a third set, is not a step here. -/
def enabled (cfg : Cfg) (τ : Nat) (S : Sys) : Label → Prop
  | .changeVoters g come go => cfg.joint τ g = false ∧ cfg.joint (τ + 1) g = true ∧
      cfg.rfOut (τ + 1) g = cfg.rf τ g ∧ S.copies g + come ≤ cfg.rf (τ + 1) g + go ∧
      cfg.rf (τ + 1) g / 2 + 1 ≤ S.copies g + come - go
  | .settleVoters g => cfg.joint τ g = true ∧ cfg.joint (τ + 1) g = false ∧
      cfg.rf (τ + 1) g = cfg.rf τ g
  | .noop | .tick | .writeChunk _ | .rotateKey _ | .destroyKey _ _ | .emit _ _ _ => True
  | .crash _ _ | .repair _ | .kmsLoss _ | .loseChunk _ | .setHold _ _ _ | .setPipeline _ _ _
  | .giveUp _ _ | .setReads _ _ _ | .setFull _ _ _ | .auditAway _ | .noRoom _ _ | .takeOn _ _ => True
  | .expire t c x h => S.auditHold t = false ∧ S.horizon t c x ≤ h ∧
      h + cfg.aggWindow ≤ S.now ∧ S.lastAway x + cfg.aggWindow ≤ S.now ∧
      (h + cfg.retain t c ≤ S.now ∨ (c.deferred = true ∧ S.auditFull t x = true))
  | .ackIntent s d => S.writable s d
  | .ackSync s d => S.writable s d ∧ (S.shards s).intents = []
  | .incorporate s => (S.shards s).used = true ∧ (S.shards s).retired = false
  | .addDerived s => (S.shards s).used = true ∧ (S.shards s).retired = false
  | .advanceDerived j w => ∃ X, S.derived[j]? = some X ∧
      (S.shards X.shard).b ≤ w ∧ w ≤ (S.shards X.shard).log.length
  | .auditAdvance s w => (S.shards s).auditW ≤ w ∧ w ≤ (S.shards s).log.length
  | .prune s b' => (S.shards s).used = true ∧ (S.shards s).b ≤ b' ∧
      b' ≤ (S.shards s).auditW ∧ S.consumersPassed s b' ∧
      cfg.quorum τ (.shard s) S ∧ (S.shards s).transferable = true
  | .pruneWithGap s b' => (S.shards s).used = true ∧ (S.shards s).b ≤ b' ∧
      (S.shards s).auditW < b' ∧ b' ≤ (S.shards s).log.length ∧
      S.consumersPassed s b' ∧ cfg.quorum τ (.shard s) S ∧
      (S.shards s).transferable = true ∧ cfg.backpressure s.1 = false
  | .pin s _ => (S.shards s).used = true ∧ (S.shards s).retired = false
  | .gc c => ¬ S.refsLive c ∧ ¬ S.refsIntent c ∧ c ∉ S.holds
  | .retopo retire fresh map' _ =>
      (retire.length = 1 ∨ fresh.length = 1) ∧
      (∀ s ∈ retire, (S.shards s).used = true ∧ (S.shards s).retired = false ∧
        (S.shards s).intents = []) ∧
      (∀ s ∈ fresh, (S.shards s).used = false) ∧
      (∀ k, map' k = S.map k ∨ (S.map k ∈ retire ∧ map' k ∈ fresh)) ∧
      (∀ k, S.map k ∈ retire → map' k ∈ fresh) ∧
      (∀ k, (map' k).1 = k.1)
  | .read r => r.answer = refAnswer S r ∧ r.bound ≤ r.maxAge ∧
      (cfg.strict r.key.1 = true ∨ S.readsOn r.key = true → r.recorded = true)
  | .retireEpoch e => ∀ s, ∀ d ∈ (S.shards s).log ++ (S.shards s).intents, d.epoch ≠ e

/-- What step `τ` does. When voters begin to change, the copies so far are the old
    set's, and the new set has those of its voters. When the change ends, only the
    new set's count. A crash takes a copy from each set that the voter is in. -/
def rstep (cfg : Cfg) (τ : Nat) (S : Sys) : Label → Sys
  | .noop => S
  | .tick => { S with now := S.now + 1 }
  | .writeChunk c => { S with durable := fun x => if x = c then true else S.durable x }
  | .ackIntent s d =>
      let S' := { S with audit := S.audit ++ [.single d.idem d.key.1 .dataPlane S.now] }
      if d.idem ∈ (S.shards s).truthIdems then S'
      else S'.setShard s (fun sh => { sh with intents := sh.intents ++ [d] })
  | .ackSync s d =>
      let S' := { S with audit := S.audit ++ [.single d.idem d.key.1 .dataPlane S.now] }
      if d.idem ∈ (S.shards s).truthIdems then S'
      else S'.setShard s (fun sh => sh.appendLog [d])
  | .incorporate s =>
      S.setShard s (fun sh => { sh.appendLog (sortP sh.intents) with intents := [] })
  | .addDerived s =>
      let sh := S.shards s
      { S with derived := S.derived ++ [⟨s, sh.log.length, sh.viewAt sh.log.length⟩] }
  | .advanceDerived j w =>
      match S.derived[j]? with
      | some X =>
          let X' : Derived := { X with w := w, content := (S.shards X.shard).viewAt w }
          { S with derived := S.derived.set j X' }
      | none => S
  | .auditAdvance s w =>
      let sh := S.shards s
      { S.setShard s (fun sh => { sh with auditW := w }) with
        audit := S.audit ++ recordsOf S.now s ((sh.log.drop sh.auditW).take (w - sh.auditW)) }
  | .prune s b' =>
      S.setShard s (fun sh => sh.pruneTo b')
  | .pruneWithGap s b' =>
      let sh := S.shards s
      { S.setShard s (fun sh => { sh.pruneTo b' with auditW := b' }) with
        audit := S.audit ++ [.gap s sh.auditW b'] }
  | .pin s exp => { S with pins := S.pins ++ [⟨s, (S.shards s).log.length, exp⟩] }
  | .gc c => { S with durable := fun x => if x = c then false else S.durable x }
  | .retopo retire fresh map' id => S.retopo cfg τ retire fresh map' id
  | .read r => { S with audit := S.audit ++ [.single r.op r.key.1 .dataPlane S.now] }
  | .emit id t c => { S with audit := S.audit ++ [.single id t c S.now] }
  | .rotateKey e => { S with sysKeys := S.sysKeys ++ [e] }
  | .retireEpoch e => { S with sysKeys := S.sysKeys.filter (fun x => x != e) }
  | .destroyKey t id =>
      { S with tenantKey := fun x => if x = t then .destroyed else S.tenantKey x,
               audit := S.audit ++ [.single id t .keyLifecycle S.now] }
  | .expire t c x h =>
      let hz := fun t' c' x' => if t' = t ∧ c' = c ∧ x' = x then h else S.horizon t' c' x'
      { S with horizon := hz, piped := S.piped ++ S.audit,
               audit := S.audit.filter (fun r => !(r.tenant == t && r.past cfg.nodeOf hz)) ++
                 [.expired c t x h] }
  | .setHold id t on =>
      { S with auditHold := fun y => if y = t then on else S.auditHold y,
               audit := S.audit ++ [.single id t .policy S.now] }
  | .setPipeline id t on =>
      { S with pipeline := fun y => if y = t then on else S.pipeline y,
               audit := S.audit ++ [.single id t .policy S.now] }
  | .giveUp id r =>
      { S with givenUp := S.givenUp ++ [r],
               audit := S.audit ++ [.single id r.tenant .policy S.now] }
  | .setReads id k on =>
      { S with readsOn := fun y => if y = k then on else S.readsOn y,
               audit := S.audit ++ [.single id k.1 .policy S.now] }
  | .setFull t x on =>
      { S with auditFull := fun t' x' => if t' = t ∧ x' = x then on else S.auditFull t' x' }
  | .noRoom _ _ => S
  | .takeOn id t => { S with audit := S.audit ++ [.single id t .dataPlane S.now] }
  | .auditAway x => { S with lastAway := fun y => if y = x then S.now else S.lastAway y }
  | .crash g w =>
      { S with
        copies := fun x =>
          if x = g then (if (!cfg.joint τ x || w.inNew) = true then S.copies x - 1 else S.copies x)
          else S.copies x
        copiesOut := fun x =>
          if x = g then (if w.inOld = true then S.copiesOut x - 1 else S.copiesOut x)
          else S.copiesOut x }
  | .repair g =>
      { S with
        copies := fun x => if x = g then cfg.rf τ x else S.copies x
        copiesOut := fun x => if x = g then cfg.rfOut τ x else S.copiesOut x }
  | .kmsLoss t => { S with tenantKey := fun x => if x = t then .lost else S.tenantKey x }
  | .loseChunk c => { S with durable := fun x => if x = c then false else S.durable x }
  | .changeVoters g come go =>
      { S with
        copies := fun x => if x = g then S.copies x + come - go else S.copies x
        copiesOut := fun x => if x = g then S.copies x else S.copiesOut x }
  | .settleVoters _ => S

def sys0 (cfg : Cfg) : Sys where
  now := 0
  shards := fun s => if s.2 = 0 then { used := true, replicas := [[]] } else {}
  map := fun k => (k.1, 0)
  durable := fun _ => false
  holds := []
  pins := []
  derived := []
  sysKeys := [0]
  tenantKey := fun _ => .live
  copies := fun g => cfg.rf 0 g
  copiesOut := fun g => cfg.rfOut 0 g
  cpLog := []
  audit := []

/-- The voters of a group change only by the two steps that say so. -/
def VotersByLabel (E : Exec) : Prop :=
  ∀ t g, (∀ come go, E.label t ≠ .changeVoters g come go) → E.label t ≠ .settleVoters g →
    E.cfg.rf (t + 1) g = E.cfg.rf t g ∧ E.cfg.rfOut (t + 1) g = E.cfg.rfOut t g ∧
    E.cfg.joint (t + 1) g = E.cfg.joint t g

/-- `E` is an execution of the reference system. -/
def Reference (E : Exec) : Prop :=
  E.sys 0 = sys0 E.cfg ∧
  (∀ t, enabled E.cfg t (E.sys t) (E.label t) ∧
    E.sys (t + 1) = rstep E.cfg t (E.sys t) (E.label t)) ∧
  A_first E ∧ VotersByLabel E

end Kiseki.Theorem
