/-
  Phase 23c: (P), stated and typechecked. **Not proved.**

  §4 (P) is prose, so `theorem-sync.py` has no code lines to match. Each
  definition below quotes the sentence it states.

  The abstract model has no request issuance, so a `ProgExec` adds the
  following to an `Exec`:
  - the requests issued, with the four conditions (P) names;
  - the response each one received, and when;
  - GST;
  - which shards' quorums are reachable (F2);
  - the state of the advisory, telemetry and cache components.

  A *system* is a map from the auxiliary components' behaviour to an
  execution. That lets the last sentence of (P) be a statement and not a
  remark.

  Nothing here is proved, and nothing proves anything from it.
  `theorem.md` §8 says so.
-/
import TheoremClauses

namespace Kiseki.Theorem

inductive ReqKind where
  | write (s : ShardId) (d : Delta)
  | read (r : Read)

/-- A client request. -/
structure Req where
  id : Nat
  kind : ReqKind
  issued : Nat
  wellFormed : Bool
  authorized : Bool
  inQuota : Bool
  inCapacity : Bool

def Req.eligible (q : Req) : Prop :=
  q.wellFormed = true ∧ q.authorized = true ∧ q.inQuota = true ∧ q.inCapacity = true

inductive Resp where
  | acked
  | answered (a : Answer)
  | typedError

/-- What the advisory, telemetry and cache components do at each step:
    healthy, slow, failed. Their behaviour is arbitrary. -/
abbrev AuxTrace := Nat → Nat

structure ProgExec where
  E : Exec
  /-- The requests issued. -/
  reqs : List Req
  /-- The response to request `id`, and when it was given. -/
  resp : Nat → Option (Nat × Resp)
  gst : Nat
  /-- F2: shard `s`'s quorum is reachable at `τ`. -/
  quorum : Nat → ShardId → Bool

def ProgExec.target (X : ProgExec) (q : Req) : ShardId :=
  match q.kind with
  | .write s _ => s
  | .read r => (X.E.sys q.issued).map r.key

/-- `q`'s target quorum is reachable for the `bound` steps after it is issued. -/
def ProgExec.reachable (X : ProgExec) (bound : Nat) (q : Req) : Prop :=
  ∀ τ, q.issued ≤ τ → τ ≤ q.issued + bound → X.quorum τ (X.target q) = true

/-- "Every request completes in bounded time." -/
def P_complete (X : ProgExec) (bound : Nat) : Prop :=
  ∀ q ∈ X.reqs, X.gst ≤ q.issued → ∃ τ r, X.resp q.id = some (τ, r) ∧ τ ≤ q.issued + bound

/-- "A request that is well formed, authorized, within quota and within
    capacity is answered, not rejected: a write is acknowledged, and a read
    returns an answer that (R) permits. A typed error is permitted only when
    one of those conditions fails or the target's quorum is unreachable."
    The answer is the one the execution records, which (R) governs. -/
def P_answered (X : ProgExec) (bound : Nat) : Prop :=
  ∀ q ∈ X.reqs, X.gst ≤ q.issued → q.eligible → X.reachable bound q →
    ∃ τ, τ ≤ q.issued + bound ∧
      match q.kind with
      | .write s d => X.resp q.id = some (τ, .acked) ∧ X.E.ack τ s d
      | .read r => ∃ r' w v, X.E.label τ = .read r' ∧ r'.op = r.op ∧
          r'.answer = .ok w v ∧ X.resp q.id = some (τ, .answered (.ok w v))

/-- "Every quorum-durable intent is incorporated in bounded time: the
    stability watermark advances on a majority, so one slow replica cannot
    stall it." -/
def P_incorporate (X : ProgExec) (bound : Nat) : Prop :=
  ∀ τ s, X.gst ≤ τ → (∀ τ', τ ≤ τ' → τ' ≤ τ + bound → X.quorum τ' s = true) →
    ∀ d ∈ ((X.E.sys τ).shards s).intents,
      ∃ τ', τ' ≤ τ + bound ∧ d.idem ∈ ((X.E.sys τ').shards s).log.map Delta.idem

/-- `I-L4`'s precondition for moving shard `s`'s boundary to `w` at `τ`:
    every consumer is past `w`, and the base is durable and transferable. -/
def L4Ready (E : Exec) (τ : Nat) (s : ShardId) (w : Nat) : Prop :=
  w ≤ ((E.sys τ).shards s).log.length ∧
  (∀ X ∈ (E.sys τ).derived, X.shard = s → w ≤ X.w) ∧
  (∀ p ∈ (E.sys τ).pins, p.shard = s → (E.sys τ).now < p.expiry → w ≤ p.w) ∧
  w ≤ ((E.sys τ).shards s).auditW ∧
  E.cfg.maj τ (.shard s) ≤ (E.sys τ).copies (.shard s) ∧
  ((E.sys τ).shards s).transferable = true

/-- "The GC boundary advances whenever every consumer advances and the base
    meets `I-L4`'s precondition." -/
def P_gc (X : ProgExec) (bound : Nat) : Prop :=
  ∀ τ s w, X.gst ≤ τ → L4Ready X.E τ s w →
    ∃ τ', τ' ≤ τ + bound ∧ w ≤ ((X.E.sys τ').shards s).b

def P_exec (X : ProgExec) (bound : Nat) : Prop :=
  P_complete X bound ∧ P_answered X bound ∧ P_incorporate X bound ∧ P_gc X bound

/-- **(P)** for a system. "No advisory, telemetry or cache component can
    delay the data path" is the order of the quantifiers: one bound serves
    every behaviour of those components. -/
def P (sys : AuxTrace → ProgExec) : Prop :=
  ∃ bound, ∀ aux, P_exec (sys aux) bound

end Kiseki.Theorem
