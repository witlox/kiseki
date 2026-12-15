/-
  Phase 23c: the theorem of `specs/theorem.md` as one statement.

  - `kiseki_safety`: any execution whose lemmas hold satisfies every
    safety clause, (N) and `π_adm` included. Symbolic Ax-C is a hypothesis.
  - `reference_satisfies_all`: some execution in F meets every lemma and
    every clause, so the statement is not vacuous. `witness` and
    `n_witness` show that execution acks, reads, prunes, splits, pins,
    records a gap, seals a payload an outsider cannot read, and
    crypto-shreds.

  The failure model is not a hypothesis of `kiseki_safety`, because the
  derivation never uses it. F enters where the lemmas are discharged
  (`reference_lemmas` takes `InF`).

  (P) is stated in `TheoremProgress.lean` and is not proved.
-/
import TheoremNReference
import TheoremRefLemmas
import TheoremProgress

namespace Kiseki.Theorem

/-- The safety clauses of §4 for an execution with its security layer. -/
def Safety (S : SecExec) : Prop :=
  T S.E ∧ O S.E ∧ D S.E ∧ R S.E ∧ I S.E ∧ N S ∧ A S.E ∧ A_adm S

/-- **The theorem, safety half.** -/
theorem kiseki_safety (S : SecExec) (hax : AxCsym S) (hL : SafetyLemmas S.E)
    (hN : NLemmas S) : Safety S :=
  have h := safety_from_lemmas hL
  have hn := n_from_lemmas hax hN
  ⟨h.1, h.2.1, h.2.2.1, h.2.2.2.1, h.2.2.2.2.1, hn.1, h.2.2.2.2.2, hn.2⟩

/-- **Satisfiable.** `refS` is in F, meets symbolic Ax-C and every lemma,
    and so satisfies every safety clause. -/
theorem reference_satisfies_all :
    ∃ S : SecExec, InF S.E ∧ AxCsym S ∧ SafetyLemmas S.E ∧ NLemmas S ∧ Safety S :=
  have hL : SafetyLemmas refS.E := reference_lemmas Witness.reference_W Witness.inF_W rfl
  ⟨refS, Witness.inF_W, refS_ax, hL, ref_NLemmas, kiseki_safety refS refS_ax hL ref_NLemmas⟩

end Kiseki.Theorem
