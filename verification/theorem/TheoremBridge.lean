/-
  Phase 23b, rule 6: the base the protocol-module bridges build on.

  A **bridge** maps a protocol module's model into the abstract model and
  proves, *from the module's own theorems*, an abstract lemma (or a
  conjunct of one) for the mapped execution. A bridge that re-proves the
  lemma without using the module's results does not earn the module its
  place.

  A **Π-module** stays only if it proves its rule falsifies no clause.
  `policy_falsifies_no_clause` is the general form for a rule that acts as
  an extra guard on the reference system's steps — admission, quota,
  placement or ordering of work: whatever the guard, the guarded system's
  executions in `F` satisfy (T)(O)(D)(R)(I)(A). A Π bridge instantiates the
  guard with the module's decision function.
-/
import TheoremRefLemmas

namespace Kiseki.Theorem

/-- An execution of the reference system in which every step additionally
    satisfies a policy guard `Q`. -/
def GuardedReference (Q : Nat → Sys → Label → Prop) (E : Exec) : Prop :=
  E.sys 0 = sys0 E.cfg ∧
    (∀ t, enabled E.cfg t (E.sys t) (E.label t) ∧ Q t (E.sys t) (E.label t) ∧
      E.sys (t + 1) = rstep E.cfg t (E.sys t) (E.label t)) ∧
    A_first E ∧ VotersByLabel E

theorem GuardedReference.reference {Q : Nat → Sys → Label → Prop} {E : Exec}
    (h : GuardedReference Q E) : Reference E :=
  ⟨h.1, fun t => ⟨(h.2.1 t).1, (h.2.1 t).2.2⟩, h.2.2⟩

/-- **A policy that only restricts which steps happen falsifies no clause.**
    For any guard `Q`, every guarded reference execution in `F` (with the
    tenant export the tenant filter) satisfies every safety lemma, hence
    every safety clause. -/
theorem policy_falsifies_no_clause (Q : Nat → Sys → Label → Prop) {E : Exec}
    (hG : GuardedReference Q E) (hF : InF E) (hX : E.cfg.tenantExport = exportFor) :
    SafetyLemmas E ∧ SafetyTODRIA E :=
  ⟨reference_lemmas hG.reference hF hX, reference_satisfies_via_lemmas hG.reference hF hX⟩

end Kiseki.Theorem
