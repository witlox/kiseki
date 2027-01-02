# State of the project: where to read it

This file holds no figures. They were copied here once, and were wrong within weeks.

| Question | Where | Checked by |
|---|---|---|
| What is true today, and how many of what | [`CLAUDE.md`](../../CLAUDE.md), with the command beside each figure | you, with that command |
| Is each safety lemma built, and is there a test that notices when it is gone | [`enforcement-map.md`](../architecture/enforcement-map.md), one row for each lemma | `python3 verification/lemma-obligations.py` |
| Is each proven function in a program that we ship | | `make linked-kernels` |
| What is specified and not built | scenarios with `@deferred-feature`, each with the reason | `git grep -c @deferred-feature specs/features` |
| What is being done, and what is left | [`enforcement-parity.md`](../implementation/enforcement-parity.md): Phase 31, and "Backlog" at its end | |
| What is known to be broken | [`specs/escalations/`](../escalations/): the Status line of each file, and the open issues on GitHub | |

**Checkpoint: 2027-01-02.** The project is baselined.

The sweeps of April and May 2026 (`SWEEP.md`, `bdd-depth-audit.md`, `gaps.md` and others) were here.
They judged the tests of that time, most of which have been replaced. `git log -- specs/fidelity` has them.
