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
  * F2 — a majority of the voters keeps its durable state between repairs —
    is `F2` below: a crash never takes a group below a majority of the voters
    of that step, nor, while they change, below a majority of the old ones
    (G78).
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

/-- F2: a crash leaves the group a majority of its voters, and while they change a
    majority of each set that the crashed voter was in. While they do not change,
    which seat it had says nothing. -/
def F2 (E : Exec) : Prop :=
  ∀ t g w, E.label t = .crash g w →
    (E.cfg.joint t g = false ∨ w.inNew = true → E.cfg.rf t g / 2 + 1 < (E.sys t).copies g) ∧
    (E.cfg.joint t g = true → w.inOld = true →
      E.cfg.rfOut t g / 2 + 1 < (E.sys t).copiesOut g)

/-- For a group whose voters do not change F2 is what it was before G78. -/
theorem F2_const {E : Exec} (h : ∀ t g, E.cfg.joint t g = false) :
    F2 E ↔ ∀ t g w, E.label t = .crash g w → E.cfg.rf t g / 2 + 1 < (E.sys t).copies g :=
  ⟨fun f t g w hl => (f t g w hl).1 (Or.inl (h t g)),
    fun f t g w hl => ⟨fun _ => f t g w hl, fun hj => by rw [h t g] at hj; cases hj⟩⟩

/-- F3: no chunk is lost to a failure. -/
def F3 (E : Exec) : Prop := ∀ t c, E.label t ≠ .loseChunk c

/-- `E ∈ F`. -/
def InF (E : Exec) : Prop := F2 E ∧ F3 E

end Kiseki.Theorem
