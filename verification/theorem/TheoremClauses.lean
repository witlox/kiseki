/-
  `specs/theorem.md` §4: the clauses, one definition per line of each code
  block.

  Phase 23a. Every logical line of a §4 code block is quoted, whitespace
  collapsed, in a `spec:` comment above the definition that states it.
  `verification/theorem-sync.py` fails when a line has no such comment or a
  comment matches no line, so the spec and this file cannot drift apart.
  A line whose clause is mechanized in a later phase carries a
  `spec-deferred:` comment instead, and the gate's `--final` mode rejects
  those.
-/
import TheoremModel

namespace Kiseki.Theorem

/-! ## (T) Truth -/

-- spec: ∀t, s. α_cs(composition store of s) = κ_s,b(t) (refinement)
def T_refinement (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).used = true →
    ((E.sys t).shards s).cstore = ((E.sys t).shards s).kappa

-- spec: ∀t, X. X not in 𝕋 ⇒ α_X(X) = π_X(σ_s|≤w_X) for its watermark w_X ≥ b (no second truth)
def T_noSecondTruth (E : Exec) : Prop :=
  ∀ t, ∀ X ∈ (E.sys t).derived,
    ((E.sys t).shards X.shard).b ≤ X.w ∧
    X.w ≤ ((E.sys t).shards X.shard).log.length ∧
    X.content = ((E.sys t).shards X.shard).viewAt X.w

-- spec: split or merge at t: σ(t⁻) = σ(t⁺) (topology is invisible)
def T_topology (E : Exec) : Prop :=
  ∀ t, (E.label t).isRetopo = true → (E.sys t).sigma = (E.sys (t + 1)).sigma

-- spec: shard s retired at t ⇒ I_s(t) = ∅ (no intent outlives its shard)
def T_retired (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).retired = true → ((E.sys t).shards s).intents = []

-- spec: compaction: b ≤ b' ⇒ fold(κ_b , L[b..]) = fold(κ_b' , L[b'..]) where κ_b' = fold(κ_b , L[b..b'])
def T_compaction : Prop :=
  ∀ (κ : State) (L : List Delta) (b b' : Nat), b ≤ b' →
    fold κ (L.drop b) = fold (fold κ ((L.drop b).take (b' - b))) (L.drop b')

def T (E : Exec) : Prop :=
  T_refinement E ∧ T_noSecondTruth E ∧ T_topology E ∧ T_retired E ∧ T_compaction

/-! ## (O) Order -/

-- spec: t ≤ t' ⇒ L_s(t) ⊑ L_s(t') (append-only)
def O_appendOnly (E : Exec) : Prop :=
  ∀ t t', t ≤ t' →
    (∀ s, ((E.sys t).shards s).log <+: ((E.sys t').shards s).log) ∧
    (E.sys t).cpLog <+: (E.sys t').cpLog

-- spec: replicas r, r' ⇒ L_s^r ⊑ L_s^r' ∨ L_s^r' ⊑ L_s^r (no split-brain)
def O_noSplitBrain (E : Exec) : Prop :=
  ∀ t s, ∀ r ∈ ((E.sys t).shards s).replicas, ∀ r' ∈ ((E.sys t).shards s).replicas,
    r <+: r' ∨ r' <+: r

-- spec: each acknowledged write appears in L_s at most once, and exactly once after its incorporation (idempotent append)
def O_idempotent (E : Exec) : Prop :=
  (∀ t s, (((E.sys t).shards s).log.map Delta.idem).Nodup) ∧
  (∀ t t' s id, t ≤ t' → id ∈ ((E.sys t).shards s).log.map Delta.idem →
    id ∈ ((E.sys t').shards s).log.map Delta.idem)

-- spec: incorporation order = perspective-sequence order (ADR-047 §1)
def O_order (E : Exec) : Prop :=
  ∀ t s, E.label t = .incorporate s →
    (((E.sys (t + 1)).shards s).log.drop ((E.sys t).shards s).log.length).Pairwise
      (fun a b => a.persp ≤ b.persp)

def O (E : Exec) : Prop :=
  O_appendOnly E ∧ O_noSplitBrain E ∧ O_idempotent E ∧ O_order E

/-! ## (D) Durability -/

-- spec: ack(δ, t) ⇒ □ ( δ ∈ I_s ∨ δ ∈ L_s ) (L_s logical, D2)
def D_ack (E : Exec) : Prop :=
  ∀ t s d, E.ack t s d → ∀ t', t < t' → ∃ s',
    d.idem ∈ (((E.sys t').shards s').log ++ ((E.sys t').shards s').intents).map Delta.idem

-- spec: ack(δ, t) ⇒ □ ( refs(δ) ⊆ durable(C) ) while any composition references them
def D_refs (E : Exec) : Prop :=
  ∀ t s d, E.ack t s d → ∀ t', t < t' → ∀ c ∈ d.refs,
    ((E.sys t').refsLive c ∨ (E.sys t').refsIntent c) → (E.sys t').durable c = true

-- spec: δ ∈ L_s ∪ I_s, tenant t ⇒ decryptable by t's authorized principals, until destroy(K_t) or F7
def D_decrypt (E : Exec) : Prop :=
  ∀ t s, ∀ d ∈ ((E.sys t).shards s).log ++ ((E.sys t).shards s).intents,
    (E.sys t).tenantKey d.key.1 = .live → d.epoch ∈ (E.sys t).sysKeys

/-- The prose after the (D) block: the truth is held to the quorum standard
    and can be restored to full redundancy — for every shard in the map and
    for the control-plane log (D5b), and for the system key material the
    retained objects need (`I-K21`, G16). -/
def D_truth (E : Exec) : Prop :=
  ∀ t, (∀ s, ((E.sys t).shards s).used = true → ((E.sys t).shards s).retired = false →
      E.cfg.maj t (.shard s) ≤ (E.sys t).copies (.shard s) ∧
      ((E.sys t).shards s).transferable = true) ∧
    E.cfg.maj t .cp ≤ (E.sys t).copies .cp ∧
    E.cfg.maj t .keys ≤ (E.sys t).copies .keys

def D (E : Exec) : Prop := D_ack E ∧ D_refs E ∧ D_decrypt E ∧ D_truth E

/-! ## (R) Reads -/

/-- The floor a read must meet, per surface. -/
def floorOK (E : Exec) (t : Nat) (r : Read) (s : ShardId) (w : Nat) : Prop :=
  match r.surface with
  | .posix =>
      ∀ t₀, t₀ < t → ∀ s₀ d,
        ((E.label t₀ = .ackIntent s₀ d ∧ d.client = r.client) ∨
          E.label t₀ = .ackSync s₀ d) →
        (E.sys t).map d.key = s → (E.sys t).covers s w d.idem
  | .object =>
      (∀ i, i < ((E.sys (t - r.maxAge)).shards s).log.length → i < w) ∧
      (∀ p, r.presented = some p → ∀ t₀, t₀ < t → ∀ s₀ d, E.ack t₀ s₀ d →
        d.client = r.client → d.persp ≤ p → (E.sys t).map d.key = s →
        (E.sys t).covers s w d.idem)

-- spec: POSIX / NFS / FUSE floor covers every write the reader's own client had acknowledged before the read began (I-V3), and every other client's write whose close or fsync completed before it
-- spec: S3 / object / native now − time(floor) ≤ min(view preference, compliance floor) (I-K9, I-CS2) and covers the client's perspective sequence if it presents one (ADR-014)
def R_read (E : Exec) : Prop :=
  ∀ t r, E.label t = .read r →
    match r.answer with
    | .ok w v =>
        w ≤ ((E.sys t).shards ((E.sys t).map r.key)).log.length ∧
        v = ((E.sys t).shards ((E.sys t).map r.key)).viewAt w r.key ∧
        floorOK E t r ((E.sys t).map r.key) w
    | _ => True

def R (E : Exec) : Prop := R_read E

/-! ## (I) Integrity -/

-- spec: ∀ w ∈ Live(t): refs(σ_s|≤w) ⊆ durable(C)
def I_live (E : Exec) : Prop :=
  ∀ t c, (E.sys t).refsLive c → (E.sys t).durable c = true

-- spec: chunk c leaves C ⇒ refcount(c) = 0 ∧ no retention hold on c ∧ no w ∈ Live(t) references c
def I_gc (E : Exec) : Prop :=
  ∀ t c, (E.sys t).durable c = true → (E.sys (t + 1)).durable c = false →
    ¬ (E.sys t).refsCurrent c ∧ c ∉ (E.sys t).holds ∧ ¬ (E.sys t).refsLive c

-- spec: δ leaves the retained suffix ⇒ every consumer, unexpired pins included, has passed δ ∧ κ_s,b covers δ under (D)
def I_prune (E : Exec) : Prop :=
  ∀ t s, ((E.sys t).shards s).b < ((E.sys (t + 1)).shards s).b →
    (∀ X ∈ (E.sys (t + 1)).derived, X.shard = s →
        ((E.sys (t + 1)).shards s).b ≤ X.w) ∧
    (∀ p ∈ (E.sys (t + 1)).pins, p.shard = s → (E.sys (t + 1)).now < p.expiry →
        ((E.sys (t + 1)).shards s).b ≤ p.w) ∧
    ((E.sys (t + 1)).shards s).b ≤ ((E.sys (t + 1)).shards s).auditW ∧
    E.cfg.maj (t + 1) (.shard s) ≤ (E.sys (t + 1)).copies (.shard s) ∧
    ((E.sys (t + 1)).shards s).transferable = true

def I (E : Exec) : Prop := I_live E ∧ I_gc E ∧ I_prune E

/-! ## (N) Isolation — Phase 23c -/


/-! ## (A) Accountability -/

/-- The events produced at step `t₀`. -/
def Exec.eventsAt (E : Exec) (t₀ : Nat) : List Event :=
  (E.label t₀).events (E.sys t₀).now

-- spec: e ∈ E_sec, other than a data operation of a tenant in backpressure mode, and not before the horizon of its tenant, class and node ⇒ e is recoverable from 𝒜 ∪ 𝕋, in at least one of four ways: (a) a record of e in 𝒜 — for a deferred class, owed only from δ_A after e, and from δ_A after the last time that e's node was cut off from 𝒜 (b) an aggregate record in 𝒜 preserving the fact of e and the count of its class — only for a windowed class, and owed only from when a deferred class is (c) e is itself an entry of 𝕋 — a log entry or an intent — while that entry is retained (d) a gap record in 𝒜 naming the class, tenant and interval lost — only where I-A5 lets data go on without a record, or for a windowed or deferred class's window that a crash lost, that the node could not get into 𝒜, or that it had no room for, and never for a tenant in backpressure mode
/-- A data operation of a tenant in backpressure mode, which `A_first` is about. -/
def Exec.first (E : Exec) (e : Event) : Prop :=
  e.cls.deferred = true ∧ E.cfg.backpressure e.tenant = true

/-- §4 (A), G40b, G41c, G48: `e` is owed at step `t`. At once; for a windowed or
    deferred class from `δ_A` after it, and not while the node cannot get
    records into `𝒜`, nor for `δ_A` after that. -/
def Exec.due (E : Exec) (e : Event) (t : Nat) : Prop :=
  e.cls.late = false ∨
  (¬ E.first e ∧ e.time + E.cfg.aggWindow ≤ (E.sys t).now ∧
    (E.sys t).lastAway (E.cfg.nodeOf e.id) + E.cfg.aggWindow ≤ (E.sys t).now)

/-- §4 (A) route (d), G40b, G48: a windowed or deferred event's window was
    lost to a crash, or the node could not get it into `𝒜`, or had no room for it.
    Some such step lies between the event and `t` (the model does not say which
    group crashed), and `recs` holds a gap record naming the class, the tenant,
    the node and an interval containing the event. Never for a
    tenant in backpressure mode. -/
def Exec.windowLost (E : Exec) (recs : List Record) (t₀ t : Nat) (e : Event) : Prop :=
  e.cls.late = true ∧
  (∃ t', t₀ ≤ t' ∧ t' < t ∧ ((∃ g, E.label t' = .crash g) ∨
    E.label t' = .auditAway (E.cfg.nodeOf e.id) ∨
    E.label t' = .noRoom e.tenant (E.cfg.nodeOf e.id))) ∧
  ∃ fr to, Record.windowGap e.cls e.tenant (E.cfg.nodeOf e.id) fr to ∈ recs ∧ fr ≤ e.time ∧ e.time < to ∧
    E.cfg.backpressure e.tenant = false

/-- D13c: `e` is at or after the horizon of its tenant, class and node at step
    `t`. -/
def Exec.inHorizon (E : Exec) (e : Event) (t : Nat) : Prop :=
  (E.sys t).horizon e.tenant e.cls (E.cfg.nodeOf e.id) ≤ e.time

def A_recoverable (E : Exec) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, E.due e t → E.inHorizon e t →
    recoverableFrom E.cfg.nodeOf (E.sys t).audit (E.sys t) E.cfg.backpressure e ∨
    E.windowLost (E.sys t).audit t₀ t e

/-- One step of an append-only log with a horizon: new records come at the
    end, the others keep their order, and only past ones are gone. -/
def Kept (nd : Nat → Nat) (h : TenantId → Cls → Nat → Nat) (a a' : List Record) : Prop :=
  ∃ kept new, a' = kept ++ new ∧ kept.Sublist a ∧ ∀ r ∈ a, r.past nd h = false → r ∈ kept

/-- A log that loses nothing is one. -/
theorem kept_of_prefix {nd : Nat → Nat} {h : TenantId → Cls → Nat → Nat}
    {a a' : List Record} (hp : a <+: a') : Kept nd h a a' := by
  obtain ⟨new, hn⟩ := hp
  exact ⟨a, new, hn.symm, List.Sublist.refl a, fun _ hr _ => hr⟩

/-- An event's own record is as old as the event. -/
theorem single_kept {E : Exec} {e : Event} {t : Nat} (h : E.inHorizon e t) :
    (Record.single e.id e.tenant e.cls e.time).past E.cfg.nodeOf (E.sys t).horizon = false := by
  simp only [Record.past, decide_eq_false_iff_not]
  exact Nat.not_lt.2 h

/-- A record that a further horizon keeps, a nearer one keeps too. -/
theorem past_mono {nd : Nat → Nat} {h h' : TenantId → Cls → Nat → Nat}
    (hh : ∀ t c x, h t c x ≤ h' t c x) {r : Record}
    (hr : r.past nd h' = false) : r.past nd h = false := by
  cases r with
  | gap s lo hi => rfl
  | single i t c y =>
    have := hh t c (nd i); simp only [Record.past, decide_eq_false_iff_not] at *; omega
  | aggregate c t x y z n =>
    have := hh t c x; simp only [Record.past, decide_eq_false_iff_not] at *; omega
  | windowGap c t x y z =>
    have := hh t c x; simp only [Record.past, decide_eq_false_iff_not] at *; omega
  | expired c t x y =>
    have := hh t c x; simp only [Record.past, decide_eq_false_iff_not] at *; omega

/-- What is in the audit log stays until the horizon passes it. -/
theorem kept_along {E : Exec}
    (hkept : ∀ u, Kept E.cfg.nodeOf (E.sys (u + 1)).horizon (E.sys u).audit (E.sys (u + 1)).audit)
    (hhor : ∀ u ten c x, (E.sys u).horizon ten c x ≤ (E.sys (u + 1)).horizon ten c x)
    {t t' : Nat} (h : t ≤ t') {r : Record} (hr : r ∈ (E.sys t).audit)
    (hp : r.past E.cfg.nodeOf (E.sys t').horizon = false) : r ∈ (E.sys t').audit := by
  induction h with
  | refl => exact hr
  | step _ ih =>
    obtain ⟨kept, new, he, _, hk⟩ := hkept _
    rw [he]
    exact List.mem_append_left _ (hk r (ih (past_mono (hhor _) hp)) hp)

-- spec: 𝒜 is append-only from its horizon on, and satisfies (D)
def A_appendOnly (E : Exec) : Prop :=
  ∀ t, Kept E.cfg.nodeOf (E.sys (t + 1)).horizon (E.sys t).audit (E.sys (t + 1)).audit ∧
    E.cfg.maj t .audit ≤ (E.sys t).copies .audit

-- spec: the horizon only advances, and not under a hold, nor, for a deferred class, past what is not owed yet; it advances to where the retention of the class has ended, or further for a deferred class while the node's records of the tenant take more room than they may; it is never ahead of the clock, and 𝒜 says where it is, and says no more; and a record leaves 𝒜 only without a hold, and if the tenant's audit pipeline has it or goes without it, if there is one, and what that has it keeps; and that a hold or a pipeline is set or taken away, or that a pipeline goes without a record, is in E_sec
def A_retention (E : Exec) : Prop :=
  (∀ t ten c x, (E.sys t).horizon ten c x ≤ (E.sys (t + 1)).horizon ten c x) ∧
  (∀ t ten c x, (E.sys t).horizon ten c x < (E.sys (t + 1)).horizon ten c x →
    (E.sys t).auditHold ten = false ∧
    (E.sys (t + 1)).horizon ten c x + E.cfg.aggWindow ≤ (E.sys t).now ∧
    (c.deferred = true → (E.sys t).lastAway x + E.cfg.aggWindow ≤ (E.sys t).now) ∧
    ((E.sys (t + 1)).horizon ten c x + E.cfg.retain ten c ≤ (E.sys t).now ∨
      (c.deferred = true ∧ (E.sys t).auditFull ten x = true))) ∧
  (∀ t ten c x, 0 < (E.sys t).horizon ten c x →
    (E.sys t).horizon ten c x ≤ (E.sys t).now ∧
    Record.expired c ten x ((E.sys t).horizon ten c x) ∈ (E.sys t).audit) ∧
  (∀ t ten c x to, Record.expired c ten x to ∈ (E.sys t).audit →
    to ≤ (E.sys t).horizon ten c x) ∧
  (∀ t, ∀ r ∈ (E.sys t).audit, r ∉ (E.sys (t + 1)).audit →
    (E.sys t).auditHold r.tenant = false ∧
    ((E.sys t).pipeline r.tenant = true →
      r ∈ (E.sys (t + 1)).piped ∨ r ∈ (E.sys t).givenUp)) ∧
  (∀ t, ∀ r ∈ (E.sys t).piped, r ∈ (E.sys (t + 1)).piped) ∧
  (∀ t x, (E.sys t).lastAway x ≤ (E.sys t).now) ∧
  (∀ t x, (E.sys (t + 1)).lastAway x ≠ (E.sys t).lastAway x →
    E.label t = .auditAway x ∧ (E.sys (t + 1)).lastAway x = (E.sys t).now) ∧
  (∀ t ten, (E.sys (t + 1)).auditHold ten ≠ (E.sys t).auditHold ten →
    ∃ i, E.label t = .setHold i ten ((E.sys (t + 1)).auditHold ten)) ∧
  (∀ t ten, (E.sys (t + 1)).pipeline ten ≠ (E.sys t).pipeline ten →
    ∃ i, E.label t = .setPipeline i ten ((E.sys (t + 1)).pipeline ten)) ∧
  (∀ t, ∀ r ∈ (E.sys (t + 1)).givenUp, r ∉ (E.sys t).givenUp → ∃ i, E.label t = .giveUp i r) ∧
  (E.sys 0).givenUp = []

-- spec: every read of a strict tenant, and every read where reads are switched on, is in E_sec, and so is each change of the switch
def A_reads (E : Exec) : Prop :=
  (∀ t r, E.label t = .read r →
    E.cfg.strict r.key.1 = true ∨ (E.sys t).readsOn r.key = true → r.recorded = true) ∧
  (∀ t k, (E.sys (t + 1)).readsOn k ≠ (E.sys t).readsOn k →
    ∃ i, E.label t = .setReads i k ((E.sys (t + 1)).readsOn k))

-- spec: a data operation of a tenant in backpressure mode has a record in 𝒜 before it is acknowledged or answered
/-- The record says that the node took the operation on, so it can be older than
    the event. -/
def A_first (E : Exec) : Prop :=
  ∀ t, ∀ e ∈ E.eventsAt t, E.first e →
    ∃ since, since ≤ e.time ∧ Record.single e.id e.tenant e.cls since ∈ (E.sys t).audit

-- spec: π_t(𝒜) is complete for t, from the horizon on
def A_export (E : Exec) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, E.due e t → E.inHorizon e t →
    recoverableFrom E.cfg.nodeOf (E.cfg.tenantExport e.tenant (E.sys t).audit) (E.sys t) E.cfg.backpressure e ∨
    E.windowLost (E.cfg.tenantExport e.tenant (E.sys t).audit) t₀ t e


def A (E : Exec) : Prop :=
  A_recoverable E ∧ A_appendOnly E ∧ A_retention E ∧ A_reads E ∧ A_first E ∧ A_export E

/-- The safety clauses mechanized in Phase 23a. (N) joins in Phase 23c. -/
def SafetyTODRIA (E : Exec) : Prop := T E ∧ O E ∧ D E ∧ R E ∧ I E ∧ A E

end Kiseki.Theorem
