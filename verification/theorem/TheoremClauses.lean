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
      E.cfg.maj (.shard s) ≤ (E.sys t).copies (.shard s) ∧
      ((E.sys t).shards s).transferable = true) ∧
    E.cfg.maj .cp ≤ (E.sys t).copies .cp ∧
    E.cfg.maj .keys ≤ (E.sys t).copies .keys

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
      (∀ i, i < ((E.sys (t - max r.pref r.compFloor)).shards s).log.length → i < w) ∧
      (∀ p, r.presented = some p → ∀ t₀, t₀ < t → ∀ s₀ d, E.ack t₀ s₀ d →
        d.client = r.client → d.persp ≤ p → (E.sys t).map d.key = s →
        (E.sys t).covers s w d.idem)

-- spec: POSIX / NFS / FUSE floor covers every write the reader's own client had acknowledged before the read began (I-V3), and every other client's write whose close or fsync completed before it
-- spec: S3 / object / native now − time(floor) ≤ max(view preference, compliance floor) (I-K9, I-CS2) and covers the client's perspective sequence if it presents one (ADR-014)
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
    E.cfg.maj (.shard s) ≤ (E.sys (t + 1)).copies (.shard s) ∧
    ((E.sys (t + 1)).shards s).transferable = true

def I (E : Exec) : Prop := I_live E ∧ I_gc E ∧ I_prune E

/-! ## (N) Isolation — Phase 23c -/


/-! ## (A) Accountability -/

/-- The events produced at step `t₀`. -/
def Exec.eventsAt (E : Exec) (t₀ : Nat) : List Event :=
  (E.label t₀).events (E.sys t₀).now

-- spec: e ∈ E_sec ⇒ e is recoverable from 𝒜 ∪ 𝕋, in at least one of four ways: (a) a record of e in 𝒜 — for a deferred class, owed only from δ_A after e (b) an aggregate record in 𝒜 preserving the fact of e and the count of its class — only for a windowed class, and owed only from δ_A after e (c) e is itself an entry of 𝕋 — a log entry or an intent — while that entry is retained (d) a gap record in 𝒜 naming the class, tenant and interval lost — only under I-A5's safety valve or for a windowed or deferred class's window lost to a crash, and never for a tenant in backpressure mode
/-- §4 (A), G40b, G41c: `e` is owed at step `t` — at once, or for a windowed
    or deferred class from `δ_A` after it. -/
def Exec.due (E : Exec) (e : Event) (t : Nat) : Prop :=
  e.cls.late = false ∨ e.time + E.cfg.aggWindow ≤ (E.sys t).now

/-- §4 (A) route (d), G40b: a windowed event's window was lost to a crash.
    Some crash step lies between the event and `t` (the model does not say
    which group hosts the aggregator), and `recs` holds a gap record naming
    the class, the tenant and an interval containing the event. Never for a
    tenant in backpressure mode. -/
def Exec.windowLost (E : Exec) (recs : List Record) (t₀ t : Nat) (e : Event) : Prop :=
  e.cls.late = true ∧
  (∃ t', t₀ ≤ t' ∧ t' < t ∧ ∃ g, E.label t' = .crash g) ∧
  ∃ fr to, Record.windowGap e.cls e.tenant fr to ∈ recs ∧ fr ≤ e.time ∧ e.time < to ∧
    E.cfg.backpressure e.tenant = false

def A_recoverable (E : Exec) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, E.due e t →
    recoverableFrom (E.sys t).audit (E.sys t) E.cfg.backpressure e ∨
    E.windowLost (E.sys t).audit t₀ t e

-- spec: 𝒜 is append-only and satisfies (D)
def A_appendOnly (E : Exec) : Prop :=
  ∀ t, (E.sys t).audit <+: (E.sys (t + 1)).audit ∧
    E.cfg.maj .audit ≤ (E.sys t).copies .audit

-- spec: π_t(𝒜) is complete for t
def A_export (E : Exec) : Prop :=
  ∀ t₀ t, t₀ < t → ∀ e ∈ E.eventsAt t₀, E.due e t →
    recoverableFrom (E.cfg.tenantExport e.tenant (E.sys t).audit) (E.sys t) E.cfg.backpressure e ∨
    E.windowLost (E.cfg.tenantExport e.tenant (E.sys t).audit) t₀ t e


def A (E : Exec) : Prop := A_recoverable E ∧ A_appendOnly E ∧ A_export E

/-- The safety clauses mechanized in Phase 23a. (N) joins in Phase 23c. -/
def SafetyTODRIA (E : Exec) : Prop := T E ∧ O E ∧ D E ∧ R E ∧ I E ∧ A E

end Kiseki.Theorem
