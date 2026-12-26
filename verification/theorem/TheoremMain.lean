/-
  Phase 23c: the theorem of `specs/theorem.md` as one statement.

  - `kiseki_safety`: any execution whose lemmas hold satisfies every
    safety clause, (N) and `π_adm` included. Symbolic Ax-C is a hypothesis.
  - `reference_satisfies_all`: some execution in F meets every lemma and
    every clause, so the statement is not vacuous. `witness`, `n_witness`
    and `z_witness` show that execution acks, reads, prunes, splits, pins,
    records a gap, seals a payload an outsider cannot read, refuses an
    identity what another one is shown, and crypto-shreds.

  The failure model is not a hypothesis of `kiseki_safety`, because the
  derivation never uses it. F enters where the lemmas are discharged
  (`reference_lemmas` takes `InF`).

  (P) is stated in `TheoremProgress.lean` and is not proved.
-/
import TheoremZReference
import TheoremRefLemmas
import TheoremProgress

namespace Kiseki.Theorem

/-- The safety clauses of §4 for an execution with its security and access
    layers. -/
def Safety (X : AccExec) : Prop :=
  T X.E ∧ O X.E ∧ D X.E ∧ R X.E ∧ I X.E ∧ N X.S ∧ A X.E ∧ A_adm X.S ∧ Z X

/-- **The theorem, safety half.** -/
theorem kiseki_safety (X : AccExec) (hax : AxCsym X.S) (hL : SafetyLemmas X.E)
    (hN : NLemmas X.S) (hZ : ZLemmas X) : Safety X :=
  have h := safety_from_lemmas hL
  have hn := n_from_lemmas hax hN
  ⟨h.1, h.2.1, h.2.2.1, h.2.2.2.1, h.2.2.2.2.1, hn.1, h.2.2.2.2.2, hn.2, z_from_lemmas hZ⟩

/-- **Satisfiable.** `refX` is in F, meets symbolic Ax-C and every lemma,
    and so satisfies every safety clause. -/
theorem reference_satisfies_all :
    ∃ X : AccExec, InF X.E ∧ AxCsym X.S ∧ SafetyLemmas X.E ∧ NLemmas X.S ∧ ZLemmas X ∧
      Safety X :=
  have hL : SafetyLemmas refX.E := reference_lemmas Witness.reference_W Witness.inF_W rfl
  ⟨refX, Witness.inF_W, refS_ax, hL, ref_NLemmas, ref_ZLemmas,
    kiseki_safety refX refS_ax hL ref_NLemmas ref_ZLemmas⟩

end Kiseki.Theorem
