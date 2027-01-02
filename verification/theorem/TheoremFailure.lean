/-
  `specs/theorem.md` §2, Ax-F: the failure model `F`, over the abstract model.

  Phase 23a. The environment acts through four labels — `crash`, `repair`,
  `kmsLoss`, `loseChunk`. `F` restricts them. How each axiom lands at this
  level of abstraction:

  * F1 (crash-stop / crash-recover, no Byzantine) and F4 (no correlated power
    loss inside a tier's flush window) govern *how* a replica loses durable
    state. In this model their only observable consequence is a decrement of
    a group's durable-copy count, which F2 bounds. They impose nothing
    further here.
  * F2 — fewer than a quorum of voters lose durable state between repairs —
    is `F2` below: a crash never takes a group below as many copies as a
    majority of the voters of that step, nor, while they change, below the
    larger of the two majorities (G78).
  * F3 — fewer fragments lost than the durability strategy tolerates — is
    `F3`: no chunk is lost to a failure.
  * F5 (arbitrary partitions) delays messages; the model has no messages,
    and no safety clause may depend on timing (Ax-S is for (P) only).
  * F6 — failures recur without bound — is why executions are infinite
    traces with no bound on `crash` labels.
  * F7 — tenant KMS loss — is permitted: `kmsLoss` is unrestricted, and the
    clauses exempt it.
-/
import TheoremModel

namespace Kiseki.Theorem

/-- F2: a crash leaves at least as many copies durable as a majority of the voters
    that the group has at that step, and while its voters change at least as many
    as the larger of the two majorities (`Cfg.maj`; what that says of the two sets
    is `Cfg.by_one_meets`). -/
def F2 (E : Exec) : Prop :=
  ∀ t g, E.label t = .crash g → E.cfg.maj t g < (E.sys t).copies g

/-- F3: no chunk is lost to a failure. -/
def F3 (E : Exec) : Prop := ∀ t c, E.label t ≠ .loseChunk c

/-- `E ∈ F`. -/
def InF (E : Exec) : Prop := F2 E ∧ F3 E

end Kiseki.Theorem
