/-
  Kernel ⇒ lemma bridge for the Anneal unit `inplace_audit_retention_kernel`
  (`crates/kiseki-audit/src/audit_retention_kernel.rs`), ADR-009 §3–§5.
  - `I-A8`: **bridged, conditional** (`bridge_I_A8`). The audit group carries out a removal in
    one command, `Ledger::remove`, which asks `horizon_moves` for the horizon and
    `record_may_leave` for what is before it. From the two, with what `Ledger::remove` gives
    them, follow the first, second and fifth part of the lemma: the horizon only advances, it
    advances when it may, and a record leaves without a hold and confirmed.
  What the kernel does not decide is assumed. In `Around`: that 𝒜 says where the horizon is,
  that a receiver keeps what it has, that the clock of a node's absence is right, and that a
  hold or a receiver is set by an event that is recorded. In `MovesByKernel`, about what the
  code gives the kernel, which tests hold and no proof does:
  - `now` is the system's time. The code takes what more than half of the nodes have reached
    (`Ledger::reached_ms`), which is not later unless most clocks are ahead.
  - `lastAway x ≤ away` (`Ledger::heard`, `OfNode::away_ms`), for a deferred class. For the
    others the group's own stream has one horizon for all nodes, in the time at which the
    group took a record, which is not before the event (G55).
  - `retain ≤ kept`. The model has one retention; the code has limits that can change, and
    a lower one counts for later records only (`Since`).
  - the last flag is `auditFull`. The code says so of the tenant that has the most, when all
    that nothing keeps is more than the node's share.
  - `confirmed` means that the receiver has the record, or that the tenant's admin gave it up
    (`LeavesByKernel`). The code takes a segment for confirmed that ended before what the
    receiver confirmed of the node. That this is all it takes stands on tests: the answer says
    up to where it has everything (`fetch.rs`), nothing that comes late is passed over
    (`OfNode::hear_of`), and a receiver confirms what is on its disk.
  The predicates are restated byte-identical under `kernel-bridge-sync` markers.
-/
import TheoremLemmas

namespace Kiseki.Theorem.BridgeAuditRetentionKernel

open Kiseki.Theorem

/-! ## The kernel's predicates (copied from `inplace_audit_retention_kernel/Spec.lean`) -/

-- kernel-bridge-sync: inplace_audit_retention_kernel SatisfiesIA8Horizon
def SatisfiesIA8Horizon (fromMs toMs handedMs awayMs nowMs windowMs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ (fromMs < toMs ∧ toMs ≤ handedMs ∧ awayMs + windowMs ≤ nowMs ∧
    toMs + windowMs ≤ nowMs)

-- kernel-bridge-sync: inplace_audit_retention_kernel SatisfiesIA8Ended
def SatisfiesIA8Ended (toMs nowMs keptMs : Nat) (ok : Bool) : Prop :=
  ok = true ↔ toMs + keptMs ≤ nowMs

-- kernel-bridge-sync: inplace_audit_retention_kernel SatisfiesIA8Leave
def SatisfiesIA8Leave (held hasReceiver confirmed ended deferred over ok : Bool) : Prop :=
  ok = true ↔ (held = false ∧ (hasReceiver = true → confirmed = true) ∧
    (ended = true ∨ (deferred = true ∧ over = true)))

/-- How a horizon moves: only by a command that the kernel admitted. What it is given is what
    the group knows then: the horizon that is there, a time of absence that is not too early,
    and a limit that is not below the tenant's retention. -/
def MovesByKernel (E : Exec) : Prop :=
  ∀ t ten c x, (E.sys (t + 1)).horizon ten c x ≠ (E.sys t).horizon ten c x →
    ∃ handed away kept hasReceiver confirmed ended moves leaves,
      SatisfiesIA8Horizon ((E.sys t).horizon ten c x) ((E.sys (t + 1)).horizon ten c x)
        handed away (E.sys t).now E.cfg.aggWindow moves ∧ moves = true ∧
      SatisfiesIA8Ended ((E.sys (t + 1)).horizon ten c x) (E.sys t).now kept ended ∧
      SatisfiesIA8Leave ((E.sys t).auditHold ten) hasReceiver confirmed ended c.deferred
        ((E.sys t).auditFull ten x) leaves ∧ leaves = true ∧
      (c.deferred = true → (E.sys t).lastAway x ≤ away) ∧ E.cfg.retain ten c ≤ kept

/-- How a record leaves: only as one that the kernel let go, with the hold and the receiver of
    its tenant, and confirmed only if the receiver has it, or the tenant's admin gave it up before. -/
def LeavesByKernel (E : Exec) : Prop :=
  ∀ t, ∀ r ∈ (E.sys t).audit, r ∉ (E.sys (t + 1)).audit →
    ∃ confirmed ended deferred over leaves,
      SatisfiesIA8Leave ((E.sys t).auditHold r.tenant) ((E.sys t).pipeline r.tenant)
        confirmed ended deferred over leaves ∧ leaves = true ∧
      (confirmed = true → r ∈ (E.sys (t + 1)).piped ∨ r ∈ (E.sys t).givenUp)

/-- What the kernel does not decide: the other parts of `A_retention`. -/
def Around (E : Exec) : Prop :=
  (∀ t ten c x, 0 < (E.sys t).horizon ten c x →
    (E.sys t).horizon ten c x ≤ (E.sys t).now ∧
    Record.expired c ten x ((E.sys t).horizon ten c x) ∈ (E.sys t).audit) ∧
  (∀ t ten c x to, Record.expired c ten x to ∈ (E.sys t).audit →
    to ≤ (E.sys t).horizon ten c x) ∧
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

/-- **Bridge to `I_A8`.** -/
theorem bridge_I_A8 (E : Exec) (hm : MovesByKernel E) (hl : LeavesByKernel E) (ha : Around E) :
    I_A8 E := by
  obtain ⟨says, noMore, keeps, clock, away, hold, pipe⟩ := ha
  refine ⟨fun t ten c x => ?_, fun t ten c x hlt => ?_, says, noMore, fun t r hr hr' => ?_,
    keeps, clock, away, hold, pipe⟩
  · cases Nat.decEq ((E.sys (t + 1)).horizon ten c x) ((E.sys t).horizon ten c x) with
    | isTrue h => exact Nat.le_of_eq h.symm
    | isFalse h =>
      obtain ⟨_, _, _, _, _, _, _, _, hk, hok, _⟩ := hm t ten c x h
      exact Nat.le_of_lt (hk.mp hok).1
  · obtain ⟨_, aw, kept, _, _, ended, _, _, hk, hok, he, hlv, hlo, haw, hret⟩ :=
      hm t ten c x (fun h => Nat.lt_irrefl _ (h ▸ hlt))
    obtain ⟨_, _, hawin, hto⟩ := hk.mp hok
    obtain ⟨hheld, _, hwhy⟩ := hlv.mp hlo
    refine ⟨hheld, hto, fun hd => Nat.le_trans (Nat.add_le_add_right (haw hd) _) hawin, ?_⟩
    cases hwhy with
    | inl h => exact Or.inl (Nat.le_trans (Nat.add_le_add_left hret _) (he.mp h))
    | inr h => exact Or.inr h
  · obtain ⟨_, _, _, _, _, hk, hok, hc⟩ := hl t r hr hr'
    obtain ⟨hheld, hconf, _⟩ := hk.mp hok
    exact ⟨hheld, fun hp => hc (hconf hp)⟩

/-- The kernel lets nothing go under a hold, however old or however much it is. -/
theorem nothing_leaves_under_a_hold (hasReceiver confirmed ended deferred over ok : Bool)
    (hk : SatisfiesIA8Leave true hasReceiver confirmed ended deferred over ok) : ok = false := by
  cases ok with
  | false => rfl
  | true => exact absurd (hk.mp rfl).1 (by decide)

end Kiseki.Theorem.BridgeAuditRetentionKernel
