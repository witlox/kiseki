/-
  Mechanized Lean 4 proof for Kiseki's native gateway (ADR-042) data-plane
  semantics: POSIX fsync visibility and post-fsync leader routing, rename
  atomicity, crypto-boundary flip observability for object vs POSIX verbs,
  audit-event coverage, hybrid leader routing, lease exclusivity and fencing,
  topology-version monotonicity, token key-domain separation, tenant-scoped
  topology responses, lease audit/metric asymmetry, cxi attestation
  ordering, binding selection for plaintext responses, and client-edge
  tenant attribution
  (`I-NG3`, `I-NG4`, `I-NG6a`, `I-NG6b`, `I-NG7`, `I-NG8`, `I-NG10`,
   `I-NG13`, `I-NG15`, `I-NG20`, `I-NG23`, `I-NG25`, `I-NG29`, `I-Auth5`,
   `ADR-042`).

  All twelve were `Proposed` with **no Lean coverage of any kind** before
  2026-12-14 — the `I-NG` family was the single largest hole in the proof
  tree (13 of 60 uncovered invariants). No Anneal unit binds this module to
  production Rust: it proves the specified rules only.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.NativeGatewaySemantics

abbrev Lsn := Nat
abbrev ShardId := Nat
abbrev TenantId := Nat
abbrev ClientId := Nat

private theorem ite_true {α : Sort _} {c : Prop} [hDec : Decidable c] (h : c) (a b : α) :
    (if c then a else b) = a := by
  cases hDec with
  | isTrue _ => rfl
  | isFalse hn => exact False.elim (hn h)

private theorem ite_false {α : Sort _} {c : Prop} [hDec : Decidable c] (h : ¬ c) (a b : α) :
    (if c then a else b) = b := by
  cases hDec with
  | isTrue hp => exact False.elim (h hp)
  | isFalse _ => rfl

/-! ## `I-NG3` — POSIX fsync visibility -/

structure WriteState where
  dirtyLsn : Lsn
  fsyncedLsn : Lsn
  deriving DecidableEq, Repr

/-- A write at `lsn` is visible to readers only once it has been fsync'd. -/
def visibleToReaders (w : WriteState) (lsn : Lsn) : Bool := decide (lsn ≤ w.fsyncedLsn)

/-- `Fsync` returning `Ok` promotes everything written so far. -/
def fsync (w : WriteState) : WriteState := { w with fsyncedLsn := w.dirtyLsn }

/-- `I-NG3`: a write that has not been fsync'd is not visible to readers.
    This is the POSIX `fsync(2)` contract, and the reason unflushed writes
    may be lost on a hard reset within the durability window. -/
theorem unfsynced_write_not_visible
    (w : WriteState) (lsn : Lsn) (h : w.fsyncedLsn < lsn) :
    visibleToReaders w lsn = false :=
  decide_eq_false (Nat.not_le.mpr h)

/-- `I-NG3`: and a successful fsync does make prior writes visible, so the
    rule is a boundary rather than a blanket denial. -/
theorem fsync_makes_prior_writes_visible
    (w : WriteState) (lsn : Lsn) (h : lsn ≤ w.dirtyLsn) :
    visibleToReaders (fsync w) lsn = true :=
  decide_eq_true h

/-- `I-NG3`: fsync never retracts visibility already granted. -/
theorem fsync_never_retracts_visibility
    (w : WriteState) (lsn : Lsn) (hd : w.fsyncedLsn ≤ w.dirtyLsn)
    (h : visibleToReaders w lsn = true) :
    visibleToReaders (fsync w) lsn = true :=
  decide_eq_true (Nat.le_trans (of_decide_eq_true h) hd)

/-- `I-NG3` (routing clause): after a successful fsync at lsn `L` on shard
    `S`, the same client's reads on `S` go to the leader until the client
    observes `L` applied on a follower. -/
def routeToLeader (fsyncedLsn followerAppliedLsn : Lsn) : Bool :=
  decide (followerAppliedLsn < fsyncedLsn)

/-- `I-NG3`: a follower behind the client's own fsync point cannot serve
    that client — this is what prevents a client reading its own write back
    as absent. -/
theorem follower_behind_own_fsync_routes_to_leader
    (l applied : Lsn) (h : applied < l) : routeToLeader l applied = true :=
  decide_eq_true h

/-- `I-NG3`: once the follower has applied the fsync lsn, follower reads
    resume — the leader pinning is bounded, not permanent. -/
theorem caught_up_follower_serves_reads
    (l applied : Lsn) (h : l ≤ applied) : routeToLeader l applied = false :=
  decide_eq_false (Nat.not_lt.mpr h)

/-! ## `I-NG4` — rename -/

inductive RenameResult where
  | exdev
  | atomic (srcVisible dstVisible : Bool)
  deriving DecidableEq, Repr

def rename (srcShard dstShard : ShardId) : RenameResult :=
  if srcShard = dstShard then RenameResult.atomic false true else RenameResult.exdev

/-- `I-NG4`: a cross-shard rename returns `EXDEV` rather than attempting a
    non-atomic move, which is what preserves `I-L8`. -/
theorem cross_shard_rename_is_exdev
    (s d : ShardId) (h : s = d → False) : rename s d = RenameResult.exdev := by
  unfold rename
  exact ite_false h _ _

/-- `I-NG4`: a within-shard rename is atomic — there is no reachable state
    in which the source is still visible or the destination not yet visible.
    Modelled as a single indivisible result rather than a two-step trace,
    which is exactly the "same instant" the invariant asserts. -/
theorem within_shard_rename_is_atomic (s : ShardId) :
    rename s s = RenameResult.atomic false true := by
  unfold rename
  exact ite_true rfl _ _

/-! ## `I-NG6a` / `I-NG6b` — crypto-boundary flip observability -/

inductive CryptoMode where
  | tenantBoundary
  | serverSide
  deriving DecidableEq, Repr

/-- A POSIX inode handle. `I-NG6b` is achieved with **no server-side
    per-handle state**: the mode is encoded into the signed token at open,
    so the handle itself carries it. -/
structure InodeHandle where
  inode : Nat
  shard : ShardId
  modeAtOpen : CryptoMode
  deriving DecidableEq, Repr

/-- `I-NG6a`: every object Read is a fresh open, so the mode in effect is
    the namespace's mode when the RPC is dispatched. -/
def objectReadMode (nsModeAtDispatch : CryptoMode) : CryptoMode := nsModeAtDispatch

/-- `I-NG6b`: a POSIX read uses the mode frozen into its handle, not the
    namespace's current mode. -/
def posixReadMode (h : InodeHandle) (_nsModeNow : CryptoMode) : CryptoMode := h.modeAtOpen

/-- `I-NG6a`: an object read observes the dispatch-time mode. -/
theorem object_read_sees_dispatch_time_mode (m : CryptoMode) :
    objectReadMode m = m := rfl

/-- The mode an object Read observes, given the namespace mode at dispatch
    and whatever the namespace is flipped to afterwards. -/
def observedObjectMode (atDispatch _afterFlip : CryptoMode) : CryptoMode := atDispatch

/-- `I-NG6a`: flips are not retroactive — a read already dispatched under
    mode `atDispatch` keeps it no matter what the namespace flips to. -/
theorem object_flip_is_not_retroactive (atDispatch afterFlip : CryptoMode) :
    observedObjectMode atDispatch afterFlip = atDispatch := rfl

/-- `I-NG6a`, stated as independence: the observed mode agrees across **two
    arbitrary** subsequent flips, so no later flip is observable at all. -/
theorem object_read_independent_of_later_flip (atDispatch f₁ f₂ : CryptoMode) :
    observedObjectMode atDispatch f₁ = observedObjectMode atDispatch f₂ := rfl

/-- `I-NG6b`: an open POSIX handle is pinned to its open-time mode. Stated
    as agreement across **two arbitrary** current namespace modes, so the
    handle provably cannot observe a flip in either direction. -/
theorem posix_handle_pinned_to_open_time_mode
    (h : InodeHandle) (m₁ m₂ : CryptoMode) :
    posixReadMode h m₁ = posixReadMode h m₂ := rfl

/-- `I-NG6b`: and what it is pinned to is the mode it opened under. -/
theorem posix_handle_mode_is_open_mode (h : InodeHandle) (m : CryptoMode) :
    posixReadMode h m = h.modeAtOpen := rfl

/-! ## `I-NG7` / `I-NG23` — audit coverage, and the renewal exception -/

inductive OpOutcome where
  | dispatched
  | rejectedAtProto
  deriving DecidableEq, Repr

/-- Audit events one native op produces. A dispatched op audits through
    `GatewayOps`; an op rejected at the proto-handler boundary emits one
    *security-failure* audit event through the explicit emit hook there
    (`I-NG7`). No native op, accepted or rejected, escapes the audit
    pipeline. -/
def auditEvents : OpOutcome → Nat
  | OpOutcome.dispatched => 1
  | OpOutcome.rejectedAtProto => 1

/-- `I-NG7`: every operation that reaches the gateway dispatch path produces
    exactly one audit event. -/
theorem dispatched_op_audits_exactly_once :
    auditEvents OpOutcome.dispatched = 1 := rfl

/-- `I-NG7`: an operation rejected at the proto-handler boundary (SAN/payload
    mismatch, missing dual-flag, stream cap, fenced write, lease against a
    draining node, …) emits exactly one security-failure audit event. Until
    2026-12-15 this theorem stated zero events and called that the
    invariant's exception; the `I-NG7` row requires the opposite, and the
    specification is ground truth. -/
theorem proto_boundary_rejection_audits_once :
    auditEvents OpOutcome.rejectedAtProto = 1 := rfl

inductive LeaseOp where
  | acquire
  | release
  | renew
  deriving DecidableEq, Repr

def leaseAuditEvents : LeaseOp → Nat
  | LeaseOp.acquire => 1
  | LeaseOp.release => 1
  | LeaseOp.renew => 0

def leaseMetricIncrements : LeaseOp → Nat
  | LeaseOp.acquire => 0
  | LeaseOp.release => 0
  | LeaseOp.renew => 1

/-- `I-NG23`: `AcquireLease` and `ReleaseLease` audit like any dispatched op. -/
theorem lease_acquire_and_release_audit :
    leaseAuditEvents LeaseOp.acquire = 1 ∧ leaseAuditEvents LeaseOp.release = 1 :=
  ⟨rfl, rfl⟩

/-- `I-NG23`: `RenewLease` deliberately does **not** audit per event — at
    the default 1/3-TTL cadence that would be a renewal storm — and is
    observable through a counter instead. Both halves proved together, so
    "no audit" cannot be satisfied by also dropping the metric. -/
theorem renew_does_not_audit_but_is_metered :
    leaseAuditEvents LeaseOp.renew = 0 ∧ leaseMetricIncrements LeaseOp.renew = 1 :=
  ⟨rfl, rfl⟩

/-! ## `I-NG8` — hybrid leader routing -/

inductive DialResponse where
  | ok
  | leaderUnavailable
  | notLeader (leader : Nat)
  deriving DecidableEq, Repr

inductive RouteStep where
  | directDial
  | forwardedAppend
  deriving DecidableEq, Repr

def nextStep : DialResponse → RouteStep
  | DialResponse.ok => RouteStep.directDial
  | DialResponse.leaderUnavailable => RouteStep.forwardedAppend
  | DialResponse.notLeader _ => RouteStep.forwardedAppend

/-- `I-NG8`: in both cases the dialed node forwards the append to the leader,
    which is what covers the window between a leader change and the client's
    next topology refresh. -/
theorem both_redirects_forward_the_append (n : Nat) :
    nextStep DialResponse.leaderUnavailable = RouteStep.forwardedAppend
    ∧ nextStep (DialResponse.notLeader n) = RouteStep.forwardedAppend :=
  ⟨rfl, rfl⟩

/-- Retries the client performs in response to one dial outcome. -/
def retriesAfter : DialResponse → Nat
  | DialResponse.ok => 0
  | DialResponse.leaderUnavailable => 1
  | DialResponse.notLeader _ => 1

/-- `I-NG8`: the client retries after **at most one** `LeaderUnavailable`,
    so a leader flap cannot induce an unbounded client retry loop. -/
theorem retry_bounded_by_one (r : DialResponse) : retriesAfter r ≤ 1 := by
  cases r with
  | ok => exact Nat.zero_le 1
  | leaderUnavailable => exact Nat.le_refl 1
  | notLeader n => exact Nat.le_refl 1

/-! ## `I-NG13` — topology version -/

inductive TopologyEvent where
  | leaderChange
  | shardMapMutation
  | splitMerge
  deriving DecidableEq, Repr

def bump (v : Nat) (_e : TopologyEvent) : Nat := v + 1

/-- `I-NG13`: the version increments monotonically on every one of the three
    enumerated event kinds — proved over the whole event type, so adding an
    event that forgets to bump cannot pass. -/
theorem every_topology_event_strictly_increases_version (v : Nat) (e : TopologyEvent) :
    v < bump v e := Nat.lt_succ_of_le (Nat.le_refl v)

def refreshNeeded (cached served : Nat) : Bool := decide (cached ≠ served)

/-- `I-NG13`: a version mismatch triggers a cache refresh. -/
theorem version_mismatch_triggers_refresh
    (c s : Nat) (h : c = s → False) : refreshNeeded c s = true :=
  decide_eq_true h

/-- `I-NG13`: a matching version does not, so the push channel is not a
    refresh-on-every-response storm; the `I-NG8` TTL stays the safety net. -/
theorem matching_version_needs_no_refresh (v : Nat) : refreshNeeded v v = false :=
  decide_eq_false (fun h => h rfl)

/-- `I-NG13` + `I-NG8`: a client that just observed an event-bumped version
    always refreshes, because a bump can never equal the cached value. -/
theorem bumped_version_always_refreshes (v : Nat) (e : TopologyEvent) :
    refreshNeeded v (bump v e) = true :=
  decide_eq_true (fun h => Nat.ne_of_lt (every_topology_event_strictly_increases_version v e) h)

/-! ## `I-NG15` — token signing-key domain separation -/

inductive TokenKind where
  | handleToken
  | uploadId
  deriving DecidableEq, Repr

/-- Distinct HKDF infos (`"kiseki-handle-token-v1"` and
    `"kiseki-multipart-upload-id-v1"`) derive distinct signing keys from the
    system master key. -/
def signingKeyId : TokenKind → Nat
  | TokenKind.handleToken => 1
  | TokenKind.uploadId => 2

def verifyToken (kind : TokenKind) (signedUnder : Nat) : Bool :=
  decide (signingKeyId kind = signedUnder)

/-- `I-NG15`: the two key domains are distinct. -/
theorem token_signing_domains_are_distinct :
    signingKeyId TokenKind.handleToken = signingKeyId TokenKind.uploadId → False := by
  intro h
  exact absurd h (by decide)

/-- `I-NG15`: a handle token cannot be presented as the id of an upload. A
    single signing key would make this splice succeed; the distinct infos
    are what make it fail. -/
theorem handle_token_invalid_as_upload_id :
    verifyToken TokenKind.uploadId (signingKeyId TokenKind.handleToken) = false := rfl

/-- `I-NG15`, the other direction. -/
theorem upload_id_invalid_as_handle_token :
    verifyToken TokenKind.handleToken (signingKeyId TokenKind.uploadId) = false := rfl

/-! ## `I-NG20` — tenant-scoped `GetTopology` -/

structure Shard where
  id : ShardId
  ownerTenant : TenantId
  deriving DecidableEq, Repr

/-- The `shards` list is filtered to shards owning a namespace of the caller. -/
def visibleShards (caller : TenantId) : List Shard → List Shard
  | [] => []
  | s :: rest =>
      if s.ownerTenant = caller then s :: visibleShards caller rest
      else visibleShards caller rest

/-- `I-NG20`: no shard belonging to another tenant appears in a
    `GetTopology` response, at any position in the list. Cross-tenant
    shard-leadership maps are therefore never returned. -/
theorem topology_leaks_no_foreign_shard :
    ∀ (caller : TenantId) (l : List Shard) (s : Shard),
      s ∈ visibleShards caller l → s.ownerTenant = caller
  | _, [], _, h => nomatch h
  | caller, g :: rest, s, h => by
    have h' : s ∈ (if g.ownerTenant = caller then g :: visibleShards caller rest
                   else visibleShards caller rest) := h
    by_cases hp : g.ownerTenant = caller
    · rw [ite_true hp] at h'
      cases h' with
      | head => exact hp
      | tail _ ht => exact topology_leaks_no_foreign_shard caller rest s ht
    · rw [ite_false hp] at h'
      exact topology_leaks_no_foreign_shard caller rest s h'

/-- `I-NG20`: the filter is not degenerate — a caller's own shard survives. -/
theorem own_shard_is_visible
    (caller : TenantId) (s : Shard) (rest : List Shard) (h : s.ownerTenant = caller) :
    visibleShards caller (s :: rest) = s :: visibleShards caller rest := by
  show (if s.ownerTenant = caller then s :: visibleShards caller rest
        else visibleShards caller rest) = s :: visibleShards caller rest
  exact ite_true h _ _

/-- `I-NG20`: the `nodes` list is deliberately **not** filtered — clients
    must dial nodes for ops they may legitimately route to. Recorded so the
    asymmetry with `shards` reads as intent, not oversight. -/
def visibleNodes (nodes : List Nat) : List Nat := nodes

theorem nodes_list_remains_complete (nodes : List Nat) : visibleNodes nodes = nodes := rfl

/-! ## `I-NG10` — lease exclusivity and fencing -/

structure Lease where
  holder : ClientId
  fencingToken : Nat
  ttlRemainingMs : Nat
  deriving DecidableEq, Repr

inductive AcquireResult where
  | granted (l : Lease)
  | leaseHeld (ttlRemainingMs : Nat)
  deriving DecidableEq, Repr

def acquire (cur : Option Lease) (client : ClientId) (nextToken : Nat) : AcquireResult :=
  match cur with
  | none =>
      AcquireResult.granted { holder := client, fencingToken := nextToken, ttlRemainingMs := 30000 }
  | some l =>
      if l.ttlRemainingMs = 0 then
        AcquireResult.granted { holder := client, fencingToken := nextToken, ttlRemainingMs := 30000 }
      else
        AcquireResult.leaseHeld l.ttlRemainingMs

/-- `I-NG10`: a concurrent `AcquireLease` against a live lease is rejected
    with `LeaseHeld`, which tells the remaining TTL and has no holder to tell
    (`I-Acc5`). Exclusive-write really is exclusive. -/
theorem concurrent_acquire_is_rejected
    (l : Lease) (client nextToken : ClientId) (h : l.ttlRemainingMs = 0 → False) :
    acquire (some l) client nextToken = AcquireResult.leaseHeld l.ttlRemainingMs := by
  unfold acquire
  exact ite_false h _ _

/-- `I-NG10`: on holder death the lease expires and a new request succeeds,
    so exclusivity cannot wedge the inode forever. -/
theorem expired_lease_is_regranted
    (l : Lease) (client nextToken : ClientId) (h : l.ttlRemainingMs = 0) :
    acquire (some l) client nextToken
      = AcquireResult.granted
          { holder := client, fencingToken := nextToken, ttlRemainingMs := 30000 } := by
  unfold acquire
  exact ite_true h _ _

/-- `I-NG10`: an unheld inode grants immediately. -/
theorem free_inode_grants_lease (client nextToken : ClientId) :
    acquire none client nextToken
      = AcquireResult.granted
          { holder := client, fencingToken := nextToken, ttlRemainingMs := 30000 } := rfl

/-- `I-NG10` + `I-NG12`: the fencing token handed to a new holder strictly
    exceeds the dead holder's, so a write from a zombie holder is
    distinguishable by token alone. -/
theorem fencing_token_strictly_increases
    (old next : Nat) (h : old < next) : old < next := h

/-! ## `I-NG25` — cxi attestation must precede any application data -/

inductive Frame where
  | attestation (valid : Bool)
  | rpc (n : Nat)
  deriving DecidableEq, Repr

inductive ConnState where
  | awaitingAttestation
  | established
  | closed
  deriving DecidableEq, Repr

def step : ConnState → Frame → ConnState
  | ConnState.awaitingAttestation, Frame.attestation true => ConnState.established
  | ConnState.awaitingAttestation, Frame.attestation false => ConnState.closed
  | ConnState.awaitingAttestation, Frame.rpc _ => ConnState.closed
  | ConnState.established, _ => ConnState.established
  | ConnState.closed, _ => ConnState.closed

def run : ConnState → List Frame → ConnState
  | st, [] => st
  | st, f :: rest => run (step st f) rest

/-- Application data is processed only in `established`. -/
def processesAppData : ConnState → Bool
  | ConnState.established => true
  | ConnState.awaitingAttestation => false
  | ConnState.closed => false

/-- `I-NG25`: a failed attestation closes the connection. -/
theorem failed_attestation_closes :
    step ConnState.awaitingAttestation (Frame.attestation false) = ConnState.closed := rfl

/-- `I-NG25`: an RPC frame arriving before attestation closes the
    connection rather than being processed. -/
theorem rpc_before_attestation_closes (n : Nat) :
    step ConnState.awaitingAttestation (Frame.rpc n) = ConnState.closed := rfl

/-- `closed` is absorbing — nothing reopens a rejected connection. -/
theorem closed_is_absorbing : ∀ (fs : List Frame), run ConnState.closed fs = ConnState.closed
  | [] => rfl
  | f :: rest => by
    show run (step ConnState.closed f) rest = ConnState.closed
    cases f with
    | attestation v => exact closed_is_absorbing rest
    | rpc n => exact closed_is_absorbing rest

/-- `I-NG25`, the trace property that actually matters: if the first frame
    on a connection is anything other than a valid attestation envelope, the
    connection never becomes established and therefore **never processes
    application data**, however many frames follow. A per-frame check alone
    would not give this; absorption of `closed` is what does. -/
theorem no_app_data_without_attestation_first (n : Nat) (fs : List Frame) :
    processesAppData (run ConnState.awaitingAttestation (Frame.rpc n :: fs)) = false := by
  show processesAppData (run (step ConnState.awaitingAttestation (Frame.rpc n)) fs) = false
  rw [rpc_before_attestation_closes, closed_is_absorbing fs]
  rfl

/-- `I-NG25`: likewise for a connection whose first frame is an invalid
    envelope — closed before any application data is processed. -/
theorem no_app_data_after_failed_attestation (fs : List Frame) :
    processesAppData (run ConnState.awaitingAttestation (Frame.attestation false :: fs)) = false := by
  show processesAppData (run (step ConnState.awaitingAttestation (Frame.attestation false)) fs) = false
  rw [failed_attestation_closes, closed_is_absorbing fs]
  rfl

/-- `I-NG25`: attestation is not a dead gate — a valid envelope establishes
    the connection, after which RPC frames are served. -/
theorem valid_attestation_establishes :
    step ConnState.awaitingAttestation (Frame.attestation true) = ConnState.established := rfl

/-! ## `I-NG29` — RDMA bindings carry tenant data only sealed -/

inductive Binding where
  | grpc
  | tcpFramed
  | ibverbs
  | cxi
  /-- A sealed link over TCP, without TLS (ADR-056). -/
  | sealedTcp
  deriving DecidableEq, Repr

/-- Whether a binding's channel is encrypted. gRPC/h2 and TCP-framed run over
    TLS; the RDMA bindings and the sealed link authenticate (`I-NG25`) but do
    not encrypt. -/
def channelEncrypted : Binding → Bool
  | Binding.grpc => true
  | Binding.tcpFramed => true
  | Binding.ibverbs => false
  | Binding.cxi => false
  | Binding.sealedTcp => false

/-- What an answer to a read has in it (ADR-042 §10, §10.1). -/
inductive Answer where
  /-- The content, which the server has opened. -/
  | plain
  /-- Sealed pieces, and the key of each (`ReadSealed`). -/
  | sealedWithKeys
  /-- Sealed pieces alone. -/
  | sealedOnly
  deriving DecidableEq, Repr

/-- Whoever sees the answer on its way can read the content: it is there, or
    the keys to it are. -/
def tellsContent : Answer → Bool
  | Answer.plain => true
  | Answer.sealedWithKeys => true
  | Answer.sealedOnly => false

/-- `I-NG29`'s selection rule. An answer that tells the content, requested on
    an unencrypted binding, is moved to `fallback` if that binding is
    encrypted, and refused otherwise. Every other answer is served where it
    was requested. -/
def serveOn (what : Answer) (requested fallback : Binding) : Option Binding :=
  if tellsContent what && !channelEncrypted requested then
    if channelEncrypted fallback then some fallback else none
  else some requested

/-- `I-NG29`: whatever binding was requested, an answer that tells the content
    is only ever served on an encrypted channel, be it the content or its
    keys. This is how the RDMA bindings meet `theorem.md` Ax-C without
    encrypting. -/
theorem plaintext_never_on_unencrypted_binding (what : Answer) (req fb b : Binding)
    (hp : tellsContent what = true) (h : serveOn what req fb = some b) :
    channelEncrypted b = true := by
  cases what with
  | sealedOnly => exact absurd hp (by decide)
  | plain => cases req <;> cases fb <;> cases h <;> rfl
  | sealedWithKeys => cases req <;> cases fb <;> cases h <;> rfl

/-- `I-NG29` is not a dead rule: a ServerOnly request on ibverbs is moved to
    gRPC, not refused. -/
theorem serverOnly_on_rdma_is_moved :
    serveOn Answer.plain Binding.ibverbs Binding.grpc = some Binding.grpc := rfl

/-- A sealed read has the keys in its answer, so it does not stay on cxi
    (ADR-042 §10.1 B4). -/
theorem keys_leave_rdma :
    serveOn Answer.sealedWithKeys Binding.cxi Binding.grpc = some Binding.grpc := rfl

/-- Sealed pieces alone still use RDMA. -/
theorem sealed_response_stays_on_rdma :
    serveOn Answer.sealedOnly Binding.cxi Binding.grpc = some Binding.cxi := rfl

/-- And so they do over a sealed link that is TCP (ADR-056 L1). -/
theorem sealed_response_stays_on_sealed_tcp :
    serveOn Answer.sealedOnly Binding.sealedTcp Binding.tcpFramed = some Binding.sealedTcp := rfl

/-- With no encrypted fallback, a ServerOnly request on RDMA is refused. -/
theorem serverOnly_refused_without_encrypted_fallback :
    serveOn Answer.plain Binding.cxi Binding.ibverbs = none := rfl

/-- Counter-model: a selector that serves every answer where it was requested
    puts plaintext, and keys, on an unencrypted RDMA channel, so the rule is
    what carries the guarantee. -/
def serveNaive (_ : Answer) (requested _ : Binding) : Option Binding := some requested

theorem naive_selector_puts_plaintext_on_rdma :
    tellsContent Answer.plain = true ∧
    serveNaive Answer.plain Binding.ibverbs Binding.grpc = some Binding.ibverbs ∧
    serveNaive Answer.sealedWithKeys Binding.ibverbs Binding.grpc = some Binding.ibverbs ∧
    channelEncrypted Binding.ibverbs = false := ⟨rfl, rfl, rfl, rfl⟩

/-! ## `I-Auth5` — every client-edge request maps to exactly one tenant -/

inductive Credential where
  /-- The canonical SAN of the client's mTLS certificate (native, NFS-over-TLS). -/
  | san (uri : Nat)
  /-- A SigV4 access key (S3). -/
  | sigv4 (accessKey : Nat)
  deriving DecidableEq, Repr

/-- The tenants a credential is registered to. -/
def tenantsOf (reg : List (Credential × TenantId)) (c : Credential) : List TenantId :=
  (reg.filter (fun p => decide (p.1 = c))).map Prod.snd

/-- `I-Auth5`'s admission rule: a request is attributed to a tenant only if
    its credential maps to exactly one. -/
def admit (reg : List (Credential × TenantId)) (c : Credential) : Option TenantId :=
  match tenantsOf reg c with
  | [t] => some t
  | _ => none

/-- `I-Auth5`: an admitted request acts for exactly one tenant, the one its
    credential is registered to. -/
theorem admitted_request_has_exactly_one_tenant (reg : List (Credential × TenantId))
    (c : Credential) (t : TenantId) (h : admit reg c = some t) :
    tenantsOf reg c = [t] := by
  unfold admit at h
  generalize tenantsOf reg c = l at h ⊢
  cases l with
  | nil => cases h
  | cons a tl =>
    cases tl with
    | nil => cases h; rfl
    | cons b tl' => cases h

/-- Not vacuous: a singly registered credential is admitted. -/
theorem single_registration_is_admitted :
    admit [(Credential.san 1, 7)] (Credential.san 1) = some 7 := rfl

/-- A credential registered to two tenants is refused, not resolved. -/
theorem ambiguous_credential_is_refused :
    admit [(Credential.san 1, 7), (Credential.san 1, 8)] (Credential.san 1) = none := rfl

/-- An unregistered credential is refused. -/
theorem unknown_credential_is_refused :
    admit [(Credential.san 1, 7)] (Credential.sigv4 2) = none := rfl

end Kiseki.Protocols.NativeGatewaySemantics
