/-
  Phase 23b, rule 6: bridge for `NativeGatewaySemantics` (`I-NG3`, `I-NG7`,
  `I-NG23`; ADR-042).

  Two maps, one per claim group.

  **Map 1 (`I-NG3` → `I-V5`).** Native is an object surface: `I-CS1`
  (Confirmed) and ADR-047 §F-3 make it asynchronous, so a native read is a
  `Read` on `Surface.object` and a native write acknowledged by `Fsync`
  returning `Ok` is `ackIntent`. One shard `(0, 0)`; its leader's log is the
  abstract log and every key maps to it (the map ignores the tenant carried
  by keys and shard ids). A write is appended at once — its intent is
  incorporated in the step that acknowledges it — and stamped with its log
  sequence number, `persp = position + 1`, which is the perspective sequence
  of this map. Each client has the module's `WriteState`; a write runs the
  module's `fsync`. A follower has an applied index. A read by client `c`
  **presents `c`'s fsync lsn** as its perspective, and is served at prefix
  `log.length` when the module's `routeToLeader` sends it to the leader,
  else at the follower's applied index.

  Proved: `I_V5` for every trace (`bridge_I_V5`), using
  `follower_behind_own_fsync_routes_to_leader`. Note what this does and does
  not say. A client that has fsync'd nothing presents `0` and is owed
  nothing, which is the `I-NG3` row's "other clients … may briefly see
  pre-fsync state". The unfsynced-write half of `I-NG3` is not exercised:
  every write in this map is fsync'd as it is written.

  **Map 2 (`I-NG7`, `I-NG23`, and `I-A7`'s policy class → `Recorded`).**
  Each native op is an `emit` event; the audit log grows by
  `List.replicate n (single …)` where `n` is the module's own count
  (`auditEvents`, `leaseAuditEvents`). A dispatched data-plane op is class
  `dataPlane`; an op rejected at the proto boundary is class `policy`; every
  lease op is class `lease`. `policy` is wider here than `theorem.md` §4 (A)
  defines it (G44): the module does not say why an op was rejected, so failed
  identity checks are in it too. Every rejection is recorded, so the denials
  among them are.

  Proved: `I_NG7` for every trace; `Recorded _ .policy` — the second
  conjunct of `I_A7` — for every trace; `I_NG23` for every trace. A
  `RenewLease` is not an E_sec event (G40d), so the map gives it none. These are
  weak theorems: the map supplies the appending, the module only the count.

  Lean 4.35.0, core only, constructive (`propext`, `Quot.sound`).
-/
import TheoremBridge
import NativeGatewaySemantics

namespace Kiseki.Theorem.BridgeNativeGatewaySemantics

open Kiseki.Theorem
open Kiseki.Protocols.NativeGatewaySemantics (WriteState fsync routeToLeader
  follower_behind_own_fsync_routes_to_leader
  OpOutcome auditEvents LeaseOp leaseAuditEvents dispatched_op_audits_exactly_once
  proto_boundary_rejection_audits_once lease_acquire_and_release_audit)

/-! ## List lemmas (own, to stay constructive) -/

theorem take_append_mem {α : Type} {a : α} :
    ∀ {L : List α} {n : Nat} (M : List α), a ∈ L.take n → a ∈ (L ++ M).take n
  | [], 0, _, h => nomatch h
  | [], _ + 1, _, h => nomatch h
  | _ :: _, 0, _, h => nomatch h
  | x :: L, n + 1, M, h => by
    have h' : a ∈ x :: L.take n := h
    show a ∈ x :: (L ++ M).take n
    cases h' with
    | head => exact List.Mem.head _
    | tail _ ht => exact List.Mem.tail _ (take_append_mem M ht)

theorem take_le_mem {α : Type} {a : α} :
    ∀ {L : List α} {n m : Nat}, a ∈ L.take n → n ≤ m → a ∈ L.take m
  | [], 0, _, h, _ => nomatch h
  | [], _ + 1, _, h, _ => nomatch h
  | _ :: _, 0, _, h, _ => nomatch h
  | _ :: _, _ + 1, 0, _, hle => absurd hle (Nat.not_succ_le_zero _)
  | x :: L, n + 1, m + 1, h, hle => by
    have h' : a ∈ x :: L.take n := h
    show a ∈ x :: L.take m
    cases h' with
    | head => exact List.Mem.head _
    | tail _ ht => exact List.Mem.tail _ (take_le_mem ht (Nat.le_of_succ_le_succ hle))

theorem take_length_self {α : Type} : ∀ (L : List α), L.take L.length = L
  | [] => rfl
  | x :: L => by
    show x :: L.take L.length = x :: L
    rw [take_length_self L]

/-! ## Map 1: `I-NG3` → `I-V5` -/

def s0 : ShardId := (0, 0)

inductive GOp where
  /-- A native write, acknowledged by `Fsync` returning `Ok`. -/
  | write (d : Delta)
  | apply
  | read (c : ClientId) (k : Key) (op : Nat)
  | idle

structure GState where
  log : List Delta
  ws : ClientId → WriteState
  applied : Nat

def g0 : GState := { log := [], ws := fun _ => ⟨0, 0⟩, applied := 0 }

/-- The delta as appended: its perspective sequence is its log sequence
    number. -/
def stamp (g : GState) (d : Delta) : Delta := { d with persp := g.log.length + 1 }

def gstep (g : GState) : GOp → GState
  | .write d =>
    { g with
      log := g.log ++ [stamp g d],
      ws := fun c => if c = d.client then fsync ⟨g.log.length + 1, (g.ws c).fsyncedLsn⟩
        else g.ws c }
  | .apply => { g with applied := if g.applied < g.log.length then g.applied + 1 else g.applied }
  | .read .. => g
  | .idle => g

/-- The prefix a read by client `c` is served at: the leader's log when the
    module routes it to the leader, else the follower's applied index. -/
def readW (g : GState) (c : ClientId) : Nat :=
  if routeToLeader (g.ws c).fsyncedLsn g.applied = true then g.log.length else g.applied

/-- A native read: object surface, presenting the reader's own fsync lsn. -/
def readOf (g : GState) (c : ClientId) (k : Key) (op : Nat) : Read :=
  { op := op, key := k, client := c, surface := .object,
    presented := some (g.ws c).fsyncedLsn, pref := 0, compFloor := none, bound := 0,
    answer := .ok (readW g c) (fold State.empty (g.log.take (readW g c)) k) }

def glabel (g : GState) : GOp → Label
  | .write d => .ackIntent s0 (stamp g d)
  | .read c k op => .read (readOf g c k op)
  | .apply => .noop
  | .idle => .noop

def gtrace (ops : Nat → GOp) : Nat → GState
  | 0 => g0
  | t + 1 => gstep (gtrace ops t) (ops t)

def gshards (g : GState) (s : ShardId) : Shard :=
  if s = s0 then { used := true, log := g.log } else {}

def gsys (t : Nat) (g : GState) : Sys :=
  { now := t, shards := gshards g, map := fun _ => s0, durable := fun _ => true, holds := [],
    pins := [], derived := [], sysKeys := [], tenantKey := fun _ => .live,
    copies := fun _ => 0, cpLog := [], audit := [] }

def cfg0 : Cfg :=
  { rf := fun _ _ => 1, rf_pos := fun _ _ => Nat.le_refl 1, backpressure := fun _ => false,
    tenantExport := exportFor }

/-- The mapped execution of a native trace. -/
def execOf (ops : Nat → GOp) : Exec :=
  { cfg := cfg0, sys := fun t => gsys t (gtrace ops t),
    label := fun t => glabel (gtrace ops t) (ops t) }

theorem gshards_s0 (g : GState) : gshards g s0 = { used := true, log := g.log } :=
  rfl

/-- Every client's fsync point is within the leader's log. -/
def FsyncInLog (g : GState) : Prop := ∀ c, (g.ws c).fsyncedLsn ≤ g.log.length

/-- `d` sits within the first `d.persp` entries of the log. -/
def Stamped (g : GState) (d : Delta) : Prop := d ∈ g.log.take d.persp

theorem gstep_fsyncInLog (g : GState) (op : GOp) (h : FsyncInLog g) :
    FsyncInLog (gstep g op) := by
  intro c
  cases op with
  | write d =>
    show (if c = d.client then fsync ⟨g.log.length + 1, (g.ws c).fsyncedLsn⟩
      else g.ws c).fsyncedLsn ≤ (g.log ++ [stamp g d]).length
    rw [List.length_append]
    split
    · exact Nat.le_refl _
    · exact Nat.le_trans (h c) (Nat.le_add_right _ _)
  | apply => exact h c
  | read => exact h c
  | idle => exact h c

theorem gstep_stamped (g : GState) (op : GOp) (d : Delta) (h : Stamped g d) :
    Stamped (gstep g op) d := by
  cases op with
  | write e => exact take_append_mem [stamp g e] h
  | apply => exact h
  | read => exact h
  | idle => exact h

theorem ack_stamped (g : GState) (op : GOp) (s : ShardId) (d : Delta)
    (h : glabel g op = .ackIntent s d ∨ glabel g op = .ackSync s d) :
    Stamped (gstep g op) d := by
  cases op with
  | write e =>
    rcases h with h | h
    · have he : stamp g e = d := (Label.ackIntent.inj h).2
      subst he
      show stamp g e ∈ (g.log ++ [stamp g e]).take (g.log.length + 1)
      have hl : (g.log ++ [stamp g e]).length = g.log.length + 1 := List.length_append
      rw [← hl, take_length_self]
      exact List.mem_append_right _ (List.Mem.head _)
    · exact nomatch h
  | apply => rcases h with h | h <;> exact nomatch h
  | read => rcases h with h | h <;> exact nomatch h
  | idle => rcases h with h | h <;> exact nomatch h

/-- The trace invariant: fsync points stay in the log, and every write
    acknowledged so far sits within its own perspective prefix. -/
theorem trace_inv (ops : Nat → GOp) : ∀ t,
    FsyncInLog (gtrace ops t) ∧
    ∀ t₀, t₀ < t → ∀ s d, (execOf ops).ack t₀ s d → Stamped (gtrace ops t) d
  | 0 => ⟨fun _ => Nat.le_refl 0, fun _ h => absurd h (Nat.not_lt_zero _)⟩
  | t + 1 => by
    have ⟨hf, hc⟩ := trace_inv ops t
    refine ⟨gstep_fsyncInLog _ _ hf, fun t₀ ht₀ s d hl => ?_⟩
    rcases Nat.lt_or_ge t₀ t with hlt | hge
    · exact gstep_stamped _ _ d (hc t₀ hlt s d hl)
    · have he : t₀ = t := Nat.le_antisymm (Nat.le_of_lt_succ ht₀) hge
      subst he
      exact ack_stamped _ _ s d hl

/-- **The module's routing rule, in the abstract model**: a read is served at
    a prefix at least as long as the reader's own fsync point. The follower
    case is closed by the module's `follower_behind_own_fsync_routes_to_leader`. -/
theorem fsync_floor (g : GState) (c : ClientId) (hf : FsyncInLog g) :
    (g.ws c).fsyncedLsn ≤ readW g c := by
  unfold readW
  split
  · exact hf c
  · next hr =>
    rcases Nat.lt_or_ge g.applied (g.ws c).fsyncedLsn with hlt | hge
    · exact absurd (follower_behind_own_fsync_routes_to_leader _ _ hlt) hr
    · exact hge

/-- **Bridge: `I-V5`** (`I-NG3`'s ρ entry, revised) for every native trace.
    The proof does not use the hypothesis that the write is the reader's own:
    the fsync floor covers any write with perspective at most the presented
    one. -/
theorem bridge_I_V5 (ops : Nat → GOp) : I_V5 (execOf ops) := by
  intro t r w v hl ha _ p hp t₀ ht₀ s₀ d hack _ hdp _
  have ⟨hf, hc⟩ := trace_inv ops t
  have hst := hc t₀ ht₀ s₀ d hack
  have hl' : glabel (gtrace ops t) (ops t) = .read r := hl
  revert hl'
  cases ops t with
  | read c k op =>
    intro hl'
    have hr : readOf (gtrace ops t) c k op = r := Label.read.inj hl'
    subst hr
    have hpe : ((gtrace ops t).ws c).fsyncedLsn = p := Option.some.inj hp
    have hwv := Answer.ok.inj ha
    have hww : readW (gtrace ops t) c = w := hwv.1
    have hle : d.persp ≤ w := by
      rw [← hww]
      exact Nat.le_trans hdp (hpe ▸ fsync_floor _ c hf)
    show d.idem ∈ (gshards (gtrace ops t) s0).inherited ∨
      d.idem ∈ ((gshards (gtrace ops t) s0).log.take w).map Delta.idem
    rw [gshards_s0]
    exact Or.inr (List.mem_map_of_mem (take_le_mem hst hle))
  | write _ => intro h; exact nomatch h
  | apply => intro h; exact nomatch h
  | idle => intro h; exact nomatch h

/-! ## Map 2: `I-NG7`, `I-NG23`, `I-A7`'s policy class → `Recorded` -/

inductive NOp where
  | data (id : Nat) (ten : TenantId) (o : OpOutcome)
  | lease (id : Nat) (ten : TenantId) (l : LeaseOp)
  | idle

/-- A dispatched op is a data-plane event. A proto-boundary rejection counts
    as `policy`, whatever its reason: wider than a policy-enforcement denial
    (`theorem.md` §4 (A), G44). -/
def clsOf : OpOutcome → Cls
  | .dispatched => .dataPlane
  | .rejectedAtProto => .policy

def nlabel : NOp → Label
  | .data id ten o => .emit id ten (clsOf o)
  | .lease _ _ .renew => .noop
  | .lease id ten _ => .emit id ten .lease
  | .idle => .noop

/-- The records one op appends: as many as the module's count says. -/
def nrecs (now : Nat) : NOp → List Record
  | .data id ten o => List.replicate (auditEvents o) (.single id ten (clsOf o) now)
  | .lease id ten l => List.replicate (leaseAuditEvents l) (.single id ten .lease now)
  | .idle => []

def naudit (ops : Nat → NOp) : Nat → List Record
  | 0 => []
  | t + 1 => naudit ops t ++ nrecs t (ops t)

def asys (t : Nat) (a : List Record) : Sys :=
  { now := t, shards := fun _ => {}, map := fun _ => s0, durable := fun _ => true, holds := [],
    pins := [], derived := [], sysKeys := [], tenantKey := fun _ => .live,
    copies := fun _ => 0, cpLog := [], audit := a }

def execA (ops : Nat → NOp) : Exec :=
  { cfg := cfg0, sys := fun t => asys t (naudit ops t), label := fun t => nlabel (ops t) }

theorem event_of_emit {e : Event} {id ten : Nat} {c : Cls} {now : Nat}
    (h : e ∈ (Label.emit id ten c).events now) : e = ⟨id, ten, c, now, none⟩ := by
  cases h with
  | head => rfl
  | tail _ h' => exact nomatch h'

/-- A lease op's only event, if any, is its `.lease` event; a renewal has none. -/
theorem lease_event {e : Event} {id ten : Nat} {l : LeaseOp} {now : Nat}
    (h : e ∈ (nlabel (.lease id ten l)).events now) : e = ⟨id, ten, .lease, now, none⟩ := by
  cases l with
  | renew => exact nomatch h
  | acquire => exact event_of_emit h
  | release => exact event_of_emit h

/-- Route (a) by the next step for every data-plane event of a native
    trace, from the module's `dispatched_op_audits_exactly_once`. Weak: the
    map does the appending; the module supplies only the count. -/
theorem recorded_dataPlane (ops : Nat → NOp) : Recorded (execA ops) .dataPlane := by
  intro t e he hc
  have he' : e ∈ (nlabel (ops t)).events t := he
  show Record.single e.id e.tenant e.cls e.time ∈ naudit ops t ++ nrecs t (ops t)
  revert he'
  cases ops t with
  | data id ten o =>
    intro he'
    have hev := event_of_emit he'
    subst hev
    cases o with
    | dispatched =>
      show Record.single id ten .dataPlane t ∈
        naudit ops t ++ List.replicate (auditEvents .dispatched) (.single id ten .dataPlane t)
      rw [dispatched_op_audits_exactly_once]
      exact List.mem_append_right _ (List.Mem.head _)
    | rejectedAtProto => exact nomatch hc
  | lease id ten l =>
    intro he'
    have hev := lease_event he'
    subst hev
    exact nomatch hc
  | idle => intro he'; exact nomatch he'

/-- **Bridge: `I-NG7`** for every native trace. The map records each
    data-plane event by the next step, which the deferred form (G41c, D29b)
    admits, because the map's audit log only grows and its horizon stays.
    The conjuncts on reads are met trivially: the map labels every op an
    `emit`, so all of them are recorded, and it has no switch. -/
theorem bridge_I_NG7 (ops : Nat → NOp) : I_NG7 (execA ops) :=
  ⟨deferred_of_recorded
      (fun u => kept_of_prefix (List.prefix_append (naudit ops u) (nrecs u (ops u))))
      (fun _ _ _ _ => Nat.le_refl _) (recorded_dataPlane ops),
    ⟨(fun t r hl _ => by
      have hl' : nlabel (ops t) = .read r := hl
      revert hl'
      cases ops t with
      | data id ten o => intro h; cases h
      | lease id ten l => cases l <;> (intro h; cases h)
      | idle => intro h; cases h),
    fun _ _ h => absurd rfl h⟩, fun _ _ _ h => nomatch h.2⟩

/-- **Bridge: the `.policy` conjunct of `I-A7`** (`(I_A7 E).2.1`) for every
    native trace: each proto-boundary rejection — a policy-enforcement
    denial — is recorded, from the module's
    `proto_boundary_rejection_audits_once`. The other three conjuncts of
    `I_A7` are not claimed: this map produces no event of their classes, so
    they would hold vacuously. Weak in the same way as `bridge_I_NG7`. -/
theorem bridge_I_A7_policy (ops : Nat → NOp) : Recorded (execA ops) .policy := by
  intro t e he hc
  have he' : e ∈ (nlabel (ops t)).events t := he
  show Record.single e.id e.tenant e.cls e.time ∈ naudit ops t ++ nrecs t (ops t)
  revert he'
  cases ops t with
  | data id ten o =>
    intro he'
    have hev := event_of_emit he'
    subst hev
    cases o with
    | rejectedAtProto =>
      show Record.single id ten .policy t ∈
        naudit ops t ++ List.replicate (auditEvents .rejectedAtProto) (.single id ten .policy t)
      rw [proto_boundary_rejection_audits_once]
      exact List.mem_append_right _ (List.Mem.head _)
    | dispatched => exact nomatch hc
  | lease id ten l =>
    intro he'
    have hev := lease_event he'
    subst hev
    exact nomatch hc
  | idle => intro he'; exact nomatch he'

/-- **Bridge: `I-NG23`** for every native trace, from the module's
    `lease_acquire_and_release_audit`. Weak in the same way. A renewal is
    not an E_sec event (G40d): the module meters it with a counter and
    `I-NG23` writes no record, so the map gives it no event. -/
theorem bridge_I_NG23 (ops : Nat → NOp) : I_NG23 (execA ops) := by
  intro t e he hc
  have he' : e ∈ (nlabel (ops t)).events t := he
  show Record.single e.id e.tenant e.cls e.time ∈ naudit ops t ++ nrecs t (ops t)
  revert he'
  cases ops t with
  | data id ten o =>
    intro he'
    have hev := event_of_emit he'
    subst hev
    cases o <;> exact nomatch hc
  | lease id ten l =>
    intro he'
    have ⟨ha, hr⟩ := lease_acquire_and_release_audit
    cases l with
    | acquire =>
      have hev := event_of_emit he'
      subst hev
      show Record.single id ten .lease t ∈
        naudit ops t ++ List.replicate (leaseAuditEvents .acquire) (.single id ten .lease t)
      rw [ha]; exact List.mem_append_right _ (List.Mem.head _)
    | release =>
      have hev := event_of_emit he'
      subst hev
      show Record.single id ten .lease t ∈
        naudit ops t ++ List.replicate (leaseAuditEvents .release) (.single id ten .lease t)
      rw [hr]; exact List.mem_append_right _ (List.Mem.head _)
    | renew => exact nomatch he'
  | idle => intro he'; exact nomatch he'

end Kiseki.Theorem.BridgeNativeGatewaySemantics
