# Kiseki

Distributed storage system for HPC/AI workloads. 22 production Rust
crates (+ 2 test-only crates: `kiseki-acceptance`, `kiseki-profile`),
52 ADRs (51 Accepted, 0 Proposed, 1 Rejected — ADR-046; the last eight Proposed ADRs were settled against `specs/theorem.md` 2026-12-15, all accepted, five after amendment), 211
invariants across 22 families (counts re-measured 2026-12-14 after promoting 26 ADR-only IDs; other counts 2026-12-13).

Formal verification (`verification/`, `make verify-lean`): 24 in-place
Anneal (`cargo-anneal v0.2.0-alpha.17`) MIR units verifying 153 live
production Rust functions (`0` duplicated `.rs` files in `verification/`,
`0 sorry`, `taint_reasons: []`) + **14** mechanized Lean 4.35.0 distributed
protocol and crash-recovery modules (**93** constructive theorems replayed
through `nanoda_bin`) + the **mechanized theorem** (`verification/theorem/`,
9 modules, **2** replayed theorems: (T)(O)(D)(R)(I)(A) are jointly
satisfiable on every execution in F, and non-vacuously so — Phase 23a;
derivation from the lemmas, (N) and (P) are not yet proven, see
`specs/theorem.md` §8). `verification/verify.sh` `REPLAY_DECLS` is the
single source of both figures (95 entries, `Kiseki.Theorem.*` the theorem's)
— derive them from the array, not from this line.
See `docs/architecture/formal-verification.md`.

**Per-invariant Lean coverage is 202 of 211** (re-measured 2026-12-14). It
was **151 of 211** that morning: 60 invariants were named by no `.lean` file
at all, concentrated in `I-NG` (13), `I-K` (12), `I-O` and `I-WA` (5 each).
Modules 9-14 closed 51 of those. The remaining **9** are deliberately not
mechanized — `I-Auth2`, `I-FUSE-5`, `I-FUSE-6`, `I-K11`, `I-K13`, `I-NG27`,
`I-O3`, `I-O4`, `I-O7` — because each is an optionality statement, a Rust
trait bound, a PKI/deployment topology, an architectural layering claim, a
trust-domain classification, a deferred mechanism, or OS-level monitoring.
`verification/README.md` §"Invariants deliberately not mechanized" gives the
reason per ID. **Do not read "202 of 211" as "9 proofs outstanding"**, and do
not read it as enforcement: it counts invariants whose ID a `.lean` file
names.

Modules 6-14 are **weaker evidence than modules 1-5** and say so in their own
headers: no Anneal unit binds any of them to production Rust, and modules 6-8
additionally rest on ADRs (045, 048, 049) that were `Proposed` until
2026-12-15 and are now Accepted — accepted, not built: 048 at a rev 2 that
changes the design its module models. They prove the specified rules only —
Specified-and-Proven, never Enforced.

The attribution gate was also fixed that day. It read `cells[3]` for every
README row, which is the claims column for a 24-unit row but the **trailing
empty cell** for a protocol row — so all five protocol modules contributed
zero claims while still counting as scanned rows, and the sweep read as
perfect because it had nothing to check. Supported claims went 130 → 178 on
the fix plus modules 6-8, and → **228 across 38 rows** with modules 9-14.
This is the same lesson as the `I-FUSE-n` regex gap below, one level in:
**a row whose claims cannot be located is not a row that passed.** The
residual weakness is unfixed — a protocol row's haystack is its own `.lean`
file, so those claims are self-witnessing.

**The family figure moved twice on 2026-12-14; quote the per-invariant one
instead.** "Covers all 19 invariant families" was true on 2026-12-13.
Promoting 26 ADR-only IDs took the catalogue to **22** families, making it
19 of 22. Modules 6-14 then gave every family coverage, so the family figure
is now **22 of 22** — which is precisely why it is a bad number to lead with:
it went from complete to incomplete to complete again without the proofs
underneath it changing character.

Use the per-invariant figure, which is harder to satisfy trivially:
**202 of 211 invariants named by some `.lean` file; 17 of 22 families
fully covered, 5 partial** — `I-NG` 29/30, `I-K` 18/20, `I-FUSE` 6/8,
`I-O` 6/9, `I-Auth` 3/4. Gated by `verification/invariant-attribution.py`,
which reports **228 claims supported, 0 unsupported, 0 allowlisted** across
38 rows.

Until the regex fix in `7a2b33c` the gate attested **18** families, not
19: `I-FUSE-n` matched neither alternative of the `INV` pattern, so unit
24's claims were reported as neither `ok` nor `BAD` — skipped entirely,
while an empty allowlist made the sweep read as perfect. Six I-FUSE
claims (`-1, -2, -3, -4, -7, -8`) are now gated. The pattern's third
alternative also admits `I-FUSE-3.1`; `-5` is named nowhere, and `-6`
only via a compile-fail test, so those two still rest on
`inplace_fuse_safety_kernel/Spec.lean`'s prose rather than the gate.

The lesson generalises past this one family: **a gate that cannot parse
an id reports neither pass nor fail for it.** Zero unsupported claims is
not evidence that every claim was examined.

Kernel coverage is **119/145** referenced from production (26 orphaned,
26 allowlisted, 8 wrapper-only, 29 test-only) — not an enforcement
figure. A proof does not imply a caller.

BDD acceptance: 370 scenarios. **Tier 2 is RED on `main`** (measured
2026-12-13, `62e1f71`: 368 pass + 2 fail). GH #99 (6-shard leader
election) fails deterministically; the rest of the suite is
environment-flaky at ~2-3 rotating failures per run. See
`specs/implementation/enforcement-parity.md` §"Tier 2 is not green on
`main`".

Four scenarios carry `@flaky` and so get `acceptance.rs:779`'s two
retries — D-10 cross-stream (`multi-node-raft.feature:472`), 6-node EC
PUT (`chunk-storage.feature:192`), NFSv4 10KB write/read-back
(`nfs4-rfc7862.feature:49`), and one `@deferred-feature` scenario that
never runs (`device-inventory.feature:102`). The rotating failures are
not among them, so they retry zero times.

**The 370 reconciles exactly**, so neither number needs re-deriving: 402
`Scenario:` headers in `specs/features/`, minus the one `Scenario
Outline` plus its 6 `Examples` rows (`native-gateway.feature:281`) = 407,
minus **36 `@deferred-feature`** (23 in `native-gateway.feature`, 8 in
`device-inventory.feature`, 1 each in `cluster-formation`,
`pnfs-rfc8435`, `small-file-placement` and 2 in `multi-node-raft`), minus
1 `@e2e-deferred` = **370**.

Only **64 of the 402 carry `@integration`** — the tag the 2026-04 depth
sweep was built around no longer describes most of the suite, so every
per-tier figure in `specs/fidelity/INDEX.md` rates a sixth of it. And
**1,877 of 3,533 step definitions are unreachable from any scenario**
(`python3 verification/unbound-steps.py`): a step existing says nothing
about a scenario exercising it. Cross-node steps do drive
real multi-node clusters via `ClusterHarness`
(`tests/steps/cluster_harness.rs`) against spawned `kiseki-server`
binaries; in-memory stores remain in the single-node and domain step
files, and Phase 18f found fabricated depth witnesses among them.

Workspace tests: **2,854** in Tier 1, plus **31** `#[ignore = "slow:…"]`
added in Tier 2 (was 23 until 2026-12-13: `47d21d7` added the CPU and heap
drain probes and demoted the load-sensitive journal-mutex contention gate
out of Tier 1; then the shard-count scaling sweep and the demoted fsync
amortisation probe — the latter failed CI at 4.70x against its own 4.0x
bound; then the 2026-12-14 boot-rebuild probe). Both tiers re-measured
2026-12-14 by
`cargo nextest list --profile fast --workspace --exclude kiseki-acceptance
| wc -l` (and `--profile slow --run-ignored=only` for the 31). The old
"~1650" figure is retired. Largest contributors: `kiseki-gateway` **651**
(363 unit + 288 across 17 RFC-contract integration binaries),
`kiseki-server` **385** across three binaries, `kiseki-log` 278,
`kiseki-client` 257, `kiseki-chunk` 152, `kiseki-control` 149,
`kiseki-composition` 126, `kiseki-chunk-cluster` 119.

CI splits those 2,854 across two invocations (`ci.yml:184-185`): workspace
minus `kiseki-chunk-cluster` (2,735), then `kiseki-chunk-cluster` alone
(119). The split dodges a process-wide rustls CryptoProvider clash in the
gRPC TLS round-trip tests; `.config/nextest.toml` additionally pins
`grpc_tls_san_round_trip` and `grpc_peer_round_trip` to a serial
`tls-server` test-group with `max-threads = 1`.

E2e tests: **79** tests across 18 Python test files via docker compose
(`tests/e2e/`, `make e2e` — real server, real protocols, the ground
truth). Count from `pytest --collect-only -q`, 2026-12-13. **The suite
has not been run since 2026-05-05**, when it held 31 tests and reported
28 pass + 2 skipped + 3 ReadTimeout pressure flakes (S3 PUT, S3 HEAD,
FUSE remote-HTTP cross-protocol). The 48 tests added since have no
recorded result; treat the whole suite as unmeasured until Tier 3 runs
again.

GCP perf cluster: 3 Terraform profiles (default/transport/gpu) in
`infra/gcp/`. **`transport` requires europe-west1**
(c3-standard-88-lssd is not available in west6 default). 2026-05-02
fabric write quorum-loss root-caused to H2 flow-control window
default (commit `f362060` bumped to 16 MiB stream / 32 MiB
connection). TCP_NODELAY on the fabric Channel was confirmed
default-on in tonic 0.14.5; the workspace is now on **0.14.6**
(`Cargo.lock`) and that finding has not been re-confirmed against it.
Re-run on real hardware still pending. See
`docs/performance/README.md`.

**Current programme: `specs/implementation/enforcement-parity.md`**
(opened 2026-12-12, continues the `build-phases.md` spine at Phase 18;
work recorded through Phase 22c). Its target — not a description of
today — is parity between Specified, Proven and Enforced: every proven
rule with a live production caller and a falsifiable test, every
specified invariant either enforced or explicitly marked unbuilt, and
gates that cannot go green without having run. Read it for what was
decided and what is in flight; read `specs/escalations/` (27 files; 15 open as of 2026-12-15) for
what is known broken. `specs/architecture/build-phases.md` itself stops
at Phase 16.

Landed earlier, kept as history: Phase 16 (cross-node chunk
replication) complete in code; Phase 17 follow-ups — ADR-040 persistent
CompositionStore (commit `9e55e64`), per-shard leader endpoint, delta
hydration with `name_inserts` / `name_removes` on followers; ADR-041
(multiplexed Raft transport — single port per node) + ADR-033 §4
(cluster-wide split apply hook), 2026-05-04. See
`specs/implementation/post-2026-05-03-sweep.md`.

May 2026 perf-fix sweep: local single-node matrix shows NFSv4 GET
went from 24 op/s · p99 30 s to 27 291 op/s · p99 4 ms, pNFS GET
fixed from 100 % errors to 16 549 op/s, and S3 GET 5.6×. FUSE p99
collapsed from 160 ms (RwLock-across-gateway-call + per-write
composition fsync) to ~4 ms (3-phase write-lock + composition
group commit). Group-commit fsync(2) correctness preserved via
`gateway.fsync_pending()` hook chain — see
`docs/operations/durability.md` for per-knob loss windows. Target
deployment is 10–100+ nodes where R-3 / EC-4+2 + scrub recover any
per-node loss window.

## Language

- Core: Rust (22 production crates + `kiseki-acceptance` & `kiseki-profile` test crates)
- Boundary: gRPC / protobuf (service definitions in `specs/architecture/proto/kiseki/v1/`)
- Client bindings: Rust native + C FFI (`kiseki-client/include/kiseki_client.h`),
  Python via PyO3 (`kiseki-client/src/python.rs`, `python` feature). A **C++
  wrapper is planned, not written** — ADR-043 §D5 names it as a cdylib
  consumer; the tree contains no `.cpp`/`.hpp` and no `cxx` dependency.
- Crypto: aws-lc-rs, AES-256-GCM, HKDF-SHA256. **FIPS is opt-in and off by
  default** — `kiseki-crypto`'s `fips` feature (`default = []`) gates
  `aws-lc-rs/fips`, nothing in the workspace enables it, and CI only
  `cargo check`s it (`feature-matrix.yml:58`). "FIPS-validated" describes the
  intended deployment profile, not the default build.
- Formal proofs: Lean 4.35.0 + Anneal MIR (`verification/`)

## Workflow

Diamond workflow via `.claude/CLAUDE.md`. Role definitions in `.claude/roles/`.

## Spec documents (read order for new sessions)

1. `specs/ubiquitous-language.md` — domain terms (read first, always)
2. `specs/domain-model.md` — 8 bounded contexts and relationships
3. `specs/theorem.md` — the one theorem everything else serves:
   definitions, axioms (the failure model), seven safety clauses plus
   progress, and a lemma index giving every invariant exactly one role
   (127 safety lemmas, 23 progress, 9 corollaries, 52 policy
   obligations). Read it before the invariants; an invariant that
   contradicts a clause is wrong. Not mechanized.
4. `specs/invariants.md` — 211 invariants across 22 families (the lemmas)
5. `specs/architecture/module-graph.md` — crate/package structure
6. `specs/architecture/api-contracts.md` — per-context interfaces
7. `specs/architecture/enforcement-map.md` — invariant → *intended* code
   location. Design intent, **not** a report of what ships: rows are
   UNVERIFIED by default. 18 of its 118 family-table rows carry a verdict;
   100 have never been checked, and **no row has ever been marked
   ENFORCED**. The 11 rows that cited a Go tree that was never written are
   fixed (2026-12-12); **~15 still name symbols with zero repository
   occurrences** (`rebuild_view`, `kiseki-keyserver`, `LayoutManagerOps`,
   `GetNamespaceShardMap`, …). Read its "Verified enforcement status"
   section for the rows actually checked, and keep Specified / Proven /
   Enforced distinct — a proof does not imply a caller.
8. `specs/architecture/build-phases.md` — implementation order
9. `specs/architecture/error-taxonomy.md` — typed errors
10. `specs/features/*.feature` — Gherkin scenarios (the tests)
11. `specs/architecture/adr/*.md` — architecture decision records

## Background documents (reference as needed)

- `docs/analysis/design-conversation.md` — original design conversation
- `docs/prior-art/deltafs-mochi-evaluation.md` — DeltaFS + Mochi comparison
- `specs/SEED.md` — original analyst seed
- `specs/assumptions.md` — 74 tracked assumptions
- `specs/failure-modes.md` — failure modes (P0-P3)
- `specs/adversarial-findings.md` — analyst adversarial findings
- `specs/findings/architecture-review.md` — architect adversarial findings
- `specs/cross-context/interactions.md` — data paths and failure cascades

## Pre-commit

Run `make` before committing. `make verify` is an alias for `check`
and runs **eleven** targets, not four: `rust-fmt-check`, `rust-clippy`,
`test-fast`, `arch-check`, plus **seven** Python gates —
`kernel-coverage`, `invariant-attribution`, `unit-source-integrity`,
`unbound-steps`, `self-witnessing-steps`, `adr-impl-refs` (ADRs must not
cite implementation that does not exist) and `adr-mirror`
(`docs/decisions/adr/` must be a byte-exact copy of
`specs/architecture/adr/`; fix with `make docs-sync`). Derive the list
from the `check:` line rather than trusting this count.

Six of the seven are regex heuristics over source text — strictly weaker
than the proofs they police, and the only thing connecting the proofs to
shipped code. `adr-mirror` is the exception: it compares bytes, so it is
exact. It exists because the two ADR trees are hand-maintained copies and
13 of 52 had drifted — mostly harmlessly, but **ADR-008's accepted Rev 2
existed only in the `docs/` copy**, making the mirror authoritative for
one decision while nothing reported it.

`make verify` contains **no Lean**. When modifying verified `*_kernel.rs`
modules, C-FFI entrypoints, or `verification/`, also run `make verify-lean`
(~5m30s). It needs no provisioning, but the binaries are not on a bare
`PATH`: `cargo-anneal` lives at `~/.cargo/bin/cargo-anneal` (or set
`CARGO_ANNEAL`, `verify.sh:34`) and Lean/`leanexport`/`nanoda_bin` come from
the anneal-managed pinned toolchain under
`~/.cache/anneal/toolchain/<hash>/lean/bin/`, resolved by `resolve_lean_bin`
(`verify.sh:165`) or `LEAN_BIN`. A `command -v` check reports "not
installed" when everything is present.

All 13 required status checks on ruleset `main-2` must pass, including all
six formal-verification jobs (`gh api repos/:owner/:repo/rulesets/23463414`).
