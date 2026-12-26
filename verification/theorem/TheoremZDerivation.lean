/-
  The derivation of clause (Z) from its lemmas.

  The lemmas speak of the system's own decision; the clause speaks of D18.
  `I-Acc4` joins the two, so each line that needs a decision needs it.
-/
import TheoremZLemmas

namespace Kiseki.Theorem

variable {X : AccExec}

theorem clause_Z (h1 : I_Acc1 X) (h2 : I_Acc2 X) (h3 : I_Acc3 X) (h4 : I_Acc4 X)
    (h5 : I_Acc5 X) (h7 : I_Acc7 X) : Z X := by
  have hd : X.decide = X.may :=
    funext fun i => funext fun k => funext fun R => funext fun σ => funext fun N => h4 i k R σ N
  unfold I_Acc2 at h2
  unfold I_Acc3 at h3
  unfold I_Acc5 at h5
  rw [hd] at h2 h3 h5
  exact ⟨h2, h3, h7, h5, h1, policy_narrows X⟩

/-- The (Z) lemmas, bundled. -/
structure ZLemmas (X : AccExec) : Prop where
  Acc1 : I_Acc1 X
  Acc2 : I_Acc2 X
  Acc3 : I_Acc3 X
  Acc4 : I_Acc4 X
  Acc5 : I_Acc5 X
  Acc7 : I_Acc7 X

theorem z_from_lemmas (h : ZLemmas X) : Z X :=
  clause_Z h.Acc1 h.Acc2 h.Acc3 h.Acc4 h.Acc5 h.Acc7

end Kiseki.Theorem
