# The proof gates cannot block a merge

**Status** (2027-01-02): **closed.** The ruleset `main-2` has 13 required checks, the
Lean job and the proof gates among them.

**Earlier status** (triaged 2026-12-15 against `specs/theorem.md`, from this file's own text; not re-verified against code): **open** — process and CI policy; no theorem clause, but it is why no proven lemma is gate-enforced.

**Date**: 2026-12-13
**From**: implementer (enforcement-parity, Phase 22a)
**To**: architect, repository owner
**Severity**: High. No production defect. The defect is that this
programme's own detection layer is advisory — every gate it has built,
including the two added this week, is unable to stop a merge.

This is the programme's thesis applied to its own CI. `a proven rule is
not an enforced rule` has a sibling: **a gate that runs is not a gate
that gates.** Found while diagnosing why PR #306 (docs-only) would not
merge.

---

## 1. What gates today

`main` has no branch protection. It has two rulesets. `main-1` forbids
deletion and non-fast-forward. `main-2` requires linear history and
**five status checks**:

| Required context | Workflow |
|---|---|
| `Format` | ci.yml |
| `Clippy` | ci.yml |
| `Cargo Deny` | ci.yml |
| `Unit Tests (Tier 1 fast)` | ci.yml |
| `BDD @smoke (Tier 1 fast)` | ci.yml |

`main-2` was created **2026-09-15**. `strict_required_status_checks_policy`
is true; `do_not_enforce_on_create` is true.

## 2. What does not gate

The repository defines **27** job-level check contexts across 7
workflows. `release.yml` (8 jobs) is `workflow_dispatch`-only and
`bdd.yml` (2) is push-to-main plus nightly, so neither can ever be a PR
check — correctly, they are Tier 2 and Tier 3.

On a PR touching `crates/`, **14** contexts report: `ci.yml`'s 7,
`formal-verification.yml`'s 6, and `dependabot` (which runs on every PR
and skips unless the actor is dependabot). `feature-matrix` adds one more
if `Cargo.toml`, `Cargo.lock`, `**/build.rs` or `.cargo/**` changed.

**Five gate.** The eight substantive ones that do not:

| Job | Workflow | What lands unnoticed if it fails |
|---|---|---|
| `Proto Coverage` | ci.yml | a proto field with no generated binding |
| `Architecture Check` | ci.yml | an ADR-027 dependency-direction violation |
| `Lean 4 + Anneal Formal Proofs (24 MIR Units + 5 Protocol Models)` | formal-verification.yml | **a broken proof, a `sorry`, a tainted receipt** |
| `Verified Kernel Functions Are Reachable` | formal-verification.yml | a new orphaned kernel predicate |
| `Proof Claims Match The Specs` | formal-verification.yml | an invariant attributed to a predicate that does not mention it |
| `BDD Steps Are Reachable From A Scenario` | formal-verification.yml | a step definition no scenario binds |
| `BDD Then Steps Do Not Write What They Assert` | formal-verification.yml | a step that fabricates its own evidence |
| `Proof Sources Match Their Receipts` | formal-verification.yml | a kernel edited without regenerating its receipt |

**Every proof gate in this repository is advisory.** The 24 Anneal units
and 5 protocol models — the thing the root `CLAUDE.md` leads with — cannot
block a merge. Neither can `self-witnessing-steps`, added two days ago in
#305 and described there as a hard-zero gate. It is a hard zero that
stops nothing.

The merge gate is: formatting, lints, dependency licences, fast unit
tests, and the BDD smoke subset.

## 3. The path-filter deadlock (fixed in #307)

A required status check that is path-filtered out of a PR does not pass by
default. It never reports, so GitHub holds it at `Expected` and the PR
sits at `mergeStateStatus=BLOCKED` with nothing to fix and nothing to
re-run.

`ci.yml`'s `pull_request` trigger carried `paths-ignore` for `docs/**`,
`specs/**`, `examples/**`, `infra/**`, `*.md`. So **any PR touching only
those paths was unmergeable.**

Measured:

- PR #306 (`specs/architecture/enforcement-map.md` only) has one check
  total: `dependabot / skipping`. All five required contexts are absent
  from its `statusCheckRollup`.
- #276, the only docs-only PR that ever merged, merged **2026-06-12** —
  three months before `main-2` existed.
- Every docs-only change since `main-2` (`e3a63b9`, `0dfb328`, `7b476c0`,
  `af30eec`, all 2026-12-11) went **direct to `main`, no PR**.

The gate never blocked a bad docs change. It made docs changes skip
review.

**Fixed**: #307, merged as `1ece2e2`, removes `paths-ignore` from the
`pull_request` trigger, accepting a full Tier 1 run on docs-only PRs in
exchange for a green required check meaning the check ran. The `push:
branches: [main]` trigger keeps its filter — a post-merge run is a signal,
not a gate.

#307 explicitly **rejects** the standard workaround — a companion workflow
on the complementary path set exporting the same five job names and
exiting 0 — because that is a required gate reporting green without having
run.

**Verified against the case that motivated it**, rather than assumed from
the diff. #306 was rebased onto `1ece2e2` as `6540d4a`, changing one file
(`specs/architecture/enforcement-map.md`) and nothing else:

| | before #307 | after #307 |
|---|---|---|
| contexts reported | 1 (`dependabot / skipping`) | 8 |
| of the 5 required | 0 | 5, all SUCCESS |
| `mergeStateStatus` | `BLOCKED` | `CLEAN` |

Merged as `1a4fd76`. A specs-only PR is mergeable through review again for
the first time since 2026-09-15.

## 4. Prerequisite: the proof gates cannot simply be marked required

`formal-verification.yml`'s `pull_request` trigger is a positive `paths:`
allowlist:

```yaml
paths: [crates/**, verification/**, Cargo.toml, Cargo.lock,
        rust-toolchain.toml, .github/workflows/formal-verification.yml]
```

Adding its six jobs to `main-2` without changing that **recreates the
#306 deadlock for every PR that touches none of those paths** — which is
every specs-only and docs-only PR, i.e. the whole of Phase 22a and 22c.
Marking a path-filtered job required is the defect, not the fix.

### 4a. A detection gap in the filter itself, independent of the above

`verification/unbound-steps.py:41,55` reads `specs/features/*.feature`.
That path is **not** in the allowlist. So a `.feature`-only edit changes
the gate's answer without running the gate.

Falsified, not assumed. Dropping one scenario block from
`specs/features/log.feature` and touching nothing else:

```
baseline:  unbound-steps: OK   (1877 unreachable, at the ceiling)
after:     unbound-steps: FAIL (1882 unreachable, ceiling is 1877)
```

The workflow would not have run on that PR. Nor on the subsequent push to
`main`, since the `push` trigger carries the same filter. The failure
surfaces on the **next PR that happens to touch `crates/`**, where it is
attributed to an innocent change. A deferred, misattributed gate failure
is worse than no gate, because it trains people to distrust the gate.

## 5. What is asked

**(a) A repository settings change — owner only.** Add to ruleset
`main-2`: `Proto Coverage`, `Architecture Check`, and the six
formal-verification contexts. This changes who can merge what, so it is
not an implementer's call. **Do (b) first** or it deadlocks.

**(b) An in-repo prerequisite, with a cost tradeoff — architect's call.**
`formal-verification.yml`'s six jobs must be able to report on every PR
before any of them is marked required. Three options:

| Option | Cost | Honesty |
|---|---|---|
| Drop the `paths:` filter entirely | a docs-only PR replays 24 Anneal units + 5 Lean protocol models | honest, expensive |
| Add `specs/features/**` to `paths:` | closes §4a only; §4 deadlock remains for pure-docs PRs | partial |
| **Split the five cheap gates into their own workflow**, filtered on `crates/**` + `specs/features/**` + `verification/**`, leaving the expensive Lean replay where it is | one new workflow file; the Lean job stays path-filtered and therefore stays unrequirable | honest and cheap, but the Lean proof gate still does not gate |

The third is recommended for the five cheap gates. It does not solve the
Lean job, which is the expensive one and the one `CLAUDE.md` leads with —
that genuinely trades CI minutes against enforcement and wants an explicit
decision.

**(c) Not deferrable to a gate.** Four docs-only commits reached `main`
without review on 2026-12-11. Whatever is decided above, direct-push to
`main` is what made the deadlock survivable and invisible; it is also how
a change that fails an advisory gate reaches `main` with no PR to show it.

---

## 6. Relation to the rest of the programme

This is the fourth finding of one shape in three days, and the shape is
now worth naming explicitly.

| Finding | Where the claim was | What was true |
|---|---|---|
| split midpoint | #303 described the fix as complete | a third production site was live on `main` (#304) |
| audit steps | nine `Then` steps asserted an audit event | seven appended the event first (#305) |
| I-Auth4 | `Proven` column cited a real, proven predicate | the predicate is about access-request transitions, not network binding (#306) |
| **the gates** | **CI green across 14 contexts** | **5 can block; the 8 that encode this programme's rules cannot** |

In each case the artefact existed, ran, and reported success, and the
success meant less than it appeared to. `specs/architecture/enforcement-map.md`
keeps `Specified` / `Proven` / `Enforced` distinct for invariants. The
same three states apply to gates: **written**, **running**, **blocking** —
and this repository has 8 gates that are running and not blocking.
