# Fidelity Index — Kiseki

> ## ⚠ Read this banner before trusting anything below
>
> **`.claude/CLAUDE.md`'s mode detection reads this file first to establish
> project state.** Its checkpoint is **2026-04-26** — eight months stale as
> of 2026-12-13 — and it said *"14 crates, 37 ADRs"* when reality was 22
> and 52. A session starting from it starts from a false baseline and then
> rebuilds state by grepping, which is how the programme loses its thread.
>
> **Headline counts, re-measured 2026-12-13; a row carrying a later date was re-measured then** (the only figures in this
> file verified at that date):
>
> | | Value | Source |
> |---|---|---|
> | Production crates | **22** (+2 test-only: `kiseki-acceptance`, `kiseki-profile`) | 24 `crates/*/Cargo.toml` |
> | ADRs | **52** — 51 Accepted, 0 Proposed, 1 Rejected (ADR-046) — re-measured 2026-12-15 after every Proposed ADR was settled | `specs/architecture/adr/` |
> | Invariants | **231** across **23** families (+10 `I-Acc`, 2026-12-26; +4 from `theorem.md` G34, +3 from G39, 2026-12-15; +3 Π from the D26 owner decisions, 2026-12-19) | `grep -cE '^\| *I-[A-Za-z]' specs/invariants.md`; families = distinct `I-<prefix>` |
> | Invariant roles under the theorem | **52** safety lemmas, all derived (34 for (T)–(A), 11 + `I-A3` for (N) and `π_adm`, 6 for (Z)) · **23** progress · **9** corollaries · **77** refinements (ρ) · **71** policy obligations = 231 (2026-12-26, derived from the proofs) | `specs/theorem.md` §5 lemma index; `make lemma-index` checks it against the derivation's signatures |
> | Verified production fns | **179** across the 28 units (2026-12-28) | sum of `selected[]` over `verification/receipts/*.json` |
> | Lean theorems replayed | **81** protocol + **23** theorem + **85** bridge (2026-12-28) | `verify.sh` `REPLAY_DECLS`, 189 entries; `Kiseki.Theorem.*` are the theorem's and the bridges' (not `grep '^theorem'`) |
> | BDD scenario headers | **433** (37 `@deferred-feature`, 62 `@slow`, 95 `@integration`, 4 `@flaky`), re-measured 2026-12-18 | per-scenario tag census, feature-level tags included |
> | …scenarios the runner executes | **400** | 433 − 1 outline + 6 `Examples` − 37 deferred − 1 `@e2e-deferred` = 400. Tier 2 run 50348177112 (2026-12-18) executed 399, all passing; its tree predates the drain-abort scenario. Tier 2 was green on `main` the same day (push run 50348130651) |
> | Workspace tests | **2,976** Tier 1 (2,852 + 124 across CI's two invocations) + **33** slow-marked in Tier 2 — re-measured 2026-12-18 | `cargo nextest list --profile fast --workspace --exclude kiseki-acceptance \| wc -l` |
> | E2e tests | **79** across 18 files | `cd tests/e2e && pytest --collect-only -q` |
> | Anneal MIR units | **28**, `EXPECTED_UNITS=28` (2026-12-28: `inplace_audit_retention_kernel` added) | `verification/verify.sh:17`, 28 `verification/inplace_*` |
> | Lean protocol modules | **10** + an `AllProtocols` aggregator. 4 were retired 2026-12-15, and all 10 are bridged to the theorem, most conditionally | `verification/protocols/`; verdicts in `enforcement-parity.md` Phases 23b and 23c |
> | Mechanized theorem | `kiseki_safety`: T∧O∧D∧R∧I∧N∧A∧Z and `π_adm` **derived from 52 lemmas**, satisfiable and non-vacuous. (N) is symbolic, with computational soundness assumed. (P) is stated and **not proved** (2026-12-15) | `verification/theorem/` (45 modules); `specs/theorem.md` §8 |
> | Kernel coverage | **146 / 164** referenced from production — 18 orphaned, 18 allowlisted, **8 wrapper-only, 25 test-only** (2026-12-25) | `make kernel-coverage` |
> | Safety lemma obligations | **29** ENFORCED, **21** WIRED, **2** UNBUILT of 52 (2026-12-28; the changes since 2026-12-22 are in `CLAUDE.md`; 2026-12-22: I-V1 → ENFORCED (same round and kernel; two read-floor holes closed); I-L4 → ENFORCED (learners gathered); I-T1 → WIRED → ENFORCED after S3/NFS/DS refuse other tenants' certificates; I-V3 → ENFORCED; I-CS2 → ENFORCED; I-CS2 → WIRED; I-V3 → WIRED; 2026-12-21: I-T3 → WIRED (#503), I-V1 → WIRED, I-WA8 → WIRED, I-N3 → ENFORCED, I-C2b → ENFORCED, I-L3 → ENFORCED; before, 9/17/19, flat since 2026-12-20) | `make lemma-obligations` |
>
> **The formal-verification lane is the project's correctness mechanism, and
> its design does not let a proof claim be asserted** — `make verify-lean`
> re-runs `cargo-anneal` and replays the protocol theorems through
> `nanoda_bin`, checking each receipt's source `sha256` against the working
> tree, so "the proof covers this function" is recomputed rather than
> trusted. The `0 sorry` claim holds: the only `sorry` strings under
> `verification/` are doc comments, and the enforcing check is
> `verify.sh:284` grepping the axiom log for **`sorryAx`**, which is how a
> proof hole actually manifests.
>
> **Latest local run, 2026-12-21** (`parity/i-c2b-enforced`): 25/25 Anneal units passed, `taint_reasons=[]` and 25 source digests matching, 154 declarations audited (0 sorryAx), 22 restated kernel predicates linked by `rfl` across 8 unit/bridge pairs, nanoda replay passed, kernel coverage 137/156. Again on `parity/i-l3-enforced`: 25/25, 155 audited, replay passed, 138/157.
>
> **Executed locally, 2026-12-13 — not inferred.** `make verify-lean`
> (`bash verification/verify.sh`) run in full, 5m30s:
>
> ```
> [2/5] Batch summary: 24/24 passed (0 failed) in 325497 ms (jobs=4)
> [3/5] All 24 Anneal Receipt v3 files verified with taint_reasons=[];
>       24 source digest(s) match the working tree.
> [4/5] Audited 24 protocol theorems (0 sorryAx, constructive axioms
>       <= {propext, Quot.sound}). Independent nanoda_bin kernel replay passed.
> [5/5] kernel coverage: 119/145 ... 8 wrapper-only; 29 test-only
> Formal verification suite passed (independent kernel replay included).
> ```
>
> **Re-run later the same day on `parity/22c-row-audit` (`8b43f2f`), same
> result**, so the lane is green against the current working tree and not
> only against the commit above: `24/24 passed (0 failed) in 622760 ms`,
> `taint_reasons=[]` on all 24, `24 source digest(s) match the working
> tree`, `24 protocol theorems (0 sorryAx)`, replay passed, `119/145`. The
> batch took 10m23s rather than 5m30s only because the machine was loaded.
>
> **Measuring this repo with a dirty tree gives wrong answers — a worked
> example (2026-12-13).** A `cargo nextest list` during this audit failed
> with `error[E0277]: Database doesn't implement std::fmt::Debug` at
> `crates/kiseki-server/src/tuning.rs:332`, pointing at a `#[derive(Debug)]`
> on `FjallTuningPersistence`. Re-run alone, `cargo check -p kiseki-server
> --tests` **passed**: the file had a hand-written `impl std::fmt::Debug`
> and the derive was gone. The failure was a mid-edit snapshot of the
> in-flight redb→fjall migration, not a state of the branch. **Do not record
> a build failure from a shared tree without re-running it in isolation**;
> the same session also watched `invariant-attribution.py` go from 54
> allowlisted claims to 0 between two runs an hour apart.
>
> **Running it needs no provisioning, but the binaries are not on `PATH`.**
> `verify.sh` resolves them itself and that is worth knowing before
> concluding, as an earlier revision of this banner wrongly did, that the
> toolchain is absent:
>
> - `cargo-anneal` — `~/.cargo/bin/cargo-anneal` (v0.2.0-alpha.17), or the
>   `CARGO_ANNEAL` env var (`verify.sh:34`).
> - Lean, `leanexport`, `nanoda_bin` — the anneal-managed **pinned**
>   toolchain under `~/.cache/anneal/toolchain/<hash>/lean/bin/`, found by
>   `resolve_lean_bin` (`verify.sh:165`), or the `LEAN_BIN` env var. Lean
>   reports **4.35.0**, matching the pin. `lake` is *not* required —
>   `verify.sh` drives `lean` and `leanexport` directly.
> - A `command -v` check therefore reports "not installed" when everything
>   is in fact present. Read `resolve_lean_bin`, or just run the target.
>
> CI runs the same lane as the merge-blocking job **"Lean 4 + Anneal Formal
> Proofs (24 MIR Units + 5 Protocol Models)"**
> (`.github/workflows/formal-verification.yml:48`, ~10 min; observed pass on
> PR #317, 10m08s). All six formal-verification jobs are required —
> confirmed 2026-12-13 against the live ruleset, not the workflow file:
> `gh api repos/:owner/:repo/rulesets/23463414` returns 13 required
> contexts, and the six are `Lean 4 + Anneal Formal Proofs`, `Verified
> Kernel Functions Are Reachable`, `Proof Claims Match The Specs`, `BDD
> Steps Are Reachable From A Scenario`, `BDD Then Steps Do Not Write What
> They Assert`, `Proof Sources Match Their Receipts`. Local and CI agree.
>
> **Counts that look inconsistent and are not** (re-measured 2026-12-15,
> after Phase 23c).
>
> - `verify.sh` says "11 modules", while root `CLAUDE.md` says 10. There
>   are 10 real protocol modules plus an `AllProtocols` aggregator.
> - The 36 theorem modules are:
>   - 17 for the theorem itself (`Theorem*.lean`);
>   - `TheoremBridge`;
>   - 17 bridges: 10 for protocol modules, and 7 for Anneal kernels
>     (`BridgeViewPinKernel`, `BridgeAuditPolicyKernel`,
>     `BridgeLogShardKernel`, `BridgeTenantPolicyKernel`,
>     `BridgeClientCacheKernel`; Phase 24 step 2;
>     `BridgeKeyEpochDedupKernel`, `BridgeCrushPlacementKernel`; Phase 25);
>   - the `TheoremAll` umbrella.
> - `find verification -name '*.lean' | xargs grep -h '^theorem' | wc -l`
>   returns **550** (2026-12-16). The replayed set is the **146** named in `verify.sh`'s
>   `REPLAY_DECLS`:
>   - 81 protocol theorems;
>   - 11 for the theorem;
>   - 54 bridge theorems.
>
>   `REPLAY_DECLS` is the single source for both the `#print axioms` audit
>   and the kernel replay. The other declarations are helper lemmas,
>   companion theorems and the Anneal units' own obligations. Do not
>   re-derive any of these counts by grep; read `REPLAY_DECLS`.
>
> **Coverage has two figures, and the claimed one is the headline.**
> `python3 verification/invariant-attribution.py --coverage` computes both
> and excludes `verification/theorem/` by rule, because a lemma hypothesis
> naming an ID assumes it.
>
> - **Claimed:** 165 of 232 invariants appear in a README claims cell,
>   which the attribution gate checks.
>   - 0 families are fully claimed and 20 partly. Phase 23c's trims took
>     X, WA and CC from full to partial.
>   - `I-TQ` and `I-DI` have no claim. Both lost their only module when it
>     was retired.
> - **Named:** 188 of 232 (2026-12-28) are named by some `.lean` file. This figure
>   counts docstring mentions, including IDs whose claims the bridge review
>   dropped.
>
> Before the review the figures were 201 claimed and 202 of 211 named. The
> drop is the review working, not proof lost:
> - Four modules were retired: `BlockJournalCrash`,
>   `TierQuotaAccounting`, `DeviceInventoryBudgets` and
>   `AuditOrderingAndAvailability`.
> - Claims that no module theorem supports were removed from the
>   surviving rows.
>
> Per-module verdicts are in `enforcement-parity.md` Phases 23b and 23c.
> The 67 unclaimed IDs, six of them `I-Acc` (2026-12-26), break down as:
> - 9 deliberately not mechanized (`verification/README.md`);
> - 1 G34 invariant (`I-V5`, `I-L16` and `I-L17` are claimed since 2026-12-23, -24 and -25), named only as a lemma hypothesis;
> - `I-K21` (Phase 23e), named only as a lemma hypothesis;
> - `I-O10`, `I-Auth6` and `I-K22` (2026-12-19), with no Lean model yet;
> - 47 dropped by the review: 42 in Phase 23b, plus `I-X1`, `I-K3`,
>   `I-WA4` and `I-CC2` in Phase 23c, less `I-L1` and `I-L2`, which
>   `DecoupledAckRaft` now supports (Phase 23f), plus `I-V1`, `I-V3`,
>   `I-A3`, `I-Auth1`, `I-L15` and `I-D2`, which their Anneal units were
>   shown not to support (Phase 24 step 2), less `I-CP6` (Phase 24
>   step 6), `I-V1` and `I-V3` (2026-12-22), which are claimed again.
>
> The family figure is still the wrong headline. It went complete →
> incomplete → complete inside 2026-12-14 without the evidence underneath
> changing.
>
> **No protocol module is bound to production Rust.** Phases 23b and 23c
> bridged all ten *to the theorem*: each bridge proves an abstract lemma
> from the module's own theorems. That makes them Specified-and-Proven against
> the theorem, never Enforced.
>
> Several bridges are conditional on stated hypotheses:
> - `ChunkRefcountConvergence`'s `Coupled` obligations;
> - `BootOrderAndPlacement`'s disk facts;
> - crash-free traces only for `TopologyDrainAndMerge`;
> - `KeyEnvelopeSeparation`'s `ImagesAt` and `KeyOfOwner`. `KeyOfOwner`
>   is `I-K3`'s content, assumed;
> - `AdvisoryIsolation`'s `TelemetryFromAdmitted`.
>
> Several are weak because the map does the work:
> - `NativeGatewaySemantics`' audit counts;
> - `CompositionOverlayAndCache`'s I-L9, where the threshold change is the
>   identity.
>
> The bridges also found two modules wrong against the spec:
> - `NativeGatewaySemantics` claimed rejections are not audited. It is
>   fixed.
> - `HydratorCompactionGap` mislabelled its theorems. They are relabelled.
>
> They also found G35a–c in `theorem.md` §7. Stating (N) found G36a–d.
> The `KeyEnvelopeSeparation` review found that ADR-003's tenant KEK wraps
> no secret (`specs/escalations/2026-12-15-tenant-kek-wraps-no-secret.md`).
> Under ADR-003 the (N) lemmas fail, so `kiseki_safety` does not cover that
> design.

> **The attribution gate's figure.** It is computed from
> `verification/README.md`'s claims column by
> `verification/invariant-attribution.py`.
> - On **2026-12-15**, after Phase 23c, it reports **173 supported, 0
>   unsupported, 0 allowlisted** across 34 rows. That is 180 after Phase
>   23b, less the claims trimmed from rows 9 and 11.
> - On 2026-12-14 it reported 228 across 38 rows. Retiring 4 rows and
>   trimming the others removed 48 claims.
> - Phase 22a emptied the allowlist.
>
> **That figure was 130 the day before, and the 48-claim jump is a gate
> fix, not new proof.** `invariant-attribution.py` read `cells[3]` for every
> README row. After its `ROW` regex consumes the leading `| n |`, that is
> the claims column for a 6-cell Anneal row but the **trailing empty cell**
> for a 4-cell protocol row — so all five protocol modules contributed
> exactly zero claims while still counting as scanned rows, and the sweep
> read as perfect because it had nothing to check. 130 → 159 on the column
> fix alone, → 178 with the three new module rows. **A row whose claims
> cannot be located is not a row that passed.** Residual weakness, unfixed:
> a protocol row's haystack is its own `.lean` file, so those claims are
> self-witnessing — the gate confirms the module *names* the ID, never that
> it proves anything about it.
>
> The earlier clean sweep covered **18** families, not 19:
> its `INV` pattern (`invariant-attribution.py:73`,
> `I-[A-Za-z]{1,4}(?:[0-9]{1,2}[a-z]?|-[A-Za-z]+)`) matches neither
> `I-FUSE-1` nor any other `I-FUSE-n`, so unit 24's claims are reported as
> neither `ok` nor `BAD` — they are skipped. The FUSE family's coverage
> rests on `inplace_fuse_safety_kernel/Spec.lean`'s own prose (which names
> I-FUSE-1, -2, -3, -3.1, -4, -7, -8 — not -5, and -6 only via a
> compile-fail test). Found 2026-12-13.
>
> **`make verify` contains no Lean.** It is `rust-fmt-check`,
> `rust-clippy`, `test-fast`, `arch-check` and **five Python scripts**
> (`Makefile:303`): `kernel-coverage`, `invariant-attribution`,
> `unit-source-integrity`, `unbound-steps`, `self-witnessing-steps`. Those
> scripts are what connect the proofs to shipped code — reachability, step
> honesty, proof-claim attribution, receipt digests — and they are regex
> heuristics over source text, strictly weaker than the proofs they
> police. The proofs cannot be fooled by a bad regex; equally, they say
> nothing about whether a caller exists. **Enforcement parity lives in the
> Python half**, which is why `kernel-coverage.py` is called the
> programme's own instrumentation and why its correctness (Phase 18a) came
> before any wiring.
>
> **Do not read 119/145 as an enforcement figure.** It counts a function as
> referenced even when the only reference is a wrapper nothing calls or a
> test. Keep **Specified / Proven / Enforced** distinct — a proof does not
> imply a caller. That distinction is the whole subject of
> `specs/implementation/enforcement-parity.md`.
>
> **Known stale and NOT refreshed here**, because each needs a real sweep
> rather than a re-count: the per-crate confidence rollup, the BDD depth
> distribution, the per-feature table, the invariant enforcement summary,
> and the ADR status table. Each now carries a dated marker naming what is
> wrong with it — read the marker, not the numbers. Everything below the
> banner is dated 2026-04-26 unless a `2026-12-13` note says otherwise.
>
> **Two of the April "top 5 gaps" are closed, and both were closed by code a
> later reader took for missing.** Gap 1 (persistence.feature) and gap 4
> (the self-witnessing Then anti-pattern) are resolved; gap 3's two API
> prerequisites shipped while the step comments still announce them as
> absent. The pattern is worth naming: in this repo, **a comment saying a
> thing is needed outlives the thing being built**. Grep for the symbol
> under several spellings before writing that it does not exist.
>
> **Current sources of truth**: root `CLAUDE.md` (counts and phase),
> `specs/implementation/enforcement-parity.md` (the programme, its
> decisions and progress), `specs/escalations/` (**46 files** on 2026-12-18, open count not
> re-derived; **31 files, 23 open** as of 2026-12-15; `ls specs/escalations/*.md | wc -l`; open = no closed or superseded status line).

**Checkpoint**: 2026-04-26 (post-Phase 14 — backup/restore, security
hardening, slow-suite Raft, end-to-end tracing). **Everything below this
line dates from that checkpoint unless a dated note says otherwise.** The
banner above is the only part of this file re-measured on 2026-12-13.

**Fidelity sweeping is no longer the live activity.** The programme since
2026-12-12 is `specs/implementation/enforcement-parity.md` (Phase 18
onward, recorded through Phase 22c): closing the gap between Proven and
Enforced, one invariant family at a time, recording positives as well as
negatives. The 2026-04-30 Phase-17 incremental audit (`phase-17-audit.md`,
Gate 2 conditional pass, 2 High findings A1/A2 on I-2's halt-mode 503 path)
was the last audit in the old cadence; its findings were never closed in
this file. Read `enforcement-parity.md` for the current plan and
`specs/escalations/` for what is open.

**A re-sweep is wanted, not scheduled.** The per-crate confidence rollup,
the depth distribution, the per-feature table, the invariant enforcement
summary and the "ADRs (32 accepted)" section below all need a real sweep
rather than a re-count, which is why they have been left at 2026-04-26
rather than patched. Treat them as a record of what the April sweep found,
not as a description of the tree.

**One Phase 14 claim is now known false and is recorded here so it is not
repeated:** the checkpoint said "41 `todo!()` stubs in raft.rs + 18 in
log.rs all closed". Measured 2026-12-13 —
`grep -rc 'todo!(' crates/kiseki-acceptance/tests/steps/*.rs` — the step
files hold **155** `todo!()` bodies, including 11 in `raft.rs` and 15 in
`log.rs`. Whatever was closed in April did not stay closed, or the claim
counted a different set.

---

## Per-crate status (production code) — 2026-04-26, 17 of 22 crates

Confidence reflects: (a) unit + integration test coverage, (b) BDD
depth at the @integration tier, (c) presence of real backend exercises.

> **This table covers 17 crates; there are 22 production crates.** Absent
> and never swept: `kiseki-backup`, `kiseki-tracing`, `kiseki-chunk-cluster`,
> `kiseki-fuse`, `kiseki-fuse-sys` (`ls -d crates/*/Cargo.toml` → 24, minus
> the two test-only crates). The per-crate test counts and the 374 total
> below are the April figures: the live Tier 1 total is **2,831**
> (`cargo nextest list --profile fast --workspace --exclude
> kiseki-acceptance | wc -l`, 2026-12-13), +23 `#[ignore = "slow:…"]` in
> Tier 2. Every per-crate row below is low by 2-10×; `kiseki-gateway` alone
> has 651, not 39. Two notes in the table are additionally known stale: the
> `@integration` tier it rates now covers only 64 of 402 scenarios, and
> `RaftTestCluster::add_learner` / `change_membership` **do now exist**
> (`crates/kiseki-log/src/raft/test_cluster.rs:485`, `:565`) — it is the
> *step bodies* at `tests/steps/raft.rs:504`, `:509`, `:514` that still
> say "needs" them and remain `todo!()`.

| Crate | Status | Unit+Integ | BDD coverage | Confidence | Notes |
|---|---|---:|---|---|---|
| kiseki-common         | DONE   | 18 | n/a (types only) | HIGH | HLC, ids, InlineStore trait, ChunkId/KeyEpoch serde |
| kiseki-crypto         | DONE   | 32 | THOROUGH (in scope) | HIGH | AEAD, HKDF, envelope, shred, mlock — covered by real round-trips |
| kiseki-proto          | DONE   |  6 | n/a | HIGH | Protobuf round-trip tests |
| kiseki-raft           | DONE   | 16 | MOCK→THOROUGH (slow only) | MEDIUM | TCP transport + RedbRaftLogStore exercised in unit tests; @slow BDD scenarios use RaftTestCluster but membership-change/snapshot transfer steps are `todo!()` |
| kiseki-transport      | DONE   | 21 | n/a (TLS in BDD is symbolic) | HIGH | Real X.509 + SPIFFE SAN + CRL revocation tests |
| kiseki-keymanager     | DONE   | 35 | MOCK | HIGH | Epochs, rotation, persistent Raft log unit-tested. BDD scenarios use MemKeyStore; external-KMS feature is SHALLOW |
| kiseki-log            | DONE   | 50 | THOROUGH (split/merge/inline), STUB (slow Raft) | MEDIUM | Real auto-split, merge, inline offload, throughput guard, compaction. Slow Raft scenarios mostly `todo!()` |
| kiseki-audit          | DONE   | 19 | SHALLOW (audit-event tests fabricate the event) | LOW-MEDIUM | Real append-only + Raft store; ~30 BDD Then steps construct AuditEvent in test body |
| kiseki-chunk          | DONE   | 34 | THOROUGH (EC + small-file + dedup) | HIGH | Real EC reconstruction, real refcount, real SmallObjectStore. Device-management Thens weak |
| kiseki-block          | DONE   | 26 | THOROUGH (FileBackedDevice round-trip) | HIGH | 18 of 27 BDD scenarios THOROUGH; auto-detect Thens are SHALLOW because file-backed always reports Virtual |
| kiseki-composition    | DONE   | 12 | THOROUGH (cross-context delta inspection) | HIGH | Real CRUD + log bridge + multipart + versioning |
| kiseki-view           | DONE   | 13 | MOCK→SHALLOW | MEDIUM | Real ViewStore + pin lifecycle; materialization assertions weak |
| kiseki-advisory       | DONE   | 13 | MOCK (in BDD), THOROUGH (in unit) | MEDIUM | Adds: TelemetryBus (per-caller scoping unit-tested by phase-13f); BDD step doesn't always invoke the bus |
| kiseki-gateway        | DONE   | 39 | THOROUGH (S3 + NFS3 + NFS4 + locks) | HIGH | Real InMemoryGateway end-to-end; some Thens still construct fresh BudgetEnforcer/LockManager (phase-13f §1, §3) |
| kiseki-client         | DONE   | 23 | SHALLOW | LOW-MEDIUM | FUSE ops + discovery work; RDMA/CXI transport scenarios set string flags only |
| kiseki-control        | DONE   | 22 | MOCK→THOROUGH | HIGH | Adds: node_lifecycle::DrainOrchestrator (phase-13f). Topology, tenant CRUD, IAM, federation use real stores |
| kiseki-server         | WIRED  |  2 | (composed) | MEDIUM | Composes everything; no own BDD |

Total unit + integration tests: ~~**374** pass, 0 fail~~ — 2026-04-26.
**Live figure 2026-12-13: 2,831 in Tier 1 + 23 slow-marked in Tier 2**
(`cargo nextest list --profile fast --workspace --exclude
kiseki-acceptance`). Not a pass/fail claim: `list` enumerates, it does
not run.

### Confidence rollup

| Level | Crates | What it means |
|---|---|---|
| HIGH    | 9 | common, crypto, proto, transport, keymanager, log (modulo slow Raft), chunk, block, composition, gateway, control — real backends exercised, falsifiable assertions |
| MEDIUM  | 5 | raft (slow gaps), audit, view, advisory, server |
| LOW-MED | 2 | client (RDMA/CXI symbolic), audit (test-fabricated events) |

(No LOW — every crate has at least one real-backend test. The LOW-MED
distinction matters: a crate with mostly correct code but BDD
scenarios that don't really test it is functionally OK at unit tier
but mis-labeled at integration tier.)

---

## BDD coverage

### Counts — re-measured 2026-12-13

| Metric | Value | Command |
|---|---:|---|
| Feature files | 29 | `ls specs/features/*.feature \| wc -l` |
| `Scenario:` headers (all tags) | 402 | `grep -hE '^\s*Scenario' specs/features/*.feature \| wc -l` |
| …of which `@deferred-feature` (never run) | 36 | 23 `native-gateway`, 8 `device-inventory`, 1 each in `cluster-formation`, `multi-node-raft` ×2, `pnfs-rfc8435`, `small-file-placement` |
| …of which `@slow` (Tier 2 only) | 62 | tag census over the same files |
| …of which `@integration` (incl. feature-level tags) | 64 | the tier the depth table below rates |
| …of which `@flaky` (gets 2 retries) | 4 | 3 live + 1 on a deferred scenario |
| Scenarios the runner executes | **370** | 402 − 1 outline + 6 `Examples` − 36 deferred − 1 `@e2e-deferred`; matches the Tier 2 run exactly |
| Step-definition files | 36 | `ls crates/kiseki-acceptance/tests/steps/*.rs \| wc -l` |
| Step functions | 3,533 | `grep -hcE '^\s*#\[(given\|when\|then)'` |
| …unreachable from any scenario | 1,877 | `python3 verification/unbound-steps.py` (at the ratcheting ceiling) |
| `todo!()` step bodies | 155 | `grep -rc 'todo!(' .../steps/*.rs` |
| Tier 2 result on `main` | **RED** | 368 pass + 2 fail, 2026-12-13 `62e1f71` — see `enforcement-parity.md` |

The two rows that matter most: **`@integration` no longer describes the
suite** (64 of 402), so every per-tier figure below is rating a sixth of
it; and **over half the step definitions are unreachable from any
scenario** (1,877 of 3,533), so a step existing says nothing about a
scenario exercising it.

### Depth distribution — 2026-04-26, STALE, needs a re-sweep

> Rated against the 241-scenario `@integration` tier as it stood in April.
> That tier now holds 64 scenarios and the suite holds 402. Do not
> arithmetic these percentages forward; they need re-rating, not rescaling.

| Depth | @integration count | % |
|---|---:|---:|
| THOROUGH (real backend, falsifiable) | 35 + 10 (phase-13f) = 45  | 19% of 241 |
| MOCK (real domain logic, in-memory)  | 92 + 4  (phase-13f) = 96  | 40% of 241 |
| SHALLOW (constructor axiom / vacuous) | 81 + 0 = 81               | 34% of 241 |
| STUB (`todo!()` / empty / no impl)    | 19 + 0 = 19               |  8% of 241 |

(Phase-13f rated 4 SHALLOW + 4 MOCK + 6 THOROUGH within its 14
scenarios; aggregated above.)

### Per-feature distribution (with phase-13f scenarios merged in)

| Feature | Total | THOR | MOCK | SHAL | STUB |
|---|---:|---:|---:|---:|---:|
| authentication              | 0   | —  | —  | —  | — |
| block-storage               | 27  | 18 |  6 |  3 |  0 |
| chunk-storage               | 6   |  4 +1 (phase-13f) = 5 |  2 |  0 |  0 |
| cluster-formation           | 23  |  4 |  9 |  6 |  4 |
| composition                 | 1   |  1 |  0 |  0 |  0 |
| control-plane               | 8   |  0 |  6 |  2 |  0 |
| device-management           | 12  |  2 |  3 |  6 |  1 |
| erasure-coding              | 3   |  3 |  0 |  0 |  0 |
| external-kms                | 18  |  0 |  3 | 14 |  1 |
| key-management              | 6   |  1 |  4 |  1 |  0 |
| log                         | 17  | 6 + 4 (p13f-T) = 10 |  4 |  3 |  4 |
| multi-node-raft             | 30  |  6 |  9 |  3 | 12 |
| native-client               | 9   |  1 |  2 |  6 |  0 |
| operational                 | 11  | 3 + 4 (p13f-T) = 7 |  3 +2 (p13f) =5 |  4 |  1 |
| persistence                 | 14  |  0 |  0 |  0 | 14 |
| protocol-gateway            | 14  | 4 + 6 (p13f-T) =10 |  3 |  0 +4 (p13f) = 4 (4 are M) |  0 |
| small-file-placement        | 13  |  1 |  3 |  9 |  0 |
| storage-admin               | 20  |  3 |  6 | 11 |  0 |
| view-materialization        | 8   |  1 |  3 |  4 |  0 |
| workflow-advisory           | 1   |  0 |  1 |  0 |  0 |

---

## Invariants — enforcement summary — 2026-04-26, SUPERSEDED

> **Do not use this table.** It totals **96** invariants across 11
> categories; `specs/invariants.md` holds **185** across **19** families
> (`grep -cE '^\| *I-[A-Za-z]' specs/invariants.md` → 185, 2026-12-13), so
> it is missing 89 invariants and 8 whole families (device, composition,
> consistency, integrity, external-KMS, time, pNFS, composition-persistence,
> native-gateway, client-cache, FUSE). Its "Enforced (real test)" column is
> also the wrong question: it records *a test exists*, which is not *the
> shipped path applies the rule*.
>
> The live answer is `specs/architecture/enforcement-map.md`
> §"Verified enforcement status" — 18 of 118 family-table rows carry a
> verdict, 100 have never been checked, and **no row has ever been marked
> ENFORCED**. Closing that is the whole of
> `specs/implementation/enforcement-parity.md`. Kept below only because
> deleting a sweep's output loses the record of what April believed.

| Category | Count | Enforced (real test) | Documented (no falsifying test) |
|---|---:|---:|---:|
| Log (I-L1..L15)                  | 15 | I-L1, L2 (in unit), L6, L11, L12, L13, L14, L15 (8) | L3, L4, L5, L7, L8, L9 (some unit-tested), L10 (7) |
| Chunk (I-C1..C8)                 | 8  | I-C1, C2, C3, C4 (4) | I-C5, C6, C7, C8 (4) |
| Key (I-K1..K14)                  | 14 | I-K1, K2, K3, K4, K6, K7, K8 (7) | I-K5, K9..K14 (7) |
| Tenant (I-T1..T7)                | 7  | I-T1 partially, I-T2, T3 (3) | I-T4..T7 (4) |
| View (I-V1..V4)                  | 4  | I-V1 partially | I-V2..V4 (3) |
| Auth (I-Auth1..4)                | 4  | I-Auth1..4 in unit | (BDD scenarios moved out) |
| Audit (I-A1..A5)                 | 5  | I-A1, A2 in unit | I-A3..A5 (3) — test-fabricated events |
| Operational (I-O1..O6)           | 6  | I-O1, O2, O3 | I-O4, O5, O6 |
| Advisory (I-WA1..WA19)           | 19 | I-WA1..7 (unit), I-WA5 (phase-13f unit) | I-WA8..WA19 (mostly doc-only) |
| Small-File (I-SF1..SF7)          | 7  | I-SF1, SF5, SF6 (in unit) | I-SF2, SF3, SF4, SF7 (4) |
| Node lifecycle (I-N1..N7, ADR-035) | 7 | I-N1, N4, N6, N7 (phase-13f) | I-N2, N3, N5 (3) |
| **Total**                        | **96** | ~46 enforced | ~50 documented-only |

(96 = the 63 in the prior INDEX + 7 from ADR-035 + 19 (Advisory) +
7 small-file. Prior INDEX combined some categories; this is the
finer-grained current count from `enforcement-map.md` after
phase-13f.)

---

## ADRs — 2026-04-26, STALE

> **The headline was "32 accepted"; there are 52 ADRs, 43 Accepted, 8
> Proposed, 1 Rejected** (per-file `Status:` line, 2026-12-13). The table
> below stops at ADR-032 and so says nothing about ADRs 033-051 or 057 —
> which is where the open design work is. Two of its rows are additionally
> wrong today:
>
> - **025 "ENFORCED in unit"** — ADR-025's own status line reads
>   `**Status**: Proposed.`
> - **028 "provider abstraction does not exist"** — it exists. The
>   `TenantKmsProvider` trait ships with **four** implementations,
>   feature-gated in `release.yml:170` (`kms-vault`, `kms-aws`, `kms-azure`,
>   `kms-gcp`). What is missing is the *configuration surface*: the only
>   registry is `tests/world/kms.rs:11` and no tenant can select a provider
>   through the product. See the dated update under gap 2 below.
>
> Per-ADR enforcement status belongs in `enforcement-map.md`, not here.

Phase-13f-audit's per-ADR enforcement table covers ADRs 021, 030, 034,
035 — copy that for those.

For other ADRs:

| ADR | Decision | Status |
|---|---|---|
| 001-019 | Foundational decisions | Mostly ENFORCED via unit tests, structurally enforced by code organization |
| 020 | Workflow Advisory | ENFORCED in unit (BudgetEnforcer + WorkflowTable); BDD MOCK |
| 022 | Transport (TLS) | ENFORCED in unit (kiseki-transport); BDD scenarios SHALLOW (TLS termination handled upstream) |
| 023 | Native client (FUSE/SDK) | DOCUMENTED in BDD (RDMA/CXI symbolic) |
| 025 | Storage admin gRPC | ENFORCED in unit; BDD MOCK→SHALLOW |
| 026 | Multi-node Raft | ENFORCED in unit; BDD MOCK in slow tier (when run); STUB for membership change |
| 027 | Control plane migration | ENFORCED in unit + BDD MOCK |
| 028 | External KMS providers | DOCUMENTED only — provider abstraction does not exist; BDD SHALLOW |
| 029 | Block storage (raw devices) | ENFORCED via FileBackedDevice in BDD |
| 031 | Client-side cache | ENFORCED in unit + BDD MOCK |
| 032 | Async GatewayOps | ENFORCED in unit; BDD coverage limited |

---

## Highest-priority gaps (top 5) — opened 2026-04-26, triaged 2026-12-13

Listed in descending impact order as of April. Each gap now carries a
dated verdict; **two of the five are closed**, and both were closed by code
that a later reader assumed was still missing. Check before re-raising.

### 1. persistence.feature is fully unimplemented — **CLOSED (2026-12-13)**

**File**: `specs/features/persistence.feature` (14 scenarios) +
`crates/kiseki-acceptance/tests/steps/log.rs` (was `:752-1228`, 9 `todo!()`).

> **Resolved — do not re-raise.** Action (a) landed: `PersistentShardStore`
> is promoted into the World (`tests/acceptance.rs:499-544`, with an
> `open`-or-reuse helper and a real close-then-reopen-against-the-same-path
> cycle). Action (b) landed: all 14 scenarios are now `@library @slow` —
> *not* `@integration @slow` — so they run in Tier 2, and the 2026-12-13
> Tier 2 measurement's two failures are both in `multi-node-raft.feature`,
> neither in `persistence.feature`. Action (c) is moot. What remains is a
> *naming* question, not a coverage one: these scenarios exercise the store
> directly rather than a running server, which is what `@library` denotes.

The April finding, kept for the record: all 14 scenarios were
`@integration @slow`, step bodies ranged from `todo!()` to "no matching
step", they did not run by default, and the prior INDEX nevertheless
claimed 14/14 pass. Durability invariants I-L1, I-L4, I-K6, I-V3, I-SF5
were unenforced at integration tier.

### 2. external-kms.feature is local-AEAD round-trips, not provider tests — **HALF CLOSED (2026-12-13)**

**File**: `crates/kiseki-acceptance/tests/steps/kms.rs` (1737 lines).

14 of 18 scenarios construct `TenantKek::new([byte; 32], …)` inside
the test body, seal/unwrap an envelope, and assert the round-trip.
~~No `TenantKmsProvider` trait or implementation exists.~~ **It exists —
see the dated update below; the April sentence is wrong and is struck
rather than deleted so nobody re-derives it.** ADR-028's
provider-validated, audit-logged, in-hardware unwrap claims are
non-falsifiable.

> **Update 2026-12-13 — half resolved, and the gap moved up a level.**
> The trait exists (`kiseki-keymanager/src/provider.rs:26`) and **five**
> implementations ship (re-counted 2026-12-13,
> `grep -rn 'impl TenantKmsProvider' crates/`): `InternalProvider` plus the
> four cloud backends feature-gated in `release.yml:170` (`kms-vault`,
> `kms-aws`, `kms-azure`, `kms-gcp`), so
> (a) and (b) below are done. But the only registry holding them is
> `crates/kiseki-acceptance/tests/world/kms.rs:11` — **test-only** — and
> `kiseki-server` contains no reference to `vault` at all. **No tenant can
> select a KMS provider through the product**, so ADR-028 is built at the
> provider layer with no configuration surface. Decided in scope
> 2026-12-13; see
> `specs/escalations/2026-12-13-adr-057-enforcement-points-verified.md`
> claim 4 and the decision recorded in `enforcement-parity.md`. Needs no
> new ADR — ADR-028 owns this.

**Implementer action**:
(a) ~~Implement at least a stub `TenantKmsProvider` trait with one
in-process backend~~ — done, `InternalProvider`
(`kiseki-keymanager/src/internal_provider.rs:62`).
(b) ~~Add `httptest`-based Vault stub for the Vault scenarios~~ — done,
`VaultProvider` (`vault_provider.rs:201`) + `tests/e2e/test_vault_kms.py`
(5 tests, real Vault in compose).
(c) **Still open**: replace each Then-body local roundtrip with a call
through the provider; assert the provider observed the operation.
(d) **New, and the bigger half**: give the product a configuration
surface. `grep -rni vault crates/kiseki-server/src/` returns **0**.

### 3. multi-node-raft membership/snapshot/TLS scenarios are `todo!()` — **PARTLY CLOSED (2026-12-13)**

**File**: `crates/kiseki-acceptance/tests/steps/raft.rs:323-353,
442-454, 461-486, 504-512, 528-534, 1036-1085, 1142-1158, 1233-1338`.

12 of 30 multi-node-raft scenarios have `todo!()` bodies. They are
@slow and gated; ADR-026 invariants I-L2, I-L4, ADR-030 §7 (learner
read accelerator), ADR-035 drain → real Raft mechanics are
unenforced.

> **Partly closed, and the open part is narrower than it looks
> (2026-12-13).** Actions (a) and (b) **are done** —
> `RaftTestCluster::add_learner` (`crates/kiseki-log/src/raft/test_cluster.rs:485`)
> and `change_membership` (`:565`) exist, and `full_snapshot` is implemented
> on `test_cluster.rs:156`, `mem_transport.rs:143`, `tcp_transport.rs:1366`
> and `network.rs:57`. Action (d) is done: Tier 2 runs the `@slow` tier on
> push-to-main and nightly (`bdd.yml`), and its failures are now surfaced —
> that is how the Tier-2-red finding was made.
>
> Only **(c)** is open, and it is now a *step-body* job, not an API job.
> `raft.rs` holds 11 `todo!()` bodies, three of which still announce the
> very APIs that shipped: `:504` "needs `RaftTestCluster::add_learner` +
> `change_membership` API", `:509` and `:514` "needs snapshot transfer
> support in `TestNetwork::full_snapshot`". The remaining eight want TLS
> transport in `RaftTestCluster` (`:424`, `:434`), a message-inspection
> hook in `TestRouter` (`:429`), persistent-storage simulation (`:519`,
> `:524`, `:547`), and latency/throughput instrumentation (`:603`, `:625`).
> Re-read the stale comment before concluding the API is missing.

### 4. The "construct a fixture in the Then body and assert on it" anti-pattern — **CLOSED (2026-12-13)**

Recurred in 7 step files.

Sites: `kms.rs` (TenantKek), `view.rs:528` (VersionStore),
`admin.rs:1069` (CompactionProgress), `operational.rs:171` (KeyCache),
`operational.rs:1700` (KeyCache TTL), `client.rs` (transport flags),
`small_file.rs:175-220` (World-state round-trips). Plus the 4 sites
phase-13f flagged (LockManager × 1, BudgetEnforcer × 3).

> **CLOSED (2026-12-13) — the check exists and gates.** Action (a) is
> `verification/self-witnessing-steps.py`, a **hard-zero** gate (no
> backlog allowance) wired into `make verify` (`Makefile:303`) and required
> on `main` as the status check "BDD Then Steps Do Not Write What They
> Assert". Run today it reports:
>
> ```
> self-witnessing-steps: OK (2006 Then definitions, 0 self-witnessing,
>                            221 inert at the baseline)
> ```
>
> A companion gate, `unbound-steps.py` ("BDD Steps Are Reachable From A
> Scenario"), ratchets the unreachable-step count: 3,533 definitions,
> 1,877 unreachable, at the ceiling. Action (b) was worked site-by-site in
> Phase 18f, which found and fixed three fabricated depth witnesses.
>
> **The gates have a known blind spot** — see `enforcement-map.md` on
> `then_tuning_values` (`admin.rs:1124`), which builds two local
> `CompactionConfig`s and asserts they differ: self-witnessing in substance,
> invisible to the script because the values are locals rather than world
> state. The 221 "inert" steps are the other half of that baseline.

### 5. Audit-event Then steps reproduce an "I am the producer" pattern in 30+ sites — **OPEN**

Sites grep'd: 12 `// TODO: wire audit infrastructure` in crypto.rs,
6 in chunk.rs, 5 in auth.rs, plus uncounted "construct AuditEvent
literal" sites in operational.rs (lines 60-100, 130-145, 855-870,
920-940, 1000-1015, 1080-1100), admin.rs:331 etc.

> **Still open, barely moved, and now owned by an ADR (2026-12-13).** The
> marker count is **22**, down one from 23:
> `grep -rc "TODO: wire audit infrastructure" .../steps/*.rs` → crypto.rs
> 11, chunk.rs 6, auth.rs 5. Action (c) is done — the escalation
> `specs/escalations/audit-emission-gap.md` exists — and the decision it
> forced is now **ADR-057 "Audit emission and operator alerting"
> (Accepted, rev 2)**, so the emission side has a design rather than a
> TODO. Actions (a) and (b) are not done.
>
> Scope beyond the steps, from `enforcement-map.md`: I-A4 (audit as a
> delta-GC floor) is **UNBUILT** because `kiseki-audit` never reads the
> delta log at all — `AuditStore::append(event)` is a push API, so there
> is no audit position to register with `gc_boundary()`. I-A6 (tuning
> changes audited) is **UNBUILT**: `SetTuningParams`
> (`kiseki-server/src/storage_admin.rs:945`) emits nothing, and the only
> `TuningParameterChanged` in the tree is a struct declared inside a unit
> test body. Fixing the Then steps does not fix either.

**Implementer action**:
(a) Add a helper `assert_audit_event_emitted_for(world, predicate)`
that captures `world.audit_log.tip()` *before* the When and asserts
it advanced *as a side-effect*.
(b) For each site, replace `world.audit_log.append(AuditEvent{…})`
inside the Then with a call to the helper.
(c) ~~Where the production code does not emit, file an escalation in
`specs/escalations/audit-emission-gap.md`~~ — done; superseded by
ADR-057.
