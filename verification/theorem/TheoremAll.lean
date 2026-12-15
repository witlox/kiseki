/-
  Umbrella for the mechanized theorem (`specs/theorem.md`). `verify.sh`
  audits every `#print axioms` line below against {propext, Quot.sound} and
  replays the same declarations through nanoda_bin; the count is pinned to the
  `Kiseki.Theorem.*` entries of `REPLAY_DECLS`.
-/
import TheoremWitness

#print axioms Kiseki.Theorem.reference_satisfies
#print axioms Kiseki.Theorem.witness
