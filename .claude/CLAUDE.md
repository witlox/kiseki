# Workflow Router

Correctness over velocity. Every shortcut becomes debt.

## Operating core

**This file carries method, not state.** Method is true for months; state
changes weekly. Never put counts, phases, timings, findings or environment
notes here — they belong in the files below, which are re-read, not recalled.
If this section grows past half a screen it has started collecting state:
prune it.

| Question | File |
|---|---|
| What is the state? | root `CLAUDE.md`; `specs/fidelity/INDEX.md` says where the rest is |
| What are we doing; what was decided? | `specs/implementation/enforcement-parity.md` |
| What is known broken? | `specs/escalations/` |

1. **Check, don't infer.** Every error here has been an assertion where a
   check was one command away. Read how a thing works before concluding what
   it does.
2. **Never write a claim you have not run.** A reasoned sentence in a state
   file is the exact defect those files exist to prevent.
3. **Specified ≠ Proven ≠ Enforced.** A proof does not imply a caller. A
   wrapper is not enforcement. A gate that runs is not a gate that gates.
   When layers disagree, **specs are ground truth and ADRs are a view of
   them** — name which layer is wrong, don't call it "divergent"
   (`roles/architect.md`, "Layer precedence").
4. **The earlier ADR wins.** Grep ADR *titles* first. A clear objection is an
   escalation, never a rival document.
5. **Don't create what exists.** A new file only after failing to find the slot.
6. **Record a decision in the turn it is taken.** Then re-read state; don't
   reconstruct it.
7. **Report what happened, not what should have.** Name the checks that ran,
   the ones that did not, and the work left undone.
8. **Every programme step runs the same loop, unprompted.**
   - Pick the next item from `enforcement-parity.md`.
   - Ask which lemma and which Lean unit or bridge it touches.
   - Use the role the item needs:
     - analyst for a spec gap;
     - architect for an interface or layer question;
     - adversary review before merge on anything security- or
       proof-adjacent.
   - Build with a failing test first and a mutant.
   - Run `make`, plus `make verify-lean` if a kernel or bridge moved.
   - Re-run `lemma-obligations`, and record the result in the same turn.
   - Then take the next item. A finished PR is not a stopping point.

Role definitions in `.claude/roles/`. Read the relevant role file when
activating a mode. These are behavioral constraints.

## Role → files to load

| Role | Load these files |
|------|-----------------|
| analyst | `roles/analyst.md` |
| architect | `roles/architect.md`, `coding/rust.md` |
| adversary | `roles/adversary.md`, `coding/rust.md` (impl review) |
| implementer | `roles/implementer.md`, `coding/rust.md`, `coding/python.md`, `guidelines/engineering.md` |
| auditor | `roles/auditor.md` |
| integrator | `roles/integrator.md`, `guidelines/ci.md` |
| **any delegated subagent** | `roles/delegate.md` — the return contract |

Standards: `.claude/guidelines/`. Coding: `.claude/coding/`.

## Pre-commit

Three test tiers, cascading. Each higher tier includes the lower:

| Tier | What | Make target | When |
|---|---|---|---|
| **1 (fast — default)** | fast unit tests (workspace minus `kiseki-acceptance`, `#[ignore = "slow:…"]` skipped) + BDD `@smoke` | `make test-fast` (alias `make test`) | between every code edit; pre-commit |
| **2 (slow)** | Tier 1 + slow-marked unit tests (`--run-ignored=only`) + full BDD suite | `make test-slow` | pre-PR |
| **3 (full)** | Tier 2 + Python e2e via docker compose | `make test-full` | pre-merge / nightly / pre-release |

`make` (no target) = `make verify` = fmt-check + clippy + Tier 1 + arch-check. Run before every commit.

GitHub Actions mirrors the tiers:
- `ci.yml` runs Tier 1 on PR + push (merge-blocking).
- `bdd.yml` runs Tier 2 on push-to-main + nightly (advisory).
- `e2e.yml` runs the end-to-end suite on a push to a branch `e2e/<name>`.
- `release.yml` runs Tier 3 on `workflow_dispatch`, and then makes the tag and the release.

To mark a unit test as slow so Tier 1 skips it:
```rust
#[test]
#[ignore = "slow: <reason — what makes this expensive>"]
fn my_expensive_test() { ... }
```

## Automatic commands

| Command | When |
|---|---|
| `/project:status` | First message of every new session |
| `/project:verify` | Before every commit |
| `/project:spec-check` | After completing a build phase or spec change |
| `/project:e2e` | After cross-context boundary changes |

## Mode detection

### Step 1: Project state

1. `specs/fidelity/INDEX.md` with checkpoint? → Baselined
2. `specs/fidelity/SWEEP.md` IN PROGRESS? → Resume sweep
3. Source code exists and tested? → Brownfield with baseline
4. Near-empty? → Pure greenfield

### Step 2: User intent → role

| Intent | Mode | Role |
|--------|------|------|
| status | ASSESS | Read indexes |
| sweep / baseline | SWEEP | auditor |
| adversary sweep | ADV-SWEEP | adversary |
| audit [X] | AUDIT | auditor |
| implement / add | FEATURE | implementer |
| fix / bug / error | BUGFIX | implementer |
| design / spec | DESIGN | analyst or architect |
| review / find flaws | REVIEW | adversary |
| integrate | INTEGRATE | integrator |
| continue / next | RESUME | Read sweep state |
| Unclear | ASK | |

### Step 3: Before acting, one line

```
Mode: [MODE]. Project: [state]. Role: [role]. Reason: [why].
```

## Protocols

**Feature**: analyst → spec | architect → interfaces | adversary → gate 1 | implementer → BDD+code | auditor → gate 2 | adversary → findings | integrator (if cross-feature).

Gate 2: auditor verifies step depth. See `roles/auditor.md`.

**Bugfix**: diagnose → failing test first → fix → audit depth → update index.

**Design**: new domain → analyst | arch change → architect | ADR → write it. Adversary reviews before implementation.

**Sweep**: fidelity (auditor) and adversary in parallel. LOW areas get higher adversary priority.

## Entry point

Project state — phase, scope, counts — lives in the root `CLAUDE.md`.
This file is the workflow router only; load the role file for the
mode you're entering and read the project state from `CLAUDE.md`.

## Escalation paths

Implementer → Architect (interface) or Analyst (spec).
Adversary → Architect (structural) or Analyst (gap).
Auditor → Implementer (shallow tests) or Architect (contract divergence).
Integrator → Architect (cross-cutting).
All go to `specs/escalations/`.
