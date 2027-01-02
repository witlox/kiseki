# Kiseki

Distributed storage system for HPC/AI workloads. 22 production Rust crates
(and 2 for tests: `kiseki-acceptance`, `kiseki-profile`), 56 ADRs (55
Accepted, 1 Rejected: ADR-046), 238 invariants in 23 families.

This file says what is true today. How it came about is in
`specs/implementation/enforcement-parity.md`. **Derive a figure before you
repeat it**: the command stands beside each one.

## State (2027-01-02)

**Phase 32 is going on: what the product lacks** (rotation of a tenant's key,
the C and Python libraries, a FIPS build in CI, three nodes per shard, adding a
node, files of 4 GiB and more over NFS and a mount). The release waits for it. Its steps are in
`specs/implementation/phase-32-order.md`. The enforcement-parity programme is
closed: every one of the 52 safety lemmas is built and runs in the shipped
programs:

- **30 ENFORCED**: a proven function decides, and a bridge ties it to the theorem.
- **22 WIRED**: built, with a test that a planted bug fails. What decides is
  outside the proofs (openraft, rustls, aws-lc, or the act of recording), so
  they stay WIRED (D42).
- **0 UNBUILT.** `python3 verification/lemma-obligations.py`; one row of
  evidence per lemma in `specs/architecture/enforcement-map.md`.

What is left, none of it a lemma that is missing, is the list "Backlog" at the
end of the programme file. What is known to be broken is in `specs/escalations/`; read
each file's Status line.

Specified, Proven and Enforced are three things. A proof does not imply a
caller, and a caller does not imply a test that notices when it is gone.

## Formal verification

`verification/`, `make verify-lean`. All figures come from `REPLAY_DECLS` in
`verification/verify.sh` (201 entries) and from the gates.

- **28 Anneal units** verify **169** functions of the production Rust in
  place. **161** of them are kernel functions that must be in a finished
  program, and all are: `make linked-kernels`, and CI on every PR. There is no
  list of exceptions. Owner's rule: a proven function is called by the running
  system, or it is not among the proofs.
- **10 protocol modules** in Lean 4.35.0, **84** theorems. Each is bridged to
  the theorem; none is bound to production Rust.
- **The theorem** (`verification/theorem/`, 45 modules): 24 theorems and 93
  bridges. `kiseki_safety` derives the clauses (T) (O) (D) (R) (I) (N) (A) and
  (Z) from the 52 lemmas. (P), progress, is stated and not proved.
- **Assumed, not proved:** the lemmas themselves, that the symbolic reading of
  the cryptography is sound, that nonces are unique, and that there is no
  timing channel (`specs/theorem.md` §8).
- **162 of 238 invariants are claimed** by a unit or module, and 185 are named
  in some `.lean` file: `python3 verification/invariant-attribution.py
  --coverage`. Quote the first. Neither says how deep a proof is, nor that
  anything is enforced.

Details: `docs/architecture/formal-verification.md`, `verification/README.md`.

## Tests

| What | How many | Command |
|---|---|---|
| Tier 1, fast | 5,919 tests and 129 smoke scenarios (2027-01-02) | `make` |
| Slow tests | 88 marked `slow:` or for measuring | `cargo nextest run --profile slow --run-ignored=only` |
| All scenarios | 404 run, all pass (CI run 53263847564, 2027-01-02); 112 more do not run (111 `@deferred-feature`, specified and not built; 1 `@e2e-deferred`) | `gh workflow run bdd.yml --ref <branch>`, about 45 minutes |
| End to end | 18 Python files over docker compose | `make e2e`, or push a branch `e2e/<name>`. On GitHub 2027-01-02 (run 53263848041): 67 passed, 6 skipped. Six of those need a mount by a real kernel or a FUSE mount under load, which only a developer machine has; last run there 2026-12-16, where #375 failed (an NFSv4.1 write that hangs) |

- Most scenarios that matter start real `kiseki-server` processes, up to
  seven, through `ClusterHarness`. Some older step files still use stores in memory.
- A scenario tagged `@lemma:<ID>` has a planted bug in
  `verification/mutants/`: `bash verification/run-mutant.sh <ID>` applies the
  patch, runs the scenario, which has to fail, and takes the patch back. The
  patches are in no build.
- CI runs the tests of `kiseki-chunk-cluster` by themselves, because two
  rustls providers clash in one process.
- Known to fail now and then: `multi-node-raft.feature:279` (throughput).
  Look at why before you call a failure flaky: on 2027-01-01 a "busy machine"
  was a keyserver that never slept.

GCP perf cluster: 3 Terraform profiles in `infra/gcp/`; `transport` needs
europe-west1. Not run since 2026-05. See `docs/performance/README.md`.

## Language

- Core: Rust (22 production crates + `kiseki-acceptance` & `kiseki-profile` test crates)
- Boundary: gRPC / protobuf (service definitions in `specs/architecture/proto/kiseki/v1/`)
- Client bindings: Rust native + C FFI (`kiseki-client/include/kiseki_client.h`),
  Python via PyO3 (`kiseki-client/src/python.rs`, `python` feature). For C++ the
  header has a small class `kiseki::Client` around the C functions.
- Crypto: aws-lc-rs, AES-256-GCM, HKDF-SHA256. **FIPS is opt-in and off by
  default.** With the feature `fips` the programs link the FIPS module of
  AWS-LC, leave out what it does not approve in TLS, Kerberos and chunk
  names, and do not start otherwise; the
  job "FIPS build" in `feature-matrix.yml` tests that. It is no claim of
  compliance: the encryption of stored data derives its nonces, and the
  module's policy does not approve that (`docs/secure/model.md`, "FIPS").
- Formal proofs: Lean 4.35.0 + Anneal MIR (`verification/`)

## Workflow

Diamond workflow via `.claude/CLAUDE.md`. Role definitions in `.claude/roles/`.

## Spec documents (read order for new sessions)

1. `specs/ubiquitous-language.md` — domain terms (read first, always)
2. `specs/domain-model.md` — 8 bounded contexts and relationships
3. `specs/theorem.md` — the one theorem everything else serves:
   definitions, axioms (the failure model), eight safety clauses plus
   progress, and a lemma index giving every invariant exactly one role
   (52 safety lemmas, 23 progress, 9 corollaries, 82 refinements, 72 policy
   obligations). Read it before the invariants; an invariant that
   contradicts a clause is wrong. The safety clauses (T)–(A), (N) included, are mechanized and derived from the lemmas; (P) is stated, not proved.
4. `specs/invariants.md` — 238 invariants across 23 families (the lemmas)
5. `specs/architecture/module-graph.md` — crate/package structure
6. `specs/architecture/api-contracts.md` — per-context interfaces
7. `specs/architecture/enforcement-map.md` — invariant → code. The rows of the
   52 lemmas are checked by a gate. The tables per family below them are design
   intent, and most of their rows have never been checked against the code.
8. `specs/architecture/build-phases.md` — order of the first 16 phases; the later ones are in `specs/implementation/enforcement-parity.md`
9. `specs/architecture/error-taxonomy.md` — typed errors
10. `specs/features/*.feature` — Gherkin scenarios (the tests)
11. `specs/architecture/adr/*.md` — architecture decision records

## Background documents (reference as needed)

- `docs/analysis/design-conversation.md` — original design conversation
- `docs/prior-art/deltafs-mochi-evaluation.md` — DeltaFS + Mochi comparison
- `specs/SEED.md` — original analyst seed
- `specs/assumptions.md` — 76 tracked assumptions
- `specs/failure-modes.md` — failure modes (P0-P3)
- `specs/adversarial-findings.md` — analyst adversarial findings
- `specs/findings/architecture-review.md` — architect adversarial findings
- `specs/cross-context/interactions.md` — data paths and failure cascades

## Pre-commit

Run `make` before committing. It runs formatting, clippy, Tier 1 and the
architecture check, and the Python gates of `verification/`; the `check:` line
of the `Makefile` is the list. What the gates are for:

- **Proofs and code:** `kernel-coverage`, `unit-source-integrity`,
  `kernel-bridge-sync`, `lemma-obligations`, `lemma-index`, `theorem-sync`,
  `invariant-attribution`.
- **Claims in text:** `adr-impl-refs` (an ADR names only what exists),
  `adr-mirror` (`docs/decisions/adr/` is a copy of `specs/architecture/adr/`;
  `make docs-sync`).
- **Scenarios:** `unbound-steps`, `self-witnessing-steps`.
- **Planted bugs:** `mutant-patches`, every patch in `verification/mutants/` still
  fits the code; `--remake <base>` writes those anew that moved lines broke.
- **Audit and rights:** `absent-producers`, `audit-sources`, `requester-table`.

Most of them read source text with patterns, which is weaker than the proofs
they police. **A gate that cannot parse something reports neither pass nor
fail for it.**

`make` runs no Lean. After a change to a `*_kernel.rs`, a C entry point or
`verification/`, run `make verify-lean` too (about 10 minutes). `cargo-anneal`
is in `~/.cargo/bin`, and Lean in the toolchain that it manages under
`~/.cache/anneal/`; neither is on the `PATH`, so `command -v` finds nothing
when all is there.

All 13 required checks of the ruleset `main-2` must pass
(`gh api repos/:owner/:repo/rulesets/23463414`). Their job names are part of
the ruleset: do not rename them.
