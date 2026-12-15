/-
  Mechanized Lean 4 proof for Kiseki's boot sequencing and device-placement
  preconditions: inventory freshness bounds, the "no fjall open before
  policy" boot order and its RaftLog exemption, Strict-mode start failure,
  derivation observability, fjall path-move safety, and the metadata-pool
  role requirement
  (`I-DI1`, `I-DI3`, `I-DI5`, `I-DI13`, `I-CP-Move`, `I-SF8`,
   `ADR-049`, `ADR-030`).

  These six are the `I-DI` / placement invariants that
  `DeviceInventoryBudgets.lean` (retired 2026-12-15) deliberately left out, plus the two rows
  (`I-CP-Move`, `I-SF8`) promoted on 2026-12-14. All were `Proposed` with no
  Lean coverage of any kind. No Anneal unit binds this module to production
  Rust: it proves the specified rules only.

  Note on `I-CP-Move`: the ID breaks the family-prefix convention — it is an
  `I-CP` row owned by ADR-049, not ADR-040. It is modelled here rather than
  with the other `I-CP` rows for that reason.

  Verified with Lean 4.35.0 (`0 sorry`, standard axioms only).
-/

namespace Kiseki.Protocols.BootOrderAndPlacement

abbrev Millis := Nat
abbrev PathId := Nat
abbrev Bytes := Nat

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

/-! ## `I-DI1` — inventory freshness -/

def refreshIntervalMs : Millis := 60000
def catalogApplyToleranceMs : Millis := 30000

/-- The bound is derived, not a magic constant: one refresh interval plus
    the catalog-apply tolerance. -/
def freshnessBoundMs : Millis := refreshIntervalMs + catalogApplyToleranceMs

def isFresh (ageMs : Millis) : Bool := decide (ageMs ≤ freshnessBoundMs)

/-- `I-DI1`: the 90 s bound is exactly 60 s refresh + 30 s tolerance.
    Recorded as a theorem so the two halves cannot drift apart from the
    total in a later edit. -/
theorem freshness_bound_is_refresh_plus_tolerance : freshnessBoundMs = 90000 := rfl

/-- `I-DI1`: inventory no older than the bound is fresh. -/
theorem within_bound_is_fresh (age : Millis) (h : age ≤ freshnessBoundMs) :
    isFresh age = true := decide_eq_true h

/-- `I-DI1`: anything older is detected as stale — the bound is enforced,
    not merely documented. -/
theorem beyond_bound_is_stale (age : Millis) (h : freshnessBoundMs < age) :
    isFresh age = false := decide_eq_false (Nat.not_le.mpr h)

/-- `I-DI1`: a node refreshing on schedule is always fresh, with the whole
    catalog-apply tolerance still in hand. This is why the tolerance term
    exists: without it an on-time refresh would sit exactly on the boundary. -/
theorem on_schedule_refresh_is_fresh (age : Millis) (h : age ≤ refreshIntervalMs) :
    isFresh age = true :=
  decide_eq_true (Nat.le_trans h (Nat.le_add_right refreshIntervalMs catalogApplyToleranceMs))

/-! ## `I-DI3` — no catalog-governed fjall open before policy is read -/

inductive StoreKind where
  /-- Exempt by ADR-049 §D9: the RaftLog must open before a catalog exists
      at all, so requiring it to wait would deadlock boot. -/
  | raftLog
  | catalogGoverned
  deriving DecidableEq, Repr

inductive BootPhase where
  | preCatalog
  | policyRead
  deriving DecidableEq, Repr

def mayOpen : BootPhase → StoreKind → Bool
  | BootPhase.preCatalog, StoreKind.raftLog => true
  | BootPhase.preCatalog, StoreKind.catalogGoverned => false
  | BootPhase.policyRead, StoreKind.raftLog => true
  | BootPhase.policyRead, StoreKind.catalogGoverned => true

/-- `I-DI3`: a catalog-governed store cannot be opened before the catalog
    policy has been read. -/
theorem catalog_store_cannot_open_before_policy :
    mayOpen BootPhase.preCatalog StoreKind.catalogGoverned = false := rfl

/-- `I-DI3` (ADR-049 §D9 amendment): the RaftLog is exempt. Recorded as a
    theorem because an unexempted reading of `I-DI3` would deadlock boot —
    the catalog lives behind Raft. -/
theorem raft_log_is_exempt_from_boot_order :
    mayOpen BootPhase.preCatalog StoreKind.raftLog = true := rfl

/-- `I-DI3`: after policy is read, every store kind may open, so the rule is
    an ordering constraint and not a permanent prohibition. -/
theorem after_policy_every_store_may_open (k : StoreKind) :
    mayOpen BootPhase.policyRead k = true := by cases k <;> rfl

inductive BootStep where
  | readPolicy
  | openStore (k : StoreKind)
  deriving DecidableEq, Repr

/-- A boot sequence is admissible when every open it performs is permitted
    in the phase it occurs in. -/
def runBoot : BootPhase → List BootStep → Bool
  | _, [] => true
  | _, BootStep.readPolicy :: rest => runBoot BootPhase.policyRead rest
  | ph, BootStep.openStore k :: rest => mayOpen ph k && runBoot ph rest

/-- `I-DI3`, as a trace property: a boot that opens a catalog-governed store
    before reading policy is rejected, whatever it does afterwards. A
    per-call check alone would not give this — the sequencing in
    `runtime::start` is what the invariant actually constrains. -/
theorem boot_opening_catalog_store_first_is_rejected (rest : List BootStep) :
    runBoot BootPhase.preCatalog (BootStep.openStore StoreKind.catalogGoverned :: rest)
      = false := by
  show (mayOpen BootPhase.preCatalog StoreKind.catalogGoverned
          && runBoot BootPhase.preCatalog rest) = false
  rw [catalog_store_cannot_open_before_policy, Bool.false_and]

/-- `I-DI3`: the correct order is admissible — policy first, then any store. -/
theorem policy_then_open_is_admissible (k : StoreKind) :
    runBoot BootPhase.preCatalog [BootStep.readPolicy, BootStep.openStore k] = true := by
  show runBoot BootPhase.policyRead [BootStep.openStore k] = true
  show (mayOpen BootPhase.policyRead k && runBoot BootPhase.policyRead []) = true
  rw [after_policy_every_store_may_open k]
  rfl

/-! ## `I-DI5` — Strict mode fails the node, loudly -/

inductive PolicyMode where
  | strict
  | bestEffort
  deriving DecidableEq, Repr

inductive StartOutcome where
  | started
  | failedToStart
  deriving DecidableEq, Repr

def startNode : PolicyMode → Bool → StartOutcome
  | PolicyMode.strict, false => StartOutcome.failedToStart
  | PolicyMode.strict, true => StartOutcome.started
  | PolicyMode.bestEffort, _ => StartOutcome.started

/-- `I-DI5`: under Strict mode a node with no matching device fails to
    start. It does not start degraded and it does not start silently. -/
theorem strict_without_matching_device_fails_to_start :
    startNode PolicyMode.strict false = StartOutcome.failedToStart := rfl

/-- `I-DI5`: BestEffort starts anyway — the asymmetry between the modes is
    the whole point of having them. -/
theorem best_effort_starts_without_matching_device :
    startNode PolicyMode.bestEffort false = StartOutcome.started := rfl

/-- `I-DI5`: Strict is not a blanket refusal — with a matching device the
    node starts. -/
theorem strict_with_matching_device_starts :
    startNode PolicyMode.strict true = StartOutcome.started := rfl

/-- What the `error!` record must carry, per `I-DI5`. -/
structure FailureRecord where
  namesPolicy : Bool
  namesInventory : Bool
  namesTierName : Bool
  deriving DecidableEq, Repr

def strictFailureRecord : FailureRecord :=
  { namesPolicy := true, namesInventory := true, namesTierName := true }

/-- `I-DI5`: the failure record names the policy, the inventory and the tier
    name — all three, so the operator can tell *which* tier could not be
    resolved and against what. -/
theorem strict_failure_record_names_all_three :
    strictFailureRecord.namesPolicy = true
    ∧ strictFailureRecord.namesInventory = true
    ∧ strictFailureRecord.namesTierName = true := ⟨rfl, rfl, rfl⟩

/-! ## `I-DI13` — the derivation must be readable back -/

structure Derivation where
  intervalMs : Millis
  budgetMs : Millis
  storeCount : Nat
  mediaClass : Nat
  deriving DecidableEq, Repr

/-- What is logged at boot and exported per tier. -/
def exported (d : Derivation) : Derivation := d

/-- `I-DI13`: the export is injective, so two different derivations can
    never look alike through it. This is the invariant's actual content —
    "a derived value that cannot be read back is indistinguishable from the
    constant it replaced". An export that collapsed any two derivations
    would fail this. -/
theorem distinct_derivations_stay_distinguishable
    (d₁ d₂ : Derivation) (h : exported d₁ = exported d₂) : d₁ = d₂ := h

/-- `I-DI13`: and all four components survive the export individually, so
    the interval cannot be published without the budget it came from. -/
theorem export_carries_all_four_components (d : Derivation) :
    (exported d).intervalMs = d.intervalMs
    ∧ (exported d).budgetMs = d.budgetMs
    ∧ (exported d).storeCount = d.storeCount
    ∧ (exported d).mediaClass = d.mediaClass := ⟨rfl, rfl, rfl, rfl⟩

/-! ## `I-CP-Move` — fjall path-move safety -/

/-- The prior resolved path recorded in `kiseki-tier-paths.json`. -/
structure TierPaths where
  priorPath : PathId
  priorNonEmpty : Bool
  deriving DecidableEq, Repr

def mayOpenAtNewPath (recorded : TierPaths) (newPath : PathId) : Bool :=
  if recorded.priorPath = newPath then true else !recorded.priorNonEmpty

/-- `I-CP-Move`: a keyspace must not be opened at a new resolved path while
    a non-empty keyspace still exists at the prior path. Without this a
    policy change silently strands committed deltas, breaking ADR-040's
    `I-CP1` close-to-open consistency. -/
theorem cannot_move_while_prior_path_nonempty
    (recorded : TierPaths) (newPath : PathId)
    (hNonEmpty : recorded.priorNonEmpty = true)
    (hMoved : recorded.priorPath = newPath → False) :
    mayOpenAtNewPath recorded newPath = false := by
  unfold mayOpenAtNewPath
  rw [ite_false hMoved]
  rw [hNonEmpty]
  rfl

/-- `I-CP-Move`: once the prior path is drained the move is permitted, so
    the rule blocks unsafe moves rather than all moves. -/
theorem may_move_once_prior_path_drained
    (recorded : TierPaths) (newPath : PathId)
    (hEmpty : recorded.priorNonEmpty = false) :
    mayOpenAtNewPath recorded newPath = true := by
  unfold mayOpenAtNewPath
  by_cases hp : recorded.priorPath = newPath
  · rw [ite_true hp]
  · rw [ite_false hp, hEmpty]; rfl

/-- `I-CP-Move`: reopening at the *same* resolved path is always allowed —
    an ordinary restart is not a path move and must not be blocked by a
    non-empty keyspace. -/
theorem reopening_same_path_is_always_allowed (recorded : TierPaths) :
    mayOpenAtNewPath recorded recorded.priorPath = true := by
  unfold mayOpenAtNewPath
  exact ite_true rfl _ _

/-! ## `I-SF8` — the metadata-pool role requirement -/

inductive ClusterWarning where
  | healthy
  | persistentError
  deriving DecidableEq, Repr

def metadataRoleWarning (metadataDeviceCount : Nat) : ClusterWarning :=
  if metadataDeviceCount = 0 then ClusterWarning.persistentError else ClusterWarning.healthy

structure NodeMetadataCapacity where
  usedBytes : Bytes
  hardLimitBytes : Bytes
  deriving DecidableEq, Repr

/-- The escalation from warning to write-refusal. -/
def refusesInlineWrites (c : NodeMetadataCapacity) : Bool :=
  decide (c.hardLimitBytes < c.usedBytes)

/-- `I-SF8`: a deployment with no metadata-pool device raises a persistent
    ERROR-level cluster warning rather than starting quietly. -/
theorem no_metadata_device_raises_persistent_error :
    metadataRoleWarning 0 = ClusterWarning.persistentError := rfl

/-- `I-SF8`: one device is enough to clear the warning. -/
theorem one_metadata_device_clears_the_warning (n : Nat) :
    metadataRoleWarning (n + 1) = ClusterWarning.healthy := by
  unfold metadataRoleWarning
  exact ite_false (fun h => Nat.noConfusion h) _ _

/-- `I-SF8`: the escalation fires — past the hard limit on any voter the
    inline path refuses writes and drops to the floor. -/
theorem over_hard_limit_refuses_inline_writes
    (c : NodeMetadataCapacity) (h : c.hardLimitBytes < c.usedBytes) :
    refusesInlineWrites c = true := decide_eq_true h

/-- `I-SF8`: and within the hard limit the inline path keeps working, so
    the escalation is a bound rather than a standing refusal. -/
theorem within_hard_limit_accepts_inline_writes
    (c : NodeMetadataCapacity) (h : c.usedBytes ≤ c.hardLimitBytes) :
    refusesInlineWrites c = false := decide_eq_false (Nat.not_lt.mpr h)

end Kiseki.Protocols.BootOrderAndPlacement
